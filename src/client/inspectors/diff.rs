use super::{output, Line, Tone};
use serde::Deserialize;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Diff<'a> {
    #[serde(borrow)]
    changes: Vec<Change<'a>>,
    #[serde(default)]
    binary_changes: Vec<Binary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Change<'a> {
    file_path: String,
    change_type: &'a str,
    entity_name: String,
    start_line: Option<usize>,
    before_content: Option<String>,
    after_content: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binary {
    file_path: String,
    file_status: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Git,
    Sem,
}

/// One branch-versus-worktree comparison. `base` is an immutable object id: the
/// merge-base commit, or the empty tree when the repository has no commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    pub branch: String,
    pub base_label: String,
    pub files: Vec<ChangedFile>,
    root: PathBuf,
    base: String,
    committed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    /// Repository-relative, byte-exact; identity of the file.
    pub path: PathBuf,
    /// Git status letter, or `?` for untracked.
    pub status: char,
    /// Previous path of a rename.
    pub old_path: Option<PathBuf>,
}

impl ChangedFile {
    /// Path with control characters removed, safe to draw.
    pub(crate) fn display(&self) -> String {
        presentable(&self.path)
    }
}

#[cfg(test)]
impl Review {
    pub(crate) fn test_new(files: Vec<ChangedFile>) -> Self {
        Self {
            branch: "feature".into(),
            base_label: "main".into(),
            files,
            root: PathBuf::new(),
            base: String::new(),
            committed: true,
        }
    }
}

#[cfg(unix)]
fn git_path(bytes: &[u8]) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn git_path(bytes: &[u8]) -> Result<PathBuf, String> {
    std::str::from_utf8(bytes)
        .map(PathBuf::from)
        .map_err(|_| "Git reported a path that is not valid UTF-8".to_owned())
}

/// Keeps partial clones and sem's own Git calls from contacting a remote.
fn offline(cmd: &mut std::process::Command) {
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS");
}

fn expand_tabs(line: &str) -> Cow<'_, str> {
    if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    }
}

fn presentable(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn git_command(root: &Path) -> Result<std::process::Command, &'static str> {
    let mut cmd = crate::platform::review_git_command()?;
    // No pager, optional locks, fsmonitor hook, external diff, or pathspec magic.
    cmd.current_dir(root).args([
        "--no-pager",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
    ]);
    offline(&mut cmd);
    Ok(cmd)
}

async fn git<I, S>(root: &Path, args: I) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = git_command(root)?;
    cmd.args(args);
    output(cmd, "git").await
}

async fn git_text(root: &Path, args: &[&str]) -> Option<String> {
    let out = git(root, args).await.ok()?;
    let text = String::from_utf8(out).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty()).then(|| text.to_owned())
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

/// Merge-base of HEAD with origin/HEAD, else local main or master. Never the
/// upstream of the checked out branch, which is usually its own feature tip.
async fn default_base(root: &Path, head: &str, branch: Option<&str>) -> Option<(String, String)> {
    let mut candidates = Vec::new();
    if let Some(name) = git_text(
        root,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    {
        candidates.push((format!("refs/remotes/{name}"), name));
    }
    // On main or master the local default is HEAD itself; never fall through to the other one.
    if !matches!(branch, Some("main" | "master")) {
        for name in ["main", "master"] {
            candidates.push((format!("refs/heads/{name}"), name.to_owned()));
        }
    }
    for (full, name) in candidates {
        let Some(tip) = git_text(
            root,
            &["rev-parse", "--verify", "-q", &format!("{full}^{{commit}}")],
        )
        .await
        else {
            continue;
        };
        if let Some(base) = git_text(root, &["merge-base", head, &tip]).await {
            let label = format!("{name} · {}", short(&base));
            return Some((base, label));
        }
    }
    None
}

fn parse_name_status(bytes: &[u8]) -> Result<Vec<ChangedFile>, String> {
    let mut fields = bytes.split(|&b| b == 0).filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let status = status[0] as char;
        let Some(first) = fields.next() else { break };
        let (old_path, path) = if matches!(status, 'R' | 'C') {
            let Some(new) = fields.next() else { break };
            (Some(git_path(first)?), new)
        } else {
            (None, first)
        };
        files.push(ChangedFile {
            path: git_path(path)?,
            status,
            old_path,
        });
    }
    Ok(files)
}

/// Everything changed on the checked out branch since it left the default
/// branch, plus uncommitted and untracked work, as seen from `cwd`.
pub(crate) async fn review(cwd: &Path) -> Result<Review, String> {
    let top = git(cwd, ["rev-parse", "--show-toplevel"])
        .await
        .map_err(|_| "Not inside a Git work tree".to_owned())?;
    let top = top.strip_suffix(b"\n").unwrap_or(&top);
    let root = git_path(top)?;
    let head = git_text(&root, &["rev-parse", "--verify", "-q", "HEAD^{commit}"]).await;
    let branch = git_text(&root, &["symbolic-ref", "-q", "--short", "HEAD"]).await;
    let branch_label = match (&branch, &head) {
        (Some(b), _) => b.clone(),
        (None, Some(h)) => format!("detached @ {}", short(h)),
        (None, None) => "HEAD".to_owned(),
    };
    let (base, base_label) = match &head {
        None => {
            let tree = git(&root, ["hash-object", "-t", "tree", "--stdin"]).await?;
            let tree = String::from_utf8_lossy(&tree).trim().to_owned();
            (tree, "empty tree (no commits yet)".to_owned())
        }
        Some(h) => default_base(&root, h, branch.as_deref())
            .await
            .unwrap_or_else(|| (h.clone(), "HEAD".to_owned())),
    };
    let tracked = git(
        &root,
        [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "--name-status",
            "-z",
            &base,
            "--",
        ],
    )
    .await?;
    let mut files = parse_name_status(&tracked)?;
    let others = git(&root, ["ls-files", "-z", "--others", "--exclude-standard"]).await?;
    for path in others.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        files.push(ChangedFile {
            path: git_path(path)?,
            status: '?',
            old_path: None,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Review {
        branch: branch_label,
        base_label,
        files,
        root,
        base,
        committed: head.is_some(),
    })
}

fn note(text: &str) -> Vec<Line> {
    vec![Line::styled(&[(text, Tone::Dim)], None)]
}

pub(crate) async fn detail(
    review: &Review,
    file: &ChangedFile,
    mode: Mode,
) -> Result<Vec<Line>, String> {
    if file.status == '?' {
        return match mode {
            Mode::Git => untracked(&review.root, file).await,
            Mode::Sem => Ok(note("Semantic diff excludes untracked files; use Git mode")),
        };
    }
    match mode {
        Mode::Git => git_detail(review, file).await,
        Mode::Sem => sem_detail(review, file).await,
    }
}

fn pathspecs(file: &ChangedFile) -> impl Iterator<Item = &Path> {
    std::iter::once(file.path.as_path()).chain(file.old_path.as_deref())
}

async fn git_detail(review: &Review, file: &ChangedFile) -> Result<Vec<Line>, String> {
    let mut cmd = git_command(&review.root)?;
    cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
        "--no-prefix",
        &review.base,
        "--",
    ])
    .args(pathspecs(file));
    let bytes = output(cmd, "git diff").await?;
    Ok(patch_lines(&bytes, &review.base_label))
}

fn patch_lines(bytes: &[u8], label: &str) -> Vec<Line> {
    const MAX_ROWS: usize = 20_000;
    let text = String::from_utf8_lossy(bytes);
    let mut rows = Vec::new();
    let mut in_hunk = false;
    for line in text.lines() {
        if rows.len() >= MAX_ROWS {
            rows.push(Line::plain("Display limited to 20000 rows"));
            return rows;
        }
        let line = expand_tabs(line);
        let tone = if line.starts_with("@@") {
            in_hunk = true;
            Tone::Branch
        } else if !in_hunk {
            if line.starts_with("Binary files") {
                Tone::Warn
            } else {
                Tone::Dim
            }
        } else {
            match line.as_bytes().first() {
                Some(b'+') => Tone::Good,
                Some(b'-') => Tone::Bad,
                _ => Tone::Plain,
            }
        };
        rows.push(Line::styled(&[(line.as_ref(), tone)], None));
    }
    if rows.is_empty() {
        rows = note(&format!("No changes against {label}"));
    }
    rows
}

async fn untracked(root: &Path, file: &ChangedFile) -> Result<Vec<Line>, String> {
    use crate::platform::Untracked;
    const LIMIT: u64 = 4 * 1024 * 1024;
    let (root, rel) = (root.to_owned(), file.path.clone());
    let read =
        tokio::task::spawn_blocking(move || crate::platform::read_untracked(&root, &rel, LIMIT))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Cannot read file: {e}"))?;
    let bytes = match read {
        Untracked::Contents(bytes) => bytes,
        Untracked::TooLarge => return Ok(note("Untracked file exceeds 4 MiB; contents not shown")),
        Untracked::NotRegular(kind) => {
            return Ok(note(&format!("Untracked {kind}; contents not shown")))
        }
        Untracked::Unsupported => {
            return Ok(note(
                "This platform cannot safely open untracked files; contents not shown",
            ))
        }
    };
    if bytes[..bytes.len().min(8000)].contains(&0) {
        return Ok(note(&format!(
            "Untracked binary file ({} bytes)",
            bytes.len()
        )));
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut rows = vec![Line::styled(&[("new file", Tone::Branch)], None)];
    for line in text.lines().take(20_000) {
        rows.push(Line::styled(
            &[("+", Tone::Good), (expand_tabs(line).as_ref(), Tone::Good)],
            None,
        ));
    }
    Ok(rows)
}

async fn sem_detail(review: &Review, file: &ChangedFile) -> Result<Vec<Line>, String> {
    if !review.committed {
        return Ok(note("Semantic diff needs a commit; use Git mode"));
    }
    let mut names = Vec::new();
    for path in pathspecs(file) {
        let Some(name) = path.to_str() else {
            return Ok(note(
                "Semantic diff cannot show non-UTF-8 paths; use Git mode",
            ));
        };
        names.push(name);
    }
    let mut cmd = crate::platform::offline_sem_command()?;
    cmd.current_dir(&review.root)
        .args(["diff", &review.base, "--json", "--verbose"]);
    offline(&mut cmd);
    // Narrow only literal-looking paths; the exact filter below is what isolates the file.
    if names
        .iter()
        .all(|n| !n.contains(['*', '?', '[', '\\', ':', '\n']) && !n.starts_with('-'))
    {
        cmd.arg("--").args(&names);
    }
    let bytes = output(cmd, "sem diff").await?;
    lines(&bytes, &names, &review.base_label)
}

fn lines(bytes: &[u8], only: &[&str], label: &str) -> Result<Vec<Line>, String> {
    const MAX_ROWS: usize = 1000;
    const FILE_PREVIEW_ROWS: usize = 80;
    const MORE: &str = "  ⋯ remaining file changes omitted";
    let mut diff: Diff = serde_json::from_slice(bytes).map_err(|_| "Unsupported sem diff JSON")?;
    diff.changes
        .retain(|c| only.contains(&c.file_path.as_str()));
    diff.binary_changes
        .retain(|c| only.contains(&c.file_path.as_str()));
    if diff.changes.is_empty() && diff.binary_changes.is_empty() {
        return Ok(vec![Line::styled(
            &[
                ("No semantic changes in this file", Tone::Strong),
                (" · ", Tone::Dim),
                (label, Tone::Dim),
                ("  (use Git mode for the full diff)", Tone::Dim),
            ],
            None,
        )]);
    }
    diff.changes.sort_unstable_by(|a, b| {
        (&a.file_path, a.start_line, &a.entity_name).cmp(&(
            &b.file_path,
            b.start_line,
            &b.entity_name,
        ))
    });
    let total = diff.changes.len() + diff.binary_changes.len();
    let count = format!("{total} change{}", if total == 1 { "" } else { "s" });
    let mut rows = vec![Line::styled(
        &[
            (&count, Tone::Strong),
            (" · vs ", Tone::Dim),
            (label, Tone::Dim),
        ],
        None,
    )];
    let mut file = None;
    let mut file_end = 0;
    for change in &diff.changes {
        if file != Some(change.file_path.as_str()) {
            file = Some(&change.file_path);
            file_end = rows.len() + FILE_PREVIEW_ROWS;
            rows.push(Line::plain(""));
            let (dir, name) = change
                .file_path
                .rsplit_once('/')
                .unwrap_or(("", &change.file_path));
            let gap = if dir.is_empty() { "" } else { "  " };
            rows.push(Line::styled(
                &[
                    (name, Tone::AccentStrong),
                    (gap, Tone::Dim),
                    (dir, Tone::Dim),
                ],
                None,
            ));
        } else if rows.len() >= file_end {
            if rows.len() == file_end {
                rows.push(Line::styled(&[(MORE, Tone::Dim)], None));
            }
            continue;
        }
        let tone = match change.change_type {
            "added" => Tone::Good,
            "removed" | "deleted" => Tone::Bad,
            _ => Tone::Warn,
        };
        let location = change
            .start_line
            .map(|n| format!(" :{n}"))
            .unwrap_or_default();
        rows.push(Line::styled(
            &[
                (change.change_type, tone),
                ("  ", Tone::Plain),
                (&change.entity_name, Tone::Strong),
                (&location, Tone::Dim),
            ],
            None,
        ));
        let patch = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(40))
            .diff_lines(
                change.before_content.as_deref().unwrap_or_default(),
                change.after_content.as_deref().unwrap_or_default(),
            );
        let mut shown = false;
        let mut gap = false;
        for edit in patch.iter_all_changes() {
            let (sign, tone) = match edit.tag() {
                similar::ChangeTag::Equal => {
                    gap = shown;
                    continue;
                }
                similar::ChangeTag::Delete => ("− ", Tone::Bad),
                similar::ChangeTag::Insert => ("+ ", Tone::Good),
            };
            if rows.len() >= file_end {
                rows.push(Line::styled(&[(MORE, Tone::Dim)], None));
                break;
            }
            if gap && rows.len() + 1 < file_end {
                rows.push(Line::styled(&[("  ⋯", Tone::Dim)], None));
                gap = false;
            }
            shown = true;
            if rows.len() >= MAX_ROWS {
                break;
            }
            let line = edit.value().trim_end_matches(['\r', '\n']);
            let expanded;
            let code = if line.contains('\t') {
                expanded = line.replace('\t', "    ");
                &expanded
            } else {
                line
            };
            rows.push(Line::styled(&[(sign, tone), (code, tone)], None));
        }
        if rows.len() >= MAX_ROWS {
            rows.push(Line::plain("Display limited to 1000 rows"));
            return Ok(rows);
        }
    }
    for f in diff.binary_changes {
        if rows.len() >= MAX_ROWS {
            rows.push(Line::plain("Display limited to 1000 rows"));
            break;
        }
        rows.push(Line::styled(
            &[
                ("binary  ", Tone::Dim),
                (&f.file_path, Tone::Strong),
                ("  ", Tone::Dim),
                (&f.file_status, Tone::Branch),
            ],
            None,
        ));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_diff_shows_entity_location_and_changed_lines() {
        let rows = lines(br#"{"changes":[{"filePath":"quota.py","changeType":"modified","entityName":"quota","startLine":2,"beforeContent":"def quota():\n    return 1\n# end","afterContent":"def quota():\n    return 2\n# end"}],"binaryChanges":[{"filePath":"image.png","fileStatus":"added"}]}"#, &["quota.py", "image.png"], "HEAD").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            [
                "2 changes · vs HEAD",
                "",
                "quota.py",
                "modified  quota :2",
                "−     return 1",
                "+     return 2",
                "binary  image.png  added"
            ]
        );
        assert_eq!(rows[4].runs.last().unwrap().1, Tone::Bad);
        assert_eq!(rows[5].runs.last().unwrap().1, Tone::Good);
    }

    #[test]
    fn inspector_diff_keeps_separated_edits_together_without_repainting_unchanged_code() {
        let rows = lines(br#"{"changes":[{"filePath":"q.py","changeType":"modified","entityName":"q","beforeContent":"old1\nkeep\nold2","afterContent":"new1\nkeep\nnew2"}]}"#, &["q.py"], "HEAD").unwrap();
        let changed: Vec<_> = rows.iter().skip(4).map(|row| row.text.as_str()).collect();
        assert_eq!(changed, ["− old1", "+ new1", "  ⋯", "− old2", "+ new2"]);
    }

    fn sh(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_lists_branch_commits_dirty_and_untracked_files_from_nested_cwd() {
        let tmp = std::env::temp_dir().join(format!("herdr-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        sh(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::write(tmp.join("old name.txt"), "a\nb\nc\nd\ne\n").unwrap();
        std::fs::write(tmp.join("gone.txt"), "x\n").unwrap();
        std::fs::write(tmp.join("other.txt"), "keep\n").unwrap();
        sh(&tmp, &["add", "."]);
        sh(&tmp, &["commit", "-qm", "base"]);
        sh(&tmp, &["checkout", "-qb", "feature"]);
        sh(&tmp, &["mv", "old name.txt", "new name.txt"]);
        sh(&tmp, &["commit", "-qam", "rename"]);
        std::fs::remove_file(tmp.join("gone.txt")).unwrap();
        std::fs::write(tmp.join("other.txt"), "changed\n").unwrap();
        std::fs::write(tmp.join("sub/new.txt"), "hello\tworld\n").unwrap();
        std::os::unix::fs::symlink("other.txt", tmp.join("link")).unwrap();

        let review = review(&tmp.join("sub")).await.unwrap();
        assert_eq!(review.branch, "feature");
        assert!(
            review.base_label.starts_with("main · "),
            "{}",
            review.base_label
        );
        let got: Vec<_> = review
            .files
            .iter()
            .map(|f| (f.display(), f.status))
            .collect();
        assert_eq!(
            got,
            [
                ("gone.txt".into(), 'D'),
                ("link".into(), '?'),
                ("new name.txt".into(), 'R'),
                ("other.txt".into(), 'M'),
                ("sub/new.txt".into(), '?'),
            ]
        );
        let text = |rows: Vec<Line>| {
            rows.iter()
                .map(|r| r.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let renamed = review.files.iter().find(|f| f.status == 'R').unwrap();
        assert_eq!(renamed.old_path.as_deref(), Some(Path::new("old name.txt")));
        let patch = text(detail(&review, renamed, Mode::Git).await.unwrap());
        assert!(patch.contains("rename from old name.txt"), "{patch}");
        assert!(!patch.contains("changed"), "{patch}");

        let other = review.files.iter().find(|f| f.status == 'M').unwrap();
        let patch = text(detail(&review, other, Mode::Git).await.unwrap());
        assert!(
            patch.contains("+changed") && !patch.contains("hello"),
            "{patch}"
        );

        let fresh = review
            .files
            .iter()
            .find(|f| f.path.ends_with("new.txt"))
            .unwrap();
        let patch = text(detail(&review, fresh, Mode::Git).await.unwrap());
        assert!(patch.contains("+hello    world"), "{patch}");

        let link = review
            .files
            .iter()
            .find(|f| f.path == Path::new("link"))
            .unwrap();
        let note = text(detail(&review, link, Mode::Git).await.unwrap());
        assert!(note.contains("symbolic link"), "{note}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn review_handles_unborn_repository() {
        let tmp = std::env::temp_dir().join(format!("herdr-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        sh(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::write(tmp.join("a.txt"), "1\n").unwrap();
        let review = review(&tmp).await.unwrap();
        assert_eq!(review.branch, "main");
        assert_eq!(review.files.len(), 1);
        assert_eq!(review.files[0].status, '?');
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn scratch(name: &str) -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("herdr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        tmp
    }

    #[tokio::test]
    async fn on_local_main_with_master_present_base_is_head() {
        let tmp = scratch("both");
        sh(&tmp, &["init", "-q", "-b", "master"]);
        std::fs::write(tmp.join("a.txt"), "1\n").unwrap();
        sh(&tmp, &["add", "."]);
        sh(&tmp, &["commit", "-qm", "one"]);
        sh(&tmp, &["checkout", "-qb", "main"]);
        std::fs::write(tmp.join("a.txt"), "2\n").unwrap();
        sh(&tmp, &["commit", "-qam", "two"]);
        let review = review(&tmp).await.unwrap();
        assert_eq!(review.base_label, "HEAD");
        assert!(review.files.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn untracked_special_files_and_symlinked_ancestors_are_not_read() {
        let tmp = scratch("special");
        sh(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(tmp.join("d")).unwrap();
        let outside = scratch("outside");
        std::fs::write(outside.join("secret"), "secret\n").unwrap();
        let fifo = std::ffi::CString::new(tmp.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::fs::write(tmp.join("d/f"), "ok\n").unwrap();
        let review = review(&tmp).await.unwrap();
        // Git never lists FIFOs, but a path swapped in after listing must not block.
        let fifo = &ChangedFile {
            path: "pipe".into(),
            status: '?',
            old_path: None,
        };
        let rows = detail(&review, fifo, Mode::Git).await.unwrap();
        assert!(rows[0].text.contains("special file"), "{rows:?}");
        let f = review
            .files
            .iter()
            .find(|f| f.path == Path::new("d/f"))
            .unwrap();
        std::fs::remove_dir_all(tmp.join("d")).unwrap();
        std::os::unix::fs::symlink(&outside, tmp.join("d")).unwrap();
        std::fs::write(outside.join("f"), "stolen\n").unwrap();
        assert!(detail(&review, f, Mode::Git).await.is_err());
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sem_shows_only_selected_file_against_branch_base() {
        if crate::platform::offline_sem_command().is_err() {
            return;
        }
        let tmp = scratch("sem");
        sh(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join("sub/q.py"), "def a():\n    return 1\n").unwrap();
        std::fs::write(tmp.join("o.py"), "x=1\n").unwrap();
        sh(&tmp, &["add", "."]);
        sh(&tmp, &["commit", "-qm", "b"]);
        sh(&tmp, &["checkout", "-qb", "f"]);
        std::fs::write(tmp.join("sub/q.py"), "def a():\n    return 2\n").unwrap();
        sh(&tmp, &["commit", "-qam", "c"]);
        std::fs::write(tmp.join("sub/q.py"), "def a():\n    return 3\n").unwrap();
        std::fs::write(tmp.join("o.py"), "x=2\n").unwrap();
        let review = review(&tmp.join("sub")).await.unwrap();
        let q = review
            .files
            .iter()
            .find(|f| f.path == Path::new("sub/q.py"))
            .unwrap();
        let rows = detail(&review, q, Mode::Sem).await.unwrap();
        let text: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
        assert!(
            text.contains(&"−     return 1") && text.contains(&"+     return 3"),
            "{text:?}"
        );
        assert!(!text.iter().any(|t| t.contains("x=2")), "{text:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
