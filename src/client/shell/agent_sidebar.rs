use std::collections::HashMap;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Widget},
};

use super::*;
use crate::protocol::ClientShellAgent;

const NEST: usize = 2;

/// Fold identity of an Agents panel parent. Spaces folds use their own prefix, so the
/// same workspace folds independently in each panel.
pub(super) fn agent_fold_key(workspace_id: &str) -> String {
    format!("agents:{workspace_id}")
}

#[derive(Clone)]
pub(super) struct AgentFold {
    pub(super) key: String,
    pub(super) collapsed: bool,
}

pub(super) struct AgentRow {
    pub(super) pane_id: String,
    pub(super) status: crate::api::schema::AgentStatus,
    pub(super) focused: bool,
    pub(super) rows: Vec<Vec<crate::ui::ResolvedToken>>,
    /// Levels below an open parent workspace.
    pub(super) depth: usize,
    /// Muted, noninteractive header for an agentless parent workspace.
    pub(super) title: Option<String>,
    /// Disclosure for a parent whose descendants hold agents.
    pub(super) fold: Option<AgentFold>,
}

impl AgentRow {
    pub(super) fn title(label: &str, depth: usize, fold: AgentFold) -> Self {
        Self {
            pane_id: String::new(),
            status: crate::api::schema::AgentStatus::Unknown,
            focused: false,
            rows: Vec::new(),
            depth,
            title: Some(label.to_owned()),
            fold: Some(fold),
        }
    }
}

pub(super) struct AgentHeading<'a> {
    pub(super) label: &'a str,
    pub(super) depth: usize,
    pub(super) fold: AgentFold,
}

pub(super) struct GroupedAgent<'a> {
    pub(super) agent: &'a ClientShellAgent,
    pub(super) depth: usize,
    /// Set on the first agent of a workspace that has descendants with agents.
    pub(super) fold: Option<AgentFold>,
    /// Root Space label, or the source branch or Space label for a descendant.
    pub(super) origin: Option<&'a str>,
}

pub(super) enum GroupedRow<'a> {
    /// Agentless parent workspace, kept even when folded so it can be reopened.
    Heading(AgentHeading<'a>),
    Agent(GroupedAgent<'a>),
}

const SPACES: crate::config::AgentPanelSortConfig = crate::config::AgentPanelSortConfig::Spaces;
const ROOTS: crate::config::AgentPanelSortConfig =
    crate::config::AgentPanelSortConfig::RootWorktree;

/// Fold identity of a `RootWorktree` group; independent of the Spaces-order keys.
fn root_fold_key(workspace_id: &str) -> String {
    format!("agent-roots:{workspace_id}")
}

/// Workspace index by id and each workspace's open parent index (self links dropped).
fn workspace_tree(
    snapshot: &ClientShellSnapshot,
    sort: crate::config::AgentPanelSortConfig,
) -> (HashMap<&str, usize>, Vec<Option<usize>>) {
    let index = snapshot
        .workspaces
        .iter()
        .enumerate()
        .map(|(index, workspace)| (workspace.workspace_id.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut primaries = HashMap::new();
    if sort == ROOTS {
        for (i, workspace) in snapshot.workspaces.iter().enumerate() {
            if let Some(w) = workspace
                .worktree
                .as_ref()
                .filter(|w| !w.is_linked_worktree)
            {
                primaries.entry(w.key.as_str()).or_insert(i);
            }
        }
    }
    let parents = super::render::sidebar::workspace_parents(snapshot, &index, |key| {
        primaries.get(key).copied()
    });
    (index, parents)
}

fn agents_by_workspace(snapshot: &ClientShellSnapshot) -> HashMap<&str, Vec<&ClientShellAgent>> {
    let mut by_workspace = HashMap::<&str, Vec<&ClientShellAgent>>::new();
    for agent in &snapshot.agents {
        by_workspace
            .entry(agent.workspace_id.as_str())
            .or_default()
            .push(agent);
    }
    by_workspace
}

struct RootNode {
    workspace: usize,
    parent: Option<usize>, // Index in the preorder layout, not the snapshot.
    depth: usize,
    has_agents: bool,
    has_populated_children: bool,
}

/// Keep the visible ancestry even when a parent has no agents of its own.
fn root_layout(parents: &[Option<usize>], has_agents: impl Fn(usize) -> bool) -> Vec<RootNode> {
    let mut children = vec![Vec::new(); parents.len()];
    for (child, parent) in parents.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(child);
        }
    }
    let mut seen = vec![false; parents.len()];
    let mut nodes = Vec::<RootNode>::with_capacity(parents.len());
    let mut climbed = vec![false; parents.len()];
    let mut stack = Vec::new();
    for start in 0..parents.len() {
        if seen[start] {
            continue;
        }
        let mut root = start;
        while let Some(parent) = parents[root] {
            if std::mem::replace(&mut climbed[root], true) {
                break;
            }
            root = parent;
        }
        stack.push((root, None::<usize>));
        while let Some((next, parent)) = stack.pop() {
            if std::mem::replace(&mut seen[next], true) {
                continue;
            }
            let index = nodes.len();
            let populated = has_agents(next);
            nodes.push(RootNode {
                workspace: next,
                parent,
                depth: parent.map_or(0, |p| nodes[p].depth + 1),
                has_agents: populated,
                has_populated_children: false,
            });
            stack.extend(
                children[next]
                    .iter()
                    .rev()
                    .map(|&child| (child, Some(index))),
            );
        }
    }
    for i in (0..nodes.len()).rev() {
        if nodes[i].has_agents || nodes[i].has_populated_children {
            if let Some(parent) = nodes[i].parent {
                nodes[parent].has_populated_children = true;
            }
        }
    }
    nodes
}

fn root_rows<'a>(
    snapshot: &'a ClientShellSnapshot,
    collapsed: Option<&HashSet<String>>,
) -> Vec<GroupedRow<'a>> {
    let (index, parents) = workspace_tree(snapshot, ROOTS);
    let by_workspace = agents_by_workspace(snapshot);
    let mut out = Vec::with_capacity(snapshot.agents.len());
    let nodes = root_layout(&parents, |i| {
        by_workspace.contains_key(snapshot.workspaces[i].workspace_id.as_str())
    });
    let mut folded_at = None;
    for node in nodes {
        if folded_at.is_some_and(|depth| node.depth <= depth) {
            folded_at = None;
        }
        let workspace = &snapshot.workspaces[node.workspace];
        let mut fold = (folded_at.is_none() && node.has_populated_children).then(|| {
            let key = root_fold_key(&workspace.workspace_id);
            let folded = collapsed.is_some_and(|keys| keys.contains(&key));
            AgentFold {
                key,
                collapsed: folded,
            }
        });
        let collapse_children = fold.as_ref().is_some_and(|f| f.collapsed);
        if node.has_agents && index[workspace.workspace_id.as_str()] == node.workspace {
            let origin = if node.parent.is_some() {
                workspace
                    .branch
                    .as_deref()
                    .filter(|branch| !branch.is_empty())
                    .unwrap_or(&workspace.label)
            } else {
                &workspace.label
            };
            for agent in &by_workspace[workspace.workspace_id.as_str()] {
                if folded_at.is_none() || agent.focused {
                    out.push(GroupedRow::Agent(GroupedAgent {
                        agent,
                        depth: folded_at.map_or(node.depth, |d| d + 1),
                        fold: fold.take(),
                        origin: Some(origin),
                    }));
                }
            }
        } else if let Some(fold) = fold {
            out.push(GroupedRow::Heading(AgentHeading {
                label: &workspace.label,
                depth: node.depth,
                fold,
            }));
        }
        if collapse_children {
            folded_at = Some(node.depth);
        }
    }
    for agent in &snapshot.agents {
        if !index.contains_key(agent.workspace_id.as_str()) {
            out.push(GroupedRow::Agent(GroupedAgent {
                agent,
                depth: 0,
                fold: None,
                origin: None,
            }));
        }
    }
    out
}

/// Grouped rows for `sort`. `Spaces` nests linked worktrees under their open parent and is
/// `None` when no workspace has one, so callers keep the flat order. `RootWorktree` always groups.
pub(super) fn grouped_rows<'a>(
    snapshot: &'a ClientShellSnapshot,
    sort: crate::config::AgentPanelSortConfig,
    collapsed: Option<&HashSet<String>>,
) -> Option<Vec<GroupedRow<'a>>> {
    if sort == ROOTS {
        return Some(root_rows(snapshot, collapsed));
    }
    let (index, parents) = workspace_tree(snapshot, SPACES);
    if parents.iter().all(Option::is_none) {
        return None;
    }
    let mut children = vec![Vec::new(); parents.len()];
    for (child, parent) in parents.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(child);
        }
    }
    let by_workspace = agents_by_workspace(snapshot);

    struct Walk<'a, 'b> {
        snapshot: &'a ClientShellSnapshot,
        children: &'b [Vec<usize>],
        by_workspace: &'b HashMap<&'a str, Vec<&'a ClientShellAgent>>,
        collapsed: Option<&'b HashSet<String>>,
        seen: Vec<bool>,
        out: Vec<GroupedRow<'a>>,
    }
    impl<'a> Walk<'a, '_> {
        /// Descendants of `workspace`, nearest first; cycle safe.
        fn below(&self, workspace: usize) -> Vec<usize> {
            let mut seen = vec![false; self.children.len()];
            seen[workspace] = true;
            let mut out = Vec::new();
            let mut queue = std::collections::VecDeque::from([workspace]);
            while let Some(next) = queue.pop_front() {
                for child in &self.children[next] {
                    if !std::mem::replace(&mut seen[*child], true) {
                        out.push(*child);
                        queue.push_back(*child);
                    }
                }
            }
            out
        }

        fn agents_of(&self, workspace: usize) -> Option<&Vec<&'a ClientShellAgent>> {
            self.by_workspace
                .get(self.snapshot.workspaces[workspace].workspace_id.as_str())
        }

        fn visit(&mut self, workspace: usize, depth: usize) {
            if std::mem::replace(&mut self.seen[workspace], true) {
                return;
            }
            let snapshot = self.snapshot;
            let item = &snapshot.workspaces[workspace];
            let below = self.below(workspace);
            let foldable = below
                .iter()
                .any(|descendant| self.agents_of(*descendant).is_some());
            let fold = foldable.then(|| {
                let key = agent_fold_key(&item.workspace_id);
                AgentFold {
                    collapsed: self.collapsed.is_some_and(|groups| groups.contains(&key)),
                    key,
                }
            });
            match (self.agents_of(workspace).cloned(), fold.clone()) {
                (Some(agents), fold) => {
                    for (position, agent) in agents.into_iter().enumerate() {
                        self.out.push(GroupedRow::Agent(GroupedAgent {
                            agent,
                            depth,
                            fold: if position == 0 { fold.clone() } else { None },
                            origin: None,
                        }));
                    }
                }
                (None, Some(fold)) => self.out.push(GroupedRow::Heading(AgentHeading {
                    label: &item.label,
                    depth,
                    fold,
                })),
                (None, None) => {}
            }
            if fold.is_some_and(|fold| fold.collapsed) {
                // The focused agent stays reachable under its folded ancestor.
                let focused = below.iter().find_map(|descendant| {
                    self.agents_of(*descendant)?
                        .iter()
                        .copied()
                        .find(|agent| agent.focused)
                });
                if let Some(agent) = focused {
                    self.out.push(GroupedRow::Agent(GroupedAgent {
                        agent,
                        depth: depth + 1,
                        fold: None,
                        origin: None,
                    }));
                }
                for descendant in below {
                    self.seen[descendant] = true;
                }
                return;
            }
            let children = self.children;
            for child in &children[workspace] {
                self.visit(*child, depth + 1);
            }
        }
    }

    let mut walk = Walk {
        snapshot,
        children: &children,
        by_workspace: &by_workspace,
        collapsed,
        seen: vec![false; parents.len()],
        out: Vec::with_capacity(snapshot.agents.len()),
    };
    // Roots first; leftovers are cycle members, rooted at their first workspace.
    for root in (0..parents.len())
        .filter(|root| parents[*root].is_none())
        .chain(0..parents.len())
    {
        walk.visit(root, 0);
    }
    // Agents of workspaces missing from the snapshot keep their flat position at the end.
    for agent in &snapshot.agents {
        if !index.contains_key(agent.workspace_id.as_str()) {
            walk.out.push(GroupedRow::Agent(GroupedAgent {
                agent,
                depth: 0,
                fold: None,
                origin: None,
            }));
        }
    }
    Some(walk.out)
}

/// Fold the selected heading, or the nearest heading above a leaf in roots mode.
pub(super) fn agent_fold_key_for(
    snapshot: &ClientShellSnapshot,
    workspace_id: &str,
    sort: crate::config::AgentPanelSortConfig,
) -> Option<String> {
    if sort == ROOTS {
        let (index, parents) = workspace_tree(snapshot, ROOTS);
        let target = *index.get(workspace_id)?;
        let by_workspace = agents_by_workspace(snapshot);
        let nodes = root_layout(&parents, |i| {
            by_workspace.contains_key(snapshot.workspaces[i].workspace_id.as_str())
        });
        let mut node = nodes.iter().find(|node| node.workspace == target)?;
        while !node.has_populated_children {
            node = &nodes[node.parent?];
        }
        return Some(root_fold_key(
            &snapshot.workspaces[node.workspace].workspace_id,
        ));
    }
    let key = agent_fold_key(workspace_id);
    grouped_rows(snapshot, SPACES, None)?
        .into_iter()
        .find_map(|row| {
            let fold = match row {
                GroupedRow::Heading(heading) => Some(heading.fold),
                GroupedRow::Agent(item) => item.fold,
            }?;
            (fold.key == key).then_some(key.clone())
        })
}

pub(super) fn ordered_agent_pane_ids(
    snapshot: &ClientShellSnapshot,
    sort: crate::config::AgentPanelSortConfig,
    collapsed: Option<&HashSet<String>>,
) -> Vec<String> {
    if snapshot.agent_view_label.is_some() {
        return snapshot
            .agent_order
            .iter()
            .filter(|pane_id| {
                snapshot
                    .agents
                    .iter()
                    .any(|agent| agent.pane_id == pane_id.as_str())
            })
            .cloned()
            .collect();
    }
    if matches!(sort, SPACES | ROOTS) {
        if let Some(grouped) = grouped_rows(snapshot, sort, collapsed) {
            return grouped
                .into_iter()
                .filter_map(|item| match item {
                    GroupedRow::Agent(item) => Some(item.agent.pane_id.clone()),
                    GroupedRow::Heading(_) => None,
                })
                .collect();
        }
    }
    let mut agents = snapshot.agents.iter().collect::<Vec<_>>();
    if sort == crate::config::AgentPanelSortConfig::Priority {
        agents.sort_by_key(|agent| {
            (
                std::cmp::Reverse(status_priority(agent.agent_status)),
                std::cmp::Reverse(agent.state_change_seq),
            )
        });
    }
    agents
        .into_iter()
        .map(|agent| agent.pane_id.clone())
        .collect()
}

pub(super) fn render_agent_panel(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    collapsed: &HashSet<String>,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !render_agent_panel_header(
        buffer,
        area,
        snapshot.agent_view_label.as_deref(),
        config,
        hits,
    ) {
        return;
    }

    let rows = agent_rows(snapshot, config, None, Some(collapsed));
    render_agent_list(
        buffer,
        area,
        &rows,
        snapshot
            .agent_view_label
            .as_ref()
            .map(|_| " no matching agents"),
        config,
        agent_scroll,
        hits,
        |row| row.rows.len(),
        |buffer, rect, row, hits| {
            if row.title.is_none() {
                hits.agents.push((rect, row.pane_id.clone()));
            }
            if let (Some(toggle), Some(fold)) =
                (render_agent_row(buffer, rect, row, config), &row.fold)
            {
                hits.agent_folds
                    .push((toggle, ClientEndpointId::Local, fold.key.clone()));
            }
        },
    );
}

pub(super) fn render_agent_panel_header(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) -> bool {
    if area.height == 0 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        &"─".repeat(area.width as usize),
        Style::default().fg(config.palette.surface_dim),
    );
    if area.height < 2 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y + 1,
        area.width,
        " agents",
        Style::default()
            .fg(config.palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let sort_label = agent_view_label.unwrap_or(match config.agent_panel_sort {
        crate::config::AgentPanelSortConfig::Spaces => "grouped",
        crate::config::AgentPanelSortConfig::Priority => "priority",
        crate::config::AgentPanelSortConfig::RootWorktree => "roots",
    });
    let sort_width = display_width(sort_label).min(area.width as usize) as u16;
    let sort_rect = Rect::new(
        area.right().saturating_sub(sort_width),
        area.y + 1,
        sort_width,
        1,
    );
    hits.agent_sort_toggle = if config.mouse_capture && agent_view_label.is_none() {
        sort_rect
    } else {
        Rect::default()
    };
    put_text(
        buffer,
        sort_rect.x,
        sort_rect.y,
        sort_rect.width,
        sort_label,
        Style::default()
            .fg(if agent_view_label.is_some() {
                config.palette.accent
            } else {
                config.palette.overlay0
            })
            .add_modifier(Modifier::BOLD),
    );
    true
}

pub(super) fn render_agent_list<T>(
    buffer: &mut Buffer,
    area: Rect,
    rows: &[T],
    empty_message: Option<&str>,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
    row_lines: impl Fn(&T) -> usize,
    mut render_row: impl FnMut(&mut Buffer, Rect, &T, &mut ShellHitMap),
) {
    let body = Rect::new(
        area.x,
        area.y.saturating_add(3),
        area.width,
        area.height.saturating_sub(3),
    );
    hits.agent_body = body;
    if body.is_empty() || rows.is_empty() {
        *agent_scroll = 0;
        if let Some(message) = empty_message.filter(|_| !body.is_empty()) {
            put_text(
                buffer,
                body.x,
                body.y,
                body.width,
                message,
                Style::default()
                    .fg(config.palette.overlay0)
                    .add_modifier(Modifier::DIM),
            );
        }
        return;
    }

    let row_heights = rows
        .iter()
        .map(|row| row_lines(row).max(1).min(u16::MAX as usize) as u16)
        .collect::<Vec<_>>();
    let gaps = rows
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index + 1 < rows.len() {
                config.agents.row_gap
            } else {
                0
            }
        })
        .collect::<Vec<_>>();
    let metrics =
        super::scroll::list_scroll_metrics(&row_heights, &gaps, body.height, *agent_scroll);
    hits.agent_max_scroll = metrics.max_offset_from_bottom;
    hits.agent_scroll_metrics = Some(metrics);
    *agent_scroll = metrics
        .max_offset_from_bottom
        .saturating_sub(metrics.offset_from_bottom);
    let show_scrollbar = metrics.max_offset_from_bottom > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    let mut y = body.y;
    for (index, row) in rows.iter().enumerate().skip(*agent_scroll) {
        let height = row_heights[index].min(body.height);
        if y.saturating_add(height) > body.bottom() {
            break;
        }
        let rect = Rect::new(body.x, y, content_width, height);
        render_row(buffer, rect, row, hits);
        y = y
            .saturating_add(height)
            .saturating_add(if index + 1 < rows.len() {
                config.agents.row_gap
            } else {
                0
            });
    }

    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.agent_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, &config.palette);
    }
}

pub(super) fn agent_rows(
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    machine: Option<&str>,
    collapsed: Option<&HashSet<String>>,
) -> Vec<AgentRow> {
    let sort = config.agent_panel_sort;
    if snapshot.agent_view_label.is_none() && matches!(sort, SPACES | ROOTS) {
        if let Some(grouped) = grouped_rows(snapshot, sort, collapsed) {
            let mut rows = Vec::with_capacity(grouped.len());
            for item in grouped {
                match item {
                    GroupedRow::Heading(heading) => {
                        rows.push(AgentRow::title(heading.label, heading.depth, heading.fold));
                    }
                    GroupedRow::Agent(item) => {
                        if let Some(row) =
                            agent_row(snapshot, item.agent, config, machine, item.origin)
                        {
                            rows.push(AgentRow {
                                depth: item.depth,
                                fold: item.fold,
                                ..row
                            });
                        }
                    }
                }
            }
            return rows;
        }
    }
    ordered_agent_pane_ids(snapshot, config.agent_panel_sort, collapsed)
        .into_iter()
        .filter_map(|pane_id| {
            let agent = snapshot
                .agents
                .iter()
                .find(|agent| agent.pane_id == pane_id)?;
            agent_row(snapshot, agent, config, machine, None)
        })
        .collect()
}

pub(super) fn agent_row(
    snapshot: &ClientShellSnapshot,
    agent: &ClientShellAgent,
    config: &ClientShellConfig,
    machine: Option<&str>,
    origin: Option<&str>,
) -> Option<AgentRow> {
    let workspace = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == agent.workspace_id)?;
    let tab = snapshot.tabs.iter().find(|tab| tab.tab_id == agent.tab_id);
    let pane = snapshot
        .panes
        .iter()
        .find(|pane| pane.pane_id == agent.pane_id);
    let tab_count = snapshot
        .tabs
        .iter()
        .filter(|candidate| candidate.workspace_id == agent.workspace_id)
        .count();
    let tab_label = tab
        .filter(|tab| tab_count > 1 || tab.custom_label)
        .map(|tab| tab.label.as_str());
    let agent_label = agent
        .display_agent
        .as_deref()
        .or(agent.name.as_deref())
        .or(agent.agent.as_deref())
        .or(agent.title.as_deref());
    let labels = agent
        .state_labels
        .iter()
        .cloned()
        .collect::<HashMap<_, _>>();
    let tokens = agent.tokens.iter().cloned().collect::<HashMap<_, _>>();
    let state_text = labels
        .get(status_text(agent.agent_status))
        .map(String::as_str)
        .unwrap_or_else(|| sidebar_status_text(agent.agent_status));
    let canonical_agent = agent
        .agent
        .as_deref()
        .and_then(crate::detect::parse_agent_label);
    let mut rows = crate::ui::sidebar_agent_rows(
        &config.agents,
        crate::ui::AgentTokenContext {
            machine,
            workspace: &workspace.label,
            tab: tab_label,
            pane: agent
                .title
                .as_deref()
                .or_else(|| pane.and_then(|pane| pane.label.as_deref())),
            agent_label,
            terminal_title: agent.terminal_title.as_deref(),
            terminal_title_stripped: agent.terminal_title_stripped.as_deref(),
            canonical_agent,
            tokens: &tokens,
        },
        state_text,
    );
    if let Some(origin) = origin {
        use crate::ui::ResolvedTokenKind::{Branch, StateIcon, Workspace};
        let shown = rows
            .iter()
            .flatten()
            .any(|token| matches!(&token.kind, Workspace(text) | Branch(text) if text == origin));
        if !shown {
            let origin = crate::ui::ResolvedToken {
                kind: Branch(origin.to_owned()),
                style: Default::default(),
            };
            match rows.first_mut() {
                Some(row) => row.push(origin),
                None => rows.push(vec![
                    crate::ui::ResolvedToken {
                        kind: StateIcon,
                        style: Default::default(),
                    },
                    origin,
                ]),
            }
        }
    }
    Some(AgentRow {
        pane_id: agent.pane_id.clone(),
        status: agent.agent_status,
        focused: agent.focused,
        rows,
        depth: 0,
        title: None,
        fold: None,
    })
}

/// Draws a row and, for a foldable parent, its disclosure; returns that click target.
pub(super) fn render_agent_row(
    buffer: &mut Buffer,
    rect: Rect,
    row: &AgentRow,
    config: &ClientShellConfig,
) -> Option<Rect> {
    let Some(fold) = &row.fold else {
        render_agent_row_body(buffer, rect, row, config);
        return None;
    };
    let text = Rect::new(rect.x, rect.y, rect.width.saturating_sub(1), rect.height);
    render_agent_row_body(buffer, text, row, config);
    let toggle = Rect::new(
        rect.right().saturating_sub(1),
        rect.y,
        u16::from(rect.width > 0),
        u16::from(rect.height > 0),
    );
    let mut style = Style::default().fg(config.palette.accent);
    if row.focused && row.title.is_none() {
        style = style.bg(config.palette.active_row_bg);
    }
    put_text(
        buffer,
        toggle.x,
        toggle.y,
        toggle.width,
        if fold.collapsed { "▸" } else { "▾" },
        style,
    );
    Some(toggle)
}

fn render_agent_row_body(
    buffer: &mut Buffer,
    rect: Rect,
    row: &AgentRow,
    config: &ClientShellConfig,
) {
    let palette = &config.palette;
    if let Some(title) = &row.title {
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width,
            &format!(" {}{title}", " ".repeat(row.depth * NEST)),
            Style::default().fg(palette.subtext0),
        );
        return;
    }
    let nest = row.depth * NEST;
    let row_style = if row.focused {
        Style::default().bg(palette.active_row_bg)
    } else {
        Style::default()
    };
    let name_style = if row.focused {
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.subtext0)
            .add_modifier(Modifier::BOLD)
    };
    let status_style = Style::default().fg(status_color(row.status, palette));
    let secondary = Style::default().fg(palette.overlay0);
    let icon = (
        status_icon(row.status, config.status_indicators),
        Style::default().fg(status_color(row.status, palette)),
    );
    let rows = if row.rows.is_empty() {
        vec![vec![crate::ui::ResolvedToken {
            kind: crate::ui::ResolvedTokenKind::StateIcon,
            style: Default::default(),
        }]]
    } else {
        row.rows.clone()
    };
    for (index, tokens) in rows.iter().take(rect.height as usize).enumerate() {
        let indent = nest + if index == 0 { 1 } else { 3 };
        let mut spans = vec![ratatui::text::Span::raw(" ".repeat(indent))];
        spans.extend(crate::ui::resolved_token_spans(
            tokens,
            icon,
            status_style,
            name_style,
            secondary,
            secondary,
            palette,
            rect.width.saturating_sub(indent as u16) as usize,
        ));
        Paragraph::new(Line::from(spans)).style(row_style).render(
            Rect::new(rect.x, rect.y + index as u16, rect.width, 1),
            buffer,
        );
    }
}

fn put_text(buffer: &mut Buffer, x: u16, y: u16, width: u16, text: &str, style: Style) {
    for (offset, character) in text.chars().take(width as usize).enumerate() {
        if let Some(cell) = buffer.cell_mut((x + offset as u16, y)) {
            cell.set_char(character).set_style(style);
        }
    }
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn sidebar_status_text(status: crate::api::schema::AgentStatus) -> &'static str {
    use crate::api::schema::AgentStatus;
    match status {
        AgentStatus::Blocked => "blocked",
        AgentStatus::Done => "done",
        AgentStatus::Working => "working",
        AgentStatus::Idle | AgentStatus::Unknown => "idle",
    }
}
