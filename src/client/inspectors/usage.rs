//! Usage accounts and reports belong to this installation of herdrd.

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
const AUTO_STALE_SECS: i64 = 15 * 60;
const MANUAL_STALE_SECS: i64 = 6 * 3600;
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_LIMITS: usize = 32;
const MAX_TICKETS: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct Report {
    #[serde(default, skip_serializing)]
    email: String,
    /// Human-facing provider identity (name or email); never an opaque ID or token.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    account_name: String,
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

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
struct ForkAccount {
    id: String,
    provider: String,
    /// Set only by a successful helper login; older entries stay manual (or native Codex).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collector: bool,
    /// Local display alias set by `label`; wins over the report's `account_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
}

/// Stdout of `fork-usage-v1 fetch`: a Service-shaped report, or a quota failure
/// `{"err":..,"retry_after_seconds":N}`.
#[derive(Deserialize)]
struct Fetched {
    #[serde(flatten)]
    report: Report,
    #[serde(default)]
    retry_after_seconds: Option<i64>,
}

/// External programs, injectable so tests never run a real CLI.
#[derive(Clone, Copy)]
struct Tools<'a> {
    codex: &'a Path,
    collector: &'a Path,
}

fn with_tools<T>(f: impl FnOnce(Tools<'_>) -> T) -> T {
    // Next to the running executable, never PATH. An unresolvable path fails to spawn.
    let collector = std::env::current_exe()
        .map(|p| p.with_file_name(COLLECTOR))
        .unwrap_or_default();
    f(Tools {
        codex: Path::new("codex"),
        collector: &collector,
    })
}

pub(crate) fn accounts() -> Result<Vec<Account>, String> {
    let fork = fork_root();
    with_tools(|t| refresh_due(&fork, t, now_secs()));
    collect(&fork, now_secs())
}

// ---- fork-owned management (wired to CLI by root) ----

const FAILURE_RETRY_SECS: i64 = 60;
const APP_SERVER_DEADLINE: Duration = Duration::from_secs(20);
const IDENTITY_GRACE: Duration = Duration::from_secs(1);
const COLLECTOR_DEADLINE: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RPC_LINE: usize = 1 << 20;
const COLLECTOR: &str = "herdrd-usage-collector";

/// Seconds before an automatic refresh; helper accounts stay stale-flagged after 15 minutes.
fn ttl_secs(provider: &str) -> i64 {
    if matches!(provider, "codex" | "opencode") {
        60
    } else {
        300
    }
}

/// Create an account. Codex logs in natively; other providers log in through the private
/// collector and become automatically refreshed. The account appears only after login.
pub(crate) fn link(provider: &str) -> Result<String, String> {
    with_tools(|t| link_in(&fork_root(), provider, Some(t)))
}

pub(crate) fn relink(id: &str) -> Result<(), String> {
    with_tools(|t| refresh_account(&fork_root(), id, t, Refresh::Relink, now_secs))
}

/// Replaces a manual (not helper-linked) non-codex fork-owned account's report with
/// user-supplied nonsecret JSON:
/// `{"plan":"Pro","limits":[{"name":"5h","used":42,"resets_at":"2026-01-01T00:00:00Z"}],
/// "tickets":{"available_count":1,"applicable_available_count":1,"expires":["..."]}}`.
pub(crate) fn report(id: &str, json: &str) -> Result<(), String> {
    report_in(&fork_root(), id, json, now_secs())
}

/// Refreshes one fork-owned account now: Codex through its app-server, helper-linked
/// accounts through the collector. A stored Retry-After still applies.
pub(crate) fn refresh(id: &str) -> Result<(), String> {
    with_tools(|t| refresh_in(&fork_root(), id, t, now_secs()))
}

/// Remove a fork-owned account and report.
pub(crate) fn remove(id: &str) -> Result<(), String> {
    with_tools(|t| remove_in(&fork_root(), id, Some(t)))
}

/// Sets (or, with an empty name, clears) a fork-owned account's display alias.
pub(crate) fn label(id: &str, name: &str) -> Result<(), String> {
    label_in(&fork_root(), id, name)
}

fn label_in(root: &Path, id: &str, name: &str) -> Result<(), String> {
    let alias = match name.trim() {
        "" => None,
        n => Some(valid_name(n).ok_or_else(|| {
            format!("name must be 1-{NAME_MAX} printable characters and not look like a token")
        })?),
    };
    let _guard = lock(root)?;
    let mut accounts = load_fork(root)?;
    accounts
        .iter_mut()
        .find(|a| a.id == id)
        .ok_or_else(|| "no such fork-owned account".to_string())?
        .alias = alias;
    save_fork(root, &accounts)
}

/// Fork-owned `(id, provider)` pairs, for a CLI `list`.
pub(crate) fn owned() -> Result<Vec<(String, String)>, String> {
    Ok(load_fork(&fork_root())?
        .into_iter()
        .map(|a| (a.id, a.provider))
        .collect())
}

fn codex_command(program: &Path, dir: &Path, action: &str) -> Command {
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

fn link_in(root: &Path, provider: &str, tools: Option<Tools>) -> Result<String, String> {
    let provider = provider_key(provider).ok_or_else(|| {
        format!(
            "unknown provider; use one of {}",
            PROVIDERS.map(|(k, ..)| k).join(", ")
        )
    })?;
    // The id and directory are reserved now; the account is registered (and so visible
    // and refreshable) only after login succeeds.
    let (id, dir) = {
        let _guard = lock(root)?;
        ensure_real_dir(&root.join("accounts"))?;
        let accounts = load_fork(root)?;
        // ponytail: a crash mid-login leaves a pending directory that blocks a second
        // Antigravity link until removed by hand.
        if provider == "antigravity"
            && (accounts.iter().any(|a| a.provider == provider)
                || fs::read_dir(root.join("accounts")).is_ok_and(|rd| {
                    rd.flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("antigravity-"))
                }))
        {
            return Err("only one Antigravity account per fork".into());
        }
        let mut n = 1;
        loop {
            let id = format!("{provider}-{n}");
            n += 1;
            if accounts.iter().any(|a| a.id == id) {
                continue;
            }
            let dir = account_dir(root, &id);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    restrict(&dir);
                    break (id, dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("cannot create account directory".into()),
            }
        }
    };
    let collector = tools.is_some() && provider != "codex";
    let result = match tools {
        Some(t) if !login(t, provider, &dir) => Err(if provider == "codex" {
            "official Codex login did not complete".to_string()
        } else {
            "usage login did not complete".to_string()
        }),
        _ => register(root, &id, provider, collector),
    };
    if let Err(e) = result {
        if let Some(t) = tools.filter(|_| collector) {
            run_bounded(collector_command(t.collector, &dir, "unlink", provider));
        }
        let _ = remove_slot(&dir);
        return Err(e);
    }
    Ok(id)
}

fn register(root: &Path, id: &str, provider: &str, collector: bool) -> Result<(), String> {
    let _guard = lock(root)?;
    let mut accounts = load_fork(root)?;
    accounts.push(ForkAccount {
        id: id.to_string(),
        provider: provider.to_string(),
        collector,
        alias: None,
    });
    save_fork(root, &accounts)
}

/// Interactive provider login with inherited stdio, isolated to the account directory.
fn login(t: Tools, provider: &str, dir: &Path) -> bool {
    let mut cmd = if provider == "codex" {
        let mut c = codex_command(t.codex, dir, "login");
        c.args(["-c", "cli_auth_credentials_store=\"file\""]);
        c
    } else {
        collector_command(t.collector, dir, "link", provider)
    };
    cmd.status().is_ok_and(|s| s.success())
}

fn collector_command(program: &Path, dir: &Path, action: &str, provider: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(["fork-usage-v1", action, provider])
        .current_dir(dir);
    cmd
}

/// A symlink in the account slot is unlinked, never followed.
fn remove_slot(dir: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(dir),
        Ok(_) => fs::remove_file(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Serializes sign-in, refresh and removal for one account without blocking other accounts.
fn account_lock(root: &Path, id: &str, wait: bool) -> Result<fs::File, String> {
    if !safe_id(id) {
        return Err("no such fork-owned account".into());
    }
    let dir = root.join("locks");
    ensure_real_dir(&dir)?;
    let path = dir.join(format!("{id}.lock"));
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
    if wait {
        file.lock().map_err(|_| "cannot lock account".to_owned())?;
    } else {
        file.try_lock()
            .map_err(|_| "another account operation is running".to_owned())?;
    }
    Ok(file)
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
    r.account_name = valid_name(&r.account_name).unwrap_or_default();
    Ok(())
}

fn report_in(root: &Path, id: &str, json: &str, now: i64) -> Result<(), String> {
    let _guard = lock(root)?;
    let account = load_fork(root)?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "no such fork-owned account".to_string())?;
    if account.provider == "codex" || account.collector {
        return Err("this account refreshes automatically; use refresh".into());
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

fn remove_in(root: &Path, id: &str, tools: Option<Tools>) -> Result<(), String> {
    ensure_real_dir(root)?;
    ensure_real_dir(&root.join("accounts"))?;
    ensure_real_dir(&root.join("reports"))?;
    let missing = "no such fork-owned account";
    let _busy = account_lock(root, id, true)?;
    let _guard = lock(root)?;
    let mut accounts = load_fork(root)?;
    let account = accounts.iter().find(|a| a.id == id).ok_or(missing)?;
    let dir = account_dir(root, id);
    let is_real_dir = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
    if let Some(t) = tools.filter(|_| is_real_dir) {
        if account.provider == "codex" {
            let mut cmd = codex_command(t.codex, &dir, "logout");
            cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
            run_bounded(cmd);
        } else if account.collector
            && !run_bounded(collector_command(
                t.collector,
                &dir,
                "unlink",
                &account.provider,
            ))
        {
            return Err("could not remove fork login; account kept for retry".into());
        }
    }
    remove_slot(&dir).map_err(|_| "could not remove account directory")?;
    let reports = root.join("reports");
    let _ = fs::remove_file(reports.join(format!("{id}.json")));
    let _ = fs::remove_file(reports.join(format!("{id}.json.tmp")));
    accounts.retain(|a| a.id != id);
    save_fork(root, &accounts)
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

fn read_report(root: &Path, id: &str) -> Option<Report> {
    read_capped(&root.join("reports").join(format!("{id}.json")))
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice::<Report>(&b).ok())
}

/// Outside any retry window and older than the TTL (or never fetched).
fn due(r: Option<&Report>, ttl: i64, now: i64) -> bool {
    r.is_none_or(|r| {
        now >= parse_rfc3339(&r.retry_until).unwrap_or(0)
            && now - parse_rfc3339(&r.fetched_at).unwrap_or(0) >= ttl
    })
}

/// Codex and helper-linked accounts that are due are refreshed in parallel, each bounded
/// by its deadline. Legacy manual accounts are never touched. Runs off the render path
/// (the inspector loads usage in a blocking task) and never prompts.
fn refresh_due(root: &Path, tools: Tools, now: i64) {
    let Ok(accounts) = load_fork(root) else {
        return;
    };
    let ids: Vec<String> = accounts
        .into_iter()
        .filter(|a| a.provider == "codex" || a.collector)
        .filter(|a| {
            due(
                read_report(root, &a.id).as_ref(),
                ttl_secs(&a.provider),
                now,
            )
        })
        .map(|a| a.id)
        .collect();
    std::thread::scope(|s| {
        for id in &ids {
            s.spawn(move || {
                let _ = refresh_account(root, id, tools, Refresh::Automatic, || now);
            });
        }
    });
}

fn refresh_in(root: &Path, id: &str, tools: Tools, now: i64) -> Result<(), String> {
    refresh_account(root, id, tools, Refresh::Manual, || now)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Automatic,
    Manual,
    Relink,
}

fn refresh_account(
    root: &Path,
    id: &str,
    tools: Tools,
    mode: Refresh,
    now: impl FnOnce() -> i64,
) -> Result<(), String> {
    ensure_real_dir(root)?;
    ensure_real_dir(&root.join("accounts"))?;
    ensure_real_dir(&root.join("reports"))?;
    let _busy = account_lock(root, id, mode == Refresh::Relink)?;
    let account = load_fork(root)?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "no such fork-owned account".to_string())?;
    let automatic = account.provider == "codex" || account.collector;
    if !automatic && mode != Refresh::Relink {
        return Err(format!(
            "{} has no automatic refresh; use report",
            account.provider
        ));
    }
    let dir = account_dir(root, id);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err("account directory missing".into());
    }
    if mode == Refresh::Relink {
        if !login(tools, &account.provider, &dir) {
            return Err(format!("sign-in did not complete for {id}"));
        }
        if !automatic {
            // Upgrade a manual entry only after sign-in. Keep any concurrent label edit.
            let _guard = lock(root)?;
            let mut accounts = load_fork(root)?;
            accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or("no such fork-owned account")?
                .collector = true;
            save_fork(root, &accounts)?;
        }
    }
    let result = refresh_limits(root, &account, &dir, tools, now(), mode);
    if mode == Refresh::Relink {
        result.map_err(|e| format!("signed in to {id}, but could not refresh usage: {e}"))
    } else {
        result
    }
}

fn refresh_limits(
    root: &Path,
    account: &ForkAccount,
    dir: &Path,
    tools: Tools,
    now: i64,
    mode: Refresh,
) -> Result<(), String> {
    let id = &account.id;
    let last = read_report(root, id);
    let retry = last
        .as_ref()
        .filter(|r| {
            account.provider != "codex"
                && !(mode == Refresh::Relink
                    && matches!(
                        public_error(&r.err).as_str(),
                        "login expired" | "HTTP 401" | "HTTP 403"
                    ))
        })
        .and_then(|r| parse_rfc3339(&r.retry_until))
        .filter(|t| *t > now);
    if let Some(t) = retry {
        return if mode != Refresh::Automatic {
            Err(format!("refresh paused; retry in {}", until(t - now)))
        } else {
            Ok(())
        };
    }
    if mode == Refresh::Automatic && !due(last.as_ref(), ttl_secs(&account.provider), now) {
        return Ok(());
    }
    let fresh = if account.provider == "codex" {
        fetch_codex(tools.codex, dir, now).map_err(|e| (e, FAILURE_RETRY_SECS))
    } else {
        fetch_collector(
            tools.collector,
            dir,
            &account.provider,
            now,
            COLLECTOR_DEADLINE,
        )
    };
    let _guard = lock(root)?;
    match fresh {
        Ok(mut r) => {
            keep_identity(&mut r, last.as_ref());
            write_report(root, id, &r)
        }
        Err((msg, secs)) => {
            let mut r = last.unwrap_or_default();
            r.err = msg.clone();
            r.retry_until = format_rfc3339(now.saturating_add(secs).min(253_402_300_799));
            write_report(root, id, &r)?;
            Err(msg)
        }
    }
}

/// Runs `fetch` with stdout capped and a hard deadline. Quota failures come back as
/// `(vocabulary message, retry seconds)`; anything off-contract is a generic failure.
fn fetch_collector(
    program: &Path,
    dir: &Path,
    provider: &str,
    now: i64,
    deadline: Duration,
) -> Result<Report, (String, i64)> {
    let bad = || ("fetch failed".to_string(), FAILURE_RETRY_SECS);
    let mut cmd = collector_command(program, dir, "fetch", provider);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| bad())?;
    let stdout = child.stdout.take().ok_or_else(bad)?;
    let guard = KillOnDrop(child);
    let end = Instant::now() + deadline;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_ok();
        let _ = tx.send(ok.then_some(buf));
    });
    let body = rx
        .recv_timeout(deadline)
        .ok()
        .flatten()
        .filter(|b| b.len() as u64 <= MAX_FILE_BYTES)
        .ok_or_else(bad)?;
    let mut guard = guard;
    loop {
        match guard.0.try_wait() {
            Ok(Some(s)) if s.success() => break,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => return Err(bad()),
        }
    }
    let Fetched {
        mut report,
        retry_after_seconds,
    } = serde_json::from_slice(&body).map_err(|_| bad())?;
    if !report.err.is_empty() {
        let secs = retry_after_seconds.unwrap_or(FAILURE_RETRY_SECS).max(1);
        return Err((public_error(&report.err), secs));
    }
    validate_report(&mut report).map_err(|_| bad())?;
    if report.limits.is_empty() && report.tickets.is_none() {
        return Err(bad());
    }
    report.retry_until.clear();
    report.fetched_at = format_rfc3339(now);
    Ok(report)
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
fn fetch_codex(program: &Path, dir: &Path, now: i64) -> Result<Report, String> {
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
    // Identity is best effort: no refresh, no auth data kept beyond a validated email.
    // Quota never waits on it past IDENTITY_GRACE and never fails because of it.
    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"herdrd","title":null,"version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"account/read","params":{"refreshToken":false}}"#,
        "\n"
    );
    stdin.write_all(requests.as_bytes()).map_err(|_| FAIL)?;
    stdin.flush().map_err(|_| FAIL)?;
    let deadline = Instant::now() + APP_SERVER_DEADLINE;
    let mut report = None;
    let mut identity: Option<Option<String>> = None;
    let mut grace_end = None;
    loop {
        if report.is_some() && identity.is_some() {
            break;
        }
        let left = grace_end
            .unwrap_or(deadline)
            .saturating_duration_since(Instant::now());
        let line = match rx.recv_timeout(left) {
            Ok(l) => l,
            Err(_) if report.is_some() => break,
            Err(_) => return Err("codex did not answer in time".into()),
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match v.get("id").and_then(|i| i.as_i64()) {
            Some(2) => {
                if v.get("error").is_some() {
                    return Err("codex reports no usable login".into());
                }
                let result = v.get("result").ok_or(FAIL)?;
                report = Some(report_from_rate_limits(result, now).ok_or(FAIL)?);
                grace_end = Some(deadline.min(Instant::now() + IDENTITY_GRACE));
            }
            Some(3) => {
                identity = Some(
                    v.get("result")
                        .and_then(|r| r.get("account"))
                        .and_then(|a| a.get("email"))
                        .and_then(|e| e.as_str())
                        .and_then(valid_name),
                );
            }
            _ => {}
        }
    }
    let mut report = report.ok_or(FAIL)?;
    report.account_name = identity.flatten().unwrap_or_default();
    Ok(report)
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
                if status_ok && exp.is_none_or(|e| e > now) {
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

fn collect(root: &Path, now: i64) -> Result<Vec<Account>, String> {
    let mut accounts = load_fork(root)?;
    accounts.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let overrides = load_colors(root);
    let mut out = Vec::with_capacity(accounts.len());
    for (key, title, default) in PROVIDERS {
        let color = overrides.get(key).copied().unwrap_or(default);
        for account in accounts.iter().filter(|a| a.provider == key) {
            let report = read_report(root, &account.id);
            out.push(render(account, report.as_ref(), title, color, now));
        }
    }
    Ok(out)
}

/// Optional `usage/colors.json`, e.g. `{"claude": "#ff8800", "codex": "6"}`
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

fn render(
    account: &ForkAccount,
    report: Option<&Report>,
    title: &'static str,
    color: Color,
    now: i64,
) -> Account {
    let id = format!("fork:{}", account.id);
    // Alias, then the provider's own name, then the stable fork id; never an ordinal.
    let name = account
        .alias
        .as_deref()
        .and_then(valid_name)
        .or_else(|| report.and_then(|r| valid_name(&r.account_name)))
        .unwrap_or_else(|| account.id.clone());
    let mut heading = name.clone();
    let plan = report.map(|r| plan_label(&r.plan));
    if let Some(p) = plan.filter(|p| !p.is_empty()) {
        heading.push_str(" · ");
        heading.push_str(&p);
    }
    let (tail, rows) = match report {
        None => (
            "no report".to_string(),
            vec![UsageDetail::Note {
                text: "no usage reported yet".into(),
                warning: false,
            }],
        ),
        Some(r) => view(r, account, now),
    };
    Account {
        id,
        summary: format!("{title} {name} {tail}"),
        status: tail,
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
fn view(r: &Report, account: &ForkAccount, now: i64) -> (String, Vec<UsageDetail>) {
    let stale_after = if account.collector || account.provider == "codex" {
        AUTO_STALE_SECS
    } else {
        MANUAL_STALE_SECS
    };
    let age = parse_rfc3339(&r.fetched_at).map(|f| (now - f).max(0));
    let stale_age = age.is_none_or(|a| a > stale_after);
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
        let error = public_error(&r.err);
        let mut text = format!("⚠ {error}");
        if let Some(t) = parse_rfc3339(&r.retry_until).filter(|t| *t > now) {
            text.push_str(&format!(" · retry in {}", until(t - now)));
        }
        rows.push(note(text, true));
        if error == "login expired" {
            rows.push(note(format!("herdrd usage relink {}", account.id), false));
        }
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

const NAME_MAX: usize = 80;

/// A display name or email, trimmed. None when empty, over-long, containing control
/// characters, or token-like (secret words, known token prefixes, or one long opaque word).
fn valid_name(s: &str) -> Option<String> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    let opaque = !t.contains('@') && !t.contains(char::is_whitespace) && t.chars().count() >= 24;
    let secret = [
        "token",
        "secret",
        "bearer",
        "password",
        "apikey",
        "api_key",
        "api-key",
        "authorization",
    ]
    .iter()
    .any(|w| lower.contains(w));
    let prefixed = ["eyj", "sk-", "ghp_", "gho_", "xox"]
        .iter()
        .any(|p| lower.starts_with(p));
    (!t.is_empty()
        && t.chars().count() <= NAME_MAX
        && !t.chars().any(char::is_control)
        && !opaque
        && !secret
        && !prefixed)
        .then(|| t.to_string())
}

/// A report without identity (identity read failed) keeps the last known one.
fn keep_identity(r: &mut Report, prev: Option<&Report>) {
    if r.account_name.is_empty() {
        if let Some(p) = prev {
            r.account_name = p.account_name.clone();
        }
    }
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
    fn inspector_usage_lists_only_registered_accounts() {
        let base = tmp("independent");
        let fork = base.join("herdrd/usage");
        let official = base.join("herdr/plugins/config/ai-usage");
        put(
            &official,
            "accounts.json",
            r#"[{"id":"claude-default","provider":"claude"}]"#,
        );
        put(&official, "cache/claude-default.json", "{}");
        put(&official, "colors.json", r#"{"claude":"7"}"#);
        assert!(collect(&fork, NOW).unwrap().is_empty());
        for (provider, ..) in PROVIDERS {
            link_in(&fork, provider, None).unwrap();
        }
        link_in(&fork, "claude", None).unwrap();
        link_in(&fork, "codex", None).unwrap();
        put(
            &fork,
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
        for (provider, ..) in PROVIDERS {
            put(&fork, &format!("reports/{provider}-1.json"), &rep);
        }
        put(&fork, "reports/claude-2.json", &rep);
        put(&fork, "reports/codex-2.json", "{}");
        put(&fork, "reports/claude-unlinked.json", &rep);
        let out = collect(&fork, NOW).unwrap();
        assert_eq!(out.len(), 8);
        let c: Vec<_> = out
            .iter()
            .filter(|a| a.summary.starts_with("Claude"))
            .collect();
        assert_eq!(c[0].id, "fork:claude-1");
        assert_eq!(c[0].summary, "Claude claude-1 42%");
        assert_eq!(c[0].heading, "claude-1 · Max");
        assert_eq!(c[0].provider, "Claude");
        assert_eq!(c[0].color, Color::Rgb(255, 136, 0));
        assert_eq!(c[1].id, "fork:claude-2");
        assert_eq!(c[1].summary, "Claude claude-2 42%");
        assert_eq!(c[1].heading, "claude-2 · Max");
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
        assert!(codex.iter().any(|a| a.summary == "Codex codex-2 no data"));
        assert!(out.iter().all(|a| !a.summary.contains('#')));
        let grok = out.iter().find(|a| a.provider == "Grok").unwrap();
        assert_eq!(grok.color, Color::Rgb(0xE5, 0xE5, 0xE5));
        for p in ["OpenCode Go", "Cursor", "Grok", "Google Antigravity"] {
            assert!(out.iter().any(|a| a.summary.starts_with(p)), "{p}");
        }
    }

    #[test]
    fn inspector_usage_stale_and_errors_are_never_current_or_full() {
        let fork = tmp("stale-fork");
        for p in ["claude", "codex", "grok", "cursor", "opencode"] {
            link_in(&fork, p, None).unwrap();
        }
        let mut accounts = load_fork(&fork).unwrap();
        for a in &mut accounts {
            a.collector = a.provider != "codex";
        }
        save_fork(&fork, &accounts).unwrap();
        let old = format_rfc3339(NOW - 3600);
        put(
            &fork,
            "reports/claude-1.json",
            &format!(
                r#"{{"limits":[{{"name":"5h","used":90,"resets_at":"{}"}}],"fetched_at":"{old}"}}"#,
                format_rfc3339(NOW + 100)
            ),
        );
        put(
            &fork,
            "reports/codex-1.json",
            &format!(
                r#"{{"limits":[{{"name":"5h","used":20,"resets_at":"{}"}}],"fetched_at":"{}"}}"#,
                format_rfc3339(NOW - 10),
                fresh()
            ),
        );
        put(
            &fork,
            "reports/grok-1.json",
            &format!(
                r#"{{"err":"HTTP 500 secret-body-token","fetched_at":"{}"}}"#,
                fresh()
            ),
        );
        put(
            &fork,
            "reports/cursor-1.json",
            &format!(
                r#"{{"limits":[{{"name":"m","used":30,"resets_at":"{}"}}],"err":"rate limited","retry_until":"{}","fetched_at":"{}"}}"#,
                format_rfc3339(NOW + 100),
                format_rfc3339(NOW + 300),
                fresh()
            ),
        );
        put(&fork, "reports/opencode-1.json", "not json");
        let out = collect(&fork, NOW).unwrap();
        let by = |p: &str| out.iter().find(|a| a.summary.starts_with(p)).unwrap();
        assert_eq!(by("Claude").summary, "Claude claude-1 10% stale");
        assert!(text(by("Claude")).contains("stale · updated 1h00m ago"));
        assert_eq!(by("Codex").summary, "Codex codex-1 80% stale");
        assert!(matches!(
            &by("Codex").rows[..],
            [
                UsageDetail::Note { warning: true, .. },
                UsageDetail::Limit { used: 20, reset, .. }
            ] if reset == "↻ ended"
        ));
        assert_eq!(by("Grok").summary, "Grok grok-1 error");
        assert!(text(by("Grok")).contains("HTTP 500") && !text(by("Grok")).contains("secret"));
        assert_eq!(by("Cursor").summary, "Cursor cursor-1 70% stale");
        assert!(text(by("Cursor")).contains("rate limited · retry in 5m"));
        assert_eq!(by("OpenCode").summary, "OpenCode Go opencode-1 no report");
    }

    #[test]
    fn inspector_usage_fork_account_lifecycle_never_touches_shared() {
        let shared = tmp("life-shared");
        put(&shared, "cache/claude-default.json", "{}");
        let fork = tmp("life-fork");
        assert_eq!(link_in(&fork, "cursor", None).unwrap(), "cursor-1");
        assert_eq!(link_in(&fork, "cursor", None).unwrap(), "cursor-2");
        assert!(link_in(&fork, "nope", None).is_err());
        assert_eq!(collect(&fork, NOW).unwrap().len(), 2);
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
        let out = collect(&fork, NOW).unwrap();
        let a = out.iter().find(|a| a.id == "fork:cursor-2").unwrap();
        assert_eq!(a.summary, "Cursor cursor-2 75%");
        assert_eq!(
            out.iter()
                .find(|a| a.id == "fork:cursor-1")
                .unwrap()
                .summary,
            "Cursor cursor-1 no report"
        );
        assert!(remove_in(&fork, "claude-default", None).is_err());
        remove_in(&fork, "cursor-2", None).unwrap();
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
        link_in(&fork, "codex", None).unwrap();
        let log = fork.join("seen");
        let compact = CODEX_RESULT.replace('\n', "");
        let prog = fake_codex(
            &fork,
            &format!(
                "echo \"$CODEX_HOME|$1|$2|$3\" > '{}'\nread a; read b; read c; read d\necho \"$a|$b|$c|$d\" >> '{}'\necho '{{\"id\":1,\"result\":{{}}}}'\necho '{{\"id\":2,\"result\":{compact}}}'\nsleep 5",
                log.display(), log.display()
            ),
        );
        let start = Instant::now();
        refresh_in(&fork, "codex-1", codex(&prog), NOW).unwrap();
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
                && seen.contains(r#""method":"account/read","params":{"refreshToken":false}"#)
        );
        let out = collect(&fork, NOW).unwrap();
        assert_eq!(out[0].summary, "Codex codex-1 45%");
        assert_eq!(out[0].status, "45%");
        assert!(report_in(&fork, "codex-1", "{}", NOW).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_codex_failure_keeps_last_limits_stale_and_backs_off() {
        let fork = tmp("rpc-fail");
        link_in(&fork, "codex", None).unwrap();
        let good = fake_codex(
            &fork,
            &format!(
                "read a; read b; read c\necho '{{\"id\":2,\"result\":{}}}'",
                CODEX_RESULT.replace('\n', "")
            ),
        );
        refresh_in(&fork, "codex-1", codex(&good), NOW - 3600).unwrap();
        let bad = fake_codex(
            &fork,
            "read a; read b; read c\necho '{\"id\":2,\"error\":{\"message\":\"token=SECRET\"}}'",
        );
        assert!(refresh_in(&fork, "codex-1", codex(&bad), NOW).is_err());
        let out = collect(&fork, NOW).unwrap();
        assert_eq!(out[0].summary, "Codex codex-1 45% stale");
        let t = text(&out[0]);
        assert!(
            t.contains("retry in 1m") && t.contains("stale") && !t.contains("SECRET"),
            "{t}"
        );
        assert!(refresh_in(&fork, "codex-1", codex("/nonexistent/codex"), NOW).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_remove_never_follows_symlinks_and_rejects_unsafe_roots() {
        let fork = tmp("sym");
        let victim = tmp("sym-victim");
        put(&victim, "keep.txt", "x");
        assert_eq!(link_in(&fork, "grok", None).unwrap(), "grok-1");
        let dir = account_dir(&fork, "grok-1");
        fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&victim, &dir).unwrap();
        remove_in(&fork, "grok-1", None).unwrap();
        assert!(victim.join("keep.txt").exists() && fs::symlink_metadata(&dir).is_err());
        let bad = tmp("sym-root");
        std::os::unix::fs::symlink(&victim, bad.join("usage")).unwrap();
        assert!(link_in(&bad.join("usage"), "grok", None).is_err());
        assert!(victim.read_dir().unwrap().count() == 1);
        let base = tmp("sym-parent");
        let id = link_in(&base, "codex", None).unwrap();
        fs::rename(base.join("accounts"), base.join("outside")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), base.join("accounts")).unwrap();
        assert!(remove_in(&base, &id, None).is_err());
        assert!(refresh_in(&base, &id, codex("/nonexistent/codex"), NOW).is_err());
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
                .map(|_| s.spawn(|| link_in(&fork, "cursor", None).unwrap()))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut u = ids.clone();
        u.sort();
        u.dedup();
        assert_eq!(u.len(), 8);
        assert_eq!(owned_in(&fork).len(), 8);
        fs::create_dir(account_dir(&fork, "cursor-9")).unwrap();
        assert_eq!(link_in(&fork, "cursor", None).unwrap(), "cursor-10");
    }

    fn codex(p: &str) -> Tools<'_> {
        Tools {
            codex: Path::new(p),
            collector: Path::new("/nonexistent/collector"),
        }
    }

    /// A fake collector: logs `cwd|args` per call; `body` answers `fetch`.
    #[cfg(unix)]
    fn fake_collector(root: &Path, link_ok: bool, fetch: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = root.join(format!(
            "fake-collector-{}",
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let log = root.join("calls");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\necho \"$(pwd)|$1|$2|$3\" >> '{log}'\ncase \"$2\" in\nlink) exit {link};;\nunlink) exit 0;;\nfetch) {fetch};;\nesac",
                log = log.display(),
                link = if link_ok { 0 } else { 1 },
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn calls(root: &Path, action: &str) -> usize {
        fs::read_to_string(root.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.split('|').nth(2) == Some(action))
            .count()
    }

    fn helper(p: &Path) -> Tools<'_> {
        Tools {
            codex: Path::new("/nonexistent/codex"),
            collector: p,
        }
    }

    const FETCH_OK: &str = r#"echo '{"plan":"Pro","email":"me@example.com","limits":[{"name":"5h","used":40,"resets_at":"2027-01-15T10:00:00Z"}]}'"#;

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_link_registers_only_after_login_and_cleans_up() {
        let fork = tmp("clink");
        let bad = fake_collector(&fork, false, "exit 1");
        assert!(link_in(&fork, "cursor", Some(helper(&bad))).is_err());
        assert!(owned_in(&fork).is_empty());
        assert!(!account_dir(&fork, "cursor-1").exists(), "cleaned up");
        assert_eq!(calls(&fork, "unlink"), 1);

        let good = fake_collector(&fork, true, FETCH_OK);
        assert_eq!(
            link_in(&fork, "cursor", Some(helper(&good))).unwrap(),
            "cursor-1"
        );
        let log = fs::read_to_string(fork.join("calls")).unwrap();
        let want = format!(
            "{}|fork-usage-v1|link|cursor",
            fs::canonicalize(account_dir(&fork, "cursor-1"))
                .unwrap()
                .display()
        );
        assert!(log.lines().any(|l| l == want), "{log}");
        assert!(load_fork(&fork).unwrap()[0].collector);
        assert!(
            report_in(&fork, "cursor-1", "{}", NOW).is_err(),
            "automatic accounts take no manual report"
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_relink_recovers_expired_slot_without_replacing_it() {
        let fork = tmp("relink");
        let good = fake_collector(&fork, true, FETCH_OK);
        let expired = fake_collector(
            &fork,
            false,
            r#"echo '{"err":"login expired","retry_after_seconds":3600}'"#,
        );
        let other = link_in(&fork, "claude", Some(helper(&good))).unwrap();
        let id = link_in(&fork, "claude", Some(helper(&good))).unwrap();
        label_in(&fork, &id, "Work").unwrap();
        refresh_in(&fork, &id, helper(&good), NOW).unwrap();
        assert!(refresh_in(&fork, &id, helper(&expired), NOW + 1).is_err());
        let before = read_report(&fork, &id).unwrap();
        let hint = format!("herdrd usage relink {id}");
        assert!(collect(&fork, NOW + 2)
            .unwrap()
            .iter()
            .any(|a| text(a).contains(&hint)));

        assert!(
            refresh_account(&fork, &id, helper(&expired), Refresh::Relink, || NOW + 2).is_err()
        );
        assert_eq!(read_report(&fork, &id), Some(before));
        assert_eq!(calls(&fork, "unlink"), 0);
        refresh_account(&fork, &id, helper(&good), Refresh::Relink, || NOW + 3).unwrap();
        assert_eq!(owned_in(&fork), [other.clone(), id.clone()]);
        assert!(read_report(&fork, &other).is_none());
        let after = read_report(&fork, &id).unwrap();
        assert_eq!(after.fetched_at, format_rfc3339(NOW + 3));
        assert!(after.err.is_empty() && after.retry_until.is_empty());
        assert!(collect(&fork, NOW + 3)
            .unwrap()
            .iter()
            .any(|a| a.summary == "Claude Work 60%"));
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_antigravity_is_linked_once_per_fork() {
        let fork = tmp("agy");
        let h = fake_collector(&fork, true, FETCH_OK);
        assert_eq!(
            link_in(&fork, "antigravity", Some(helper(&h))).unwrap(),
            "antigravity-1"
        );
        assert!(link_in(&fork, "antigravity", Some(helper(&h))).is_err());
        assert_eq!(owned_in(&fork).len(), 1);
        // A pending (mid-login) link also blocks a second one.
        remove_in(&fork, "antigravity-1", None).unwrap();
        fs::create_dir_all(account_dir(&fork, "antigravity-1")).unwrap();
        assert!(link_in(&fork, "antigravity", Some(helper(&h))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_refresh_follows_ttl_and_skips_legacy() {
        let fork = tmp("cttl");
        let h = fake_collector(&fork, true, FETCH_OK);
        link_in(&fork, "cursor", Some(helper(&h))).unwrap();
        link_in(&fork, "opencode", Some(helper(&h))).unwrap();
        link_in(&fork, "grok", None).unwrap(); // legacy manual: no marker
        refresh_due(&fork, helper(&h), NOW);
        assert_eq!(calls(&fork, "fetch"), 2, "legacy grok is never fetched");
        refresh_due(&fork, helper(&h), NOW + 59);
        assert_eq!(calls(&fork, "fetch"), 2);
        refresh_due(&fork, helper(&h), NOW + 60);
        assert_eq!(calls(&fork, "fetch"), 3, "opencode TTL is 60s");
        refresh_due(&fork, helper(&h), NOW + 300);
        assert_eq!(calls(&fork, "fetch"), 5, "others refresh at 300s");
        let out = collect(&fork, NOW + 300).unwrap();
        let c = out.iter().find(|a| a.id == "fork:cursor-1").unwrap();
        assert_eq!(c.summary, "Cursor cursor-1 60%");
        assert!(!text(c).contains("example.com"));
        let stale = collect(&fork, NOW + 300 + 901).unwrap();
        assert!(stale
            .iter()
            .find(|a| a.id == "fork:cursor-1")
            .unwrap()
            .summary
            .contains("stale"));
        let legacy = refresh_in(&fork, "grok-1", helper(&h), NOW).unwrap_err();
        assert!(legacy.contains("report"), "{legacy}");
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_retry_after_survives_manual_refresh_and_keeps_last_good() {
        let fork = tmp("cretry");
        let good = fake_collector(&fork, true, FETCH_OK);
        link_in(&fork, "cursor", Some(helper(&good))).unwrap();
        refresh_in(&fork, "cursor-1", helper(&good), NOW).unwrap();
        let limited = fake_collector(
            &fork,
            true,
            r#"echo '{"err":"rate limited token=SECRET","retry_after_seconds":900}'"#,
        );
        let before = calls(&fork, "fetch");
        assert!(refresh_in(&fork, "cursor-1", helper(&limited), NOW + 400).is_err());
        let r = read_report(&fork, "cursor-1").unwrap();
        assert_eq!(r.limits.len(), 1, "last good limits kept");
        assert_eq!(r.fetched_at, format_rfc3339(NOW));
        assert_eq!(r.retry_until, format_rfc3339(NOW + 400 + 900));
        // Manual and automatic refresh inside the window never reach the helper.
        let err = refresh_in(&fork, "cursor-1", helper(&good), NOW + 500).unwrap_err();
        assert!(err.contains("retry in"), "{err}");
        assert!(
            refresh_account(&fork, "cursor-1", helper(&good), Refresh::Relink, || NOW
                + 500)
            .unwrap_err()
            .contains("refresh paused")
        );
        refresh_due(&fork, helper(&good), NOW + 500);
        assert_eq!(calls(&fork, "fetch"), before + 1);
        assert_eq!(
            read_report(&fork, "cursor-1").unwrap().retry_until,
            format_rfc3339(NOW + 1300)
        );
        let out = collect(&fork, NOW + 500).unwrap();
        let t = text(out.iter().find(|a| a.id == "fork:cursor-1").unwrap());
        assert!(
            t.contains("rate limited") && t.contains("retry in") && !t.contains("SECRET"),
            "{t}"
        );
        // Past the window the next fetch succeeds and clears the error.
        refresh_in(&fork, "cursor-1", helper(&good), NOW + 1300).unwrap();
        assert!(read_report(&fork, "cursor-1").unwrap().err.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_contract_violations_are_generic_and_bounded() {
        let fork = tmp("cbad");
        let good = fake_collector(&fork, true, FETCH_OK);
        link_in(&fork, "cursor", Some(helper(&good))).unwrap();
        let dir = account_dir(&fork, "cursor-1");
        for body in [
            "echo 'token=SECRET'; exit 3",
            "echo '{\"limits\":[{\"name\":\"x\",\"used\":500}]}'",
            "echo '{}'",
            "head -c 2000000 /dev/zero | tr '\\0' 'a'",
        ] {
            let h = fake_collector(&fork, true, body);
            let e = fetch_collector(&h, &dir, "cursor", NOW, Duration::from_secs(5)).unwrap_err();
            assert_eq!(
                e,
                ("fetch failed".to_string(), FAILURE_RETRY_SECS),
                "{body}"
            );
        }
        let hang = fake_collector(&fork, true, "sleep 30");
        let start = Instant::now();
        assert!(fetch_collector(&hang, &dir, "cursor", NOW, Duration::from_millis(300)).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(fetch_collector(
            Path::new("/nonexistent/collector"),
            &dir,
            "cursor",
            NOW,
            Duration::from_secs(1)
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_refresh_is_single_flight_per_account() {
        let fork = tmp("clock");
        let h = fake_collector(&fork, true, FETCH_OK);
        link_in(&fork, "cursor", Some(helper(&h))).unwrap();
        let held = account_lock(&fork, "cursor-1", false).unwrap();
        assert!(refresh_in(&fork, "cursor-1", helper(&h), NOW).is_err());
        refresh_due(&fork, helper(&h), NOW);
        assert_eq!(calls(&fork, "fetch"), 0);
        drop(held);
        refresh_in(&fork, "cursor-1", helper(&h), NOW).unwrap();
        assert_eq!(calls(&fork, "fetch"), 1);
        remove_in(&fork, "cursor-1", Some(helper(&h))).unwrap();
        assert_eq!(calls(&fork, "unlink"), 1);
    }

    #[test]
    fn inspector_usage_old_accounts_without_marker_stay_manual() {
        let fork = tmp("legacy");
        put(
            &fork,
            "accounts.json",
            r#"[{"id":"cursor-1","provider":"cursor"},{"id":"codex-1","provider":"codex"}]"#,
        );
        fs::create_dir_all(account_dir(&fork, "cursor-1")).unwrap();
        let a = load_fork(&fork).unwrap();
        assert!(!a[0].collector);
        let j = r#"{"limits":[{"name":"m","used":10}]}"#;
        report_in(&fork, "cursor-1", j, NOW).unwrap();
        assert!(refresh_in(&fork, "cursor-1", codex("/x"), NOW).is_err());
    }

    #[cfg(unix)]
    fn codex_with_identity(dir: &Path, order: &str) -> String {
        let quota = format!(
            r#"echo '{{"id":2,"result":{}}}'"#,
            CODEX_RESULT.replace('\n', "")
        );
        let who = r#"echo '{"id":3,"result":{"account":{"type":"chatgpt","email":"dana@example.test","planType":"pro"}}}'"#;
        let body = match order {
            "who-first" => format!("{who}\n{quota}"),
            "quota-first" => format!("{quota}\n{who}"),
            "rejected" => {
                format!("echo '{{\"id\":3,\"error\":{{\"message\":\"nope\"}}}}'\n{quota}\nsleep 5")
            }
            _ => format!("{quota}\nsleep 5"), // identity never answers
        };
        fake_codex(dir, &format!("read a; read b; read c; read d\n{body}"))
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_codex_identity_any_order_and_absent_never_holds_quota() {
        let fork = tmp("ident-codex");
        link_in(&fork, "codex", None).unwrap();
        for order in ["who-first", "quota-first"] {
            let p = codex_with_identity(&fork, order);
            refresh_in(&fork, "codex-1", codex(&p), NOW).unwrap();
            let out = collect(&fork, NOW).unwrap();
            assert_eq!(out[0].summary, "Codex dana@example.test 45%", "{order}");
            assert_eq!(out[0].heading, "dana@example.test · pro");
            assert_eq!(out[0].id, "fork:codex-1");
        }
        // Rejected and absent identity: quota still lands promptly; last identity kept.
        for order in ["rejected", "absent"] {
            let p = codex_with_identity(&fork, order);
            let start = Instant::now();
            refresh_in(&fork, "codex-1", codex(&p), NOW + 1).unwrap();
            assert!(start.elapsed() < Duration::from_secs(4), "{order}");
            assert_eq!(
                collect(&fork, NOW + 1).unwrap()[0].summary,
                "Codex dana@example.test 45%",
                "{order}"
            );
        }
        // A quota failure never touches identity or invents quota.
        let bad = fake_codex(
            &fork,
            "read a; read b; read c; read d\necho '{\"id\":2,\"error\":{}}'",
        );
        assert!(refresh_in(&fork, "codex-1", codex(&bad), NOW + 2).is_err());
        assert!(read_report(&fork, "codex-1").unwrap().account_name == "dana@example.test");
        // Never-identified account falls back to the stable id.
        let fork2 = tmp("ident-codex-none");
        link_in(&fork2, "codex", None).unwrap();
        let p = codex_with_identity(&fork2, "absent");
        refresh_in(&fork2, "codex-1", codex(&p), NOW).unwrap();
        assert!(read_report(&fork2, "codex-1")
            .unwrap()
            .account_name
            .is_empty());
        assert_eq!(
            collect(&fork2, NOW).unwrap()[0].summary,
            "Codex codex-1 45%"
        );
    }

    #[test]
    fn inspector_usage_display_alias_beats_report_name_and_fallbacks_hold() {
        let fork = tmp("alias");
        link_in(&fork, "cursor", None).unwrap();
        link_in(&fork, "cursor", None).unwrap();
        let j = |name: &str| {
            format!(
                r#"{{"account_name":"{name}","email":"legacy@example.test","plan":"Pro","limits":[{{"name":"m","used":25}}]}}"#
            )
        };
        report_in(&fork, "cursor-1", &j("Dana Test"), NOW).unwrap();
        let names = |fork: &Path| -> Vec<String> {
            collect(fork, NOW)
                .unwrap()
                .iter()
                .map(|a| a.summary.clone())
                .collect()
        };
        assert_eq!(
            names(&fork),
            ["Cursor Dana Test 75%", "Cursor cursor-2 no report"]
        );
        assert!(!format!("{:?}", collect(&fork, NOW).unwrap()).contains("legacy@"));
        label_in(&fork, "cursor-1", "  work  ").unwrap();
        let out = collect(&fork, NOW).unwrap();
        assert_eq!(out[0].summary, "Cursor work 75%");
        assert_eq!(out[0].heading, "work · Pro");
        assert_eq!(out[0].id, "fork:cursor-1", "id stays stable");
        // The alias survives a new report and a registry reload.
        report_in(&fork, "cursor-1", &j("Other"), NOW).unwrap();
        assert_eq!(names(&fork)[0], "Cursor work 75%");
        label_in(&fork, "cursor-1", "").unwrap();
        assert_eq!(names(&fork)[0], "Cursor Other 75%");
        for bad in [
            "sk-abcdef",
            "my token",
            "eyJhbGciOi",
            "0123456789abcdef0123456789abcdef",
            "a\u{7}b",
        ] {
            assert!(label_in(&fork, "cursor-1", bad).is_err(), "{bad}");
        }
        assert!(label_in(&fork, "nope-1", "x").is_err());
        // Token-like report names are dropped, not shown.
        report_in(
            &fork,
            "cursor-1",
            &j("0123456789abcdef0123456789abcdef"),
            NOW,
        )
        .unwrap();
        assert_eq!(names(&fork)[0], "Cursor cursor-1 75%");
        assert!(read_report(&fork, "cursor-1")
            .unwrap()
            .account_name
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn inspector_usage_collector_identity_persists_across_failures_and_nameless_fetches() {
        let fork = tmp("ident-coll");
        let named = fake_collector(
            &fork,
            true,
            r#"echo '{"account_name":"dana@example.test","limits":[{"name":"5h","used":40}]}'"#,
        );
        link_in(&fork, "cursor", Some(helper(&named))).unwrap();
        refresh_in(&fork, "cursor-1", helper(&named), NOW).unwrap();
        let nameless = fake_collector(&fork, true, FETCH_OK);
        refresh_in(&fork, "cursor-1", helper(&nameless), NOW + 100).unwrap();
        let limited = fake_collector(&fork, true, r#"echo '{"err":"rate limited"}'"#);
        assert!(refresh_in(&fork, "cursor-1", helper(&limited), NOW + 200).is_err());
        let out = collect(&fork, NOW + 200).unwrap();
        assert_eq!(out[0].summary, "Cursor dana@example.test 60% stale");
    }
}
