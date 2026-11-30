use super::*;
use ratatui::{
    text::Line,
    widgets::{Paragraph, Widget},
};

pub(in crate::client::shell) fn selection_background(palette: &Palette) -> ratatui::style::Color {
    if palette.selection_bg == ratatui::style::Color::Reset {
        palette.active_row_bg
    } else {
        palette.selection_bg
    }
}

pub(in crate::client::shell) fn workspace_active_background(
    palette: &Palette,
    navigating: bool,
) -> ratatui::style::Color {
    // The fallback cursor shares the active-row color; only fill the cursor while navigating.
    if navigating && palette.selection_bg == ratatui::style::Color::Reset {
        palette.sidebar_bg
    } else {
        palette.active_row_bg
    }
}

pub(in crate::client::shell) fn collapsed_sidebar_sections(
    area: Rect,
) -> (Rect, Option<u16>, Rect) {
    let content = Rect::new(area.x, area.y, area.width.saturating_sub(1), area.height);
    if content.is_empty() {
        return (Rect::default(), None, Rect::default());
    }
    if content.height < 7 {
        return (content, None, Rect::default());
    }
    let workspace_height = content.height.div_ceil(2);
    let divider_y = content.y + workspace_height;
    let detail_height = content.height.saturating_sub(workspace_height + 1);
    (
        Rect::new(content.x, content.y, content.width, workspace_height),
        Some(divider_y),
        Rect::new(content.x, divider_y + 1, content.width, detail_height),
    )
}

pub(crate) fn render_collapsed_sidebar(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    selected_workspace_id: Option<&str>,
    collapsed_groups: &HashSet<String>,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    let selection_background = selection_background(palette);
    let active_background = workspace_active_background(palette, selected_workspace_id.is_some());
    render_sidebar_background(buffer, area, palette);
    let (workspace_area, divider_y, detail_area) = collapsed_sidebar_sections(area);
    for (index, workspace) in snapshot
        .workspaces
        .iter()
        .take(workspace_area.height as usize)
        .enumerate()
    {
        let rect = Rect::new(
            workspace_area.x,
            workspace_area.y + index as u16,
            workspace_area.width,
            1,
        );
        let selected = selected_workspace_id == Some(workspace.workspace_id.as_str());
        if selected {
            buffer.set_style(rect, Style::default().bg(selection_background));
        } else if workspace.focused {
            buffer.set_style(rect, Style::default().bg(active_background));
        }
        let number_style = if selected {
            Style::default()
                .fg(palette.overlay1)
                .bg(selection_background)
        } else if workspace.focused {
            Style::default().fg(palette.text).bg(active_background)
        } else {
            Style::default().fg(palette.overlay0)
        };
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width.min(2),
            &format!("{:<2}", index + 1),
            number_style,
        );
        let status = workspace.agent_status;
        put_text(
            buffer,
            rect.x.saturating_add(2),
            rect.y,
            rect.width.saturating_sub(2),
            status_icon(status, config.status_indicators),
            Style::default().fg(status_color(status, palette)),
        );
        hits.workspaces.push(WorkspaceHit {
            rect,
            endpoint_id: ClientEndpointId::Local,
            workspace_id: workspace.workspace_id.clone(),
            indented: false,
            group_toggle: None,
        });
    }

    if let Some(divider_y) = divider_y {
        put_text(
            buffer,
            workspace_area.x,
            divider_y,
            workspace_area.width,
            &"─".repeat(workspace_area.width as usize),
            Style::default().fg(palette.surface_dim),
        );
    }

    let detail_content = Rect::new(
        detail_area.x,
        detail_area.y,
        detail_area.width,
        detail_area.height.saturating_sub(1),
    );
    for (index, pane_id) in
        super::ordered_agent_pane_ids(snapshot, config.agent_panel_sort, Some(collapsed_groups))
            .into_iter()
            .take(detail_content.height as usize)
            .enumerate()
    {
        let Some(agent) = snapshot
            .agents
            .iter()
            .find(|agent| agent.pane_id == pane_id)
        else {
            continue;
        };
        let rect = Rect::new(
            detail_content.x,
            detail_content.y + index as u16,
            detail_content.width,
            1,
        );
        if agent.focused {
            buffer.set_style(rect, Style::default().bg(palette.active_row_bg));
        }
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width.min(2),
            &format!("{:<2}", index + 1),
            Style::default().fg(if agent.focused {
                palette.text
            } else {
                palette.overlay0
            }),
        );
        put_text(
            buffer,
            rect.x.saturating_add(2),
            rect.y,
            rect.width.saturating_sub(2),
            status_icon(agent.agent_status, config.status_indicators),
            Style::default().fg(status_color(agent.agent_status, palette)),
        );
        hits.agents.push((rect, pane_id));
    }
    hits.sidebar_toggle = if area.is_empty() || workspace_area.width == 0 {
        Rect::default()
    } else {
        Rect::new(
            workspace_area.x + workspace_area.width / 2,
            area.bottom().saturating_sub(1),
            1,
            1,
        )
    };
    put_text(
        buffer,
        hits.sidebar_toggle.x,
        hits.sidebar_toggle.y,
        hits.sidebar_toggle.width,
        "»",
        if super::super::global_menu::global_menu_attention(snapshot) {
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay0)
        },
    );
}

pub(crate) fn render_sidebar(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    state: &mut ShellRenderState<'_>,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    render_sidebar_background(buffer, area, palette);
    hits.sidebar_divider = if area.is_empty() {
        Rect::default()
    } else {
        Rect::new(area.right().saturating_sub(1), area.y, 1, area.height)
    };
    let (workspace_area, detail_area) =
        crate::ui::expanded_sidebar_sections(area, state.sidebar_section_split);
    hits.sidebar_section_divider =
        crate::ui::sidebar_section_divider_rect(area, state.sidebar_section_split);
    put_text(
        buffer,
        workspace_area.x,
        workspace_area.y,
        workspace_area.width,
        " spaces",
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );

    let projection = space_projection(snapshot, state.collapsed_groups);
    let entries = &projection.entries;
    let body = Rect::new(
        workspace_area.x,
        workspace_area.y.saturating_add(WORKSPACE_HEADER_ROWS),
        workspace_area.width,
        workspace_area
            .height
            .saturating_sub(WORKSPACE_HEADER_ROWS + 1),
    );
    hits.workspace_body = body;
    let row_heights = entries
        .iter()
        .map(|entry| {
            snapshot
                .workspaces
                .get(entry.index)
                .map(|workspace| {
                    workspace_rows(
                        workspace,
                        projection.nodes[entry.index].status,
                        entry.indented,
                        &config.spaces,
                    )
                    .len()
                    .max(1)
                    .min(u16::MAX as usize) as u16
                })
                .unwrap_or(1)
        })
        .collect::<Vec<_>>();
    let gaps = entries
        .iter()
        .enumerate()
        .map(|(index, _)| {
            entries
                .get(index + 1)
                .map_or(0, |next| u16::from(!next.indented) * config.spaces.row_gap)
        })
        .collect::<Vec<_>>();
    let mut metrics = super::scroll::list_scroll_metrics(
        &row_heights,
        &gaps,
        body.height,
        *state.workspace_scroll,
    );
    if !body.is_empty() && std::mem::take(state.reveal_focused_workspace) {
        if let Some(target) = entries
            .iter()
            .position(|entry| snapshot.workspaces[entry.index].focused)
        {
            *state.workspace_scroll = super::scroll::list_scroll_start_to_reveal(
                &row_heights,
                &gaps,
                body.height,
                *state.workspace_scroll,
                target,
            );
            metrics = super::scroll::list_scroll_metrics(
                &row_heights,
                &gaps,
                body.height,
                *state.workspace_scroll,
            );
        }
    }
    hits.workspace_max_scroll = metrics.max_offset_from_bottom;
    hits.workspace_scroll_metrics = Some(metrics);
    *state.workspace_scroll = metrics
        .max_offset_from_bottom
        .saturating_sub(metrics.offset_from_bottom);
    let show_scrollbar = metrics.max_offset_from_bottom > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    let mut y = body.y;
    for (entry_position, entry) in entries.iter().enumerate().skip(*state.workspace_scroll) {
        let Some(workspace) = snapshot.workspaces.get(entry.index) else {
            continue;
        };
        let status = projection.nodes[entry.index].status;
        let rows = workspace_rows(workspace, status, entry.indented, &config.spaces);
        let row_height = (rows.len().max(1).min(u16::MAX as usize) as u16).min(body.height);
        if y.saturating_add(row_height) > body.bottom() {
            break;
        }
        let rect = Rect::new(body.x, y, content_width, row_height);
        let selected = state.selected_workspace_id.is_some_and(|target| {
            target.matches(state.active_endpoint_id, &workspace.workspace_id)
        });
        let dragged = state.dragged_workspace_id == Some(workspace.workspace_id.as_str());
        if selected {
            buffer.set_style(rect, Style::default().bg(palette.selection_bg));
        } else if dragged {
            buffer.set_style(rect, Style::default().bg(palette.surface1));
        } else if workspace.focused {
            buffer.set_style(rect, Style::default().bg(palette.active_row_bg));
        }
        render_workspace_rows(
            buffer,
            rect,
            status,
            config.status_indicators,
            entry,
            rows,
            workspace.focused,
            selected,
            state.selected_workspace_id.is_some(),
            dragged,
            palette,
        );
        let group_toggle =
            render_parent_group_toggle(buffer, rect, &projection.nodes[entry.index], palette);
        hits.workspaces.push(WorkspaceHit {
            rect,
            endpoint_id: ClientEndpointId::Local,
            workspace_id: workspace.workspace_id.clone(),
            indented: entry.indented,
            group_toggle,
        });
        let gap = entries
            .get(entry_position + 1)
            .map_or(0, |next| u16::from(!next.indented) * config.spaces.row_gap);
        y = y.saturating_add(row_height + gap);
    }

    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.workspace_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, palette);
    }

    if let Some(row) = state.workspace_drop_indicator_row.filter(|row| {
        *row >= workspace_area.y.saturating_add(1)
            && *row < workspace_area.bottom().saturating_sub(1)
    }) {
        put_text(
            buffer,
            body.x,
            row,
            body.width,
            &"─".repeat(body.width as usize),
            Style::default().fg(palette.accent),
        );
    }

    let footer_y = workspace_area.bottom().saturating_sub(1);
    if config.mouse_capture {
        hits.new_workspace = Rect::new(
            workspace_area.x,
            footer_y,
            5.min(workspace_area.width),
            u16::from(workspace_area.height > 0),
        );
        put_text(
            buffer,
            workspace_area.x,
            footer_y,
            workspace_area.width,
            " new",
            Style::default().fg(palette.overlay0),
        );
        let attention = super::super::global_menu::global_menu_attention(snapshot);
        let launcher_width = if attention { 8 } else { 6 }.min(workspace_area.width);
        hits.global_launcher = Rect::new(
            workspace_area.right().saturating_sub(launcher_width),
            footer_y,
            launcher_width,
            1,
        );
        if attention {
            let start_x = workspace_area.right().saturating_sub(6);
            put_text(
                buffer,
                start_x,
                footer_y,
                2,
                "● ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            );
            put_text(
                buffer,
                start_x.saturating_add(2),
                footer_y,
                4,
                "menu",
                Style::default().fg(palette.overlay0),
            );
        } else {
            put_right_text(
                buffer,
                workspace_area,
                footer_y,
                "menu",
                Style::default().fg(palette.overlay0),
            );
        }
    }

    super::render_agent_panel(
        buffer,
        detail_area,
        snapshot,
        config,
        state.collapsed_groups,
        state.agent_scroll,
        hits,
    );

    hits.sidebar_toggle = Rect::new(
        area.right().saturating_sub(2),
        area.bottom().saturating_sub(1),
        u16::from(area.width > 1),
        u16::from(area.height > 0),
    );
    put_text(
        buffer,
        hits.sidebar_toggle.x,
        hits.sidebar_toggle.y,
        hits.sidebar_toggle.width,
        "«",
        Style::default().fg(palette.overlay0),
    );
}

/// One Spaces row's fold state, computed once per projection.
pub(in crate::client::shell) struct SpaceNode {
    /// Fold identity when the node has foldable children.
    pub(in crate::client::shell) fold_key: Option<String>,
    pub(in crate::client::shell) folded: bool,
    /// Status shown on the row; a folded node rolls up everything hidden below it.
    pub(in crate::client::shell) status: crate::api::schema::AgentStatus,
}

/// Visible Spaces rows plus per-workspace node data, indexed like `snapshot.workspaces`.
pub(in crate::client::shell) struct SpaceProjection {
    pub(in crate::client::shell) entries: Vec<WorkspaceEntry>,
    pub(in crate::client::shell) nodes: Vec<SpaceNode>,
}

#[derive(Default)]
struct Subtree {
    status: Option<crate::api::schema::AgentStatus>,
    focused: Option<usize>,
}

impl Subtree {
    fn merge(&mut self, other: Subtree) {
        self.status = match (self.status, other.status) {
            (Some(left), Some(right)) => Some(if status_priority(right) > status_priority(left) {
                right
            } else {
                left
            }),
            (left, right) => left.or(right),
        };
        self.focused = self.focused.or(other.focused);
    }
}

struct SpaceWalk<'a> {
    snapshot: &'a ClientShellSnapshot,
    children: Vec<Vec<usize>>,
    /// Repository key and its primaries (snapshot order) for primaries of grouped repos.
    primaries: HashMap<&'a str, Vec<usize>>,
    group_key: Vec<Option<&'a str>>,
    linked_status: HashMap<&'a str, crate::api::schema::AgentStatus>,
    seen: Vec<bool>,
    entries: Vec<WorkspaceEntry>,
    nodes: Vec<SpaceNode>,
}

impl SpaceWalk<'_> {
    fn visit(&mut self, index: usize, depth: usize, last_child: bool, hidden: bool) -> Subtree {
        if std::mem::replace(&mut self.seen[index], true) {
            return Subtree::default();
        }
        if !hidden {
            self.entries.push(WorkspaceEntry {
                index,
                indented: depth > 0,
                depth,
                last_child,
            });
        }
        // Duplicate repository primaries stay flat and adjacent, before the shared children.
        let mut siblings = Vec::new();
        if depth == 0 {
            if let Some(group) = self.group_key[index]
                .and_then(|key| self.primaries.get(key))
                .filter(|group| group.first() == Some(&index))
            {
                for sibling in group.iter().skip(1).copied() {
                    if !std::mem::replace(&mut self.seen[sibling], true) {
                        if !hidden {
                            self.entries.push(WorkspaceEntry {
                                index: sibling,
                                indented: false,
                                depth: 0,
                                last_child: false,
                            });
                        }
                        siblings.push(sibling);
                    }
                }
            }
        }
        let mut below = self.descend(index, depth, hidden);
        let result = Subtree {
            status: Some(self.snapshot.workspaces[index].agent_status),
            focused: self.snapshot.workspaces[index].focused.then_some(index),
        };
        for sibling in siblings {
            let mut sibling_below = self.descend(sibling, 0, hidden);
            let own = self.snapshot.workspaces[sibling].agent_status;
            sibling_below.merge(Subtree {
                status: Some(own),
                focused: self.snapshot.workspaces[sibling].focused.then_some(sibling),
            });
            self.settle(sibling, &sibling_below);
        }
        let folded_here = !hidden && !self.children[index].is_empty() && self.nodes[index].folded;
        if folded_here {
            if let Some(active) = below.focused {
                self.entries.push(WorkspaceEntry {
                    index: active,
                    indented: true,
                    depth: depth + 1,
                    last_child: true,
                });
            }
        }
        below.merge(result);
        self.settle(index, &below);
        below
    }

    /// Visits the children of `index`; children hide when `index` is folded.
    fn descend(&mut self, index: usize, depth: usize, hidden: bool) -> Subtree {
        let children = std::mem::take(&mut self.children[index]);
        let hide = hidden || (!children.is_empty() && self.nodes[index].folded);
        let mut below = Subtree::default();
        for (position, child) in children.iter().enumerate() {
            let sub = self.visit(*child, depth + 1, position + 1 == children.len(), hide);
            below.merge(sub);
        }
        self.children[index] = children;
        below
    }

    /// Rolled-up status for a folded node: itself, everything below, and its repo's linked worktrees.
    fn settle(&mut self, index: usize, subtree: &Subtree) {
        if !self.nodes[index].folded {
            return;
        }
        let mut rolled = Subtree {
            status: subtree.status,
            focused: None,
        };
        if let Some(linked) = self.group_key[index].and_then(|key| self.linked_status.get(key)) {
            rolled.merge(Subtree {
                status: Some(*linked),
                focused: None,
            });
        }
        if let Some(status) = rolled.status {
            self.nodes[index].status = status;
        }
    }
}

pub(in crate::client::shell) fn workspace_parents(
    snapshot: &ClientShellSnapshot,
    index: &HashMap<&str, usize>,
    primary: impl Fn(&str) -> Option<usize>,
) -> Vec<Option<usize>> {
    snapshot
        .workspaces
        .iter()
        .enumerate()
        .map(|(child, workspace)| {
            workspace
                .worktree_parent_id()
                .and_then(|id| index.get(id).copied())
                .or_else(|| {
                    let worktree = workspace
                        .worktree
                        .as_ref()
                        .filter(|w| w.is_linked_worktree)?;
                    primary(&worktree.key)
                })
                .filter(|parent| *parent != child)
        })
        .collect()
}

/// Spaces tree and its fold state. A runtime parent wins; otherwise a linked worktree hangs
/// under the first primary of its repository, keeping the repository group fallback.
pub(in crate::client::shell) fn space_projection(
    snapshot: &ClientShellSnapshot,
    collapsed_groups: &HashSet<String>,
) -> SpaceProjection {
    let count = snapshot.workspaces.len();
    let index = snapshot
        .workspaces
        .iter()
        .enumerate()
        .map(|(index, workspace)| (workspace.workspace_id.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut primaries = HashMap::<&str, Vec<usize>>::new();
    let mut linked_status = HashMap::<&str, crate::api::schema::AgentStatus>::new();
    for (position, workspace) in snapshot.workspaces.iter().enumerate() {
        let Some(worktree) = &workspace.worktree else {
            continue;
        };
        if worktree.is_linked_worktree {
            linked_status
                .entry(worktree.key.as_str())
                .and_modify(|status| {
                    if status_priority(workspace.agent_status) > status_priority(*status) {
                        *status = workspace.agent_status;
                    }
                })
                .or_insert(workspace.agent_status);
        } else {
            primaries
                .entry(worktree.key.as_str())
                .or_default()
                .push(position);
        }
    }
    primaries.retain(|key, _| linked_status.contains_key(key));
    let mut group_key = vec![None; count];
    for (key, members) in &primaries {
        for member in members {
            group_key[*member] = Some(*key);
        }
    }
    let parents = workspace_parents(snapshot, &index, |key| primaries.get(key)?.first().copied());
    let mut children = vec![Vec::new(); count];
    for (child, parent) in parents.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(child);
        }
    }
    let nodes = snapshot
        .workspaces
        .iter()
        .enumerate()
        .map(|(position, workspace)| {
            let fold_key = group_key[position].map(str::to_owned).or_else(|| {
                (!children[position].is_empty())
                    .then(|| format!("spaces:{}", workspace.workspace_id))
            });
            SpaceNode {
                folded: fold_key
                    .as_ref()
                    .is_some_and(|key| collapsed_groups.contains(key)),
                fold_key,
                status: workspace.agent_status,
            }
        })
        .collect();
    let mut walk = SpaceWalk {
        snapshot,
        children,
        primaries,
        group_key,
        linked_status,
        seen: vec![false; count],
        entries: Vec::with_capacity(count),
        nodes,
    };
    for start in 0..count {
        if walk.seen[start] {
            continue;
        }
        // Climb to the root; a cycle ends after `count` hops on one of its members.
        let mut root = start;
        for _ in 0..count {
            match parents[root] {
                Some(parent) => root = parent,
                None => break,
            }
        }
        walk.visit(root, 0, false, false);
    }
    SpaceProjection {
        entries: walk.entries,
        nodes: walk.nodes,
    }
}

pub(crate) fn workspace_entries(
    snapshot: &ClientShellSnapshot,
    collapsed_groups: &HashSet<String>,
) -> Vec<WorkspaceEntry> {
    space_projection(snapshot, collapsed_groups).entries
}

pub(in crate::client::shell) fn workspace_close_is_group(
    snapshot: &ClientShellSnapshot,
    workspace: &ClientShellWorkspace,
) -> bool {
    let Some(worktree) = workspace
        .worktree
        .as_ref()
        .filter(|worktree| !worktree.is_linked_worktree)
    else {
        return false;
    };
    let mut has_child = false;
    for member in &snapshot.workspaces {
        if member.workspace_id == workspace.workspace_id {
            continue;
        }
        if let Some(candidate) = member
            .worktree
            .as_ref()
            .filter(|candidate| candidate.key == worktree.key)
        {
            if !candidate.is_linked_worktree {
                return false;
            }
            has_child = true;
        }
    }
    has_child
}

pub(in crate::client::shell) fn render_parent_group_toggle(
    buffer: &mut Buffer,
    workspace_rect: Rect,
    node: &SpaceNode,
    palette: &Palette,
) -> Option<(Rect, String)> {
    let key = node.fold_key.as_ref()?;
    let toggle = Rect::new(
        workspace_rect.right().saturating_sub(1),
        workspace_rect.y,
        1,
        1,
    );
    put_text(
        buffer,
        toggle.x,
        toggle.y,
        toggle.width,
        if node.folded { "▸" } else { "▾" },
        Style::default().fg(palette.accent),
    );
    Some((toggle, key.clone()))
}

pub(in crate::client::shell) fn workspace_rows(
    workspace: &ClientShellWorkspace,
    status: crate::api::schema::AgentStatus,
    indented: bool,
    config: &SpacesSidebarConfig,
) -> Vec<Vec<crate::ui::ResolvedToken>> {
    let label = if indented && !workspace.custom_label {
        workspace
            .branch
            .as_deref()
            .and_then(|branch| branch.strip_prefix("worktree/").or(Some(branch)))
            .unwrap_or(&workspace.label)
    } else {
        &workspace.label
    };
    let token_values = workspace.tokens.iter().cloned().collect::<HashMap<_, _>>();
    crate::ui::sidebar_space_rows(
        config,
        crate::ui::SpaceTokenContext {
            workspace: label,
            branch: workspace.branch.as_deref(),
            state_text: status_text(status),
            ahead_behind: workspace.git_ahead_behind,
            tokens: &token_values,
            suppress_git_details: indented,
        },
    )
}

pub(in crate::client::shell) fn render_workspace_rows(
    buffer: &mut Buffer,
    area: Rect,
    status: crate::api::schema::AgentStatus,
    indicators: crate::config::StatusIndicatorStyle,
    entry: &WorkspaceEntry,
    rows: Vec<Vec<crate::ui::ResolvedToken>>,
    focused: bool,
    selected: bool,
    navigating: bool,
    dragged: bool,
    palette: &Palette,
) {
    for (row_index, row) in rows.iter().enumerate() {
        let y = area.y + row_index as u16;
        if y >= area.bottom() {
            break;
        }
        let mut x = area.x;
        if entry.indented {
            x = x.saturating_add(u16::try_from(entry.depth.saturating_mul(3)).unwrap_or(u16::MAX));
            let prefix = match (row_index == 0, entry.last_child) {
                (true, true) => "└─ ",
                (true, false) => "├─ ",
                (false, true) => "     ",
                (false, false) => "│    ",
            };
            x = put_segment(
                buffer,
                x,
                y,
                area.right(),
                prefix,
                Style::default().fg(palette.overlay0),
            );
        } else if row_index == 0 {
            x = x.saturating_add(1);
        } else {
            x = x.saturating_add(3);
        }
        let highlighted = focused || dragged;
        let workspace_style = Style::default()
            .fg(if highlighted {
                palette.text
            } else {
                palette.subtext0
            })
            .add_modifier(if highlighted {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        let secondary_style = Style::default().fg(if focused {
            palette.mauve
        } else {
            palette.overlay0
        });
        let spans = crate::ui::resolved_token_spans(
            row,
            (
                status_icon(status, indicators),
                Style::default().fg(status_color(status, palette)),
            ),
            Style::default().fg(status_color(status, palette)),
            workspace_style,
            secondary_style,
            Style::default().fg(palette.overlay1),
            palette,
            area.right().saturating_sub(2).saturating_sub(x) as usize,
        );
        Paragraph::new(Line::from(spans)).render(
            Rect::new(x, y, area.right().saturating_sub(2).saturating_sub(x), 1),
            buffer,
        );
    }

    let background = if selected {
        Some(selection_background(palette))
    } else if dragged {
        Some(palette.surface1)
    } else if focused {
        Some(workspace_active_background(palette, navigating))
    } else {
        None
    };
    if let Some(background) = background {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                buffer[(x, y)].set_bg(background);
            }
        }
    }
}
