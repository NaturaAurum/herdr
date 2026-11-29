//! Native port of the ai-usage plugin's panel: provider titles, account headings, aligned
//! limit bars and ticket rows. Rows draw their own spans so colors and widths stay exact.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::*;
use crate::client::inspectors::UsageDetail;

/// Bottom help line for the Usage section; these are the keys `handle_inspector_key` honors.
pub(super) const USAGE_HELP: &str = "j/k account · ⏎ fold · r refresh · q back";

/// Columns taken by the selection gutter (`▌ `).
const GUTTER: u16 = 2;
/// Indent plus the 13-column name column shared by limit and ticket rows.
const NAME: u16 = 15;
const NAME_TEXT: u16 = 13;
const BAR_MIN: u16 = 4;
const TICKET_DOTS: u32 = 5;

pub(super) enum UsageRow<'a> {
    Gap,
    Provider {
        title: &'static str,
        color: Color,
    },
    Heading {
        text: &'a str,
        selected: bool,
        collapsed: bool,
    },
    Detail {
        detail: &'a UsageDetail,
        color: Color,
    },
}

impl InspectorState {
    /// The selected account; an unset or vanished selection falls back to the first account.
    pub(super) fn selected_usage_account(&self) -> Option<&str> {
        let accounts = self.usage.value.as_deref()?;
        self.selected_account
            .as_deref()
            .filter(|id| accounts.iter().any(|account| account.id == *id))
            .or_else(|| accounts.first().map(|account| account.id.as_str()))
    }

    pub(super) fn usage_rows(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        if let Some(error) = &self.usage.error {
            rows.push(Row::new(format!("Usage: {error}"), RowKind::Error));
        }
        match self.usage.value.as_deref() {
            Some([]) => rows.push(Row::new("No accounts found", RowKind::Dim)),
            Some(accounts) => {
                let selected = self.selected_usage_account();
                for (index, account) in accounts.iter().enumerate() {
                    if index == 0 || accounts[index - 1].provider != account.provider {
                        if index > 0 {
                            rows.push(Row::new("", RowKind::Usage(UsageRow::Gap)));
                        }
                        rows.push(Row::new(
                            "",
                            RowKind::Usage(UsageRow::Provider {
                                title: account.provider,
                                color: account.color,
                            }),
                        ));
                    }
                    let collapsed = self.collapsed.contains(&account.id);
                    rows.push(Row {
                        text: Cow::Borrowed(""),
                        kind: RowKind::Usage(UsageRow::Heading {
                            text: &account.heading,
                            selected: selected == Some(account.id.as_str()),
                            collapsed,
                        }),
                        action: Some(RowAction::Account(&account.id)),
                    });
                    if !collapsed {
                        rows.extend(account.rows.iter().map(|detail| {
                            Row::new(
                                "",
                                RowKind::Usage(UsageRow::Detail {
                                    detail,
                                    color: account.color,
                                }),
                            )
                        }));
                    }
                }
            }
            None if rows.is_empty() => rows.push(Row::new("Loading…", RowKind::Dim)),
            None => {}
        }
        rows
    }

    /// Moves the selection `delta` accounts (clamped) and reveals it when it is off screen.
    pub(super) fn select_account(&mut self, delta: isize) {
        let Some(accounts) = self.usage.value.as_deref() else {
            return;
        };
        let current = self
            .selected_usage_account()
            .and_then(|id| accounts.iter().position(|account| account.id == id))
            .unwrap_or(0);
        let Some(next) = accounts
            .get(
                current
                    .saturating_add_signed(delta)
                    .min(accounts.len().saturating_sub(1)),
            )
            .map(|account| account.id.clone())
        else {
            return;
        };
        self.reveal_account = self.account_off_screen(&next);
        self.selected_account = Some(next);
    }

    fn account_off_screen(&self, id: &str) -> bool {
        let rows = self.usage_rows();
        let start = rows
            .iter()
            .position(|row| matches!(row.action, Some(RowAction::Account(own)) if own == id));
        let Some(start) = start else { return false };
        let end = rows[start + 1..]
            .iter()
            .position(|row| {
                matches!(
                    row.kind,
                    RowKind::Usage(
                        UsageRow::Gap | UsageRow::Provider { .. } | UsageRow::Heading { .. }
                    )
                )
            })
            .map_or(rows.len(), |offset| start + 1 + offset);
        let scroll = self.scroll[self.section.index()];
        let height = usize::from(self.body_height.max(1));
        // A block taller than the body only needs its heading on screen.
        let last = end.saturating_sub(1).min(start + height - 1);
        start < scroll || last >= scroll + height
    }

    pub(super) fn toggle_selected_account(&mut self) {
        if let Some(id) = self.selected_usage_account().map(str::to_owned) {
            self.toggle_account(id);
        }
    }

    pub(super) fn toggle_account(&mut self, id: String) {
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id.clone());
        }
        self.selected_account = Some(id);
    }
}

/// Draws one usage row into `area` (height 1). `base` and `muted` carry the panel background.
pub(super) fn draw(
    buffer: &mut Buffer,
    row: &UsageRow<'_>,
    area: Rect,
    base: Style,
    muted: Style,
    palette: &Palette,
) {
    let mut pen = Pen {
        buffer,
        x: area.x,
        y: area.y,
        right: area.right(),
    };
    let body = area.width.saturating_sub(GUTTER);
    match row {
        UsageRow::Gap => {}
        UsageRow::Provider { title, color } => {
            pen.put("  ", base);
            let title_style = base.fg(*color).add_modifier(Modifier::BOLD);
            pen.put("● ", title_style);
            pen.put(&fit(title, body.saturating_sub(2)), title_style);
        }
        UsageRow::Heading {
            text,
            selected,
            collapsed,
        } => {
            if *selected {
                pen.put("▌ ", base.fg(palette.accent));
            } else {
                pen.put("  ", base);
            }
            let reserve = if *collapsed { 2 } else { 0 };
            let fitted = fit(text, body.saturating_sub(reserve));
            let (head, tail) = fitted.split_once(" · ").unwrap_or((&fitted, ""));
            let head_style = if *selected {
                base.add_modifier(Modifier::BOLD)
            } else {
                base
            };
            pen.put(head, head_style);
            if !tail.is_empty() {
                pen.put(" · ", muted);
                pen.put(tail, muted);
            }
            if *collapsed {
                pen.put(" ▸", muted);
            }
        }
        UsageRow::Detail { detail, color } => {
            pen.put("  ", base);
            match detail {
                UsageDetail::Limit { name, used, reset } => limit(
                    &mut pen, body, name, *used, reset, *color, base, muted, palette,
                ),
                UsageDetail::Tickets {
                    count,
                    usable,
                    expires,
                } => tickets(
                    &mut pen, *count, *usable, expires, *color, base, muted, palette,
                ),
                UsageDetail::Note { text, warning } => {
                    pen.put("  ", base);
                    if *warning {
                        let text = text.trim_start_matches('⚠').trim_start();
                        pen.put("⚠ ", base.fg(palette.yellow));
                        pen.put(text, base.fg(palette.yellow));
                    } else {
                        pen.put(text, muted);
                    }
                }
            }
        }
    }
}

/// `  Weekly       ██████░░░░  60% left  ↻ 3d4h`. The bar fills with usage and turns
/// yellow at 70% and red at 90%. Narrow rows drop the reset, then shorten the percentage.
#[allow(clippy::too_many_arguments)]
fn limit(
    pen: &mut Pen<'_>,
    body: u16,
    name: &str,
    used: u8,
    reset: &str,
    color: Color,
    base: Style,
    muted: Style,
    palette: &Palette,
) {
    let used = u16::from(used.min(100));
    let left = 100 - used;
    let tone = match used {
        90.. => palette.red,
        70.. => palette.yellow,
        _ => color,
    };
    let reset = fit(reset, body);
    let reset_w = display_width(&reset);
    let pct_full = 11;
    let (name_w, pct_w, reset_w) = if NAME + BAR_MIN + pct_full + reset_w <= body {
        (NAME, pct_full, reset_w)
    } else if NAME + BAR_MIN + pct_full <= body {
        (NAME, pct_full, 0)
    } else {
        let pct_short = 5;
        let name_w = body.saturating_sub(BAR_MIN + pct_short).clamp(6, NAME);
        (name_w, pct_short, 0)
    };
    pen.put("  ", base);
    let label = fit(name, name_w.saturating_sub(2).min(NAME_TEXT));
    pen.put(&label, base);
    pen.pad(name_w.saturating_sub(2), display_width(&label), base);
    let bar = body.saturating_sub(name_w + pct_w + reset_w).max(BAR_MIN);
    let fill = ((u32::from(used) * u32::from(bar) + 50) / 100) as u16;
    pen.repeat("█", fill, base.fg(tone));
    pen.repeat("░", bar - fill, muted);
    pen.formatted(format_args!(" {left:>3}%"), base.fg(tone));
    if pct_w == pct_full {
        pen.put(" left ", base.fg(tone));
    }
    if reset_w > 0 {
        pen.put(&reset, muted);
    }
}

/// `  Resets       ●●   ⌛ 4d20h · 12d0h · 1 usable now`. An expiry turns yellow within
/// three days and red within one.
#[allow(clippy::too_many_arguments)]
fn tickets(
    pen: &mut Pen<'_>,
    count: u32,
    usable: Option<u32>,
    expires: &[(String, i64)],
    color: Color,
    base: Style,
    muted: Style,
    palette: &Palette,
) {
    pen.put("  Resets", base);
    pen.pad(NAME_TEXT, 6, base);
    if count > TICKET_DOTS {
        pen.formatted(format_args!("●×{count:<3}"), base.fg(color));
    } else {
        pen.repeat("●", count as u16, base.fg(color));
        pen.repeat(" ", (TICKET_DOTS - count) as u16, base);
    }
    if !expires.is_empty() {
        pen.put("⌛ ", muted);
        for (index, (until, seconds)) in expires.iter().enumerate() {
            if pen.x == pen.right {
                break;
            }
            if index > 0 {
                pen.put(" · ", muted);
            }
            let tone = match *seconds {
                ..86_400 => muted.fg(palette.red),
                86_400..259_200 => muted.fg(palette.yellow),
                _ => muted,
            };
            pen.put(until, tone);
        }
    }
    if let Some(usable) = usable.filter(|usable| *usable > 0) {
        pen.formatted(
            format_args!(" · {usable} usable now"),
            base.fg(palette.yellow),
        );
    }
}

/// Left-to-right writer that never draws past `right` and never splits a wide glyph.
struct Pen<'a> {
    buffer: &'a mut Buffer,
    x: u16,
    y: u16,
    right: u16,
}

impl Pen<'_> {
    fn put(&mut self, text: &str, style: Style) {
        let room = self.right.saturating_sub(self.x);
        if room == 0 || text.is_empty() || self.y >= self.buffer.area.bottom() {
            return;
        }
        let text = fit(text, room);
        let (x, _) =
            self.buffer
                .set_stringn(self.x, self.y, text.as_ref(), usize::from(room), style);
        self.x = x;
    }

    fn formatted(&mut self, args: std::fmt::Arguments<'_>, style: Style) {
        struct Span<'a, 'b>(&'a mut Pen<'b>, Style);
        impl std::fmt::Write for Span<'_, '_> {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                self.0.put(s, self.1);
                Ok(())
            }
        }
        let _ = std::fmt::write(&mut Span(self, style), args);
    }

    fn repeat(&mut self, glyph: &str, count: u16, style: Style) {
        let end = self.x.saturating_add(count).min(self.right);
        for x in self.x..end {
            self.buffer[(x, self.y)].set_symbol(glyph).set_style(style);
        }
        self.x = end;
    }

    /// Spaces out a column of `width` cells of which `used` are already written.
    fn pad(&mut self, width: u16, used: u16, style: Style) {
        self.repeat(" ", width.saturating_sub(used), style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> Palette {
        Palette::catppuccin()
    }

    fn drawn(row: &UsageRow<'_>, width: u16) -> (Buffer, String) {
        let palette = palette();
        let base = Style::default().fg(palette.text).bg(palette.sidebar_bg);
        let muted = base.fg(palette.overlay0);
        let area = Rect::new(0, 0, width, 1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width + 3, 1));
        draw(&mut buffer, row, area, base, muted, &palette);
        let text = (0..width + 3)
            .map(|x| buffer[(x, 0)].symbol())
            .collect::<String>();
        (buffer, text)
    }

    fn limit_row(used: u8, reset: &str) -> UsageDetail {
        UsageDetail::Limit {
            name: "Weekly".into(),
            used,
            reset: reset.into(),
        }
    }

    fn symbols(buffer: &Buffer, from: u16, to: u16) -> String {
        (from..to).map(|x| buffer[(x, 0)].symbol()).collect()
    }

    fn detail_row(detail: &UsageDetail) -> UsageRow<'_> {
        UsageRow::Detail {
            detail,
            color: Color::Magenta,
        }
    }

    #[test]
    fn limit_row_matches_the_plugin_layout_at_panel_width() {
        let detail = limit_row(40, "↻ 3d4h");
        let (buffer, text) = drawn(&detail_row(&detail), 41);
        let bar = format!("{}{}", "█".repeat(3), "░".repeat(4));
        assert_eq!(
            text.trim_end(),
            format!("    Weekly       {bar}  60% left ↻ 3d4h")
        );
        assert_eq!(
            buffer[(17, 0)].fg,
            Color::Magenta,
            "service color below 70%"
        );
        assert_eq!(buffer[(20, 0)].fg, palette().overlay0, "remainder is dim");
    }

    #[test]
    fn bar_turns_yellow_then_red_and_never_overflows() {
        let palette = palette();
        for (used, color) in [
            (70, palette.yellow),
            (89, palette.yellow),
            (90, palette.red),
        ] {
            let detail = limit_row(used, "↻ 1h");
            let (buffer, _) = drawn(&detail_row(&detail), 41);
            assert_eq!(buffer[(17, 0)].fg, color, "{used}% used");
        }
        for width in [8, 20, 25, 30, 41] {
            let detail = limit_row(100, "↻ 12d23h");
            let (buffer, _) = drawn(&detail_row(&detail), width);
            assert_eq!(
                symbols(&buffer, width, width + 3).trim(),
                "",
                "width {width}"
            );
        }
    }

    #[test]
    fn narrow_rows_drop_the_reset_before_the_bar() {
        let detail = limit_row(50, "↻ 3d4h");
        let (_, text) = drawn(&detail_row(&detail), 30);
        assert!(text.contains("50%") && !text.contains('↻'), "{text:?}");
    }

    #[test]
    fn tickets_align_with_limits_and_color_expiry() {
        let detail = UsageDetail::Tickets {
            count: 2,
            usable: Some(1),
            expires: vec![("4d20h".into(), 400_000), ("20h".into(), 70_000)],
        };
        let (buffer, text) = drawn(&detail_row(&detail), 60);
        assert!(text.starts_with("    Resets       ●●"), "{text:?}");
        assert_eq!(buffer[(17, 0)].symbol(), "●", "dots start where bars start");
        assert_eq!(buffer[(33, 0)].symbol(), "2");
        assert_eq!(buffer[(33, 0)].fg, palette().red, "under a day left");
        assert_eq!(
            buffer[(25, 0)].fg,
            palette().overlay0,
            "far expiry stays dim"
        );
    }

    #[test]
    fn heading_marks_selection_and_dims_plan_and_cli() {
        let row = UsageRow::Heading {
            text: "#1 · pro · cli",
            selected: true,
            collapsed: false,
        };
        let (buffer, text) = drawn(&row, 30);
        assert!(text.starts_with("▌ #1 · pro · cli"), "{text:?}");
        assert_eq!(buffer[(0, 0)].fg, palette().accent);
        assert_eq!(buffer[(6, 0)].fg, palette().overlay0);
    }

    #[test]
    fn wide_glyphs_are_clamped_at_the_right_edge() {
        let row = UsageRow::Provider {
            title: "测试测试测试",
            color: Color::Red,
        };
        let (buffer, _) = drawn(&row, 7);
        for x in 7..10 {
            assert_eq!(buffer[(x, 0)].symbol(), " ", "column {x}");
        }
    }
}
