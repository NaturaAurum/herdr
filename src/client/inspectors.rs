mod diff;
mod github;
pub(crate) mod usage;

pub(crate) use diff::load as diff;
pub(crate) use github::load as github;

use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Semantic color of a text run; the shell maps it to the active theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Plain,
    Dim,
    Strong,
    Accent,
    AccentStrong,
    Good,
    Warn,
    Bad,
    Branch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub text: String,
    pub url: Option<String>,
    /// (end byte offset in `text`, tone) runs in order; empty means one default-colored run.
    pub runs: Vec<(usize, Tone)>,
}

impl Line {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        let mut text = text.into();
        text.retain(|c| !c.is_control());
        Self {
            text,
            url: None,
            runs: Vec::new(),
        }
    }

    /// One row made of toned parts. Control characters are dropped from every part.
    pub(crate) fn styled(parts: &[(&str, Tone)], url: Option<String>) -> Self {
        let mut text = String::new();
        let mut runs = Vec::with_capacity(parts.len());
        for (part, tone) in parts {
            text.extend(part.chars().filter(|c| !c.is_control()));
            runs.push((text.len(), *tone));
        }
        Self { text, url, runs }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UsageDetail {
    /// `used` percent; `reset` is `↻ 3d4h` or empty when no reset time is known.
    Limit {
        name: String,
        used: u8,
        reset: String,
    },
    /// Each expiry is (short time until, seconds left).
    Tickets {
        count: u32,
        usable: Option<u32>,
        expires: Vec<(String, i64)>,
    },
    Note {
        text: String,
        warning: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Account {
    pub id: String,
    /// Compact footer text only.
    pub summary: String,
    pub provider: &'static str,
    pub color: ratatui::style::Color,
    /// Nonsecret account label such as `#1 · plan · cli`; never an email.
    pub heading: String,
    pub rows: Vec<UsageDetail>,
}

pub(crate) async fn output(mut cmd: Command, label: &'static str) -> Result<Vec<u8>, String> {
    const LIMIT: usize = 4 * 1024 * 1024;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // A selected checkout, not a launching shell's git overrides, owns this query.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot start {label}: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("No output pipe for {label}"))?;
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut buf = Vec::new();
        (&mut stdout)
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| format!("Cannot read {label}: {e}"))?;
        if buf.len() > LIMIT {
            return Err(format!("{label} output exceeds 4 MiB"));
        }
        let status = child
            .wait()
            .await
            .map_err(|e| format!("Cannot wait for {label}: {e}"))?;
        if !status.success() {
            return Err(format!("{label} failed ({status})"));
        }
        Ok(buf)
    })
    .await
    .map_err(|_| format!("{label} timed out"))?
}
