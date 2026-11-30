//! Native GitHub PR inspector. Reads the open PR of the checked-out branch through
//! the user's already authenticated `gh` CLI (read-only queries) and renders rows.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Deserializer};

use super::{output, Line, Tone};

const QUERY: &str = r#"query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequests(headRefName: $branch, states: OPEN, first: 1) {
      nodes {
        number title url isDraft headRefName baseRefName
        commits(last: 1) { nodes { commit { statusCheckRollup {
          contexts(first: 100) { nodes {
            __typename
            ... on CheckRun { name status conclusion detailsUrl }
            ... on StatusContext { context state targetUrl }
          } }
        } } } }
        comments(last: 30) { nodes { author { login } body url createdAt } }
        reviews(last: 30) { nodes { author { login } body url submittedAt } }
        reviewThreads(first: 100) { nodes {
          isResolved path line originalLine
          comments(first: 1) { totalCount nodes { author { login } body url } }
        } }
      }
    }
  }
}"#;

// ponytail: one page of open PRs bounds output; stacks deeper than this are cut. Paginate if needed.
const OPEN_PR_LIMIT: &str = "300";
const MAX_CHECKS: usize = 30;
const MAX_THREADS: usize = 50;
const MAX_COMMENTS: usize = 20;
const TEXT_COLS: usize = 160;
const BODY_ROWS: usize = 2;
const BODY_SCAN: usize = 4000;

fn nn<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct Pr {
    #[serde(deserialize_with = "nn")]
    number: u64,
    #[serde(deserialize_with = "nn")]
    title: String,
    #[serde(deserialize_with = "nn")]
    url: String,
    #[serde(deserialize_with = "nn")]
    is_draft: bool,
    #[serde(rename = "headRefName", deserialize_with = "nn")]
    head: String,
    #[serde(rename = "baseRefName", deserialize_with = "nn")]
    base: String,
}

#[derive(Deserialize, Default)]
#[serde(default, bound(deserialize = "T: Deserialize<'de> + Default"))]
struct Nodes<T: Default> {
    #[serde(deserialize_with = "nn")]
    nodes: Vec<T>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Author {
    login: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CommentNode {
    author: Option<Author>,
    body: Option<String>,
    url: Option<String>,
    created_at: Option<String>,
    submitted_at: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ThreadComments {
    #[serde(deserialize_with = "nn")]
    total_count: u64,
    #[serde(deserialize_with = "nn")]
    nodes: Vec<CommentNode>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Thread {
    #[serde(deserialize_with = "nn")]
    is_resolved: bool,
    path: Option<String>,
    line: Option<u64>,
    original_line: Option<u64>,
    comments: ThreadComments,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Context {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
    context: Option<String>,
    state: Option<String>,
    target_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Rollup {
    contexts: Nodes<Context>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommitNode {
    commit: Option<CommitInner>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CommitInner {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PrNode {
    #[serde(flatten)]
    pr: Pr,
    #[serde(deserialize_with = "nn")]
    commits: Nodes<CommitNode>,
    #[serde(deserialize_with = "nn")]
    comments: Nodes<CommentNode>,
    #[serde(deserialize_with = "nn")]
    reviews: Nodes<CommentNode>,
    #[serde(deserialize_with = "nn")]
    review_threads: Nodes<Thread>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DefaultBranch {
    name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Repository {
    default_branch_ref: Option<DefaultBranch>,
    pull_requests: Nodes<PrNode>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Data {
    repository: Option<Repository>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Response {
    data: Option<Data>,
}

fn gh_on_path() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| d.join("gh").is_file() || d.join("gh.exe").is_file())
}

/// Read-only command pinned to the selected checkout: no prompts, no pager, no
/// inherited repository selection.
fn command(program: &str, cwd: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(program);
    c.args(args).current_dir(cwd);
    for k in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
        "GH_REPO",
    ] {
        c.env_remove(k);
    }
    c.env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_SPINNER_DISABLED", "1")
        .env("NO_COLOR", "1");
    c
}

pub(crate) async fn load(cwd: &Path) -> Result<Vec<Line>, String> {
    if !gh_on_path() {
        return Err("GitHub CLI (gh) not found".into());
    }
    let branch = output(
        command("git", cwd, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "git branch",
    )
    .await
    .map_err(|_| "Not a git repository".to_string())?;
    let branch = String::from_utf8_lossy(&branch).trim().to_string();
    let dir = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if branch == "HEAD" {
        return Ok(vec![
            Line::styled(
                &[
                    (&safe_text(&dir), Tone::Dim),
                    (" · detached HEAD", Tone::Dim),
                ],
                None,
            ),
            Line::styled(&[("No branch, so no PR to show", Tone::Dim)], None),
        ]);
    }

    let query = format!("query={QUERY}");
    let branch_arg = format!("branch={branch}");
    // -f (raw string) for the branch: -F would read "@file" values.
    let args = [
        "api",
        "graphql",
        "-F",
        "owner={owner}",
        "-F",
        "name={repo}",
        "-f",
        branch_arg.as_str(),
        "-f",
        query.as_str(),
    ];
    let raw = match output(command("gh", cwd, &args), "gh pr").await {
        Ok(raw) => raw,
        Err(_) => {
            return Err(
                if output(command("gh", cwd, &["auth", "status"]), "gh auth")
                    .await
                    .is_err()
                {
                    "GitHub CLI is not logged in; run gh auth login"
                } else {
                    "GitHub query failed (no GitHub remote, or network error)"
                }
                .into(),
            )
        }
    };
    let resp: Response =
        serde_json::from_slice(&raw).map_err(|_| "Unexpected GitHub response".to_string())?;
    let repo = resp
        .data
        .and_then(|d| d.repository)
        .ok_or_else(|| "No GitHub repository for this checkout".to_string())?;
    let default_branch = repo
        .default_branch_ref
        .and_then(|b| b.name)
        .unwrap_or_default();
    let Some(node) = repo.pull_requests.nodes.into_iter().next() else {
        return Ok(no_pr(&dir, &branch));
    };

    // A failure here only hides the stack.
    let open: Vec<Pr> = output(
        command(
            "gh",
            cwd,
            &[
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                OPEN_PR_LIMIT,
                "--json",
                "number,title,url,isDraft,headRefName,baseRefName",
            ],
        ),
        "gh pr list",
    )
    .await
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default();

    Ok(render(&dir, &branch, node, &open, &default_branch))
}

fn context_row(dir: &str, branch: &str) -> Line {
    Line::styled(
        &[
            (&safe_text(dir), Tone::Dim),
            (" · ", Tone::Dim),
            (&safe_text(branch), Tone::Branch),
        ],
        None,
    )
}

fn no_pr(dir: &str, branch: &str) -> Vec<Line> {
    vec![
        context_row(dir, branch),
        Line::plain(""),
        Line::styled(&[("No open PR for this branch", Tone::Dim)], None),
    ]
}

#[derive(PartialEq)]
enum State {
    Pass,
    Fail,
    Pending,
    Skip,
}

fn check_run_state(status: &str, conclusion: &str) -> State {
    if status != "COMPLETED" {
        return State::Pending;
    }
    match conclusion {
        "SUCCESS" | "NEUTRAL" => State::Pass,
        "SKIPPED" | "STALE" => State::Skip,
        _ => State::Fail,
    }
}

fn context_state(state: &str) -> State {
    match state {
        "SUCCESS" => State::Pass,
        "PENDING" | "EXPECTED" => State::Pending,
        _ => State::Fail,
    }
}

/// Chain of open PRs linked base -> head around `cur`, bottom first. Empty when
/// `cur` is not stacked with any other open PR.
fn stack_of(cur: &Pr, open: &[Pr], default_branch: &str) -> Vec<Pr> {
    let by_head = |h: &str| open.iter().find(|p| p.head == h);
    let mut seen = vec![cur.number];
    let mut below: Vec<Pr> = Vec::new();
    let mut base = cur.base.clone();
    while base != default_branch {
        match by_head(&base) {
            Some(p) if !seen.contains(&p.number) => {
                seen.push(p.number);
                below.insert(0, p.clone());
                base = p.base.clone();
            }
            _ => break,
        }
    }
    let mut stack = below;
    stack.push(cur.clone());
    let mut head = cur.head.clone();
    loop {
        let children: Vec<&Pr> = open
            .iter()
            .filter(|p| p.base == head && !seen.contains(&p.number))
            .collect();
        seen.extend(children.iter().map(|p| p.number));
        stack.extend(children.iter().map(|p| (*p).clone()));
        if children.len() != 1 {
            break;
        }
        head = children[0].head.clone();
    }
    if stack.len() == 1 {
        stack.clear();
    }
    stack
}

fn render(dir: &str, branch: &str, node: PrNode, open: &[Pr], default_branch: &str) -> Vec<Line> {
    let pr = &node.pr;
    // Every link must share the PR's validated https host.
    let host = host_of(&pr.url);
    let link = |u: Option<&str>| {
        u.filter(|u| host.is_some() && host_of(u) == host)
            .map(str::to_string)
    };
    let mut out: Vec<Line> = vec![context_row(dir, branch)];
    let mut row = |parts: &[(&str, Tone)], url: Option<String>| out.push(Line::styled(parts, url));

    row(&[], None);
    let pr_url = link(Some(&pr.url));
    let (state, state_tone) = if pr.is_draft {
        ("◌ Draft", Tone::Dim)
    } else {
        ("● Open", Tone::Good)
    };
    row(
        &[
            (&format!("#{}", pr.number), Tone::AccentStrong),
            ("  ", Tone::Plain),
            (state, state_tone),
        ],
        pr_url.clone(),
    );
    row(
        &[(&clip(&safe_text(&pr.title), TEXT_COLS), Tone::Strong)],
        pr_url,
    );
    row(
        &[
            (&clip(&safe_text(&pr.head), 80), Tone::Branch),
            (" → ", Tone::Dim),
            (&clip(&safe_text(&pr.base), 80), Tone::Dim),
        ],
        None,
    );

    let stack = stack_of(pr, open, default_branch);
    if !stack.is_empty() {
        row(&[], None);
        row(&[(&format!("Stack ({})", stack.len()), Tone::Strong)], None);
        for p in stack.iter().rev() {
            let current = p.number == pr.number;
            let draft = if p.is_draft { " ◌" } else { "" };
            row(
                &[
                    (if current { "▶ " } else { "  " }, Tone::Accent),
                    (
                        &format!("#{}", p.number),
                        if current {
                            Tone::AccentStrong
                        } else {
                            Tone::Plain
                        },
                    ),
                    (draft, Tone::Dim),
                    (
                        &format!(" {}", clip(&safe_text(&p.title), TEXT_COLS)),
                        Tone::Dim,
                    ),
                ],
                link(Some(&p.url)),
            );
        }
        row(
            &[(
                &format!("  ↓ {}", clip(&safe_text(&stack[0].base), 80)),
                Tone::Dim,
            )],
            None,
        );
    }

    // CI
    let contexts = node
        .commits
        .nodes
        .into_iter()
        .next()
        .and_then(|c| c.commit)
        .and_then(|c| c.status_check_rollup)
        .map(|r| r.contexts.nodes)
        .unwrap_or_default();
    let checks: Vec<(String, State, Option<String>)> = contexts
        .into_iter()
        .map(|c| {
            if c.typename.as_deref() == Some("StatusContext") {
                (
                    c.context.unwrap_or_default(),
                    context_state(c.state.as_deref().unwrap_or("")),
                    c.target_url,
                )
            } else {
                (
                    c.name.unwrap_or_default(),
                    check_run_state(
                        c.status.as_deref().unwrap_or(""),
                        c.conclusion.as_deref().unwrap_or(""),
                    ),
                    c.details_url,
                )
            }
        })
        .collect();
    let count = |s: State| checks.iter().filter(|c| c.1 == s).count();
    let (pass, fail, pending) = (
        count(State::Pass),
        count(State::Fail),
        count(State::Pending),
    );
    let total = checks.iter().filter(|c| c.1 != State::Skip).count();
    row(&[], None);
    let counts = format!(" {pass}/{total}");
    if total == 0 {
        row(&[("CI ", Tone::Strong), ("no checks", Tone::Dim)], None);
    } else if fail > 0 {
        row(
            &[
                ("CI ", Tone::Strong),
                (&format!("✗ {fail} failing"), Tone::Bad),
                (&counts, Tone::Dim),
            ],
            None,
        );
    } else if pending > 0 {
        row(
            &[
                ("CI ", Tone::Strong),
                (&format!("● {pending} pending"), Tone::Warn),
                (&counts, Tone::Dim),
            ],
            None,
        );
    } else {
        row(
            &[
                ("CI ", Tone::Strong),
                ("✓ passing", Tone::Good),
                (&counts, Tone::Dim),
            ],
            None,
        );
    }
    let mut bad = checks
        .iter()
        .filter(|c| matches!(c.1, State::Fail | State::Pending));
    for (name, state, url) in bad.by_ref().take(MAX_CHECKS) {
        let (mark, tone) = if *state == State::Fail {
            ("✗", Tone::Bad)
        } else {
            ("●", Tone::Warn)
        };
        row(
            &[
                ("  ", Tone::Plain),
                (mark, tone),
                (
                    &format!(" {}", clip(&safe_text(name), TEXT_COLS)),
                    Tone::Plain,
                ),
            ],
            link(url.as_deref()),
        );
    }
    let more = bad.count();
    if more > 0 {
        row(&[(&format!("  …and {more} more"), Tone::Dim)], None);
    }

    // Unresolved review threads
    let resolved = node
        .review_threads
        .nodes
        .iter()
        .filter(|t| t.is_resolved)
        .count();
    let threads: Vec<&Thread> = node
        .review_threads
        .nodes
        .iter()
        .filter(|t| !t.is_resolved && !t.comments.nodes.is_empty())
        .collect();
    row(&[], None);
    let resolved_note = if resolved > 0 {
        format!(" +{resolved} resolved")
    } else {
        String::new()
    };
    row(
        &[
            (&format!("Review threads ({})", threads.len()), Tone::Strong),
            (&resolved_note, Tone::Dim),
        ],
        None,
    );
    for t in threads.iter().take(MAX_THREADS) {
        let c = &t.comments.nodes[0];
        let url = link(c.url.as_deref());
        let path = t.path.as_deref().unwrap_or("");
        let name = safe_text(path.rsplit('/').next().unwrap_or(path));
        let line = t
            .line
            .filter(|l| *l > 0)
            .or(t.original_line)
            .filter(|l| *l > 0);
        let loc = match line {
            Some(l) => format!("{name}:{l}"),
            None => name,
        };
        row(
            &[
                (&clip(&loc, TEXT_COLS), Tone::Accent),
                (" ", Tone::Plain),
                (&clip(&author(c), 60), Tone::Dim),
            ],
            url.clone(),
        );
        body_rows(c.body.as_deref(), &url, &mut row);
        let replies = t.comments.total_count.saturating_sub(1);
        if replies > 0 {
            row(&[(&format!("  +{replies} replies"), Tone::Dim)], url);
        }
    }
    if threads.len() > MAX_THREADS {
        row(
            &[(
                &format!("  …and {} more threads", threads.len() - MAX_THREADS),
                Tone::Dim,
            )],
            None,
        );
    }

    // Conversation: review summaries and comments, newest first.
    let mut convo: Vec<(String, CommentNode)> = node
        .reviews
        .nodes
        .into_iter()
        .map(|c| (c.submitted_at.clone().unwrap_or_default(), c))
        .chain(
            node.comments
                .nodes
                .into_iter()
                .map(|c| (c.created_at.clone().unwrap_or_default(), c)),
        )
        .filter(|(_, c)| !clean_body(c.body.as_deref().unwrap_or("")).is_empty())
        .collect();
    convo.sort_by(|a, b| b.0.cmp(&a.0)); // stable, ISO-8601 sorts lexically
    row(&[], None);
    row(
        &[(&format!("Comments ({})", convo.len()), Tone::Strong)],
        None,
    );
    for (_, c) in convo.iter().take(MAX_COMMENTS) {
        let url = link(c.url.as_deref());
        row(&[(&clip(&author(c), 60), Tone::Dim)], url.clone());
        body_rows(c.body.as_deref(), &url, &mut row);
    }
    if convo.len() > MAX_COMMENTS {
        row(
            &[(
                &format!("  …and {} older", convo.len() - MAX_COMMENTS),
                Tone::Dim,
            )],
            None,
        );
    }
    out
}

fn author(c: &CommentNode) -> String {
    let login = c
        .author
        .as_ref()
        .and_then(|a| a.login.as_deref())
        .unwrap_or("ghost");
    safe_text(login)
}

fn body_rows(
    body: Option<&str>,
    url: &Option<String>,
    row: &mut impl FnMut(&[(&str, Tone)], Option<String>),
) {
    for l in clean_body(body.unwrap_or("")).lines().take(BODY_ROWS) {
        row(
            &[("  ", Tone::Plain), (&clip(l, TEXT_COLS), Tone::Plain)],
            url.clone(),
        );
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Single-line text safe for a terminal: control characters become spaces and
/// invisible/bidi formatting characters are dropped.
fn safe_text(s: &str) -> String {
    let t: String = s
        .chars()
        .filter(|c| !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    t.trim().to_string()
}

/// Host of a plain `https://host[:port]/...` URL, or None for anything else
/// (userinfo, whitespace, control or quoting characters, other schemes).
fn host_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    if url.chars().any(|c| {
        c.is_control() || c.is_whitespace() || matches!(c, '\\' | '"' | '<' | '>' | '\'' | '`')
    }) {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        && !host.starts_with(['.', '-', ':']);
    ok.then_some(host)
}

/// Markdown/HTML comment body to plain text lines.
fn clean_body(s: &str) -> String {
    let s: String = s.chars().take(BODY_SCAN).collect();
    let s = strip_between(&s, "<!--", "-->");
    let s = strip_md_links(&s);
    let s = strip_between(&s, "<", ">");
    s.lines()
        .map(|l| {
            let l = l.trim_start_matches(|c: char| {
                matches!(c, '#' | '>' | '*' | '-') || c.is_whitespace()
            });
            safe_text(&l.replace(['*', '`'], ""))
        })
        .filter(|l| !l.is_empty() && !l.starts_with('|'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Removes `open..close` spans; an unterminated span drops the rest.
fn strip_between(s: &str, open: &str, close: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        match rest[i + open.len()..].find(close) {
            Some(j) => rest = &rest[i + open.len() + j + close.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `![alt](url)` is dropped; `[text](url)` becomes `text`.
fn strip_md_links(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        let image = c[i] == '!' && c.get(i + 1) == Some(&'[');
        if image || c[i] == '[' {
            let start = i + usize::from(image);
            if let Some(close) = c[start..].iter().position(|&x| x == ']').map(|p| p + start) {
                if c.get(close + 1) == Some(&'(') {
                    if let Some(end) = c[close + 2..]
                        .iter()
                        .position(|&x| x == ')')
                        .map(|p| p + close + 2)
                    {
                        if !image {
                            out.extend(&c[start + 1..close]);
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(n: u64, head: &str, base: &str) -> Pr {
        Pr {
            number: n,
            title: format!("t{n}"),
            url: format!("https://github.com/o/r/pull/{n}"),
            is_draft: false,
            head: head.into(),
            base: base.into(),
        }
    }

    const FIXTURE: &str = r#"{"data":{"repository":{"defaultBranchRef":{"name":"main"},"pullRequests":{"nodes":[{
      "number":2,"title":"Mid \u001b[31mtitle","url":"https://github.com/o/r/pull/2","isDraft":true,
      "headRefName":"b","baseRefName":"a",
      "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{"nodes":[
        {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://github.com/o/r/runs/1"},
        {"__typename":"CheckRun","name":"lint","status":"IN_PROGRESS","conclusion":null,"detailsUrl":"https://evil.example/x"},
        {"__typename":"StatusContext","context":"ci/ok","state":"SUCCESS","targetUrl":null}]}}}}]},
      "comments":{"nodes":[{"author":null,"body":"<!-- hidden -->**Hello** [link](http://x)\n![img](u)\n| table |","url":"https://github.com/o/r/pull/2#c1","createdAt":"2024-01-02T00:00:00Z"}]},
      "reviews":{"nodes":[{"author":{"login":"rev"},"body":"older","url":"javascript:alert(1)","submittedAt":"2024-01-01T00:00:00Z"}]},
      "reviewThreads":{"nodes":[
        {"isResolved":true,"path":"a.rs","line":1,"originalLine":1,"comments":{"totalCount":1,"nodes":[]}},
        {"isResolved":false,"path":"src/x.rs","line":null,"originalLine":7,"comments":{"totalCount":3,"nodes":[{"author":{"login":"bob"},"body":"fix this","url":"https://github.com/o/r/pull/2#r1"}]}}]}
    }]}}}}"#;

    fn rendered() -> Vec<Line> {
        let resp: Response = serde_json::from_str(FIXTURE).unwrap();
        let repo = resp.data.unwrap().repository.unwrap();
        let node = repo.pull_requests.nodes.into_iter().next().unwrap();
        let open = [pr(1, "a", "main"), pr(2, "b", "a"), pr(3, "c", "b")];
        render("dir", "b", node, &open, "main")
    }

    fn texts(l: &[Line]) -> Vec<&str> {
        l.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn inspector_github_renders_pr_stack_ci_threads_comments() {
        let lines = rendered();
        let t = texts(&lines);
        assert_eq!(t[0], "dir · b");
        assert_eq!(t[2], "#2  ◌ Draft");
        assert_eq!(t[3], "Mid  [31mtitle");
        let start = t.iter().position(|s| *s == "Stack (3)").unwrap();
        assert!(t[start + 1].starts_with("  #3 "));
        assert!(t[start + 2].starts_with("▶ #2 "));
        assert!(t[start + 3].starts_with("  #1 "));
        assert!(t.contains(&"  ↓ main"));
        assert!(t.contains(&"CI ✗ 1 failing 1/3"));
        assert!(t.contains(&"  ✗ build") && t.contains(&"  ● lint"));
        assert!(t.contains(&"Review threads (1) +1 resolved"));
        assert!(t.contains(&"x.rs:7 bob") && t.contains(&"  +2 replies"));
        assert!(t.contains(&"Comments (2)"));
        // newest first, deleted author shown as ghost, markup stripped
        let c = t.iter().position(|s| *s == "ghost").unwrap();
        assert_eq!(t[c + 1], "  Hello link");
        assert_eq!(t[c + 2], "rev");
        assert!(!t
            .iter()
            .any(|s| s.contains("table") || s.contains("hidden")));
    }

    #[test]
    fn inspector_github_tones_separate_status_from_title() {
        let lines = rendered();
        let tones = |text: &str| {
            let l = lines.iter().find(|l| l.text == text).unwrap();
            let mut start = 0;
            l.runs
                .iter()
                .map(|(end, tone)| {
                    let part = (&l.text[start..*end], *tone);
                    start = *end;
                    part
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            tones("#2  ◌ Draft"),
            [
                ("#2", Tone::AccentStrong),
                ("  ", Tone::Plain),
                ("◌ Draft", Tone::Dim)
            ]
        );
        assert_eq!(
            tones("CI ✗ 1 failing 1/3"),
            [
                ("CI ", Tone::Strong),
                ("✗ 1 failing", Tone::Bad),
                (" 1/3", Tone::Dim)
            ]
        );
        assert_eq!(tones("  ● lint")[1], ("●", Tone::Warn));
        assert_eq!(tones("Review threads (1) +1 resolved")[0].1, Tone::Strong);
        assert_eq!(tones("  #3 t3")[1].1, Tone::Plain);
        let current = lines.iter().find(|l| l.text.starts_with("▶ #2 ")).unwrap();
        assert_eq!(tones(&current.text)[1].1, Tone::AccentStrong);
    }

    #[test]
    fn inspector_github_links_only_trusted_same_host_https() {
        let lines = rendered();
        let url_of = |text: &str| lines.iter().find(|l| l.text == text).unwrap().url.clone();
        assert_eq!(
            url_of("#2  ◌ Draft").as_deref(),
            Some("https://github.com/o/r/pull/2")
        );
        assert_eq!(
            url_of("  ✗ build").as_deref(),
            Some("https://github.com/o/r/runs/1")
        );
        assert_eq!(url_of("  ● lint"), None);
        assert_eq!(url_of("rev"), None);
        assert!(lines
            .iter()
            .filter_map(|l| l.url.as_deref())
            .all(|u| u.starts_with("https://github.com/")));
        for bad in [
            "http://github.com/x",
            "https://u@github.com/x",
            "https://github.com/a b",
            "https://github.com/\u{1b}",
            "javascript:x",
            "https:///x",
        ] {
            assert_eq!(host_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn inspector_github_stack_fork_and_unstacked() {
        let open = [
            pr(1, "a", "main"),
            pr(2, "b", "a"),
            pr(3, "c", "a"),
            pr(4, "d", "main"),
        ];
        let nums = |cur: &Pr| {
            stack_of(cur, &open, "main")
                .iter()
                .map(|p| p.number)
                .collect::<Vec<_>>()
        };
        assert_eq!(nums(&open[0]), [1, 2, 3]); // fork lists children and stops
        assert_eq!(nums(&open[1]), [1, 2]);
        assert!(nums(&open[3]).is_empty());
        let cyc = [pr(1, "a", "b"), pr(2, "b", "a")];
        assert_eq!(stack_of(&cyc[0], &cyc, "main").len(), 2); // cycle terminates
    }

    #[test]
    fn inspector_github_clean_body_and_safe_text() {
        assert_eq!(
            clean_body("# T\n> **b** `c` [x](y) ![i](z)\n<b>h</b>"),
            "T\nb c x\nh"
        );
        assert_eq!(clean_body("a <!-- unterminated"), "a");
        assert_eq!(safe_text("a\u{1b}[2Jb\u{202E}c"), "a [2Jbc");
        assert_eq!(clip("abcdef", 4), "abc…");
        assert!(clean_body(&"x\n".repeat(100_000)).lines().count() <= BODY_SCAN);
    }

    #[test]
    fn inspector_github_tolerates_nulls_and_empty() {
        let r: Response = serde_json::from_str(r#"{"data":{"repository":{"defaultBranchRef":null,"pullRequests":{"nodes":[{"number":5,"title":null,"url":"https://github.com/o/r/pull/5","commits":{"nodes":[{"commit":{"statusCheckRollup":null}}]},"reviewThreads":null}]}}}}"#).unwrap();
        let node = r
            .data
            .unwrap()
            .repository
            .unwrap()
            .pull_requests
            .nodes
            .into_iter()
            .next()
            .unwrap();
        let t = render("d", "x", node, &[], "main");
        assert!(texts(&t).contains(&"CI no checks"));
        assert!(texts(&t).contains(&"Comments (0)"));
        assert_eq!(
            texts(&no_pr("d", "x")).last(),
            Some(&"No open PR for this branch")
        );
    }
}
