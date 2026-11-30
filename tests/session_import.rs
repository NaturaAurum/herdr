use std::{fs, path::Path, process::Command};

fn run_named_cli(config: &Path, runtime: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_herdrd"))
        .args(args)
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_STATE_HOME", runtime)
        .env_remove("HERDR_CONFIG_PATH")
        .env_remove("HERDR_CLIENT_SOCKET_PATH")
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_SESSION")
        .env_remove("HERDR_ENV")
        .output()
        .unwrap()
}

fn unique_test_dir() -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!(
        "herdr-import-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&base).unwrap();
    base
}

#[test]
fn import_official_prepares_shells_without_replaying_or_overwriting() {
    let base = unique_test_dir();
    let config = base.join("config");
    let runtime = base.join("runtime");
    let source = config.join("herdr/sessions/work");
    fs::create_dir_all(&source).unwrap();
    let official = serde_json::json!({
        "version": 3, "active": 0, "selected": 0, "workspaces": [{
            "id": "w1", "identity_cwd": base, "public_pane_numbers": {"7": 2},
            "tabs": [{"layout": {"Pane": 7}, "zoomed": true, "focused": 7, "panes": {
                "7": {"cwd": base, "label": "Review", "launch_argv": ["never-launch"],
                      "managed_agent_kind": "omp", "agent_name": "Review agent",
                      "agent_session": {"agent":"omp","kind":"path","source":"omp","value":"/old/chat"},
                      "agent_resume": {"agent":"omp","source":"omp","argv":["never-resume"]}}
            }}]
        }]
    });
    let input = serde_json::to_vec(&official).unwrap();
    fs::write(source.join("session.json"), &input).unwrap();
    let import = |name: &str| {
        run_named_cli(
            &config,
            &runtime,
            &["session", "import-official", name, "--from", "work"],
        )
    };
    let result = import("copy");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let dest = config.join("herdrd/sessions/copy");
    let read = |file| {
        serde_json::from_slice::<serde_json::Value>(&fs::read(dest.join(file)).unwrap()).unwrap()
    };
    let layout = read("session.json");
    let tab = &layout["workspaces"][0]["tabs"][0];
    assert_eq!(
        tab["panes"]["7"],
        serde_json::json!({"cwd":base, "label":"Review"})
    );
    assert_eq!(tab["layout"], serde_json::json!({"Pane":7}));
    assert_eq!(tab["focused"], 7);
    let agent = &read("pending-agents.json")[0];
    assert_eq!(agent["pane_id"], "w1:p2");
    assert_eq!(agent["agent_resume"]["argv"][0], "never-resume");
    assert_eq!(agent["agent_session"]["value"], "/old/chat");
    assert!(!dest.join("herdr.sock").exists());
    fs::write(dest.join("session.json"), b"keep existing session").unwrap();
    assert!(!import("copy").status.success());
    assert!(!import("default").status.success());
    assert!(!import("../outside").status.success());
    assert_eq!(
        fs::read(dest.join("session.json")).unwrap(),
        b"keep existing session"
    );
    assert_eq!(fs::read(source.join("session.json")).unwrap(), input);
    #[cfg(unix)]
    {
        let linked = base.join("linked");
        fs::create_dir_all(linked.join("herdr")).unwrap();
        fs::create_dir_all(linked.join("herdrd")).unwrap();
        fs::write(linked.join("herdr/session.json"), &input).unwrap();
        std::os::unix::fs::symlink(linked.join("herdr"), linked.join("herdrd/sessions")).unwrap();
        assert!(
            !run_named_cli(&linked, &runtime, &["session", "import-official", "bad"])
                .status
                .success()
        );
        assert!(!linked.join("herdr/bad").exists());
    }
    fs::remove_dir_all(base).unwrap();
}
