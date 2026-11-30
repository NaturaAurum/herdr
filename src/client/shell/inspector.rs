//! Native footer and right-side inspector.
//!
//! Rendering is pure: `compose` only reads facts already held in `InspectorState`. Provider
//! work runs on the client's tokio runtime, never in compose or input handling, and returns
//! through `ClientLoopEvent::Inspector`. A result whose sequence number is no longer in
//! flight is dropped, so a changed focus context cannot show another repository's data.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use unicode_width::UnicodeWidthChar;

use super::render::{display_width, put_text};
use super::*;
use crate::client::events::ClientLoopEvent;
use crate::client::inspectors::{self, Account, Line};
use usage::UsageRow;

mod github;
mod usage;

const PR_TTL: Duration = Duration::from_secs(60);
const DIFF_TTL: Duration = Duration::from_secs(15);
const USAGE_TTL: Duration = Duration::from_secs(60);
/// The provider enforces its own deadline; this one only stops a lost task from pinning a
/// feed in "loading".
const LOAD_TIMEOUT: Duration = Duration::from_secs(25);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_CHIP: u16 = 12;
const MAX_CHIP: u16 = 28;

/// Geometry policy for the footer and the right panel.
#[derive(Clone, Debug)]
pub(super) struct InspectorLayoutConfig {
    pub(super) footer: bool,
    /// Visible sections in footer, tab and keyboard order.
    pub(super) sections: Vec<InspectorSection>,
    pub(super) footer_min_rows: u16,
    pub(super) default_width: u16,
    pub(super) min_width: u16,
    pub(super) max_width: u16,
    /// The panel is hidden rather than squeezing the pane below this width.
    pub(super) min_pane_cols: u16,
}

impl Default for InspectorLayoutConfig {
    fn default() -> Self {
        Self {
            footer: false,
            sections: InspectorSection::ALL.to_vec(),
            footer_min_rows: 8,
            default_width: 60,
            min_width: 30,
            max_width: 100,
            min_pane_cols: 40,
        }
    }
}

impl InspectorLayoutConfig {
    pub(super) fn from_config(config: &crate::config::Config) -> Self {
        let ui = &config.ui;
        let mut sections = Vec::with_capacity(InspectorSection::ALL.len());
        for configured in &ui.inspector_sections {
            let section = InspectorSection::from(*configured);
            if !sections.contains(&section) {
                sections.push(section);
            }
        }
        Self {
            footer: ui.inspector_footer && !sections.is_empty(),
            sections,
            default_width: ui.inspector_width,
            ..Self::default()
        }
    }

    pub(super) fn shows(&self, section: InspectorSection) -> bool {
        self.sections.contains(&section)
    }

    fn first_section(&self) -> InspectorSection {
        self.sections
            .first()
            .copied()
            .unwrap_or(InspectorSection::Pr)
    }

    /// Next visible section after `current`; a hidden `current` resolves to the first one.
    fn step(&self, current: InspectorSection, forward: bool) -> InspectorSection {
        let Some(position) = self.sections.iter().position(|section| *section == current) else {
            return self.first_section();
        };
        let len = self.sections.len();
        self.sections[(position + if forward { 1 } else { len - 1 }) % len]
    }

    pub(super) fn footer_height(&self, rows: u16) -> u16 {
        u16::from(self.footer && rows >= self.footer_min_rows)
    }

    /// Width the panel really gets, or 0 when it cannot fit.
    pub(super) fn fit_width(&self, requested: u16, available: u16) -> u16 {
        if requested == 0 {
            return 0;
        }
        let width = requested
            .clamp(self.min_width, self.max_width)
            .min(available.saturating_sub(self.min_pane_cols));
        if width < self.min_width {
            0
        } else {
            width
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum InspectorSection {
    Pr,
    Diff,
    Usage,
}

impl InspectorSection {
    const ALL: [Self; 3] = [Self::Pr, Self::Diff, Self::Usage];

    /// Tab text, padded so a tab draws without building a string per frame.
    fn tab(self) -> &'static str {
        match self {
            Self::Pr => " GH ",
            Self::Diff => " Diff ",
            Self::Usage => " Usage ",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Pr => 0,
            Self::Diff => 1,
            Self::Usage => 2,
        }
    }
}

impl From<crate::config::InspectorSectionConfig> for InspectorSection {
    fn from(configured: crate::config::InspectorSectionConfig) -> Self {
        use crate::config::InspectorSectionConfig as Configured;
        match configured {
            Configured::Gh => Self::Pr,
            Configured::Diff => Self::Diff,
            Configured::Usage => Self::Usage,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InspectorAction {
    Section(InspectorSection),
    /// A footer chip: open Usage showing exactly this account.
    FocusAccount(String),
    ToggleAccount(String),
    OpenUrl(String),
    Refresh,
    Close,
}

#[derive(Default)]
pub(super) struct InspectorHits {
    pub(super) footer: Rect,
    pub(super) panel: Rect,
    pub(super) divider: Rect,
    pub(super) footer_actions: Vec<(Rect, InspectorAction)>,
    pub(super) panel_actions: Vec<(Rect, InspectorAction)>,
}

pub(in crate::client) enum Payload {
    Accounts(Vec<Account>),
    Lines(Vec<Line>),
}

pub(in crate::client) struct InspectorResult {
    section: InspectorSection,
    seq: u64,
    outcome: Result<Payload, String>,
}

struct Feed<T> {
    value: Option<T>,
    error: Option<String>,
    context: Option<PathBuf>,
    loaded_at: Option<Instant>,
    inflight: Option<(u64, Instant)>,
}

impl<T> Default for Feed<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
            context: None,
            loaded_at: None,
            inflight: None,
        }
    }
}

impl<T> Feed<T> {
    fn due(&self, now: Instant, context: Option<&PathBuf>, ttl: Duration) -> bool {
        self.inflight.is_none()
            && (self.context.as_ref() != context
                || self
                    .loaded_at
                    .is_none_or(|at| now.duration_since(at) >= ttl))
    }

    fn begin(&mut self, seq: u64, now: Instant, context: Option<PathBuf>) {
        if self.context != context {
            self.value = None;
            self.error = None;
        }
        self.context = context;
        self.inflight = Some((seq, now));
    }

    fn finish(&mut self, seq: u64, now: Instant, outcome: Result<T, String>) -> bool {
        if self.inflight.map(|(inflight, _)| inflight) != Some(seq) {
            return false;
        }
        self.inflight = None;
        self.loaded_at = Some(now);
        match outcome {
            Ok(value) => {
                self.value = Some(value);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    fn expire(&mut self, now: Instant) -> bool {
        match self.inflight {
            Some((_, started)) if now.duration_since(started) >= STALL_TIMEOUT => {
                self.inflight = None;
                self.loaded_at = Some(now);
                self.error = Some("timed out".into());
                true
            }
            _ => false,
        }
    }
}

enum RowKind<'a> {
    Plain,
    Dim,
    Error,
    Link,
    /// Provider-toned runs (native GitHub rows).
    Styled(&'a Line),
    Usage(UsageRow<'a>),
}

enum RowAction<'a> {
    Account(&'a str),
    Url(&'a str),
}

impl RowAction<'_> {
    fn own(&self) -> InspectorAction {
        match self {
            Self::Account(id) => InspectorAction::ToggleAccount((*id).to_owned()),
            Self::Url(url) => InspectorAction::OpenUrl((*url).to_owned()),
        }
    }
}

struct Row<'a> {
    text: Cow<'a, str>,
    kind: RowKind<'a>,
    action: Option<RowAction<'a>>,
}

impl<'a> Row<'a> {
    fn new(text: impl Into<Cow<'a, str>>, kind: RowKind<'a>) -> Self {
        Self {
            text: text.into(),
            kind,
            action: None,
        }
    }

    fn line(line: &'a Line, indent: &str) -> Self {
        let text: Cow<'a, str> = if indent.is_empty() {
            Cow::Borrowed(line.text.as_str())
        } else {
            Cow::Owned(format!("{indent}{}", line.text))
        };
        match line.url.as_deref() {
            _ if !line.runs.is_empty() => Self {
                text,
                kind: RowKind::Styled(line),
                action: line.url.as_deref().map(RowAction::Url),
            },
            Some(url) => Self {
                text,
                kind: RowKind::Link,
                action: Some(RowAction::Url(url)),
            },
            None => Self::new(text, RowKind::Plain),
        }
    }
}

pub(super) struct InspectorState {
    pub(super) layout: InspectorLayoutConfig,
    pub(super) open: bool,
    pub(super) open_manual: bool,
    pub(super) width: u16,
    pub(super) width_manual: bool,
    /// Keyboard focus. Keys go to the panel until Esc or the prefix key.
    pub(super) focused: bool,
    /// The last composed layout had room for the panel.
    visible: bool,
    pressed: bool,
    /// Previewed width while the divider is dragged. The layout only changes on release.
    pub(super) dragging: Option<u16>,
    section: InspectorSection,
    pr: Feed<Vec<Line>>,
    diff: Feed<Vec<Line>>,
    usage: Feed<Vec<Account>>,
    selected_account: Option<String>,
    collapsed: HashSet<String>,
    reveal_account: bool,
    scroll: [usize; 3],
    cursor: [usize; 3],
    max_scroll: usize,
    body_height: u16,
    next_seq: u64,
    events: Option<tokio::sync::mpsc::Sender<ClientLoopEvent>>,
}

impl InspectorState {
    pub(super) fn new(
        layout: InspectorLayoutConfig,
        open: Option<bool>,
        width: Option<u16>,
    ) -> Self {
        let section = layout.first_section();
        let default_width = layout.default_width;
        Self {
            layout,
            open: open.unwrap_or(false),
            open_manual: open.is_some(),
            width: width.unwrap_or(default_width),
            width_manual: width.is_some(),
            focused: false,
            visible: false,
            pressed: false,
            dragging: None,
            section,
            pr: Feed::default(),
            diff: Feed::default(),
            usage: Feed::default(),
            selected_account: None,
            collapsed: HashSet::new(),
            reveal_account: false,
            scroll: [0; 3],
            cursor: [0; 3],
            max_scroll: 0,
            body_height: 0,
            next_seq: 0,
            events: None,
        }
    }

    /// Adopts reloaded settings. A remembered (dragged) width keeps priority over the config.
    pub(super) fn apply_layout(&mut self, layout: InspectorLayoutConfig) {
        if !self.width_manual {
            self.width = layout.default_width;
        }
        self.layout = layout;
        if !self.layout.shows(self.section) {
            self.section = self.layout.first_section();
        }
        if !self.layout.footer {
            self.focused = false;
        }
    }

    /// Width requested from layout; 0 while closed.
    pub(super) fn requested_width(&self) -> u16 {
        if self.layout.footer && self.open {
            self.width
        } else {
            0
        }
    }

    fn section_disabled(&self, section: InspectorSection) -> bool {
        section == InspectorSection::Diff && self.diff.value.is_none() && self.diff.error.is_some()
    }

    fn force_refresh(&mut self) {
        match self.section {
            InspectorSection::Pr => self.pr.loaded_at = None,
            InspectorSection::Diff => self.diff.loaded_at = None,
            InspectorSection::Usage => self.usage.loaded_at = None,
        }
    }

    /// Starts every due provider load and expires lost ones. Returns whether the view changed.
    fn drive(&mut self, now: Instant, context: Option<&Result<PathBuf, String>>) -> bool {
        if !self.layout.footer {
            return false;
        }
        let mut changed = self.usage.expire(now);
        changed |= self.pr.expire(now);
        changed |= self.diff.expire(now);
        let Some(events) = self.events.clone() else {
            return changed;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return changed;
        };
        if self.layout.shows(InspectorSection::Usage) && self.usage.due(now, None, USAGE_TTL) {
            let seq = self.take_seq();
            self.usage.begin(seq, now, None);
            runtime.spawn(load(InspectorSection::Usage, seq, None, events.clone()));
            changed = true;
        }
        if !self.open {
            return changed;
        }
        if let Some(Ok(path)) = context {
            let (section, ttl) = match self.section {
                InspectorSection::Pr => (InspectorSection::Pr, PR_TTL),
                InspectorSection::Diff => (InspectorSection::Diff, DIFF_TTL),
                InspectorSection::Usage => return changed,
            };
            let due = match section {
                InspectorSection::Pr => self.pr.due(now, Some(path), ttl),
                _ => self.diff.due(now, Some(path), ttl),
            };
            if due {
                let seq = self.take_seq();
                match section {
                    InspectorSection::Pr => self.pr.begin(seq, now, Some(path.clone())),
                    _ => self.diff.begin(seq, now, Some(path.clone())),
                }
                runtime.spawn(load(section, seq, Some(path.clone()), events));
                changed = true;
            }
        }
        changed
    }

    fn take_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn receive(&mut self, result: InspectorResult, now: Instant) -> bool {
        let InspectorResult {
            section,
            seq,
            outcome,
        } = result;
        match (section, outcome) {
            (InspectorSection::Pr, Ok(Payload::Lines(lines))) => {
                self.pr.finish(seq, now, Ok(lines))
            }
            (InspectorSection::Pr, Err(error)) => self.pr.finish(seq, now, Err(error)),
            (InspectorSection::Diff, Ok(Payload::Lines(lines))) => {
                self.diff.finish(seq, now, Ok(lines))
            }
            (InspectorSection::Diff, Err(error)) => self.diff.finish(seq, now, Err(error)),
            (InspectorSection::Usage, Ok(Payload::Accounts(accounts))) => {
                self.usage.finish(seq, now, Ok(accounts))
            }
            (InspectorSection::Usage, Err(error)) => self.usage.finish(seq, now, Err(error)),
            _ => false,
        }
    }

    fn rows<'a>(&'a self, context: &'a Result<PathBuf, String>) -> Vec<Row<'a>> {
        match self.section {
            InspectorSection::Pr => line_rows(
                &self.pr,
                context,
                "GitHub",
                "No pull request for this branch",
            ),
            InspectorSection::Diff => line_rows(&self.diff, context, "Diff", "No changes"),
            InspectorSection::Usage => self.usage_rows(),
        }
    }

    fn status_line(&self, context: &Result<PathBuf, String>) -> String {
        let (subject, loading) = match self.section {
            // A loaded GitHub feed already leads with its own `repo · branch` row.
            InspectorSection::Pr if self.pr.value.is_some() => {
                (String::new(), self.pr.inflight.is_some())
            }
            InspectorSection::Pr => (context_name(context), self.pr.inflight.is_some()),
            InspectorSection::Diff => (context_name(context), self.diff.inflight.is_some()),
            InspectorSection::Usage => (
                self.usage
                    .value
                    .as_ref()
                    .map(|accounts| format!("{} accounts", accounts.len()))
                    .unwrap_or_default(),
                self.usage.inflight.is_some(),
            ),
        };
        match (loading, subject.is_empty()) {
            (true, true) => "Refreshing…".into(),
            (true, false) => format!("{subject} · loading"),
            (false, _) => subject,
        }
    }

    fn open_account(&mut self, id: String) {
        self.section = InspectorSection::Usage;
        self.collapsed.remove(&id);
        self.selected_account = Some(id);
        self.reveal_account = true;
    }

    fn scroll_by(&mut self, delta: isize) {
        let index = self.section.index();
        self.scroll[index] = self.scroll[index]
            .saturating_add_signed(delta)
            .min(self.max_scroll);
    }

    /// GitHub rows: j/k land on the next actionable row. With none left in that direction the
    /// panel scrolls instead, so unlinked content stays reachable.
    fn step_link(&mut self, context: &Result<PathBuf, String>, forward: bool) {
        let index = self.section.index();
        let cursor = self.cursor[index];
        let target = {
            let rows = self.rows(context);
            if forward {
                (cursor + 1..rows.len()).find(|&i| rows[i].action.is_some())
            } else {
                rows[..cursor.min(rows.len())]
                    .iter()
                    .rposition(|row| row.action.is_some())
            }
        };
        match target {
            Some(target) => self.move_cursor(target as isize - cursor as isize, target + 1),
            None => self.scroll_by(if forward { 1 } else { -1 }),
        }
    }

    fn move_cursor(&mut self, delta: isize, len: usize) {
        if len == 0 {
            return;
        }
        let index = self.section.index();
        let next = self.cursor[index].saturating_add_signed(delta).min(len - 1);
        self.cursor[index] = next;
        let height = usize::from(self.body_height.max(1));
        if next < self.scroll[index] {
            self.scroll[index] = next;
        } else if next >= self.scroll[index] + height {
            self.scroll[index] = next + 1 - height;
        }
    }

    pub(super) fn render(
        &mut self,
        buffer: &mut Buffer,
        layout: &ClientShellLayout,
        config: &ClientShellConfig,
        context: &Result<PathBuf, String>,
        hits: &mut InspectorHits,
    ) {
        *hits = InspectorHits::default();
        let palette = &config.palette;
        self.visible = !layout.inspector.is_empty();
        if !self.visible {
            self.dragging = None;
            self.focused = false;
        }
        if !layout.footer.is_empty() {
            hits.footer = layout.footer;
            self.render_footer(buffer, layout.footer, palette, hits);
        }
        if self.visible {
            hits.panel = layout.inspector;
            self.render_panel(buffer, layout.inspector, palette, context, hits);
        }
        if !config.mouse_capture {
            *hits = InspectorHits::default();
        }
    }

    fn render_footer(
        &self,
        buffer: &mut Buffer,
        area: Rect,
        palette: &Palette,
        hits: &mut InspectorHits,
    ) {
        let base = Style::default().fg(palette.overlay0).bg(palette.sidebar_bg);
        buffer.set_style(area, base);
        let y = area.y;
        let mut x = area.x.saturating_add(1);
        for index in 0..self.layout.sections.len() {
            let section = self.layout.sections[index];
            let label = section.tab();
            let width = display_width(label);
            if x.saturating_add(width) > area.right() {
                break;
            }
            let style = if self.open && self.section == section {
                active_style(palette)
            } else if self.section_disabled(section) {
                base
            } else {
                base.fg(palette.subtext0)
            };
            put_text(buffer, x, y, width, label, style);
            hits.footer_actions
                .push((Rect::new(x, y, width, 1), InspectorAction::Section(section)));
            x = x.saturating_add(width).saturating_add(1);
        }

        let end = area.right().saturating_sub(1);
        let available = end.saturating_sub(x);
        if !self.layout.shows(InspectorSection::Usage) {
            return;
        }
        let accounts = self.usage.value.as_deref().unwrap_or(&[]);
        if accounts.is_empty() {
            let note = if self.usage.error.is_some() {
                "usage unavailable"
            } else if self.usage.value.is_some() {
                "no accounts"
            } else {
                "usage…"
            };
            let width = display_width(note).min(available);
            put_text(buffer, end.saturating_sub(width), y, width, note, base);
            return;
        }

        let chips = chip_widths(accounts, available);
        let hidden = accounts.len() - chips.len();
        let overflow = (hidden > 0).then(|| format!(" +{hidden} "));
        let overflow_width = overflow
            .as_deref()
            .map(display_width)
            .unwrap_or(0)
            .min(available);
        let mut total = chips.iter().sum::<u16>() + (chips.len() as u16).saturating_sub(1);
        if hidden > 0 {
            total += overflow_width + u16::from(!chips.is_empty());
        }
        let mut x = end.saturating_sub(total).max(x);
        for (account, width) in accounts.iter().zip(&chips) {
            let selected = self.open
                && self.section == InspectorSection::Usage
                && self.selected_account.as_deref() == Some(&account.id);
            let style = if selected {
                active_style(palette)
            } else {
                base.fg(palette.subtext0)
            };
            let rect = Rect::new(x, y, *width, 1);
            put_text(buffer, x, y, 1, "●", base.fg(account.color));
            let label_width = width.saturating_sub(2);
            let label = compact_account_label(
                &account.summary,
                account.provider,
                &account.status,
                label_width,
            );
            put_text(buffer, x + 2, y, label_width, &label, style);
            hits.footer_actions
                .push((rect, InspectorAction::FocusAccount(account.id.clone())));
            x = x.saturating_add(width + 1);
        }
        if let Some(overflow) = overflow {
            let style = base.fg(palette.subtext0).add_modifier(Modifier::BOLD);
            put_text(
                buffer,
                x,
                y,
                overflow_clip(overflow_width, end, x),
                &overflow,
                style,
            );
            hits.footer_actions.push((
                Rect::new(x, y, overflow_width, 1),
                InspectorAction::Section(InspectorSection::Usage),
            ));
        }
    }

    fn render_panel(
        &mut self,
        buffer: &mut Buffer,
        area: Rect,
        palette: &Palette,
        context: &Result<PathBuf, String>,
        hits: &mut InspectorHits,
    ) {
        let base = Style::default().fg(palette.text).bg(palette.sidebar_bg);
        let muted = base.fg(palette.overlay0);
        buffer.set_style(area, base);
        for y in area.y..area.bottom() {
            buffer[(area.x, y)]
                .set_symbol("│")
                .set_style(base.fg(palette.surface_dim));
        }
        hits.divider = Rect::new(area.x, area.y, 1, area.height);
        let content_x = area.x.saturating_add(2);
        let content_right = area.right().saturating_sub(1);
        if content_x >= content_right || area.height < 3 {
            return;
        }

        let mut x = content_x;
        for index in 0..self.layout.sections.len() {
            let section = self.layout.sections[index];
            let label = section.tab();
            let width = display_width(label);
            if x.saturating_add(width) > content_right {
                break;
            }
            let style = if self.section == section {
                active_style(palette)
            } else if self.section_disabled(section) {
                muted
            } else {
                base.fg(palette.subtext0)
            };
            put_text(buffer, x, area.y, width, label, style);
            hits.panel_actions.push((
                Rect::new(x, area.y, width, 1),
                InspectorAction::Section(section),
            ));
            x = x.saturating_add(width);
        }
        let mut right = content_right;
        for (label, action) in [
            (" × ", InspectorAction::Close),
            (" ↻ ", InspectorAction::Refresh),
        ] {
            let width = display_width(label);
            if right.saturating_sub(width) < x {
                break;
            }
            right -= width;
            put_text(buffer, right, area.y, width, label, muted);
            hits.panel_actions
                .push((Rect::new(right, area.y, width, 1), action));
        }

        let width = content_right - content_x;
        if self.section != InspectorSection::Usage {
            let status = self.status_line(context);
            put_text(
                buffer,
                content_x,
                area.y + 1,
                width,
                &if self.section == InspectorSection::Pr {
                    github::fit(&status, width)
                } else {
                    fit(&status, width)
                },
                muted,
            );
        }
        let help = match self.section {
            InspectorSection::Usage if self.usage.inflight.is_some() => Some("Refreshing…"),
            InspectorSection::Usage => Some(usage::USAGE_HELP),
            InspectorSection::Pr => Some(github::GH_HELP),
            InspectorSection::Diff => Some("j/k move · r refresh · x close"),
        }
        .filter(|_| area.height >= 6);
        let help_height = u16::from(help.is_some());
        if let Some(help) = help {
            put_text(
                buffer,
                content_x,
                area.bottom() - 1,
                width,
                &fit(help, width),
                muted,
            );
        }
        let body = Rect::new(
            content_x,
            area.y + 2,
            width,
            area.height.saturating_sub(2 + help_height),
        );
        let index = self.section.index();
        let height = usize::from(body.height);
        let rows = self.rows(context);
        let max_scroll = rows.len().saturating_sub(height);
        let mut scroll = self.scroll[index].min(max_scroll);
        let mut reveal_done = false;
        if self.reveal_account {
            let selected = self.selected_account.as_deref();
            if let Some(position) = rows.iter().position(
                |row| matches!(row.action, Some(RowAction::Account(id)) if Some(id) == selected),
            ) {
                scroll = position.min(max_scroll);
                reveal_done = true;
            }
        }
        let mut cursor = self.cursor[index].min(rows.len().saturating_sub(1));
        // A fresh GitHub view opens on its first actionable row, not the context header.
        let mut snapped = false;
        if self.section == InspectorSection::Pr
            && cursor == 0
            && rows.first().is_some_and(|row| row.action.is_none())
        {
            if let Some(first) = rows.iter().position(|row| row.action.is_some()) {
                cursor = first;
                snapped = true;
            }
        }
        for (offset, row) in rows.iter().skip(scroll).take(height).enumerate() {
            let y = body.y + offset as u16;
            if let RowKind::Usage(usage_row) = &row.kind {
                usage::draw(
                    buffer,
                    usage_row,
                    Rect::new(body.x, y, body.width, 1),
                    base,
                    muted,
                    palette,
                );
                if let Some(action) = &row.action {
                    hits.panel_actions
                        .push((Rect::new(body.x, y, body.width, 1), action.own()));
                }
                continue;
            }
            let mut style = match row.kind {
                RowKind::Plain | RowKind::Styled(_) => base,
                RowKind::Dim => muted,
                RowKind::Error => base.fg(palette.red),
                RowKind::Link => Style::default()
                    .fg(palette.accent)
                    .bg(palette.sidebar_bg)
                    .add_modifier(Modifier::UNDERLINED),
                RowKind::Usage(_) => base,
            };
            let selected = self.focused && scroll + offset == cursor;
            if selected {
                style = style.bg(super::sidebar::selection_background(palette));
                for cell_x in body.x..body.right() {
                    buffer[(cell_x, y)].set_symbol(" ").set_style(style);
                }
            }
            let area = Rect::new(body.x, y, body.width, 1);
            if let RowKind::Styled(line) = row.kind {
                if selected && row.action.is_some() {
                    let marker = active_style(palette).remove_modifier(Modifier::UNDERLINED);
                    put_text(buffer, body.x - 1, y, 1, "▌", marker);
                }
                github::draw(buffer, line, area, style, palette);
            } else if self.section == InspectorSection::Pr {
                put_text(
                    buffer,
                    body.x,
                    y,
                    body.width,
                    &github::fit(&row.text, body.width),
                    style,
                );
            } else {
                put_text(
                    buffer,
                    body.x,
                    y,
                    body.width,
                    &fit(&row.text, body.width),
                    style,
                );
            }
            if let Some(action) = &row.action {
                hits.panel_actions
                    .push((Rect::new(body.x, y, body.width, 1), action.own()));
            }
        }
        if max_scroll > 0 && body.height > 0 {
            let thumb = scroll * usize::from(body.height - 1) / max_scroll;
            buffer[(area.right() - 1, body.y + thumb as u16)]
                .set_symbol("┃")
                .set_style(muted);
        }
        drop(rows);
        if snapped {
            self.cursor[index] = cursor;
        }
        self.scroll[index] = scroll;
        self.max_scroll = max_scroll;
        self.body_height = body.height;
        if reveal_done {
            self.reveal_account = false;
        }
    }
}

fn overflow_clip(width: u16, end: u16, x: u16) -> u16 {
    width.min(end.saturating_sub(x).saturating_add(1))
}

fn active_style(palette: &Palette) -> Style {
    Style::default()
        .fg(palette.accent)
        .bg(palette.sidebar_bg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
}

fn compact_account_label<'a>(
    summary: &'a str,
    provider: &str,
    status: &str,
    width: u16,
) -> Cow<'a, str> {
    if display_width(summary) <= width {
        return fit(summary, width);
    }
    let short = summary
        .strip_prefix(provider)
        .unwrap_or(summary)
        .trim_start();
    if display_width(short) <= width {
        return fit(short, width);
    }
    let name = short.strip_suffix(status).unwrap_or(short).trim_end();
    let name_width = width.saturating_sub(display_width(status) + 1);
    if name_width < 2 {
        return fit(short, width);
    }
    Cow::Owned(format!("{} {status}", fit(name, name_width)))
}

fn context_name(context: &Result<PathBuf, String>) -> String {
    match context {
        Ok(path) => path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
        Err(_) => String::new(),
    }
}

fn line_rows<'a>(
    feed: &'a Feed<Vec<Line>>,
    context: &'a Result<PathBuf, String>,
    what: &str,
    empty: &'static str,
) -> Vec<Row<'a>> {
    if let Err(reason) = context {
        return vec![Row::new(
            format!("{what} unavailable: {reason}"),
            RowKind::Dim,
        )];
    }
    if feed.context.as_ref() != context.as_ref().ok() {
        return vec![Row::new("Loading…", RowKind::Dim)];
    }
    let mut rows = Vec::new();
    if let Some(error) = &feed.error {
        rows.push(Row::new(format!("{what}: {error}"), RowKind::Error));
    }
    match feed.value.as_deref() {
        Some([]) => rows.push(Row::new(empty, RowKind::Dim)),
        Some(lines) => rows.extend(lines.iter().map(|line| Row::line(line, ""))),
        None if rows.is_empty() => rows.push(Row::new("Loading…", RowKind::Dim)),
        None => {}
    }
    rows
}

/// Widths for the footer chips that fit in `available`, in account order. Fewer chips than
/// accounts means the rest sit behind the trailing `+N` chip.
fn chip_widths(accounts: &[Account], available: u16) -> Vec<u16> {
    let count = accounts.len();
    if count == 0 {
        return Vec::new();
    }
    let capacity = (usize::from(available) + 1) / usize::from(MIN_CHIP + 1);
    if count > capacity {
        // Reserve the overflow label, its padding, and one gap.
        let reserve = count.ilog10() as u16 + 5;
        let visible = available.saturating_sub(reserve).saturating_add(1) / (MIN_CHIP + 1);
        return vec![MIN_CHIP; usize::from(visible)];
    }
    let mut widths: Vec<_> = accounts
        .iter()
        .map(|account| {
            display_width(&account.summary)
                .saturating_add(2)
                .clamp(MIN_CHIP, MAX_CHIP)
        })
        .collect();
    let separators = count - 1;
    if widths.iter().map(|&w| usize::from(w)).sum::<usize>() + separators > usize::from(available) {
        widths.fill(((usize::from(available) - separators) / count) as u16);
    }
    widths
}

/// Truncates to `width` cells with an ellipsis. Provider text is untrusted, so control
/// characters never reach the terminal.
fn fit(text: &str, width: u16) -> Cow<'_, str> {
    if display_width(text) <= width && !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut used = 0u16;
    let overflows = display_width(text) > width;
    for ch in text.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        let cell = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if used + cell + u16::from(overflows) > width {
            break;
        }
        out.push(ch);
        used += cell;
    }
    if overflows && width > 0 {
        out.push('…');
    }
    Cow::Owned(out)
}

async fn load(
    section: InspectorSection,
    seq: u64,
    context: Option<PathBuf>,
    events: tokio::sync::mpsc::Sender<ClientLoopEvent>,
) {
    let work = async {
        match (section, context) {
            (InspectorSection::Usage, _) => {
                match tokio::task::spawn_blocking(inspectors::usage::accounts).await {
                    Ok(accounts) => accounts.map(Payload::Accounts),
                    Err(_) => Err("usage reader stopped".to_owned()),
                }
            }
            (InspectorSection::Pr, Some(cwd)) => inspectors::github(&cwd).await.map(Payload::Lines),
            (InspectorSection::Diff, Some(cwd)) => inspectors::diff(&cwd).await.map(Payload::Lines),
            _ => Err("no local checkout".to_owned()),
        }
    };
    let outcome = tokio::time::timeout(LOAD_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err("timed out".to_owned()));
    let _ = events
        .send(ClientLoopEvent::Inspector(InspectorResult {
            section,
            seq,
            outcome,
        }))
        .await;
}

impl ClientShellState {
    pub(in crate::client) fn set_inspector_events(
        &mut self,
        events: tokio::sync::mpsc::Sender<ClientLoopEvent>,
    ) {
        self.inspector.events = Some(events);
    }

    /// Only a focused local pane has a checkout the client can inspect.
    fn inspector_context(&self) -> Result<PathBuf, String> {
        if !self.active_endpoint_id.is_local() {
            return Err("not available on remote machines".into());
        }
        let snapshot = self
            .snapshot
            .as_deref()
            .ok_or_else(|| String::from("waiting for the workspace"))?;
        let cwd = snapshot
            .focused_pane_id
            .as_ref()
            .and_then(|id| snapshot.panes.iter().find(|pane| &pane.pane_id == id))
            .and_then(|pane| pane.foreground_cwd.as_deref().or(pane.cwd.as_deref()))
            .filter(|cwd| !cwd.is_empty())
            .ok_or_else(|| String::from("focused pane has no working directory"))?;
        let path = PathBuf::from(cwd);
        if path.is_absolute() {
            Ok(path)
        } else {
            Err("focused pane has no local path".into())
        }
    }

    fn drive_inspector(&mut self, now: Instant) -> bool {
        let context = (self.inspector.open
            && matches!(
                self.inspector.section,
                InspectorSection::Pr | InspectorSection::Diff
            ))
        .then(|| self.inspector_context());
        self.inspector.drive(now, context.as_ref())
    }

    pub(in crate::client) fn tick_inspector(&mut self, now: Instant) -> bool {
        self.drive_inspector(now)
    }

    pub(in crate::client) fn receive_inspector_result(&mut self, result: InspectorResult) -> bool {
        self.inspector.receive(result, Instant::now())
    }

    pub(super) fn inspector_render_context(&self) -> Result<PathBuf, String> {
        if self.inspector.open {
            self.inspector_context()
        } else {
            Err(String::new())
        }
    }

    fn set_inspector_open(&mut self, open: bool, outcome: &mut ClientShellInput) {
        if self.inspector.open == open {
            return;
        }
        self.inspector.open = open;
        self.inspector.open_manual = true;
        if !open {
            self.inspector.focused = false;
        }
        self.retain_pane_surface_for_resize();
        outcome.resize = true;
        self.persist_chrome_preferences(outcome);
    }

    fn toggle_inspector_section(
        &mut self,
        section: InspectorSection,
        outcome: &mut ClientShellInput,
    ) {
        if !self.inspector.layout.shows(section) {
            return;
        }
        if self.inspector.open && self.inspector.section == section {
            self.set_inspector_open(false, outcome);
        } else {
            self.inspector.section = section;
            self.set_inspector_open(true, outcome);
        }
    }

    /// Prefix + `i`: open the panel with keyboard focus, or focus it when already open.
    pub(super) fn focus_inspector_from_keyboard(&mut self, outcome: &mut ClientShellInput) {
        if !self.inspector.layout.footer {
            return;
        }
        if self.inspector.open && self.inspector.focused {
            self.set_inspector_open(false, outcome);
        } else {
            self.set_inspector_open(true, outcome);
            self.inspector.focused = true;
        }
        self.drive_inspector(Instant::now());
        outcome.repaint = true;
    }

    fn apply_inspector_action(&mut self, action: InspectorAction, outcome: &mut ClientShellInput) {
        match action {
            InspectorAction::Section(section) => self.toggle_inspector_section(section, outcome),
            InspectorAction::FocusAccount(id) => {
                self.inspector.open_account(id);
                self.set_inspector_open(true, outcome);
            }
            InspectorAction::ToggleAccount(id) => {
                self.inspector.toggle_account(id);
            }
            InspectorAction::OpenUrl(url) => {
                if url.starts_with("https://") {
                    outcome.actions.push(ClientShellAction::OpenSafeWebUrl(url));
                }
            }
            InspectorAction::Refresh => self.inspector.force_refresh(),
            InspectorAction::Close => self.set_inspector_open(false, outcome),
        }
        self.drive_inspector(Instant::now());
        outcome.repaint = true;
    }

    fn inspector_width_from_column(&self, column: u16) -> Option<u16> {
        let (cols, _) = self.last_composed_size?;
        let layout = &self.inspector.layout;
        Some(
            cols.saturating_sub(column)
                .clamp(layout.min_width, layout.max_width),
        )
    }

    fn commit_inspector_width(&mut self, column: u16, outcome: &mut ClientShellInput) {
        let Some(width) = self.inspector_width_from_column(column) else {
            return;
        };
        if self.inspector.width != width {
            self.inspector.width = width;
            self.inspector.width_manual = true;
            self.retain_pane_surface_for_resize();
            outcome.resize = true;
        }
        outcome.repaint = true;
    }

    /// Consumes mouse input over the footer and panel. Everything else passes through, and
    /// an open overlay or popup keeps precedence because those paths run first.
    pub(super) fn handle_inspector_mouse(
        &mut self,
        mouse: MouseEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !self.inspector.layout.footer || self.overlay.is_some() {
            self.inspector.pressed = false;
            self.inspector.dragging = None;
            return false;
        }
        let point = (mouse.column, mouse.row);
        let hits = &self.hits.inspector;
        let on_panel = super::contains(hits.panel, point);
        let on_chrome = on_panel || super::contains(hits.footer, point);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A lost release must not keep swallowing later drags.
                self.inspector.pressed = false;
                self.inspector.dragging = None;
                if super::contains(hits.divider, point) {
                    self.inspector.pressed = true;
                    self.inspector.dragging = self.inspector_width_from_column(mouse.column);
                    outcome.repaint = true;
                    return true;
                }
                let action = hits
                    .footer_actions
                    .iter()
                    .chain(&hits.panel_actions)
                    .find(|(rect, _)| super::contains(*rect, point))
                    .map(|(_, action)| action.clone());
                if on_chrome {
                    self.inspector.pressed = true;
                    self.inspector.focused = on_panel && self.inspector.visible;
                    outcome.repaint = true;
                    if let Some(action) = action {
                        self.apply_inspector_action(action, outcome);
                        self.inspector.focused = self.inspector.open;
                    }
                    return true;
                }
                if self.inspector.focused {
                    self.inspector.focused = false;
                    outcome.repaint = true;
                }
                false
            }
            MouseEventKind::Drag(MouseButton::Left) if self.inspector.pressed => {
                if self.inspector.dragging.is_some() {
                    self.inspector.dragging = self.inspector_width_from_column(mouse.column);
                    outcome.repaint = true;
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.inspector.pressed => {
                self.inspector.pressed = false;
                if std::mem::take(&mut self.inspector.dragging).is_some() {
                    self.commit_inspector_width(mouse.column, outcome);
                    self.persist_chrome_preferences(outcome);
                }
                true
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if on_panel => {
                let lines = isize::try_from(self.config.mouse_scroll_lines).unwrap_or(3);
                self.inspector
                    .scroll_by(if mouse.kind == MouseEventKind::ScrollUp {
                        -lines
                    } else {
                        lines
                    });
                outcome.repaint = true;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                false
            }
            _ => on_chrome,
        }
    }

    /// Keys while the panel has focus. The caller has already let the prefix key through.
    pub(super) fn handle_inspector_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) {
        use crossterm::event::KeyModifiers;
        outcome.repaint = true;
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return;
        }
        let context = self.inspector_context();
        let rows = self.inspector.rows(&context).len();
        let page = self.inspector.body_height.max(1) as isize;
        let section = self.inspector.section;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.inspector.focused = false,
            KeyCode::Char('x') => self.set_inspector_open(false, outcome),
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.inspector.section = self.inspector.layout.step(section, true);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.inspector.section = self.inspector.layout.step(section, true);
            }
            KeyCode::BackTab | KeyCode::Tab | KeyCode::Left | KeyCode::Char('h') => {
                self.inspector.section = self.inspector.layout.step(section, false);
            }
            KeyCode::Char(shortcut @ ('g' | 'd' | 'u')) => {
                let target = match shortcut {
                    'g' => InspectorSection::Pr,
                    'd' => InspectorSection::Diff,
                    _ => InspectorSection::Usage,
                };
                if self.inspector.layout.shows(target) {
                    self.inspector.section = target;
                }
            }
            KeyCode::Down | KeyCode::Char('j') if section == InspectorSection::Usage => {
                self.inspector.select_account(1)
            }
            KeyCode::Up | KeyCode::Char('k') if section == InspectorSection::Usage => {
                self.inspector.select_account(-1)
            }
            KeyCode::Home if section == InspectorSection::Usage => {
                self.inspector.select_account(isize::MIN / 2)
            }
            KeyCode::End if section == InspectorSection::Usage => {
                self.inspector.select_account(isize::MAX / 2)
            }
            KeyCode::PageDown if section == InspectorSection::Usage => {
                self.inspector.scroll_by(page)
            }
            KeyCode::PageUp if section == InspectorSection::Usage => {
                self.inspector.scroll_by(-page)
            }
            KeyCode::Enter | KeyCode::Char(' ') if section == InspectorSection::Usage => {
                self.inspector.toggle_selected_account()
            }
            KeyCode::Down | KeyCode::Char('j') if section == InspectorSection::Pr => {
                self.inspector.step_link(&context, true)
            }
            KeyCode::Up | KeyCode::Char('k') if section == InspectorSection::Pr => {
                self.inspector.step_link(&context, false)
            }
            KeyCode::Down | KeyCode::Char('j') => self.inspector.move_cursor(1, rows),
            KeyCode::Up | KeyCode::Char('k') => self.inspector.move_cursor(-1, rows),
            KeyCode::PageDown => self.inspector.move_cursor(page, rows),
            KeyCode::PageUp => self.inspector.move_cursor(-page, rows),
            KeyCode::Home => self.inspector.move_cursor(isize::MIN / 2, rows),
            KeyCode::End => self.inspector.move_cursor(isize::MAX / 2, rows),
            KeyCode::Char('r') => {
                self.inspector.force_refresh();
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let action = self
                    .inspector
                    .rows(&context)
                    .get(self.inspector.cursor[section.index()])
                    .and_then(|row| row.action.as_ref().map(RowAction::own));
                if let Some(action) = action {
                    self.apply_inspector_action(action, outcome);
                }
            }
            _ => {}
        }
        self.drive_inspector(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn chrome_state() -> ClientShellState {
        ClientShellState::new(ClientShellConfig::from_config(&Config::default()))
    }

    fn account(id: &str, summary: &str) -> Account {
        Account {
            id: id.into(),
            summary: summary.into(),
            status: summary.split_whitespace().last().unwrap_or("").into(),
            provider: "Claude",
            color: ratatui::style::Color::Magenta,
            heading: format!("#{id} · pro · cli"),
            rows: vec![inspectors::UsageDetail::Limit {
                name: "Weekly".into(),
                used: 40,
                reset: "↻ 3d4h".into(),
            }],
        }
    }

    fn load_accounts(state: &mut ClientShellState, accounts: Vec<Account>) {
        let now = Instant::now();
        state.inspector.usage.inflight = Some((7, now));
        assert!(state.receive_inspector_result(InspectorResult {
            section: InspectorSection::Usage,
            seq: 7,
            outcome: Ok(Payload::Accounts(accounts)),
        }));
    }

    fn click(state: &mut ClientShellState, rect: Rect) -> ClientShellInput {
        let mut outcome = ClientShellInput::default();
        let consumed = state.handle_inspector_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers: crossterm::event::KeyModifiers::empty(),
            },
            &mut outcome,
        );
        assert!(consumed, "click on {rect:?} must be consumed");
        outcome
    }

    fn paint(state: &mut ClientShellState, cols: u16, rows: u16) -> ClientShellLayout {
        let layout = state.layout(cols, rows);
        let mut buffer = Buffer::empty(Rect::new(0, 0, cols, rows));
        let context = state.inspector_render_context();
        state.inspector.render(
            &mut buffer,
            &layout,
            &state.config,
            &context,
            &mut state.hits.inspector,
        );
        layout
    }

    #[test]
    fn layout_reserves_footer_and_panel_without_overlap() {
        let mut state = chrome_state();
        let closed = state.layout(120, 30);
        assert_eq!(closed.footer, Rect::new(0, 29, 120, 1));
        assert!(closed.inspector.is_empty());
        assert!(closed.pane_surface.bottom() <= closed.footer.y);

        state.inspector.open = true;
        let open = state.layout(120, 30);
        assert_eq!(open.inspector.width, 60.min(120 - open.sidebar.width - 40));
        assert_eq!(open.inspector.right(), 120);
        assert_eq!(open.pane_surface.right(), open.inspector.x);
        assert_eq!(
            open.pane_surface.width + open.inspector.width + open.sidebar.width,
            120
        );
        assert_eq!(open.footer.y, open.inspector.bottom());
    }

    #[test]
    fn layout_hides_panel_when_pane_would_be_squeezed_and_skips_mobile_and_short_terminals() {
        let mut state = chrome_state();
        state.inspector.open = true;
        let narrow = state.layout(80, 30);
        assert!(narrow.inspector.is_empty(), "panel needs room for the pane");
        assert_eq!(narrow.footer.height, 1);
        let mobile = state.layout(40, 30);
        assert!(mobile.inspector.is_empty() && mobile.footer.is_empty());
        let short = state.layout(120, 6);
        assert!(short.footer.is_empty());
    }

    #[test]
    fn footer_chips_show_six_accounts_and_click_focuses_the_exact_account() {
        let mut state = chrome_state();
        load_accounts(
            &mut state,
            (1..=6)
                .map(|n| account(&format!("a{n}"), &format!("Claude #{n} {}%", n * 10)))
                .collect(),
        );
        paint(&mut state, 140, 30);
        let chips = state
            .hits
            .inspector
            .footer_actions
            .iter()
            .filter(|(_, action)| matches!(action, InspectorAction::FocusAccount(_)))
            .count();
        assert_eq!(chips, 6);

        let (rect, _) = state
            .hits
            .inspector
            .footer_actions
            .iter()
            .find(|(_, action)| *action == InspectorAction::FocusAccount("a4".into()))
            .cloned()
            .expect("chip for a4");
        let outcome = click(&mut state, rect);
        assert!(outcome.resize, "opening the panel resizes the pane");
        assert!(
            state.inspector.focused,
            "j/k must navigate accounts, not type into the shell"
        );
        assert!(state.inspector.open);
        assert_eq!(state.inspector.section, InspectorSection::Usage);
        assert_eq!(state.inspector.selected_account.as_deref(), Some("a4"));
        assert!(
            state.inspector.collapsed.is_empty(),
            "chip opens an expanded account"
        );
    }

    #[test]
    fn overflowing_chips_stay_reachable_through_the_usage_chip() {
        let mut state = chrome_state();
        load_accounts(
            &mut state,
            (1..=6)
                .map(|n| account(&format!("a{n}"), &format!("Codex #{n} 50%")))
                .collect(),
        );
        paint(&mut state, 70, 30);
        let actions = &state.hits.inspector.footer_actions;
        let shown = actions
            .iter()
            .filter(|(_, action)| matches!(action, InspectorAction::FocusAccount(_)))
            .count();
        assert!(shown > 0 && shown < 6, "shown {shown}");
        let overflow = actions
            .iter()
            .filter(|(_, action)| *action == InspectorAction::Section(InspectorSection::Usage))
            .count();
        assert_eq!(
            overflow, 2,
            "the Usage label and the +N chip both open Usage"
        );
    }

    #[test]
    fn usage_rows_group_providers_expand_by_default_and_follow_selection() {
        let mut state = chrome_state();
        state.inspector.section = InspectorSection::Usage;
        let mut codex = account("b1", "Codex #1 80% left");
        codex.provider = "Codex";
        load_accounts(
            &mut state,
            vec![
                account("a1", "Claude #1 60% left"),
                account("a2", "Claude #2 50% left"),
                codex,
            ],
        );
        let shape = |state: &ClientShellState| {
            state
                .inspector
                .rows(&Err(String::new()))
                .iter()
                .map(|row| match &row.kind {
                    RowKind::Usage(UsageRow::Gap) => 'g',
                    RowKind::Usage(UsageRow::Provider { .. }) => 'p',
                    RowKind::Usage(UsageRow::Heading { .. }) => 'h',
                    RowKind::Usage(UsageRow::Detail { .. }) => 'd',
                    _ => '?',
                })
                .collect::<String>()
        };
        assert_eq!(shape(&state), "phdhdgphd");
        assert_eq!(state.inspector.selected_usage_account(), Some("a1"));

        state.inspector.select_account(1);
        state.inspector.select_account(1);
        state.inspector.select_account(1);
        assert_eq!(state.inspector.selected_usage_account(), Some("b1"));
        state.inspector.select_account(isize::MIN / 2);
        assert_eq!(state.inspector.selected_usage_account(), Some("a1"));

        state.inspector.toggle_selected_account();
        assert_eq!(shape(&state), "phhdgphd", "a1 folds, others stay open");
        state.inspector.toggle_account("a1".into());
        assert_eq!(shape(&state), "phdhdgphd");
    }

    #[test]
    fn stale_results_are_dropped_and_lost_loads_time_out() {
        let mut state = chrome_state();
        let now = Instant::now();
        state.inspector.pr.inflight = Some((2, now));
        let stale = InspectorResult {
            section: InspectorSection::Pr,
            seq: 1,
            outcome: Ok(Payload::Lines(vec![Line::plain("old repository")])),
        };
        assert!(!state.receive_inspector_result(stale));
        assert!(state.inspector.pr.value.is_none());
        assert!(state.inspector.pr.expire(now + STALL_TIMEOUT));
        assert_eq!(state.inspector.pr.error.as_deref(), Some("timed out"));
        assert!(state.inspector.pr.inflight.is_none());
    }

    #[test]
    fn feed_reloads_after_its_ttl_or_a_context_change_and_never_double_starts() {
        let mut feed = Feed::<Vec<Line>>::default();
        let now = Instant::now();
        let repo = PathBuf::from("/repo");
        assert!(feed.due(now, Some(&repo), PR_TTL));
        feed.begin(1, now, Some(repo.clone()));
        assert!(!feed.due(now, Some(&repo), PR_TTL), "single flight");
        assert!(feed.finish(1, now, Ok(vec![Line::plain("pr")])));
        assert!(!feed.due(now + Duration::from_secs(59), Some(&repo), PR_TTL));
        assert!(feed.due(now + PR_TTL, Some(&repo), PR_TTL));
        let other = PathBuf::from("/other");
        assert!(feed.due(now, Some(&other), PR_TTL));
        let different_context = Ok(other.clone());
        let rows = line_rows(&feed, &different_context, "PR", "No PR");
        assert!(rows
            .iter()
            .all(|row| row.action.is_none() && row.text != "pr"));
        feed.begin(2, now, Some(other));
        assert!(
            feed.value.is_none(),
            "another checkout never shows old data"
        );
    }

    #[test]
    fn provider_text_cannot_inject_control_sequences() {
        assert_eq!(fit("a\u{1b}[31mb", 20), "a [31mb");
        assert_eq!(fit("abcdef", 4), "abc…");
    }

    #[test]
    fn compact_footer_keeps_account_and_quota_before_provider_name() {
        let label = "Google Antigravity Work Profile 9%";
        assert_eq!(
            compact_account_label(label, "Google Antigravity", "9%", 16),
            "Work Profile 9%"
        );
        assert_eq!(
            compact_account_label(label, "Google Antigravity", "9%", 10),
            "Work P… 9%"
        );
        assert_eq!(
            compact_account_label("Claude 팀 9% stale", "Claude", "9% stale", 11),
            "팀 9% stale"
        );
    }

    #[test]
    fn remote_endpoint_has_no_local_context() {
        let mut state = chrome_state();
        assert!(state.inspector_context().is_err());
        state.active_endpoint_id =
            ClientEndpointId::Ssh(crate::client::endpoint::ProfileId::generate());
        assert_eq!(
            state.inspector_context().unwrap_err(),
            "not available on remote machines"
        );
    }

    #[test]
    fn only_https_links_leave_the_panel() {
        let mut state = chrome_state();
        let mut outcome = ClientShellInput::default();
        state.apply_inspector_action(
            InspectorAction::OpenUrl("javascript:alert(1)".into()),
            &mut outcome,
        );
        assert!(outcome.actions.is_empty());
        state.apply_inspector_action(
            InspectorAction::OpenUrl("https://github.com/o/r/pull/1".into()),
            &mut outcome,
        );
        assert!(matches!(
            outcome.actions.as_slice(),
            [ClientShellAction::OpenSafeWebUrl(url)] if url == "https://github.com/o/r/pull/1"
        ));
    }

    fn configured(sections: &[crate::config::InspectorSectionConfig]) -> ClientShellState {
        let mut config = Config::default();
        config.ui.inspector_sections = sections.to_vec();
        ClientShellState::new(ClientShellConfig::from_config(&config))
    }

    #[test]
    fn default_production_config_enables_the_inspector_with_every_section() {
        let state = chrome_state();
        assert!(state.config.inspector.footer);
        assert_eq!(state.inspector.width, 60);
        assert_eq!(state.config.inspector.sections, InspectorSection::ALL);
    }

    #[test]
    fn configured_sections_drive_footer_tabs_keyboard_cycle_and_fetch_gating() {
        use crate::config::InspectorSectionConfig::{Gh, Usage};
        let mut state = configured(&[Usage, Gh, Usage]);
        assert_eq!(
            state.config.inspector.sections,
            [InspectorSection::Usage, InspectorSection::Pr],
            "duplicates collapse, order is kept"
        );
        assert_eq!(state.inspector.section, InspectorSection::Usage);
        assert!(!state.inspector.layout.shows(InspectorSection::Diff));

        state.inspector.open = true;
        paint(&mut state, 120, 30);
        let footer_sections = state
            .hits
            .inspector
            .footer_actions
            .iter()
            .filter_map(|(_, action)| match action {
                InspectorAction::Section(section) => Some(*section),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            footer_sections,
            [InspectorSection::Usage, InspectorSection::Pr]
        );
        let panel_sections = state
            .hits
            .inspector
            .panel_actions
            .iter()
            .filter_map(|(_, action)| match action {
                InspectorAction::Section(section) => Some(*section),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(panel_sections, footer_sections);

        let layout = &state.inspector.layout;
        assert_eq!(
            layout.step(InspectorSection::Usage, true),
            InspectorSection::Pr
        );
        assert_eq!(
            layout.step(InspectorSection::Pr, true),
            InspectorSection::Usage
        );
        assert_eq!(
            layout.step(InspectorSection::Diff, true),
            InspectorSection::Usage
        );

        let mut outcome = ClientShellInput::default();
        state.toggle_inspector_section(InspectorSection::Diff, &mut outcome);
        assert_eq!(state.inspector.section, InspectorSection::Usage);
        assert!(!outcome.resize, "a hidden section cannot be opened");
    }

    #[test]
    fn empty_section_list_turns_the_footer_off_and_usage_fetch_follows_visibility() {
        use crate::config::InspectorSectionConfig::Gh;
        assert!(!configured(&[]).config.inspector.footer);
        let state = configured(&[Gh]);
        assert!(state.config.inspector.footer);
        assert!(!state.inspector.layout.shows(InspectorSection::Usage));
    }

    #[test]
    fn reload_applies_settings_but_a_dragged_width_keeps_priority() {
        use crate::config::InspectorSectionConfig::Diff;
        let mut state = chrome_state();
        let mut config = Config::default();
        config.ui.inspector_width = 60;
        config.ui.inspector_sections = vec![Diff];
        state.config.apply_live_config(&config, &[], &[]);
        state.inspector.apply_layout(state.config.inspector.clone());
        assert_eq!(state.inspector.width, 60);
        assert_eq!(state.inspector.section, InspectorSection::Diff);

        state.inspector.width = 52;
        state.inspector.width_manual = true;
        config.ui.inspector_width = 70;
        state.config.apply_live_config(&config, &[], &[]);
        state.inspector.apply_layout(state.config.inspector.clone());
        assert_eq!(state.inspector.width, 52);

        config.ui.inspector_footer = false;
        state.config.apply_live_config(&config, &[], &[]);
        assert!(!state.config.inspector.footer);
        assert!(state.layout(120, 30).footer.is_empty());
    }
}

#[cfg(test)]
mod github_render_tests {
    use super::*;
    use crate::client::inspectors::Tone;

    fn pr_state() -> InspectorState {
        let mut state = InspectorState::new(InspectorLayoutConfig::default(), Some(true), None);
        state.section = InspectorSection::Pr;
        state.pr.context = Some(PathBuf::from("/repo"));
        let url = Some("https://github.com/o/r/pull/2".to_string());
        state.pr.value = Some(vec![
            Line::styled(&[("repo · ", Tone::Dim), ("feat", Tone::Branch)], None),
            Line::plain(""),
            Line::styled(
                &[
                    ("#2", Tone::AccentStrong),
                    ("  ", Tone::Plain),
                    ("● Open", Tone::Good),
                ],
                url.clone(),
            ),
            Line::styled(&[("Add a very long pull request title", Tone::Strong)], url),
            Line::styled(
                &[
                    ("CI ", Tone::Strong),
                    ("✗ 1 failing", Tone::Bad),
                    (" 1/3", Tone::Dim),
                ],
                None,
            ),
        ]);
        state
    }

    fn paint_panel(state: &mut InspectorState, cols: u16) -> (Buffer, InspectorHits, Palette) {
        let palette = Palette::catppuccin();
        let mut buffer = Buffer::empty(Rect::new(0, 0, cols, 10));
        let mut hits = InspectorHits::default();
        let context = Ok(PathBuf::from("/repo"));
        state.render_panel(
            &mut buffer,
            Rect::new(0, 0, cols, 10),
            &palette,
            &context,
            &mut hits,
        );
        (buffer, hits, palette)
    }

    #[test]
    fn github_rows_color_status_apart_from_title_and_mark_the_selected_link() {
        let mut state = pr_state();
        let (buffer, hits, palette) = paint_panel(&mut state, 44);
        // Body starts at (2, 2); row 2 is the PR number and state.
        let number = &buffer[(2, 4)];
        assert_eq!((number.symbol(), number.fg), ("#", palette.accent));
        assert!(number.modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(6, 4)].fg, palette.green, "open state is green");
        assert!(
            buffer[(2, 5)].modifier.contains(Modifier::BOLD),
            "title is bold"
        );
        assert_ne!(
            buffer[(2, 5)].fg,
            palette.accent,
            "title is not link-colored"
        );
        assert_eq!(buffer[(5, 6)].fg, palette.red, "failing CI is red");
        assert_eq!(buffer[(17, 6)].fg, palette.overlay0, "counts are dim");
        assert!(hits.panel_actions.iter().any(|(rect, action)| rect.y == 4
            && *action == InspectorAction::OpenUrl("https://github.com/o/r/pull/2".into())));

        state.focused = true;
        state.cursor[InspectorSection::Pr.index()] = 2;
        let (buffer, _, palette) = paint_panel(&mut state, 44);
        assert_eq!(
            buffer[(1, 4)].symbol(),
            "▌",
            "selected link gets the gutter marker"
        );
        assert_eq!(
            buffer[(6, 4)].bg,
            super::sidebar::selection_background(&palette),
            "selection keeps the semantic foreground"
        );
        assert_eq!(buffer[(6, 4)].fg, palette.green);
    }

    #[test]
    fn github_rows_clip_to_a_narrow_panel_without_losing_the_status_color() {
        let mut state = pr_state();
        let (buffer, _, palette) = paint_panel(&mut state, 22);
        // Content is 19 columns wide: the long title ends in an ellipsis inside the panel.
        assert_eq!(buffer[(20, 5)].symbol(), "…");
        assert_eq!(buffer[(6, 4)].fg, palette.green);
        assert_eq!(buffer[(5, 6)].fg, palette.red);
    }

    fn row_text(buffer: &Buffer, y: u16, cols: u16) -> String {
        (0..cols).map(|x| buffer[(x, y)].symbol()).collect()
    }

    #[test]
    fn github_panel_has_key_help_and_no_duplicate_repo_status() {
        let mut state = pr_state();
        let (buffer, _, _) = paint_panel(&mut state, 60);
        assert!(
            !row_text(&buffer, 1, 60).contains("repo"),
            "status row is not a second header"
        );
        assert!(row_text(&buffer, 2, 60).contains("repo · feat"));
        assert!(row_text(&buffer, 9, 60).contains("j/k move · Enter open · r refresh · x close"));
        state.pr.inflight = Some((1, Instant::now()));
        let (buffer, _, _) = paint_panel(&mut state, 60);
        assert!(row_text(&buffer, 1, 60).contains("Refreshing…"));
    }

    #[test]
    fn github_rows_keep_korean_and_combining_text_whole_in_a_narrow_panel() {
        let mut state = pr_state();
        state.pr.value = Some(vec![Line::styled(
            &[
                ("한글", Tone::Strong),
                ("e\u{301}x", Tone::Plain),
                ("😀한국어", Tone::Dim),
            ],
            None,
        )]);
        let (buffer, _, palette) = paint_panel(&mut state, 12);
        // Content spans x 2..=10 (9 cells); 8 cells of text fit, then the ellipsis.
        assert_eq!(buffer[(2, 2)].symbol(), "한");
        assert!(buffer[(2, 2)].modifier.contains(Modifier::BOLD));
        assert_eq!(
            buffer[(6, 2)].symbol(),
            "e\u{301}",
            "mark stays on its base"
        );
        assert_eq!(buffer[(6, 2)].fg, palette.text);
        assert_eq!(buffer[(8, 2)].symbol(), "😀");
        assert_eq!(buffer[(8, 2)].fg, palette.overlay0);
        assert_eq!(buffer[(10, 2)].symbol(), "…");
        assert!((0..12).all(|x| buffer[(x, 2)].symbol() != "\u{301}"));
    }

    #[test]
    fn github_selection_opens_on_a_link_and_jk_skip_unlinked_rows() {
        let mut state = pr_state();
        state.focused = true;
        let (buffer, _, _) = paint_panel(&mut state, 44);
        assert_eq!(
            buffer[(1, 4)].symbol(),
            "▌",
            "opens on the PR link, not the header"
        );
        let ctx = Ok(PathBuf::from("/repo"));
        let pr = InspectorSection::Pr.index();
        assert_eq!(state.cursor[pr], 2);
        state.step_link(&ctx, true);
        assert_eq!(state.cursor[pr], 3, "title shares the PR link");
        state.step_link(&ctx, true);
        assert_eq!(state.cursor[pr], 3, "no further link: stays and scrolls");
        state.step_link(&ctx, false);
        state.step_link(&ctx, false);
        assert_eq!(state.cursor[pr], 2);
    }
}
