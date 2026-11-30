use super::aggregate_navigation::{AgentFolds, AggregateItem};
use super::render::put_text;
use super::*;

pub(super) fn render_collapsed(
    buffer: &mut Buffer,
    area: Rect,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    folds: AgentFolds<'_>,
    hits: &mut ShellHitMap,
) {
    let rows = agent_rows(endpoints, active_endpoint_id, config, folds);
    for (index, row) in rows
        .into_iter()
        .filter(|row| row.agent.title.is_none())
        .take(area.height as usize)
        .enumerate()
    {
        let rect = Rect::new(area.x, area.y + index as u16, area.width, 1);
        if row.agent.focused {
            buffer.set_style(rect, Style::default().bg(config.palette.active_row_bg));
        }
        let initial = row.machine_label.chars().next().unwrap_or('?');
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width,
            &format!(
                "{initial}{}",
                status_icon(row.agent.status, config.status_indicators)
            ),
            Style::default()
                .fg(if row.stale {
                    config.palette.overlay0
                } else {
                    status_color(row.agent.status, &config.palette)
                })
                .add_modifier(if row.stale {
                    Modifier::DIM
                } else {
                    Modifier::empty()
                }),
        );
        hits.endpoint_agents
            .push((rect, row.endpoint_id, row.agent.pane_id));
    }
}

pub(super) fn render_expanded(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    folds: AgentFolds<'_>,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !super::agent_sidebar::render_agent_panel_header(
        buffer,
        area,
        agent_view_label,
        config,
        hits,
    ) {
        return;
    }
    let rows = agent_rows(endpoints, active_endpoint_id, config, folds);
    super::agent_sidebar::render_agent_list(
        buffer,
        area,
        &rows,
        agent_view_label.map(|_| " no matching agents"),
        config,
        agent_scroll,
        hits,
        |row| row.agent.rows.len(),
        |buffer, rect, row, hits| {
            let toggle = super::agent_sidebar::render_agent_row(buffer, rect, &row.agent, config);
            let interactive = row.agent.title.is_none();
            if row.stale {
                buffer.set_style(
                    rect,
                    Style::default()
                        .fg(config.palette.overlay0)
                        .add_modifier(Modifier::DIM),
                );
            }
            if let (Some(toggle), Some(fold)) = (toggle, &row.agent.fold) {
                hits.agent_folds
                    .push((toggle, row.endpoint_id.clone(), fold.key.clone()));
            }
            if interactive {
                hits.endpoint_agents.push((
                    rect,
                    row.endpoint_id.clone(),
                    row.agent.pane_id.clone(),
                ));
            }
        },
    );
}

impl ClientShellState {
    pub(super) fn reveal_endpoint_agent(
        &mut self,
        endpoint_id: &ClientEndpointId,
        pane_id: &str,
        body_height: u16,
    ) {
        if body_height == 0 {
            return;
        }
        let rows = agent_rows(
            &self.endpoints,
            &self.active_endpoint_id,
            &self.config,
            self.agent_folds(),
        );
        let Some(target) = rows
            .iter()
            .position(|row| &row.endpoint_id == endpoint_id && row.agent.pane_id == pane_id)
        else {
            return;
        };
        let heights = rows
            .iter()
            .map(|row| row.agent.rows.len().max(1).min(u16::MAX as usize) as u16)
            .collect::<Vec<_>>();
        let mut gaps = vec![self.config.agents.row_gap; rows.len()];
        if let Some(last) = gaps.last_mut() {
            *last = 0;
        }
        self.agent_scroll = super::scroll::list_scroll_start_to_reveal(
            &heights,
            &gaps,
            body_height,
            self.agent_scroll,
            target,
        );
    }
}

struct EndpointAgentRow {
    endpoint_id: ClientEndpointId,
    machine_label: String,
    stale: bool,
    agent: super::agent_sidebar::AgentRow,
}

fn agent_rows(
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    folds: AgentFolds<'_>,
) -> Vec<EndpointAgentRow> {
    let items = super::aggregate_navigation::aggregate_agent_items(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
        folds,
    );
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let row = match item {
            AggregateItem::Heading { endpoint, heading } => {
                out.push(EndpointAgentRow {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    machine_label: endpoint.label.to_owned(),
                    stale: endpoint.stale(),
                    agent: super::agent_sidebar::AgentRow::title(
                        heading.label,
                        heading.depth,
                        heading.fold,
                    ),
                });
                continue;
            }
            AggregateItem::Agent(row) => row,
        };
        let Some(mut agent) = super::agent_sidebar::agent_row(
            row.endpoint.snapshot,
            row.agent,
            config,
            Some(row.endpoint.label),
            row.origin,
        ) else {
            continue;
        };
        agent.focused &= row.endpoint.endpoint_id == active_endpoint_id;
        agent.depth = row.depth;
        agent.fold = row.fold;
        out.push(EndpointAgentRow {
            endpoint_id: row.endpoint.endpoint_id.clone(),
            machine_label: row.endpoint.label.to_owned(),
            stale: row.endpoint.stale(),
            agent,
        });
    }
    out
}
