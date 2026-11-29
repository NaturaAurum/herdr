//! Account usage inspector data.
//!
//! Shared accounts (every account the installed `ai-usage` plugin knows, default and
//! managed) are read-only: only its nonsecret `accounts.json` metadata and
//! `cache/<id>.json` usage reports are parsed. Credentials, keychains, app state
//! databases, session logs and the plugin's `dir` fields are never opened or shown.
//!
//! Fork-owned Codex accounts use `account/rateLimits/read` with an isolated `CODEX_HOME`.
//! Other providers accept nonsecret `report` JSON without signing in.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use ratatui::style::Color;
use serde::{Deserialize, Serialize};

use crate::client::inspectors::{Account, UsageDetail};

/// Key, display title and the plugin's default color.
const PROVIDERS: [(&str, &str, Color); 6] = [
    ("claude", "Claude", Color::Rgb(0xD9, 0x77, 0x57)),
    ("codex", "Codex", Color::Rgb(0x10, 0xA3, 0x7F)),
    ("opencode", "OpenCode Go", Color::Rgb(0xFA, 0xB2, 0x83)),
    ("cursor", "Cursor", Color::Rgb(0x8B, 0x9C, 0xF7)),
    ("grok", "Grok", Color::Rgb(0xE5, 0xE5, 0xE5)),
    (
        "antigravity",
        "Google Antigravity",
        Color::Rgb(0x42, 0x85, 0xF4),
    ),
];
/// Shared plugin caches refresh within five minutes while the plugin runs.
const SHARED_STALE_SECS: i64 = 15 * 60;
/// Reports typed in by the user are not refreshed by anything.
const FORK_STALE_SECS: i64 = 6 * 3600;
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_LIMITS: usize = 32;
const MAX_TICKETS: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct Report {
    #[serde(default, skip_serializing)]
    email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    plan: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    limits: Vec<LimitReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tickets: Option<TicketReport>,
    #[serde(default)]
    fetched_at: String,
    #[serde(default)]
    retry_until: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    err: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct LimitReport {
    #[serde(default)]
    name: String,
    #[serde(default)]
    used: f64,
    #[serde(default)]
    resets_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct TicketReport {
    #[serde(default, rename = "available_count")]
    count: u32,
    #[serde(default, rename = "applicable_available_count")]
    usable: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    expires: Vec<String>,
}

#[derive(Deserialize)]
struct Meta {
    #[serde(default)]
    id: String,
    #[serde(default)]
    provider: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
struct ForkAccount {
    id: String,
    provider: String,
}

struct Source {
    id: String,
    provider: &'static str,
    fork: bool,
    report: Option<Report>,
}

pub(crate) fn accounts() -> Result<Vec<Account>, String> {
    let fork = fork_root();
    refresh_due(&fork, now_secs());
    collect(&shared_root(), &fork, now_secs())
}

// ---- fork-owned management (wired to CLI by root) ----

const CODEX_TTL_SECS: i64 = 60;
const FAILURE_RETRY_SECS: i64 = 60;
const APP_SERVER_DEADLINE: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RPC_LINE: usize = 1 << 20;

/// Create an account; only the automatically refreshed Codex provider needs a login.
pub(crate) fn link(provider: &str) -> Result<String, String> {
    link_in(&fork_root(), provider, true)
}

/// Replaces a non-codex fork-owned account's report with user-supplied nonsecret JSON:
/// `{"plan":"Pro","limits":[{"name":"5h","used":42,"resets_at":"2026-01-01T00:00:00Z"}],
/// "tickets":{"available_count":1,"applicable_available_count":1,"expires":["..."]}}`.
pub(crate) fn report(id: &str, json: &str) -> Result<(), String> {
    report_in(&fork_root(), id, json, now_secs())
}

/// Refreshes one fork-owned account through its official interface. Only codex has one
/// (`codex app-server` `account/rateLimits/read`, isolated `CODEX_HOME`).
pub(crate) fn refresh(id: &str) -> Result<(), String> {
    refresh_in(&fork_root(), id, "codex", now_secs())
}

/// Remove a fork-owned account and report. Shared accounts are not in this registry.
pub(crate) fn remove(id: &str) -> Result<(), String> {
    remove_in(&fork_root(), id, true)
}

/// Fork-owned `(id, provider)` pairs, for a CLI `list`.
pub(crate) fn owned() -> Result<Vec<(String, String)>, String> {
    Ok(load_fork(&fork_root())?
        .into_iter()
        .map(|a| (a.id, a.provider))
        .collect())
}

fn codex_command(program: &str, dir: &Path, action: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.arg(action)
        .current_dir(dir)
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .env_remove("CODEX_ACCESS_TOKEN")
        .env("CODEX_HOME", dir);
    cmd
}

/// Runs to completion with all stdio detached; true only on exit 0 within the timeout.
fn run_bounded(mut cmd: Command) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn lock(root: &Path) -> Result<fs::File, String> {
    ensure_real_dir(root)?;
    let path = root.join(".lock");
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return Err("unsafe account lock".into());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| "cannot open account lock".to_owned())?;
    file.lock()
        .map_err(|_| "cannot lock fork accounts".to_owned())?;
    Ok(file)
}

/// Creates `dir` if needed and rejects a symlink or non-directory in its place.
fn ensure_real_dir(dir: &Path) -> Result<(), String> {
    const MSG: &str = "fork usage directory is unsafe";
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(MSG.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|_| MSG.to_string())?;
            restrict(dir);
            match fs::symlink_metadata(dir) {
                Ok(m) if m.is_dir() => Ok(()),
                _ => Err(MSG.into()),
            }
        }
        Err(_) => Err(MSG.into()),
    }
}

fn link_in(root: &Path, provider: &str, run_login: bool) -> Result<String, String> {
    let provider = provider_key(provider).ok_or_else(|| {
        format!(
            "unknown provider; use one of {}",
            PROVIDERS.map(|(k, ..)| k).join(", ")
        )
    })?;
    let (id, dir) = {
        let _guard = lock(root)?;
        ensure_real_dir(&root.join("accounts"))?;
        let mut accounts = load_fork(root)?;
        let mut n = 1;
        let (id, dir) = loop {
            let id = format!("{provider}-{n}");
            n += 1;
            if accounts.iter().any(|a| a.id == id) {
                continue;
            }
            let dir = account_dir(root, &id);
            match fs::create_dir(&dir) {
                Ok(()) => break (id, dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("cannot create account directory".into()),
            }
        };
        restrict(&dir);
        accounts.push(ForkAccount {
            id: id.clone(),
            provider: provider.to_string(),
        });
        if let Err(e) = save_fork(root, &accounts) {
            let _ = fs::remove_dir(&dir);
            return Err(e);
        }
        (id, dir)
    };
    if run_login && provider == "codex" {
        let ok = codex_command("codex", &dir, "login")
            .args(["-c", "cli_auth_credentials_store=\"file\""])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = remove_in(root, &id, false);
            return Err("official Codex login did not complete".into());
        }
    }
    Ok(id)
}

fn validate_report(r: &mut Report) -> Result<(), String> {
    for l in &r.limits {
        if !l.used.is_finite() || !(0.0..=100.0).contains(&l.used) {
            return Err("limit 'used' must be between 0 and 100".into());
        }
        if l.name.trim().is_empty()
            || (!l.resets_at.is_empty() && parse_rfc3339(&l.resets_at).is_none())
        {
            return Err("each limit needs a name and an RFC 3339 resets_at".into());
        }
    }
    r.limits.truncate(MAX_LIMITS);
    r.email.clear();
    Ok(())
}

fn report_in(root: &Path, id: &str, json: &str, now: i64) -> Result<(), String> {
    let _guard = lock(root)?;
    let account = load_fork(root)?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "no such fork-owned account".to_string())?;
    if account.provider == "codex" {
        return Err("codex accounts refresh automatically; use refresh".into());
    }
    let mut r: Report =
        serde_json::from_str(json).map_err(|_| "invalid report JSON".to_string())?;
    validate_report(&mut r)?;
    r.err.clear();
    r.retry_until.clear();
    r.fetched_at = format_rfc3339(now);
    write_report(root, id, &r)
}

fn write_report(root: &Path, id: &str, r: &Report) -> Result<(), String> {
    const MSG: &str = "cannot write report";
    let dir = root.join("reports");
    ensure_real_dir(&dir)?;
    let body = serde_json::to_vec_pretty(r).map_err(|_| MSG.to_string())?;
    let tmp = dir.join(format!("{id}.json.tmp"));
    replace_locked(&tmp, &dir.join(format!("{id}.json")), &body).map_err(|_| MSG.to_string())
}

fn remove_in(root: &Path, id: &str, run_logout: bool) -> Result<(), String> {
    let provider = {
        let _guard = lock(root)?;
        ensure_real_dir(&root.join("accounts"))?;
        ensure_real_dir(&root.join("reports"))?;
        let mut accounts = load_fork(root)?;
        let provider = accounts
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.provider.clone())
            .ok_or_else(|| {
                "no such fork-owned account (shared accounts are read-only)".to_string()
            })?;
        accounts.retain(|a| a.id != id);
        save_fork(root, &accounts)?;
        provider
    };
    let dir = account_dir(root, id);
    let is_real_dir = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
    if run_logout && is_real_dir && provider == "codex" {
        let mut cmd = codex_command("codex", &dir, "logout");
        cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
        run_bounded(cmd);
    }
    // A symlink in the account slot is unlinked, never followed.
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {
            let _ = fs::remove_dir_all(&dir);
        }
        Ok(_) => {
            let _ = fs::remove_file(&dir);
        }
        Err(_) => {}
    }
    let reports = root.join("reports");
    let _ = fs::remove_file(reports.join(format!("{id}.json")));
    let _ = fs::remove_file(reports.join(format!("{id}.json.tmp")));
    Ok(())
}

fn account_dir(root: &Path, id: &str) -> PathBuf {
    root.join("accounts").join(id)
}

fn restrict(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn load_fork(root: &Path) -> Result<Vec<ForkAccount>, String> {
    match read_capped(&root.join("accounts.json")) {
        Ok(Some(b)) => {
            let list: Vec<ForkAccount> = serde_json::from_slice(&b)
                .map_err(|_| "fork usage accounts unreadable".to_string())?;
            Ok(list
                .into_iter()
                .filter(|a| safe_id(&a.id) && provider_key(&a.provider).is_some())
                .collect())
        }
        Ok(None) => Ok(Vec::new()),
        Err(()) => Err("fork usage accounts unreadable".into()),
    }
}

fn save_fork(root: &Path, accounts: &[ForkAccount]) -> Result<(), String> {
    const MSG: &str = "cannot save fork usage accounts";
    ensure_real_dir(root)?;
    let body = serde_json::to_vec_pretty(accounts).map_err(|_| MSG.to_string())?;
    let tmp = root.join("accounts.json.tmp");
    replace_locked(&tmp, &root.join("accounts.json"), &body).map_err(|_| MSG.to_string())
}

fn replace_locked(tmp: &Path, dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match fs::remove_file(tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::File::create_new(tmp)?.write_all(bytes)?;
    fs::rename(tmp, dest)
}

// ---- codex official quota path ----

/// Fork-owned codex accounts whose report is missing or older than the TTL, outside any
/// failure back-off, are refreshed in parallel; each is bounded by the app-server deadline.
fn refresh_due(root: &Path, now: i64) {
    let Ok(accounts) = load_fork(root) else {
        return;
    };
    let due: Vec<String> = accounts
        .into_iter()
        .filter(|a| a.provider == "codex")
        .filter(|a| {
            let r = read_capped(&root.join("reports").join(format!("{}.json", a.id)))
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice::<Report>(&b).ok());
            match r {
                None => true,
                Some(r) => {
                    let retry = parse_rfc3339(&r.retry_until).unwrap_or(0);
                    let fetched = parse_rfc3339(&r.fetched_at).unwrap_or(0);
                    now >= retry && now - fetched >= CODEX_TTL_SECS
                }
            }
        })
        .map(|a| a.id)
        .collect();
    std::thread::scope(|s| {
        for id in &due {
            s.spawn(move || {
                let _ = refresh_in(root, id, "codex", now);
            });
        }
    });
}

fn refresh_in(root: &Path, id: &str, program: &str, now: i64) -> Result<(), String> {
    ensure_real_dir(root)?;
    ensure_real_dir(&root.join("accounts"))?;
    ensure_real_dir(&root.join("reports"))?;
    let account = load_fork(root)?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "no such fork-owned account".to_string())?;
    if account.provider != "codex" {
        return Err(format!(
            "{} has no official usage interface; use report",
            account.provider
        ));
    }
    let dir = account_dir(root, id);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err("account directory missing".into());
    }
    let fresh = fetch_codex(program, &dir, now);
    let _guard = lock(root)?;
    if !load_fork(root)?.iter().any(|a| a.id == id) {
        return Err("no such fork-owned account".into());
    }
    match fresh {
        Ok(r) => write_report(root, id, &r),
        Err(e) => {
            // Keep the last good limits and their fetched_at so they render as stale.
            let mut r = read_capped(&root.join("reports").join(format!("{id}.json")))
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice::<Report>(&b).ok())
                .unwrap_or_default();
            r.err = e.clone();
            r.retry_until = format_rfc3339(now + FAILURE_RETRY_SECS);
            write_report(root, id, &r)?;
            Err(e)
        }
    }
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `codex app-server` JSON-RPC over stdio: initialize, initialized, then
/// `account/rateLimits/read`. Only quota fields of the result are kept; auth data never
/// leaves the child and stderr is discarded.
fn fetch_codex(program: &str, dir: &Path, now: i64) -> Result<Report, String> {
    const FAIL: &str = "fetch failed";
    let mut child = codex_command(program, dir, "app-server")
        .args([
            "--listen",
            "stdio://",
            "-c",
            "cli_auth_credentials_store=\"file\"",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "codex CLI not available".to_string())?;
    let mut stdin = child.stdin.take().ok_or(FAIL)?;
    let stdout = child.stdout.take().ok_or(FAIL)?;
    let _guard = KillOnDrop(child);
    let (tx, rx) = mpsc::sync_channel::<String>(4);
    std::thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match r.by_ref().take(MAX_RPC_LINE as u64).read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"herdrd","title":null,"version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read"}"#,
        "\n"
    );
    stdin.write_all(requests.as_bytes()).map_err(|_| FAIL)?;
    stdin.flush().map_err(|_| FAIL)?;
    let deadline = Instant::now() + APP_SERVER_DEADLINE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .map_err(|_| "codex did not answer in time".to_string())?;
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if v.get("id").and_then(|i| i.as_i64()) != Some(2) {
            continue;
        }
        if v.get("error").is_some() {
            return Err("codex reports no usable login".into());
        }
        let result = v.get("result").ok_or(FAIL)?;
        return report_from_rate_limits(result, now).ok_or_else(|| FAIL.to_string());
    }
}

fn window_name(mins: Option<i64>, fallback: &str) -> String {
    match mins {
        Some(m) if m > 0 && m % 10080 == 0 => format!("{}w", m / 10080),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m}m"),
        _ => fallback.to_string(),
    }
}

/// Maps a `GetAccountRateLimitsResponse` to a report; None when it holds no snapshot.
fn report_from_rate_limits(result: &serde_json::Value, now: i64) -> Option<Report> {
    let mut report = Report {
        fetched_at: format_rfc3339(now),
        ..Report::default()
    };
    let mut buckets: Vec<(String, &serde_json::Value)> = Vec::new();
    let by_id = result
        .get("rateLimitsByLimitId")
        .and_then(|m| m.as_object());
    let main = by_id
        .and_then(|m| m.get("codex"))
        .or_else(|| result.get("rateLimits"))
        .filter(|v| v.is_object())?;
    buckets.push((String::new(), main));
    if let Some(m) = by_id {
        let mut extra: Vec<_> = m
            .iter()
            .filter(|(k, v)| k.as_str() != "codex" && v.is_object())
            .collect();
        extra.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in extra {
            let label = v.get("limitName").and_then(|n| n.as_str()).unwrap_or(k);
            buckets.push((clean(label), v));
        }
    }
    for (prefix, snap) in buckets {
        for (key, fallback) in [("primary", "primary"), ("secondary", "secondary")] {
            let Some(w) = snap.get(key).filter(|w| w.is_object()) else {
                continue;
            };
            let Some(used) = w.get("usedPercent").and_then(|u| u.as_f64()) else {
                continue;
            };
            let name = window_name(
                w.get("windowDurationMins").and_then(|m| m.as_i64()),
                fallback,
            );
            report.limits.push(LimitReport {
                name: if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix} {name}")
                },
                used: used.clamp(0.0, 100.0),
                resets_at: w
                    .get("resetsAt")
                    .and_then(|t| t.as_i64())
                    .map(format_rfc3339)
                    .unwrap_or_default(),
            });
        }
    }
    report.limits.truncate(MAX_LIMITS);
    if let Some(p) = main
        .get("planType")
        .and_then(|p| p.as_str())
        .filter(|p| *p != "unknown")
    {
        report.plan = clean(p);
    }
    if let Some(t) = result
        .get("rateLimitResetCredits")
        .filter(|t| t.is_object())
    {
        let count = t
            .get("availableCount")
            .and_then(|c| c.as_u64())
            .unwrap_or(0) as u32;
        let mut expires = Vec::new();
        let mut usable = None;
        if let Some(cs) = t.get("credits").and_then(|c| c.as_array()) {
            let mut active = 0;
            for c in cs.iter().take(MAX_TICKETS) {
                let status_ok = c.get("status").and_then(|s| s.as_str()) == Some("available");
                let exp = c.get("expiresAt").and_then(|e| e.as_i64());
                if status_ok && exp.map_or(true, |e| e > now) {
                    active += 1;
                }
                if status_ok {
                    if let Some(e) = exp {
                        expires.push(e);
                    }
                }
            }
            expires.sort_unstable();
            usable = Some(active);
        }
        report.tickets = Some(TicketReport {
            count,
            usable,
            expires: expires.into_iter().map(format_rfc3339).collect(),
        });
    }
    if report.limits.is_empty() && report.tickets.is_none() {
        return None;
    }
    Some(report)
}

// ---- collection ----

fn fork_root() -> PathBuf {
    crate::config::config_dir().join("usage")
}

/// The official plugin's config dir, deliberately not herdrd's own.
fn shared_root() -> PathBuf {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) => PathBuf::from(d).join("herdr"),
        None => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".config").join("herdr"))
            .unwrap_or_else(|| std::env::temp_dir().join("herdr")),
    };
    base.join("plugins").join("config").join("ai-usage")
}

fn provider_key(p: &str) -> Option<&'static str> {
    PROVIDERS.iter().find(|(k, ..)| *k == p).map(|(k, ..)| *k)
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// None when the file is missing; Err(()) when unreadable, oversized or a symlink.
fn read_capped(path: &Path) -> Result<Option<Vec<u8>>, ()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_FILE_BYTES => {
            fs::read(path).map(Some).map_err(|_| ())
        }
        Ok(_) => Err(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn shared_sources(root: &Path) -> Vec<Source> {
    // id -> provider, from upstream metadata (managed accounts) and cache file names
    // (default accounts such as `claude-default` appear only as caches).
    let mut ids: BTreeMap<String, Option<&'static str>> = BTreeMap::new();
    if let Ok(Some(b)) = read_capped(&root.join("accounts.json")) {
        if let Ok(metas) = serde_json::from_slice::<Vec<Meta>>(&b) {
            for m in metas {
                if safe_id(&m.id) {
                    ids.insert(m.id, provider_key(&m.provider));
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(root.join("cache")) {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            if safe_id(id) {
                ids.entry(id.to_string()).or_insert(None);
            }
        }
    }
    ids.into_iter()
        .filter_map(|(id, p)| {
            let provider = p.or_else(|| provider_key(id.split('-').next().unwrap_or("")))?;
            let report = read_capped(&root.join("cache").join(format!("{id}.json")))
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice::<Report>(&b).ok());
            Some(Source {
                id,
                provider,
                fork: false,
                report,
            })
        })
        .collect()
}

fn fork_sources(root: &Path) -> Result<Vec<Source>, String> {
    Ok(load_fork(root)?
        .into_iter()
        .map(|a| {
            let report = read_capped(&root.join("reports").join(format!("{}.json", a.id)))
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice::<Report>(&b).ok());
            Source {
                provider: provider_key(&a.provider).unwrap_or("claude"),
                id: a.id,
                fork: true,
                report,
            }
        })
        .collect())
}

fn collect(shared: &Path, fork: &Path, now: i64) -> Result<Vec<Account>, String> {
    let mut sources = shared_sources(shared);
    sources.extend(fork_sources(fork)?);
    let overrides = load_colors(shared);
    let mut out = Vec::new();
    for (key, title, default) in PROVIDERS {
        let color = overrides.get(key).copied().unwrap_or(default);
        // Shared first, `-default` first among shared, then fork-owned; ids are unique
        // per origin so the order is fully deterministic.
        let mut group: Vec<&Source> = sources.iter().filter(|s| s.provider == key).collect();
        group.sort_by_key(|s| (s.fork, !s.id.ends_with("-default"), s.id.clone()));
        for (i, s) in group.iter().enumerate() {
            out.push(render(s, title, color, i + 1, now));
        }
    }
    Ok(out)
}

/// The plugin's optional `colors.json`, e.g. `{"claude": "#ff8800", "codex": "6"}`
/// (hex or ANSI 0-255). Read-only; unknown providers and bad values are ignored.
fn load_colors(root: &Path) -> BTreeMap<String, Color> {
    read_capped(&root.join("colors.json"))
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k, parse_color(&v)?)))
        .collect()
}

fn parse_color(s: &str) -> Option<Color> {
    match s.strip_prefix('#') {
        Some(h) if h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let v = u32::from_str_radix(h, 16).ok()?;
            Some(Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
        }
        Some(_) => None,
        None => s.parse().ok().map(Color::Indexed),
    }
}

// ---- rendering ----

fn render(s: &Source, title: &'static str, color: Color, ordinal: usize, now: i64) -> Account {
    let id = format!("{}:{}", if s.fork { "fork" } else { "shared" }, s.id);
    let mut heading = format!("#{ordinal}");
    let plan = s.report.as_ref().map(|r| plan_label(&r.plan));
    if let Some(p) = plan.filter(|p| !p.is_empty()) {
        heading.push_str(" · ");
        heading.push_str(&p);
    }
    if s.fork {
        heading.push_str(" · fork");
    } else if s.id.ends_with("-default") {
        heading.push_str(" · cli");
    }
    let (tail, rows) = match &s.report {
        None => (
            "no report".to_string(),
            vec![UsageDetail::Note {
                text: "no usage reported yet".into(),
                warning: false,
            }],
        ),
        Some(r) => view(r, s.fork, now),
    };
    Account {
        id,
        summary: format!("{title} #{ordinal} {tail}"),
        provider: title,
        color,
        heading,
        rows,
    }
}

/// "self_serve_business_prolite" -> "business prolite".
fn plan_label(plan: &str) -> String {
    clean(plan.trim().trim_start_matches("self_serve_")).replace('_', " ")
}

/// Footer tail and detail rows. An ended quota window keeps its last reported value
/// and is marked stale; it is never shown as freshly full.
fn view(r: &Report, fork: bool, now: i64) -> (String, Vec<UsageDetail>) {
    let stale_after = if fork {
        FORK_STALE_SECS
    } else {
        SHARED_STALE_SECS
    };
    let age = parse_rfc3339(&r.fetched_at).map(|f| (now - f).max(0));
    let stale_age = age.map_or(true, |a| a > stale_after);
    let mut limits = Vec::new();
    let mut max_used: Option<u8> = None;
    let mut ended = false;
    for l in r.limits.iter().take(MAX_LIMITS) {
        let used = l.used.clamp(0.0, 100.0).round() as u8;
        max_used = max_used.max(Some(used));
        let reset = match parse_rfc3339(&l.resets_at) {
            Some(t) if t > now => format!("↻ {}", until(t - now)),
            Some(_) => {
                ended = true;
                "↻ ended".to_string()
            }
            None => String::new(),
        };
        let name = match l.name.trim() {
            "" => "limit".to_string(),
            n => clean(n),
        };
        limits.push(UsageDetail::Limit { name, used, reset });
    }
    let tickets = r.tickets.as_ref().filter(|t| t.count > 0).map(|t| {
        let mut exp: Vec<i64> = t
            .expires
            .iter()
            .take(MAX_TICKETS)
            .filter_map(|e| parse_rfc3339(e))
            .collect();
        exp.sort_unstable();
        UsageDetail::Tickets {
            count: t.count,
            usable: t.usable,
            expires: exp.into_iter().map(|e| (until(e - now), e - now)).collect(),
        }
    });
    let note = |text: String, warning: bool| UsageDetail::Note { text, warning };
    let no_data = limits.is_empty() && r.err.is_empty() && r.tickets.is_none();
    let mut rows = Vec::new();
    if !r.err.is_empty() {
        let mut text = format!("⚠ {}", public_error(&r.err));
        if let Some(t) = parse_rfc3339(&r.retry_until).filter(|t| *t > now) {
            text.push_str(&format!(" · retry in {}", until(t - now)));
        }
        rows.push(note(text, true));
    }
    if !no_data && (stale_age || (!r.err.is_empty() && !limits.is_empty())) {
        rows.push(note(
            match age {
                Some(a) => format!("stale · updated {} ago", until(a)),
                None => "stale · update time unknown".into(),
            },
            true,
        ));
    }
    if ended {
        rows.push(note("⚠ window ended · usage not refreshed".into(), true));
    }
    if no_data {
        rows.push(note("no usage reported yet".into(), false));
    }
    let stale = stale_age || ended || (!r.err.is_empty() && !limits.is_empty());
    let tail = match max_used {
        Some(u) if stale => format!("{}% stale", 100 - u),
        Some(u) => format!("{}%", 100 - u),
        None if !r.err.is_empty() => "error".into(),
        None if no_data => "no data".into(),
        None if stale_age => "stale".into(),
        None => "no quota".into(),
    };
    rows.extend(limits);
    rows.extend(tickets);
    (tail, rows)
}

/// Only a fixed vocabulary reaches the UI; unknown provider text is never echoed.
fn public_error(err: &str) -> String {
    let e = err.to_ascii_lowercase();
    if e.contains("rate limited") {
        "rate limited".into()
    } else if e.contains("login expired") || e.contains("not logged in") {
        "login expired".into()
    } else if let Some(i) = e.find("http ") {
        let code: String = e[i + 5..]
            .chars()
            .take_while(char::is_ascii_digit)
            .take(3)
            .collect();
        if code.len() == 3 {
            format!("HTTP {code}")
        } else {
            "fetch failed".into()
        }
    } else {
        "fetch failed".into()
    }
}

/// Plan and window names are provider text: keep printable ASCII-ish, bounded.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(48).collect()
}

/// The plugin's `until`: whole minutes rounded half up, `1h02m`, `3d4h` from 48h.
fn until(secs: i64) -> String {
    let mins = (secs.max(0) + 30) / 60;
    let (h, m) = (mins / 60, mins % 60);
    if mins == 0 {
        "now".into()
    } else if h >= 48 {
        format!("{}d{}h", h / 24, h % 24)
    } else if h >= 1 {
        format!("{h}h{m:02}m")
    } else {
        format!("{mins}m")
    }
}

// ---- RFC 3339 (the plugin writes Go's RFC3339Nano) ----

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

/// Unix seconds, or None for malformed input and Go's zero time (year 1).
fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if y < 1970 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60
    {
        return None;
    }
    let mut i = 19;
    if b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    let offset = match *b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let o = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if sign == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - offset)
}

fn format_rfc3339(t: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|d| {
            d.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod inspector_usage_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000; // 2027-01-15T08:00:00Z

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "herdrd-inspector-usage-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn fresh() -> String {
        format_rfc3339(NOW - 60)
    }

    fn text(a: &Account) -> String {
        format!("{:?}", a.rows)
    }

    #[test]
    fn inspector_usage_rfc3339_round_trips_and_rejects_zero_time() {
        assert_eq!(parse_rfc3339("2027-01-15T08:00:00Z"), Some(NOW));
        assert_eq!(
            parse_rfc3339("2027-01-15T17:00:00.123456789+09:00"),
            Some(NOW)
        );
        assert_eq!(parse_rfc3339("0001-01-01T00:00:00Z"), None);
        assert_eq!(format_rfc3339(NOW), "2027-01-15T08:00:00Z");
    }

    #[test]
    fn inspector_usage_shared_cache_all_providers_with_default_and_managed() {
        let shared = tmp("shared");
        let fork = tmp("fork-empty");
        put(
            &shared,
            "accounts.json",
            r#"[{"id":"claude-8103e5f1","provider":"claude","dir":"/secret/dir"},{"id":"codex-aa","provider":"codex","dir":"/x"}]"#,
        );
        put(
            &shared,
            "colors.json",
            r##"{"claude":"#ff8800","codex":"6","grok":"nope","bogus":"1"}"##,
        );
        let rep = format!(
            r#"{{"email":"me@example.com","plan":"Max","limits":[{{"name":"5h","used":58,"resets_at":"{}"}},{{"name":"1w","used":10,"resets_at":"{}"}}],"tickets":{{"available_count":3,"applicable_available_count":1,"expires":["{}"]}},"fetched_at":"{}","retry_until":"0001-01-01T00:00:00Z","unknown":1}}"#,
            format_rfc3339(NOW + 7200),
            format_rfc3339(NOW + 86400 * 3),
            format_rfc3339(NOW + 86400),
            fresh()
        );
        for id in [
            "claude-default",
            "claude-8103e5f1",
            "codex-default",
            "opencode-default",
            "cursor-default",
            "grok-default",
            "antigravity-default",
        ] {
            put(&shared, &format!("cache/{id}.json"), &rep);
        }
        put(&shared, "cache/claude-default.json.lock", "x");
        put(
            &shared,
            "cache/codex-aa.json",
            r#"{"fetched_at":"0001-01-01T00:00:00Z"}"#,
        );
        let out = collect(&shared, &fork, NOW).unwrap();
        assert_eq!(out.len(), 8);
        let c: Vec<_> = out
            .iter()
            .filter(|a| a.summary.starts_with("Claude"))
            .collect();
        assert_eq!(c[0].id, "shared:claude-default");
        assert_eq!(c[0].summary, "Claude #1 42%");
        assert_eq!(c[0].heading, "#1 · Max · cli");
        assert_eq!(c[0].provider, "Claude");
        assert_eq!(c[0].color, Color::Rgb(255, 136, 0));
        assert_eq!(c[1].id, "shared:claude-8103e5f1");
        assert_eq!(c[1].summary, "Claude #2 42%");
        assert_eq!(c[1].heading, "#2 · Max");
        assert_eq!(
            c[0].rows,
            [
                UsageDetail::Limit {
                    name: "5h".into(),
                    used: 58,
                    reset: "↻ 2h00m".into()
                },
                UsageDetail::Limit {
                    name: "1w".into(),
                    used: 10,
                    reset: "↻ 3d0h".into()
                },
                UsageDetail::Tickets {
                    count: 3,
                    usable: Some(1),
                    expires: vec![("24h00m".into(), 86400)]
                },
            ]
        );
        let t = text(c[0]);
        assert!(!t.contains("example.com") && !t.contains("/secret"));
        assert!(!c[0].heading.contains("example.com"));
        let codex: Vec<_> = out
            .iter()
            .filter(|a| a.summary.starts_with("Codex"))
            .collect();
        assert_eq!(codex.len(), 2);
        assert_eq!(codex[0].color, Color::Indexed(6));
        assert!(codex.iter().any(|a| a.summary == "Codex #2 no data"));
        let grok = out.iter().find(|a| a.provider == "Grok").unwrap();
        assert_eq!(grok.color, Color::Rgb(0xE5, 0xE5, 0xE5));
        for p in ["OpenCode Go", "Cursor", "Grok", "Google Antigravity"] {
            assert!(out.iter().any(|a| a.summary.starts_with(p)), "{p}");
        }
    }

    #[test]
    fn inspector_usage_stale_and_errors_are_never_current_or_full() {
        let shared = tmp("stale");
        let fork = tmp("stale-fork");
        let old = format_rfc3339(NOW - 3600);
        put(
            &shared,
            "cache/claude-default.json",
            &format!(
                r#"{{"limits":[{{"name":"5h","used":90,"resets_at":"{}"}}],"fetched_at":"{old}"}}"#,
                format_rfc3339(NOW + 100)
            ),
        );
        put(
            &shared,
            "cache/codex-default.json",
            &format!(
                r#"{{"limits":[{{"name":"5h","used":20,"resets_at":"{}"}}],"fetched_at":"{}"}}"#,
                format_rfc3339(NOW - 10),
                fresh()
            ),
        );
        put(
            &shared,
            "cache/grok-default.json",
            &format!(
                r#"{{"err":"HTTP 500 secret-body-token","fetched_at":"{}"}}"#,
                fresh()
            ),
        );
        put(
            &shared,
            "cache/cursor-default.json",
            &format!(
                r#"{{"limits":[{{"name":"m","used":30,"resets_at":"{}"}}],"err":"rate limited","retry_until":"{}","fetched_at":"{}"}}"#,
                format_rfc3339(NOW + 100),
                format_rfc3339(NOW + 300),
                fresh()
            ),
        );
        put(&shared, "cache/opencode-default.json", "not json");
        let out = collect(&shared, &fork, NOW).unwrap();
        let by = |p: &str| out.iter().find(|a| a.summary.starts_with(p)).unwrap();
        assert_eq!(by("Claude").summary, "Claude #1 10% stale");
        assert!(text(by("Claude")).contains("stale · updated 1h00m ago"));
        assert_eq!(by("Codex").summary, "Codex #1 80% stale");
        assert!(matches!(
            &by("Codex").rows[..],
            [
                UsageDetail::Note { warning: true, .. },
                UsageDetail::Limit { used: 20, reset, .. }
            ] if reset == "↻ ended"
        ));
        assert_eq!(by("Grok").summary, "Grok #1 error");
        assert!(text(by("Grok")).contains("HTTP 500") && !text(by("Grok")).contains("secret"));
        assert_eq!(by("Cursor").summary, "Cursor #1 70% stale");
        assert!(text(by("Cursor")).contains("rate limited · retry in 5m"));
        assert_eq!(by("OpenCode").summary, "OpenCode Go #1 no report");
    }

    #[test]
    fn inspector_usage_fork_account_lifecycle_never_touches_shared() {
        let shared = tmp("life-shared");
        put(&shared, "cache/claude-default.json", "{}");
        let fork = tmp("life-fork");
        assert_eq!(link_in(&fork, "cursor", false).unwrap(), "cursor-1");
        assert_eq!(link_in(&fork, "cursor", false).unwrap(), "cursor-2");
        assert!(link_in(&fork, "nope", false).is_err());
        assert_eq!(
            collect(&shared, &fork, NOW)
                .unwrap()
                .iter()
                .filter(|a| a.id.starts_with("fork:"))
                .count(),
            2
        );
        let j = format!(
            r#"{{"plan":"Pro","limits":[{{"name":"month","used":25,"resets_at":"{}"}}]}}"#,
            format_rfc3339(NOW + 86400)
        );
        report_in(&fork, "cursor-2", &j, NOW - 10).unwrap();
        assert!(report_in(
            &fork,
            "cursor-2",
            r#"{"limits":[{"name":"x","used":101}]}"#,
            NOW
        )
        .is_err());
        assert!(report_in(&fork, "claude-default", &j, NOW).is_err());
        let out = collect(&shared, &fork, NOW).unwrap();
        let a = out.iter().find(|a| a.id == "fork:cursor-2").unwrap();
        assert_eq!(a.summary, "Cursor #2 75%");
        assert_eq!(
            out.iter()
                .find(|a| a.id == "fork:cursor-1")
                .unwrap()
                .summary,
            "Cursor #1 no report"
        );
        assert!(remove_in(&fork, "claude-default", false).is_err());
        remove_in(&fork, "cursor-2", false).unwrap();
        assert!(shared.join("cache/claude-default.json").exists());
        assert_eq!(owned_in(&fork), vec!["cursor-1".to_string()]);
    }

    fn owned_in(root: &Path) -> Vec<String> {
        load_fork(root).unwrap().into_iter().map(|a| a.id).collect()
    }

    const CODEX_RESULT: &str = r#"{
      "rateLimits": {"limitId":"codex","planType":"pro","primary":{"usedPercent":30,"windowDurationMins":300,"resetsAt":1800007200},"secondary":{"usedPercent":55,"windowDurationMins":10080,"resetsAt":1800259200}},
      "rateLimitsByLimitId": {
        "codex": {"limitId":"codex","planType":"pro","primary":{"usedPercent":30,"windowDurationMins":300,"resetsAt":1800007200},"secondary":{"usedPercent":55,"windowDurationMins":10080,"resetsAt":1800259200}},
        "codex_other": {"limitId":"codex_other","limitName":"GPT-Spark","primary":{"usedPercent":5,"windowDurationMins":300,"resetsAt":1800003600},"secondary":null}
      },
      "rateLimitResetCredits": {"availableCount":3,"credits":[
        {"id":"opaque-1","status":"available","expiresAt":1800086400,"grantedAt":1,"resetType":"codexRateLimits"},
        {"id":"opaque-2","status":"redeemed","expiresAt":1800172800,"grantedAt":1,"resetType":"codexRateLimits"},
        {"id":"opaque-3","status":"available","expiresAt":1799990000,"grantedAt":1,"resetType":"codexRateLimits"}]}
    }"#;

    #[test]
    fn inspector_usage_codex_rate_limits_map_to_distinct_windows_and_tickets() {
        let v: serde_json::Value = serde_json::from_str(CODEX_RESULT).unwrap();
        let r = report_from_rate_limits(&v, NOW).unwrap();
        let names: Vec<_> = r.limits.iter().map(|l| (l.name.as_str(), l.used)).collect();
        assert_eq!(names, [("5h", 30.0), ("1w", 55.0), ("GPT-Spark 5h", 5.0)]);
        assert_eq!(r.plan, "pro");
        let t = r.tickets.unwrap();
        assert_eq!((t.count, t.usable, t.expires.len()), (3, Some(1), 2));
        assert!(report_from_rate_limits(&serde_json::json!({}), NOW).is_none());
        assert!(
            report_from_rate_limits(&serde_json::json!({"rateLimits":{"primary":null}}), NOW)
                .is_none()
        );
    }

    #[cfg(unix)]
    fn fake_codex(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-codex");
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_codex_app_server_handshake_uses_isolated_home() {
        let fork = tmp("rpc");
        link_in(&fork, "codex", false).unwrap();
        let log = fork.join("seen");
        let compact = CODEX_RESULT.replace('\n', "");
        let prog = fake_codex(
            &fork,
            &format!(
                "echo \"$CODEX_HOME|$1|$2|$3\" > '{}'\nread a; read b; read c\necho \"$a|$b|$c\" >> '{}'\necho '{{\"id\":1,\"result\":{{}}}}'\necho '{{\"id\":2,\"result\":{compact}}}'\nsleep 5",
                log.display(), log.display()
            ),
        );
        let start = Instant::now();
        refresh_in(&fork, "codex-1", &prog, NOW).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "child must be killed, not awaited"
        );
        let seen = fs::read_to_string(&log).unwrap();
        assert!(
            seen.starts_with(&format!(
                "{}|app-server|--listen|stdio://",
                account_dir(&fork, "codex-1").display()
            )),
            "{seen}"
        );
        assert!(
            seen.contains(r#""method":"initialize""#)
                && seen.contains(r#""method":"account/rateLimits/read""#)
        );
        let out = collect(&tmp("rpc-shared"), &fork, NOW).unwrap();
        assert_eq!(out[0].summary, "Codex #1 45%");
        assert!(report_in(&fork, "codex-1", "{}", NOW).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_codex_failure_keeps_last_limits_stale_and_backs_off() {
        let fork = tmp("rpc-fail");
        link_in(&fork, "codex", false).unwrap();
        let good = fake_codex(
            &fork,
            &format!(
                "read a; read b; read c\necho '{{\"id\":2,\"result\":{}}}'",
                CODEX_RESULT.replace('\n', "")
            ),
        );
        refresh_in(&fork, "codex-1", &good, NOW - 3600).unwrap();
        let bad = fake_codex(
            &fork,
            "read a; read b; read c\necho '{\"id\":2,\"error\":{\"message\":\"token=SECRET\"}}'",
        );
        assert!(refresh_in(&fork, "codex-1", &bad, NOW).is_err());
        let out = collect(&tmp("rpc-fail-shared"), &fork, NOW).unwrap();
        assert_eq!(out[0].summary, "Codex #1 45% stale");
        let t = text(&out[0]);
        assert!(
            t.contains("retry in 1m") && t.contains("stale") && !t.contains("SECRET"),
            "{t}"
        );
        assert!(refresh_in(&fork, "codex-1", "/nonexistent/codex", NOW).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_remove_never_follows_symlinks_and_rejects_unsafe_roots() {
        let fork = tmp("sym");
        let victim = tmp("sym-victim");
        put(&victim, "keep.txt", "x");
        assert_eq!(link_in(&fork, "grok", false).unwrap(), "grok-1");
        let dir = account_dir(&fork, "grok-1");
        fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&victim, &dir).unwrap();
        remove_in(&fork, "grok-1", false).unwrap();
        assert!(victim.join("keep.txt").exists() && fs::symlink_metadata(&dir).is_err());
        let bad = tmp("sym-root");
        std::os::unix::fs::symlink(&victim, bad.join("usage")).unwrap();
        assert!(link_in(&bad.join("usage"), "grok", false).is_err());
        assert!(victim.read_dir().unwrap().count() == 1);
        let base = tmp("sym-parent");
        let id = link_in(&base, "codex", false).unwrap();
        fs::rename(base.join("accounts"), base.join("outside")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), base.join("accounts")).unwrap();
        assert!(remove_in(&base, &id, false).is_err());
        assert!(refresh_in(&base, &id, "/nonexistent/codex", NOW).is_err());
        assert!(base.join("outside").join(&id).is_dir());
        for id in ["../x", "a/b", "", ".."] {
            assert!(!safe_id(id));
        }
    }

    #[test]
    fn inspector_usage_concurrent_links_get_unique_ids() {
        let fork = tmp("conc");
        let ids: Vec<String> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| link_in(&fork, "cursor", false).unwrap()))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut u = ids.clone();
        u.sort();
        u.dedup();
        assert_eq!(u.len(), 8);
        assert_eq!(owned_in(&fork).len(), 8);
        fs::create_dir(account_dir(&fork, "cursor-9")).unwrap();
        assert_eq!(link_in(&fork, "cursor", false).unwrap(), "cursor-10");
    }
}
