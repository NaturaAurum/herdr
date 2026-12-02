//! `herdrd worktree parent`: the display parent that groups stacked worktrees.
//!
//! The parent lives in the repository's local Git config as `branch.<child>.herdr-parent`,
//! which the server reads again on its next Git status refresh. Nothing here needs the server.

use std::path::{Path, PathBuf};
use std::process::Output;

use clap::{Arg, ArgMatches, Command};

const LONG_ABOUT: &str = "\
Show or set the parent that groups stacked worktrees.

Herdr shows a linked worktree under its parent branch in the Spaces sidebar and in the \
Spaces-ordered Agents view. The parent is stored in the repository's local Git config as \
branch.<child>.herdr-parent. It changes only the display, not the Git merge base.

A child is grouped only while its parent branch is open as a linked worktree workspace of the \
same repository. Give sibling branches the same parent.";

const EXAMPLES: &str = "\
Examples:
  herdrd worktree parent set orchestrator            Group the current branch under orchestrator
  herdrd worktree parent set main --branch stack-2   Group stack-2 under main
  herdrd worktree parent show                        Print the current branch's parent
  herdrd worktree parent list                        Print CHILD<TAB>PARENT for each branch
  herdrd worktree parent clear --branch stack-2      Remove stack-2's parent";

pub(super) fn command() -> Command {
    let cwd = Arg::new("cwd")
        .long("cwd")
        .value_name("PATH")
        .help("Checkout to use [default: current directory]");
    let branch = Arg::new("branch")
        .long("branch")
        .value_name("BRANCH")
        .help("Child branch [default: the branch checked out at --cwd]");
    Command::new("parent")
        .about("Show or set the parent that groups stacked worktrees")
        .long_about(LONG_ABOUT)
        .after_help(EXAMPLES)
        .subcommand_required(true)
        .subcommand(
            Command::new("show")
                .about("Print a branch's parent; exits 1 when it has none")
                .args([cwd.clone(), branch.clone()]),
        )
        .subcommand(
            Command::new("set")
                .about("Group a branch under a parent branch")
                .arg(
                    Arg::new("parent")
                        .value_name("PARENT")
                        .required(true)
                        .help("Existing local branch to group the child under"),
                )
                .args([cwd.clone(), branch.clone()]),
        )
        .subcommand(
            Command::new("clear")
                .about("Remove a branch's parent")
                .args([cwd.clone(), branch]),
        )
        .subcommand(
            Command::new("list")
                .about("Print CHILD<TAB>PARENT for every branch with a parent")
                .arg(cwd),
        )
}

pub(super) fn run(args: &[String]) -> std::io::Result<i32> {
    let argv = std::iter::once("parent".to_owned()).chain(args.iter().cloned());
    let matches = match command()
        .bin_name("herdrd worktree parent")
        .try_get_matches_from(argv)
    {
        Ok(matches) => matches,
        Err(error) => return crate::cli::print_clap_error(&error),
    };
    if crate::cli::target::is_remote() {
        eprintln!(
            "herdrd worktree parent edits a local checkout; run it on the machine with the repository"
        );
        return Ok(2);
    }
    let Some((action, matches)) = matches.subcommand() else {
        return Ok(2);
    };
    let cwd = matches.get_one::<String>("cwd").map_or_else(
        || PathBuf::from("."),
        |path| crate::worktree::expand_tilde_path(path),
    );
    let result = match action {
        "list" => list(&cwd),
        _ => child_branch(&cwd, matches).and_then(|child| match action {
            "show" => show(&cwd, &child),
            "set" => {
                let parent = matches
                    .get_one::<String>("parent")
                    .map_or("", String::as_str);
                set(&cwd, &child, parent)
            }
            _ => clear(&cwd, &child),
        }),
    };
    Ok(result.unwrap_or_else(|message| {
        eprintln!("{message}");
        1
    }))
}

fn key(child: &str) -> String {
    format!("branch.{child}.herdr-parent")
}

fn git(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("could not run git: {error}"))
}

fn git_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.trim() {
        "" => format!("git failed with {}", output.status),
        message => message.to_owned(),
    }
}

/// `--branch`, else the branch checked out at `cwd`.
fn child_branch(cwd: &Path, matches: &ArgMatches) -> Result<String, String> {
    if let Some(branch) = matches.get_one::<String>("branch") {
        require_branch(cwd, branch)?;
        return Ok(branch.clone());
    }
    let output = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    match output.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        Some(1) => Err(format!(
            "HEAD is detached in {}; pass --branch",
            cwd.display()
        )),
        _ => Err(git_error(&output)),
    }
}

fn require_branch(cwd: &Path, branch: &str) -> Result<(), String> {
    let reference = format!("refs/heads/{branch}");
    let output = git(cwd, &["show-ref", "--verify", "--quiet", &reference])?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => Err(format!("no local branch named {branch}")),
        _ => Err(git_error(&output)),
    }
}

fn show(cwd: &Path, child: &str) -> Result<i32, String> {
    let output = git(
        cwd,
        &["config", "--local", "--includes", "--get", &key(child)],
    )?;
    match output.status.code() {
        Some(0) => {
            println!("{}", String::from_utf8_lossy(&output.stdout).trim_end());
            Ok(0)
        }
        Some(1) => {
            eprintln!("{child} has no parent");
            Ok(1)
        }
        _ => Err(git_error(&output)),
    }
}

fn set(cwd: &Path, child: &str, parent: &str) -> Result<i32, String> {
    if parent == child {
        return Err(format!("{child} cannot be its own parent"));
    }
    require_branch(cwd, parent)?;
    let output = git(cwd, &["config", "--local", &key(child), parent])?;
    if !output.status.success() {
        return Err(git_error(&output));
    }
    println!("{child} is grouped under {parent}");
    Ok(0)
}

fn clear(cwd: &Path, child: &str) -> Result<i32, String> {
    let output = git(cwd, &["config", "--local", "--unset-all", &key(child)])?;
    // Exit 5 means the key was not set, which is already the requested state.
    if !output.status.success() && output.status.code() != Some(5) {
        return Err(git_error(&output));
    }
    println!("{child} has no parent");
    Ok(0)
}

fn list(cwd: &Path) -> Result<i32, String> {
    let pattern = r"^branch\..*\.herdr-parent$";
    let output = git(
        cwd,
        &[
            "config",
            "--local",
            "--includes",
            "-z",
            "--get-regexp",
            pattern,
        ],
    )?;
    match output.status.code() {
        Some(0) => {}
        Some(1) => return Ok(0),
        _ => return Err(git_error(&output)),
    }
    for (child, parent) in parse_list(&String::from_utf8_lossy(&output.stdout)) {
        println!("{child}\t{parent}");
    }
    Ok(0)
}

/// `git config -z --get-regexp` prints `key\nvalue\0` per entry.
fn parse_list(stdout: &str) -> Vec<(&str, &str)> {
    stdout
        .split('\0')
        .filter_map(|entry| {
            let (key, parent) = entry.split_once('\n')?;
            let child = key.strip_prefix("branch.")?.strip_suffix(".herdr-parent")?;
            Some((child, parent))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(repo: &Path, args: &[&str]) -> i32 {
        let mut argv: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        argv.extend(["--cwd".to_owned(), repo.display().to_string()]);
        run(&argv).unwrap()
    }

    fn stored(repo: &Path, child: &str) -> Option<String> {
        let output = git(repo, &["config", "--local", "--get", &key(child)]).unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    #[test]
    fn set_show_and_clear_edit_the_repository_config() {
        let repo = std::env::temp_dir().join(format!("herdr-parent-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
            &["branch", "lead"],
            &["branch", "feat.v1.2"],
        ] {
            assert!(git(&repo, args).unwrap().status.success());
        }

        // Without --branch the child is the checked-out branch.
        assert_eq!(run_in(&repo, &["set", "lead"]), 0);
        assert_eq!(stored(&repo, "main").as_deref(), Some("lead"));
        assert_eq!(run_in(&repo, &["set", "lead", "--branch", "feat.v1.2"]), 0);
        assert_eq!(stored(&repo, "feat.v1.2").as_deref(), Some("lead"));
        assert_eq!(run_in(&repo, &["show", "--branch", "feat.v1.2"]), 0);

        // Typos and self-parenting are refused without touching the config.
        assert_eq!(
            run_in(&repo, &["set", "missing", "--branch", "feat.v1.2"]),
            1
        );
        assert_eq!(run_in(&repo, &["set", "lead", "--branch", "lead"]), 1);
        assert_eq!(run_in(&repo, &["set", "lead", "--branch", "nope"]), 1);
        assert_eq!(stored(&repo, "feat.v1.2").as_deref(), Some("lead"));

        let listed = git(
            &repo,
            &[
                "config",
                "--local",
                "-z",
                "--get-regexp",
                r"^branch\..*\.herdr-parent$",
            ],
        )
        .unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        assert_eq!(
            parse_list(&listed),
            [("main", "lead"), ("feat.v1.2", "lead")]
        );

        assert_eq!(run_in(&repo, &["clear", "--branch", "feat.v1.2"]), 0);
        assert_eq!(stored(&repo, "feat.v1.2"), None);
        assert_eq!(run_in(&repo, &["clear", "--branch", "feat.v1.2"]), 0);
        assert_eq!(run_in(&repo, &["show", "--branch", "feat.v1.2"]), 1);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
