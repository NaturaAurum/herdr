use super::*;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};

const SPACES: crate::config::AgentPanelSortConfig = crate::config::AgentPanelSortConfig::Spaces;

/// ws_1 -> {ws_2 -> ws_3, ws_4}; every workspace holds one agent.
fn tree_snapshot() -> ClientShellSnapshot {
    let mut projected = snapshot();
    let base = projected.workspaces[0].clone();
    for (number, (id, parent)) in [
        ("ws_2", Some("ws_1")),
        ("ws_3", Some("ws_2")),
        ("ws_4", Some("ws_1")),
    ]
    .into_iter()
    .enumerate()
    {
        projected.workspaces.push(ClientShellWorkspace {
            workspace_id: id.into(),
            number: number + 2,
            label: format!("title-{id}"),
            focused: false,
            worktree_parent_id: parent.map(Into::into),
            ..base.clone()
        });
    }
    projected.agents = [
        ("pane_1", "ws_1"),
        ("pane_2", "ws_2"),
        ("pane_3", "ws_3"),
        ("pane_4", "ws_4"),
    ]
    .map(|(pane, workspace)| ClientShellAgent {
        pane_id: pane.into(),
        workspace_id: workspace.into(),
        tab_id: "tab_1".into(),
        name: Some(format!("agent-{pane}")),
        display_agent: None,
        agent: Some("pi".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Idle,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    })
    .into();
    projected
}

fn folded(keys: &[&str]) -> HashSet<String> {
    keys.iter().map(|key| (*key).to_owned()).collect()
}

fn space_rows(snapshot: &ClientShellSnapshot, collapsed: &HashSet<String>) -> Vec<(String, usize)> {
    render::workspace_entries(snapshot, collapsed)
        .iter()
        .map(|entry| {
            (
                snapshot.workspaces[entry.index].workspace_id.clone(),
                entry.depth,
            )
        })
        .collect()
}

fn pane_order(snapshot: &ClientShellSnapshot, collapsed: &HashSet<String>) -> Vec<String> {
    agent_sidebar::ordered_agent_pane_ids(snapshot, SPACES, Some(collapsed))
}

#[test]
fn spaces_nest_to_depth_two_and_fold_one_parent() {
    let snapshot = tree_snapshot();
    let row = |id: &str, depth| (id.to_owned(), depth);
    assert_eq!(
        space_rows(&snapshot, &folded(&[])),
        [
            row("ws_1", 0),
            row("ws_2", 1),
            row("ws_3", 2),
            row("ws_4", 1)
        ]
    );
    assert_eq!(
        space_rows(&snapshot, &folded(&["spaces:ws_2"])),
        [row("ws_1", 0), row("ws_2", 1), row("ws_4", 1)]
    );
    // Nested folds survive their ancestor closing and reopening.
    let both = folded(&["spaces:ws_1", "spaces:ws_2"]);
    assert_eq!(space_rows(&snapshot, &both), [row("ws_1", 0)]);
    assert_eq!(
        space_rows(&snapshot, &folded(&["spaces:ws_2"])),
        space_rows(&snapshot, &folded(&["spaces:ws_2", "agents:ws_1"]))
    );
}

#[test]
fn spaces_fold_keeps_the_focused_descendant_reachable() {
    let mut snapshot = tree_snapshot();
    snapshot.workspaces[0].focused = false;
    snapshot.workspaces[2].focused = true;
    assert_eq!(
        space_rows(&snapshot, &folded(&["spaces:ws_1"])),
        [("ws_1".to_owned(), 0), ("ws_3".to_owned(), 1)]
    );
}

#[test]
fn parent_cycles_terminate_with_every_space_shown_once() {
    let mut snapshot = tree_snapshot();
    snapshot.workspaces[0].worktree_parent_id = Some("ws_3".into());
    let rows = space_rows(&snapshot, &folded(&[]));
    let mut ids = rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, ["ws_1", "ws_2", "ws_3", "ws_4"]);
}

#[test]
fn agent_folds_hide_targets_and_stay_separate_from_spaces() {
    let snapshot = tree_snapshot();
    assert_eq!(
        pane_order(&snapshot, &folded(&[])),
        ["pane_1", "pane_2", "pane_3", "pane_4"]
    );
    assert_eq!(
        pane_order(&snapshot, &folded(&["agents:ws_2"])),
        ["pane_1", "pane_2", "pane_4"]
    );
    assert_eq!(pane_order(&snapshot, &folded(&["agents:ws_1"])), ["pane_1"]);
    assert_eq!(
        pane_order(&snapshot, &folded(&["spaces:ws_1", "spaces:ws_2"])),
        ["pane_1", "pane_2", "pane_3", "pane_4"]
    );
}

fn click(state: &mut ClientShellState, rect: Rect) {
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::empty(),
    })]);
}

#[test]
fn clicking_a_disclosure_folds_only_its_panel_and_expand_restores_rows() {
    let mut config = Config::default();
    config.ui.agent_panel_sort = SPACES;
    let mut state =
        ClientShellState::new(ClientShellConfig::from_config(&config).without_inspector_chrome());
    state.set_snapshot(Box::new(tree_snapshot()));
    state.set_pane_surface(surface());
    state.compose(106, 40).expect("tree frame");
    let agent_rows = state.hits.agents.len();
    let space_hits = state.hits.workspaces.len();
    assert_eq!(agent_rows, 4);
    assert_eq!(space_hits, 4);

    let (rect, endpoint_id, key) = state.hits.agent_folds[0].clone();
    assert!(endpoint_id.is_local());
    assert_eq!(key, "agents:ws_1");
    click(&mut state, rect);
    state.compose(106, 40).expect("agents folded frame");
    assert!(state.collapsed_groups.contains("agents:ws_1"));
    assert_eq!(state.hits.agents.len(), 1);
    assert_eq!(state.hits.workspaces.len(), space_hits);

    let rect = state.hits.agent_folds[0].0;
    click(&mut state, rect);
    state.compose(106, 40).expect("agents reopened frame");
    assert!(state.collapsed_groups.is_empty());
    assert_eq!(state.hits.agents.len(), agent_rows);

    let (rect, key) = state.hits.workspaces[0]
        .group_toggle
        .clone()
        .expect("space toggle");
    assert_eq!(key, "spaces:ws_1");
    click(&mut state, rect);
    state.compose(106, 40).expect("spaces folded frame");
    assert!(state.collapsed_groups.contains("spaces:ws_1"));
    assert_eq!(state.hits.workspaces.len(), 1);
    assert_eq!(state.hits.agents.len(), agent_rows);
}

fn navigating_state() -> ClientShellState {
    let mut config = Config::default();
    config.ui.agent_panel_sort = SPACES;
    let mut state =
        ClientShellState::new(ClientShellConfig::from_config(&config).without_inspector_chrome());
    state.set_snapshot(Box::new(tree_snapshot()));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    state.navigate_workspace_id = state.navigation_target(&ClientEndpointId::Local, "ws_1");
    state
}

fn press(state: &mut ClientShellState, code: KeyCode, modifiers: KeyModifiers) {
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        code, modifiers,
    ))]);
}

#[test]
fn keyboard_folds_selected_space_and_agents_node_without_leaving_navigation() {
    let mut state = navigating_state();
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    assert!(state.collapsed_groups.contains("spaces:ws_1"));
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    assert!(state.collapsed_groups.is_empty());

    press(&mut state, KeyCode::Left, KeyModifiers::SHIFT);
    assert!(state.collapsed_groups.contains("agents:ws_1"));
    press(&mut state, KeyCode::Left, KeyModifiers::SHIFT);
    assert_eq!(state.collapsed_groups.len(), 1, "collapse is idempotent");
    press(&mut state, KeyCode::Right, KeyModifiers::SHIFT);
    assert!(state.collapsed_groups.is_empty());
    assert_eq!(state.mode, ClientShellMode::Navigate);

    // A leaf has nothing to fold.
    state.navigate_workspace_id = state.navigation_target(&ClientEndpointId::Local, "ws_3");
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    press(&mut state, KeyCode::Left, KeyModifiers::SHIFT);
    assert!(state.collapsed_groups.is_empty());
}

#[test]
fn keyboard_space_fold_moves_hidden_selection_to_the_folded_parent() {
    let mut state = navigating_state();
    state.navigate_workspace_id = state.navigation_target(&ClientEndpointId::Local, "ws_2");
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    assert!(state.collapsed_groups.contains("spaces:ws_2"));
    state.navigate_workspace_id = state.navigation_target(&ClientEndpointId::Local, "ws_3");
    state.keep_navigation_visible(&ClientEndpointId::Local, "ws_2");
    assert_eq!(
        state.navigate_workspace_id,
        state.navigation_target(&ClientEndpointId::Local, "ws_2")
    );
}

fn repo_workspace(
    id: &str,
    key: &str,
    linked: bool,
    base: &ClientShellWorkspace,
) -> ClientShellWorkspace {
    ClientShellWorkspace {
        workspace_id: id.into(),
        label: id.into(),
        focused: false,
        worktree: Some(ClientShellWorktree {
            key: key.into(),
            label: key.into(),
            is_linked_worktree: linked,
        }),
        ..base.clone()
    }
}

#[test]
fn repo_fallback_keeps_primaries_flat_before_linked_children_in_snapshot_order() {
    let mut snapshot = snapshot();
    let base = snapshot.workspaces[0].clone();
    snapshot.workspaces = vec![
        repo_workspace("child", "repo", true, &base),
        repo_workspace("first", "repo", false, &base),
        repo_workspace("second", "repo", false, &base),
        repo_workspace("solo", "other", false, &base),
    ];
    let rows = space_rows(&snapshot, &folded(&[]));
    let ids = rows
        .iter()
        .map(|(id, depth)| (id.as_str(), *depth))
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [("first", 0), ("second", 0), ("child", 1), ("solo", 0)]
    );
    let projection = super::render::sidebar::space_projection(&snapshot, &folded(&["repo"]));
    assert!(projection.nodes[1].fold_key.as_deref() == Some("repo"));
    assert!(projection.nodes[2].fold_key.as_deref() == Some("repo"));
    assert!(projection.nodes[3].fold_key.is_none());
    assert_eq!(projection.entries.len(), 3, "folded group hides its child");
}

/// Balanced parent-linked tree of `count` workspaces, one agent each.
fn bench_snapshot(count: usize) -> ClientShellSnapshot {
    let mut projected = snapshot();
    let base = projected.workspaces[0].clone();
    projected.workspaces = (0..count)
        .map(|index| ClientShellWorkspace {
            workspace_id: format!("ws_{}", index + 1),
            number: index + 1,
            label: format!("space-{index}"),
            focused: index == 0,
            worktree_parent_id: (index > 0).then(|| format!("ws_{}", (index - 1) / 2 + 1)),
            ..base.clone()
        })
        .collect();
    projected.agents = (0..count)
        .map(|index| ClientShellAgent {
            pane_id: format!("pane_{}", index + 1),
            workspace_id: format!("ws_{}", index + 1),
            tab_id: "tab_1".into(),
            name: Some(format!("agent-{index}")),
            display_agent: None,
            agent: Some("pi".into()),
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            agent_status: AgentStatus::Working,
            state_change_seq: index as u64,
            state_labels: Vec::new(),
            tokens: Vec::new(),
            focused: false,
        })
        .collect();
    projected
}

#[test]
#[ignore = "timing benchmark; run explicitly in release"]
fn root_worktree_bench() {
    profile_agent_groups(crate::config::AgentPanelSortConfig::RootWorktree);
}

#[test]
#[ignore = "timing benchmark; run explicitly in release"]
fn tree_fold_bench() {
    profile_agent_groups(SPACES);
}

fn profile_agent_groups(sort: crate::config::AgentPanelSortConfig) {
    const ITERATIONS: u32 = 2_000;
    for count in [1usize, 15] {
        let mut config = Config::default();
        config.ui.agent_panel_sort = sort;
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&config));
        state.set_snapshot(Box::new(bench_snapshot(count)));
        state.set_pane_surface(surface());
        let root_fold = agent_sidebar::agent_fold_key_for(&bench_snapshot(count), "ws_1", sort);
        for (label, collapsed) in [
            ("open", Vec::new()),
            (
                "folded",
                ["spaces:ws_1".to_owned()]
                    .into_iter()
                    .chain(root_fold)
                    .collect(),
            ),
        ] {
            state.collapsed_groups = collapsed.into_iter().collect();
            state.compose(106, 40).expect("warm frame");
            let visible = state.hits.workspaces.len();
            let start = std::time::Instant::now();
            for _ in 0..ITERATIONS {
                std::hint::black_box(state.compose(106, 40).expect("frame"));
            }
            let compose = start.elapsed() / ITERATIONS;
            let snapshot = bench_snapshot(count);
            let start = std::time::Instant::now();
            for _ in 0..ITERATIONS {
                std::hint::black_box(render::workspace_entries(
                    &snapshot,
                    &state.collapsed_groups,
                ));
                std::hint::black_box(agent_sidebar::ordered_agent_pane_ids(
                    &snapshot,
                    sort,
                    Some(&state.collapsed_groups),
                ));
            }
            let paths = start.elapsed() / ITERATIONS;
            println!(
                "workspaces={count} {label}: visible_spaces={visible} compose={compose:?} \
                 entries+agents={paths:?}"
            );
        }
    }
}
