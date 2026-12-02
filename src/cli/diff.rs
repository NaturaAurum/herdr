//! `herdrd diff`: a read-only, full-screen review of the checkout's changes.
//!
//! `State` is pure and synchronous. It never runs a provider itself: it queues
//! `Request`s that the event loop spawns, and ignores any result whose
//! generation is not the latest one it asked for. Rendering only reads `State`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::state::Palette;
use crate::client::inspectors::diff::{self, ChangedFile, Mode, Review};
use crate::client::inspectors::{Line, Tone};

/// Below this many columns the list and the file detail share one pane.
const NARROW: u16 = 72;
const WHEEL_STEP: isize = 3;
/// Display cells per horizontal pan step.
const PAN_STEP: isize = 8;

pub(crate) fn run() -> std::io::Result<i32> {
    let cwd = std::env::current_dir()?;
    let palette = crate::app::client_palette_from_config(&crate::config::Config::load().config);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let (tx, rx) = mpsc::channel::<Msg>();

    let guard = TerminalGuard::enter()?;
    let result = event_loop(cwd, &palette, rt.handle(), &tx, &rx);
    drop(guard);
    rt.shutdown_background();
    result.map(|()| 0)
}

fn event_loop(
    cwd: PathBuf,
    palette: &Palette,
    runtime: &tokio::runtime::Handle,
    tx: &mpsc::Sender<Msg>,
    rx: &mpsc::Receiver<Msg>,
) -> io::Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;

    let input_tx = tx.clone();
    std::thread::spawn(move || loop {
        let msg = match event::read() {
            Ok(event) => Msg::Input(event),
            Err(err) => Msg::InputFailed(err),
        };
        let failed = matches!(msg, Msg::InputFailed(_));
        if input_tx.send(msg).is_err() || failed {
            break;
        }
    });

    let mut state = State::new(cwd);
    let mut tasks = Tasks::default();
    let mut dirty = true;
    let result = loop {
        if state.quit {
            break Ok(());
        }
        let size = terminal.size()?;
        state.set_area(Rect::new(0, 0, size.width, size.height));
        pump(&mut state, runtime, tx, &mut tasks);
        if dirty {
            terminal.draw(|frame| {
                let area = frame.area();
                draw(&state, palette, frame.buffer_mut(), area);
            })?;
            dirty = false;
        }
        // Block for one message, then batch whatever else is queued into one redraw.
        let Ok(first) = rx.recv() else { break Ok(()) };
        let mut failure = None;
        for msg in std::iter::once(first).chain(rx.try_iter()) {
            dirty |= match msg {
                Msg::Input(event) => state.handle_event(event),
                Msg::InputFailed(err) => {
                    failure = Some(err);
                    break;
                }
                Msg::Review(generation, result) => {
                    state.apply_review(generation, result);
                    true
                }
                Msg::Detail(generation, result) => {
                    state.apply_detail(generation, result);
                    true
                }
            };
        }
        if let Some(err) = failure {
            break Err(err);
        }
    };
    tasks.abort();
    result
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            cursor::Show,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

enum Msg {
    Input(Event),
    InputFailed(io::Error),
    Review(u64, Result<Review, String>),
    Detail(u64, Result<Vec<Line>, String>),
}

enum Request {
    Review {
        generation: u64,
        cwd: PathBuf,
    },
    Detail {
        generation: u64,
        review: Arc<Review>,
        index: usize,
        mode: Mode,
    },
}

#[derive(Default)]
struct Tasks {
    review: Option<tokio::task::JoinHandle<()>>,
    detail: Option<tokio::task::JoinHandle<()>>,
}

impl Tasks {
    fn abort(&mut self) {
        for task in [self.review.take(), self.detail.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

fn pump(
    state: &mut State,
    runtime: &tokio::runtime::Handle,
    tx: &mpsc::Sender<Msg>,
    tasks: &mut Tasks,
) {
    for request in state.requests.drain(..) {
        let tx = tx.clone();
        match request {
            Request::Review { generation, cwd } => {
                if let Some(old) = tasks.review.take() {
                    old.abort();
                }
                tasks.review = Some(runtime.spawn(async move {
                    let result = diff::review(&cwd).await;
                    let _ = tx.send(Msg::Review(generation, result));
                }));
            }
            Request::Detail {
                generation,
                review,
                index,
                mode,
            } => {
                if let Some(old) = tasks.detail.take() {
                    old.abort();
                }
                tasks.detail = Some(runtime.spawn(async move {
                    let result = diff::detail(&review, &review.files[index], mode).await;
                    let _ = tx.send(Msg::Detail(generation, result));
                }));
            }
        }
    }
}

enum Load {
    Loading,
    Ready,
    Failed(String),
}

enum DetailView {
    Empty,
    Loading,
    Ready(Detail),
    Failed(String),
}

struct Detail {
    lines: Vec<Line>,
    /// Widest line in display cells, bounding horizontal panning.
    width: usize,
}

/// One line of the file tree. Names are display copies; the raw path stays in
/// `Review` for identity, and `file` indexes `Review::files`.
enum Entry {
    Dir {
        depth: usize,
        name: String,
    },
    File {
        depth: usize,
        name: String,
        file: usize,
        status: char,
        /// Full path for the detail header, `old → new` for a rename.
        title: String,
    },
}

impl Entry {
    fn file(&self) -> Option<usize> {
        match self {
            Entry::File { file, .. } => Some(*file),
            Entry::Dir { .. } => None,
        }
    }
}

/// The first file row at or after `row`, else the closest one before it.
fn nearest_file(entries: &[Entry], row: usize) -> Option<usize> {
    let row = row.min(entries.len());
    (row..entries.len())
        .chain((0..row).rev())
        .find(|&index| entries[index].file().is_some())
}

/// GitHub-style tree of the files whose path contains every filter term,
/// ignoring case. Directories come before files, and a directory that holds
/// only one subdirectory is joined with it (`client/inspectors/`).
fn tree(files: &[ChangedFile], filter: &str) -> Vec<Entry> {
    #[derive(Default)]
    struct Node<'a> {
        dirs: BTreeMap<&'a str, Node<'a>>,
        files: Vec<(usize, &'a str)>,
    }

    fn emit(
        node: &Node<'_>,
        depth: usize,
        files: &[ChangedFile],
        labels: &[String],
        out: &mut Vec<Entry>,
    ) {
        for (name, mut dir) in &node.dirs {
            let mut name = (*name).to_owned();
            while dir.files.is_empty() && dir.dirs.len() == 1 {
                let Some((child, only)) = dir.dirs.iter().next() else {
                    break;
                };
                name.push('/');
                name.push_str(child);
                dir = only;
            }
            out.push(Entry::Dir { depth, name });
            emit(dir, depth + 1, files, labels, out);
        }
        for &(index, name) in &node.files {
            let file = &files[index];
            let title = match &file.old_path {
                Some(old) => format!("{} → {}", clean(&old.to_string_lossy()), labels[index]),
                None => labels[index].clone(),
            };
            let status = if file.status.is_control() {
                '·'
            } else {
                file.status
            };
            out.push(Entry::File {
                depth,
                name: name.to_owned(),
                file: index,
                status,
                title,
            });
        }
    }

    let terms: Vec<String> = filter.split_whitespace().map(str::to_lowercase).collect();
    let labels: Vec<String> = files.iter().map(ChangedFile::display).collect();
    let mut root = Node::default();
    for (index, label) in labels.iter().enumerate() {
        let lower = label.to_lowercase();
        if !terms.iter().all(|term| lower.contains(term.as_str())) {
            continue;
        }
        // Git lists an untracked nested repository as `sub/`.
        let label = label.trim_end_matches('/');
        let (dir, name) = label.rsplit_once('/').unwrap_or(("", label));
        let node = dir
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(&mut root, |node, part| node.dirs.entry(part).or_default());
        node.files.push((index, name));
    }
    let mut out = Vec::new();
    emit(&root, 0, files, &labels, &mut out);
    out
}

struct State {
    cwd: PathBuf,
    mode: Mode,
    load: Load,
    refreshing: bool,
    review: Option<Arc<Review>>,
    base: String,
    branch: String,
    entries: Vec<Entry>,
    filter: String,
    /// Keys type into the filter instead of running commands.
    editing_filter: bool,
    selected: Option<usize>,
    list_scroll: usize,
    detail_scroll: usize,
    pan: usize,
    detail: DetailView,
    review_generation: u64,
    detail_generation: u64,
    requests: Vec<Request>,
    area: Rect,
    show_detail: bool,
    quit: bool,
}

impl State {
    fn new(cwd: PathBuf) -> Self {
        let mut state = Self {
            cwd,
            mode: Mode::Git,
            load: Load::Loading,
            refreshing: false,
            review: None,
            base: String::new(),
            branch: String::new(),
            entries: Vec::new(),
            filter: String::new(),
            editing_filter: false,
            selected: None,
            list_scroll: 0,
            detail_scroll: 0,
            pan: 0,
            detail: DetailView::Empty,
            review_generation: 0,
            detail_generation: 0,
            requests: Vec::new(),
            area: Rect::default(),
            show_detail: false,
            quit: false,
        };
        state.request_review();
        state
    }

    fn layout(&self) -> Layout {
        layout(self.area, self.show_detail)
    }

    fn selected_file(&self) -> Option<usize> {
        self.selected
            .and_then(|row| self.entries.get(row))
            .and_then(Entry::file)
    }

    fn selected_path(&self) -> Option<PathBuf> {
        let file = self.review.as_ref()?.files.get(self.selected_file()?)?;
        Some(file.path.clone())
    }

    /// The filter box exists only while files are listed.
    fn has_files(&self) -> bool {
        matches!(self.load, Load::Ready)
            && self
                .review
                .as_ref()
                .is_some_and(|review| !review.files.is_empty())
    }

    /// Lists the files matching the filter. Keeps `keep` selected while it is
    /// listed, else selects the file nearest row `fallback`. Returns whether it kept it.
    fn rebuild(&mut self, keep: Option<PathBuf>, fallback: usize) -> bool {
        let Some(review) = self.review.clone() else {
            return false;
        };
        self.entries = tree(&review.files, &self.filter);
        let kept = keep.and_then(|path| {
            self.entries.iter().position(|entry| {
                entry
                    .file()
                    .is_some_and(|index| review.files[index].path == path)
            })
        });
        self.selected = kept.or_else(|| nearest_file(&self.entries, fallback));
        self.ensure_visible();
        kept.is_some()
    }

    /// After a filter edit; a file that no longer matches yields to the first match.
    fn refilter(&mut self) {
        let before = self.selected_file();
        if !self.rebuild(self.selected_path(), 0) {
            self.detail_scroll = 0;
            self.pan = 0;
        }
        if self.selected_file() != before {
            self.request_detail();
        }
    }

    fn clear_filter(&mut self) {
        if !self.filter.is_empty() {
            self.filter.clear();
            self.refilter();
        }
    }

    fn list_height(&self) -> usize {
        layout(self.area, false).list.height as usize
    }

    fn detail_rows(&self) -> usize {
        layout(self.area, true).detail.height.saturating_sub(1) as usize
    }

    /// A resize only clamps the list: herdr can resize the pane on a click, and
    /// recentering on the selection would undo the user's scrolling.
    fn set_area(&mut self, area: Rect) {
        if area != self.area {
            self.area = area;
            let max = self.entries.len().saturating_sub(self.list_height());
            self.list_scroll = self.list_scroll.min(max);
        }
    }

    fn request_review(&mut self) {
        self.review_generation += 1;
        self.refreshing = true;
        self.requests
            .retain(|request| !matches!(request, Request::Review { .. }));
        self.requests.push(Request::Review {
            generation: self.review_generation,
            cwd: self.cwd.clone(),
        });
    }

    /// Loads the selected file in the current mode; any older request is superseded.
    fn request_detail(&mut self) {
        self.detail_generation += 1;
        self.requests
            .retain(|request| !matches!(request, Request::Detail { .. }));
        let (Some(review), Some(index)) = (self.review.clone(), self.selected_file()) else {
            self.detail = DetailView::Empty;
            return;
        };
        self.detail = DetailView::Loading;
        self.requests.push(Request::Detail {
            generation: self.detail_generation,
            review,
            index,
            mode: self.mode,
        });
    }

    fn apply_review(&mut self, generation: u64, result: Result<Review, String>) {
        if generation != self.review_generation {
            return;
        }
        self.refreshing = false;
        match result {
            Ok(review) => {
                let keep = self.selected_path();
                self.base = clean(&review.base_label);
                self.branch = clean(&review.branch);
                self.review = Some(Arc::new(review));
                self.load = Load::Ready;
                if !self.rebuild(keep, self.selected.unwrap_or(0)) {
                    self.detail_scroll = 0;
                    self.pan = 0;
                }
                self.request_detail();
            }
            // The previous review stays, so a later refresh can restore the selection.
            Err(message) => {
                self.load = Load::Failed(clean_multiline(&message));
                self.show_detail = false;
            }
        }
        self.editing_filter &= self.has_files();
    }

    fn apply_detail(&mut self, generation: u64, result: Result<Vec<Line>, String>) {
        if generation != self.detail_generation {
            return;
        }
        self.detail = match result {
            Ok(lines) => {
                let lines: Vec<Line> = lines.into_iter().map(sanitize_line).collect();
                let width = lines
                    .iter()
                    .map(|line| line.text.width())
                    .max()
                    .unwrap_or(0);
                DetailView::Ready(Detail { lines, width })
            }
            Err(message) => DetailView::Failed(clean_multiline(&message)),
        };
    }

    fn select(&mut self, row: usize) {
        if self.selected == Some(row) || self.entries.get(row).and_then(Entry::file).is_none() {
            return;
        }
        self.selected = Some(row);
        self.detail_scroll = 0;
        self.pan = 0;
        self.ensure_visible();
        self.request_detail();
    }

    /// Moves `delta` files up or down, skipping directory rows.
    fn move_selection(&mut self, delta: isize) {
        let Some(mut row) = self.selected else {
            return;
        };
        for _ in 0..delta.unsigned_abs() {
            let is_file = |&index: &usize| self.entries[index].file().is_some();
            let next = if delta > 0 {
                (row + 1..self.entries.len()).find(is_file)
            } else {
                (0..row).rev().find(is_file)
            };
            let Some(next) = next else {
                break;
            };
            row = next;
        }
        self.select(row);
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.detail_scroll = 0;
        self.pan = 0;
        self.request_detail();
    }

    fn toggle_mode(&mut self) {
        self.set_mode(match self.mode {
            Mode::Git => Mode::Sem,
            Mode::Sem => Mode::Git,
        });
    }

    fn scroll_detail(&mut self, delta: isize) {
        let total = match &self.detail {
            DetailView::Ready(detail) => detail.lines.len(),
            _ => 0,
        };
        let max = total.saturating_sub(self.detail_rows()) as isize;
        self.detail_scroll = (self.detail_scroll as isize)
            .saturating_add(delta)
            .clamp(0, max) as usize;
    }

    /// Horizontal scroll in display cells.
    fn pan_detail(&mut self, delta: isize) {
        let DetailView::Ready(detail) = &self.detail else {
            return;
        };
        let viewport = layout(self.area, true).detail.width.saturating_sub(1) as usize;
        let max = detail.width.saturating_sub(viewport) as isize;
        self.pan = (self.pan as isize).saturating_add(delta).clamp(0, max) as usize;
    }

    fn scroll_list(&mut self, delta: isize) {
        let max = self.entries.len().saturating_sub(self.list_height()) as isize;
        self.list_scroll = (self.list_scroll as isize)
            .saturating_add(delta)
            .clamp(0, max) as usize;
    }

    fn ensure_visible(&mut self) {
        let height = self.list_height();
        if height == 0 {
            return;
        }
        if let Some(selected) = self.selected {
            // Scrolling up also reveals the directory rows heading the file.
            let mut top = selected;
            while top > 0 && selected - top + 1 < height && self.entries[top - 1].file().is_none() {
                top -= 1;
            }
            if top < self.list_scroll {
                self.list_scroll = top;
            } else if selected >= self.list_scroll + height {
                self.list_scroll = selected + 1 - height;
            }
        }
        self.list_scroll = self
            .list_scroll
            .min(self.entries.len().saturating_sub(height));
    }

    /// Returns whether the screen needs a repaint.
    fn handle_event(&mut self, event: Event) -> bool {
        match event {
            Event::Key(key) if key.kind != event::KeyEventKind::Release => self.handle_key(key),
            Event::Mouse(mouse) => return self.handle_mouse(mouse),
            Event::Resize(..) => {}
            _ => return false,
        }
        true
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.editing_filter {
            self.edit_filter(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let in_detail = self.layout().narrow && self.show_detail;
        let page = self.detail_rows().saturating_sub(1).max(1) as isize;
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('u') if ctrl => self.scroll_detail(-(page / 2).max(1)),
            KeyCode::Char('d') if ctrl => self.scroll_detail((page / 2).max(1)),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc | KeyCode::Backspace if in_detail => self.show_detail = false,
            KeyCode::Esc if !self.filter.is_empty() => self.clear_filter(),
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('/') if self.has_files() => {
                self.editing_filter = true;
                self.show_detail = false;
            }
            KeyCode::Char('r') => self.request_review(),
            KeyCode::Char('g') => self.set_mode(Mode::Git),
            KeyCode::Char('s') => self.set_mode(Mode::Sem),
            KeyCode::Tab | KeyCode::Char('m') => self.toggle_mode(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')
                if self.layout().narrow && !in_detail && self.selected.is_some() =>
            {
                self.show_detail = true;
            }
            KeyCode::Left | KeyCode::Char('H') => self.pan_detail(-PAN_STEP),
            KeyCode::Right | KeyCode::Char('L') => self.pan_detail(PAN_STEP),
            KeyCode::Char('0') => self.pan = 0,
            KeyCode::Up | KeyCode::Char('k') if in_detail => self.scroll_detail(-1),
            KeyCode::Down | KeyCode::Char('j') if in_detail => self.scroll_detail(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Char('K') => self.scroll_detail(-1),
            KeyCode::Char('J') => self.scroll_detail(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll_detail(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_detail(page),
            KeyCode::Home if in_detail => self.scroll_detail(isize::MIN),
            KeyCode::End if in_detail => self.scroll_detail(isize::MAX),
            KeyCode::Home => self.move_selection(isize::MIN),
            KeyCode::End => self.move_selection(isize::MAX),
            _ => {}
        }
    }

    fn edit_filter(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let typed = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Esc => {
                self.editing_filter = false;
                self.clear_filter();
            }
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.refilter();
                }
            }
            KeyCode::Char(c) if typed && !c.is_control() => {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let layout = self.layout();
        let (x, y) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // Clicking the filter box starts typing; any other click stops it.
                self.editing_filter = self.has_files() && contains(layout.filter, x, y);
                if contains(layout.git, x, y) {
                    self.set_mode(Mode::Git);
                } else if contains(layout.sem, x, y) {
                    self.set_mode(Mode::Sem);
                } else if contains(layout.list, x, y) {
                    let row = self.list_scroll + (y - layout.list.y) as usize;
                    if self.entries.get(row).and_then(Entry::file).is_some() {
                        self.select(row);
                        self.show_detail = layout.narrow;
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if mouse.kind == MouseEventKind::ScrollUp {
                    -WHEEL_STEP
                } else {
                    WHEEL_STEP
                };
                if contains(layout.list, x, y) {
                    self.scroll_list(delta);
                } else if contains(layout.detail, x, y) {
                    self.scroll_detail(delta);
                }
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                if contains(layout.detail, x, y) {
                    let delta = if mouse.kind == MouseEventKind::ScrollLeft {
                        -PAN_STEP
                    } else {
                        PAN_STEP
                    };
                    self.pan_detail(delta);
                }
            }
            // Motion, drags and releases change nothing.
            _ => return false,
        }
        true
    }
}

struct Layout {
    git: Rect,
    sem: Rect,
    filter: Rect,
    list: Rect,
    detail: Rect,
    narrow: bool,
}

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

/// Rows 0-1 are the header, the last row is the footer, the rest is the body.
fn layout(area: Rect, show_detail: bool) -> Layout {
    let narrow = area.width < NARROW;
    let body_height = area.height.saturating_sub(3);
    let body = Rect::new(area.x, area.y + 2.min(area.height), area.width, body_height);
    let (git, sem) = if area.width >= 16 {
        let sem = Rect::new(area.right() - 6, area.y, 5, 1);
        (Rect::new(sem.x - 6, area.y, 5, 1), sem)
    } else {
        (Rect::default(), Rect::default())
    };
    // The file list column starts with a one-row filter box.
    let split = |column: Rect| {
        let bar = column.height.min(1);
        (
            Rect::new(column.x, column.y, column.width, bar),
            Rect::new(column.x, column.y + bar, column.width, column.height - bar),
        )
    };
    let (filter, list, detail) = if narrow {
        if show_detail {
            (Rect::default(), Rect::default(), body)
        } else {
            let (filter, list) = split(body);
            (filter, list, Rect::default())
        }
    } else {
        let list_width = (area.width / 3).clamp(24, 48);
        let (filter, list) = split(Rect::new(body.x, body.y, list_width, body.height));
        (
            filter,
            list,
            Rect::new(
                body.x + list_width + 1,
                body.y,
                area.width - list_width - 1,
                body.height,
            ),
        )
    };
    Layout {
        git,
        sem,
        filter,
        list,
        detail,
        narrow,
    }
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn clean_multiline(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// Provider lines are already stripped; this guards the public-field escape hatch.
/// Losing tones is better than painting a control sequence.
fn sanitize_line(line: Line) -> Line {
    if line.text.chars().any(char::is_control) {
        Line::plain(line.text)
    } else {
        line
    }
}

fn clip_start(text: &str, max: usize) -> Cow<'_, str> {
    if text.width() <= max {
        return Cow::Borrowed(text);
    }
    if max == 0 {
        return Cow::Borrowed("");
    }
    let mut used = 1;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let width = grapheme.width();
        if used + width > max {
            break;
        }
        used += width;
        start = index;
    }
    Cow::Owned(format!("…{}", &text[start..]))
}

/// File names keep their start: siblings often share a suffix such as `_test.go`.
fn clip_end(text: &str, max: usize) -> Cow<'_, str> {
    if text.width() <= max {
        return Cow::Borrowed(text);
    }
    if max == 0 {
        return Cow::Borrowed("");
    }
    let mut used = 1;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let width = grapheme.width();
        if used + width > max {
            break;
        }
        used += width;
        end = index + grapheme.len();
    }
    Cow::Owned(format!("{}…", &text[..end]))
}

fn tone_style(tone: Tone, base: Style, palette: &Palette) -> Style {
    match tone {
        Tone::Plain => base,
        Tone::Dim => base.fg(palette.overlay0),
        Tone::Strong => base.add_modifier(Modifier::BOLD),
        Tone::Accent => base.fg(palette.accent),
        Tone::AccentStrong => base.fg(palette.accent).add_modifier(Modifier::BOLD),
        Tone::Good => base.fg(palette.green),
        Tone::Warn => base.fg(palette.yellow),
        Tone::Bad => base.fg(palette.red),
        Tone::Branch => base.fg(palette.mauve),
    }
}

fn status_tone(status: char) -> Tone {
    match status {
        'A' => Tone::Good,
        'M' | 'T' => Tone::Warn,
        'D' | 'U' => Tone::Bad,
        'R' | 'C' => Tone::Branch,
        '?' => Tone::Accent,
        _ => Tone::Plain,
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, right: u16, text: &str, style: Style) -> u16 {
    if x >= right {
        return x;
    }
    buf.set_stringn(x, y, text, (right - x) as usize, style).0
}

fn put_status(buf: &mut Buffer, x: u16, y: u16, right: u16, status: char, style: Style) {
    let mut encoded = [0; 4];
    put(buf, x, y, right, status.encode_utf8(&mut encoded), style);
}

/// Draws `segment` after dropping `skip` leading display cells, carrying the unspent
/// remainder to the next segment. A wide grapheme cut in half leaves blank cells.
fn put_cut(
    buf: &mut Buffer,
    x: &mut u16,
    y: u16,
    right: u16,
    segment: &str,
    skip: &mut usize,
    style: Style,
) {
    let mut start = 0;
    let mut pad = 0;
    if *skip > 0 {
        for (index, grapheme) in segment.grapheme_indices(true) {
            if *skip == 0 {
                break;
            }
            let width = grapheme.width();
            start = index + grapheme.len();
            if width <= *skip {
                *skip -= width;
            } else {
                pad = width - *skip;
                *skip = 0;
            }
        }
    }
    if pad > 0 {
        *x = put(buf, *x, y, right, &" ".repeat(pad), style);
    }
    *x = put(buf, *x, y, right, &segment[start..], style);
}

fn put_runs(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    right: u16,
    line: &Line,
    pan: usize,
    base: Style,
    p: &Palette,
) {
    let (mut x, mut skip, mut start) = (x, pan, 0);
    for (end, tone) in &line.runs {
        let end = (*end).min(line.text.len());
        let Some(segment) = line.text.get(start..end) else {
            break;
        };
        put_cut(
            buf,
            &mut x,
            y,
            right,
            segment,
            &mut skip,
            tone_style(*tone, base, p),
        );
        start = end;
    }
    if let Some(rest) = line.text.get(start..) {
        put_cut(buf, &mut x, y, right, rest, &mut skip, base);
    }
}

fn put_center(buf: &mut Buffer, area: Rect, row: u16, text: &str, style: Style) {
    if row >= area.height {
        return;
    }
    let width = (text.width() as u16).min(area.width);
    let x = area.x + (area.width - width) / 2;
    put(buf, x, area.y + row, area.right(), text, style);
}

fn draw(s: &State, p: &Palette, buf: &mut Buffer, area: Rect) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let l = layout(area, s.show_detail);
    let text = Style::default().fg(p.text);
    let dim = Style::default().fg(p.overlay0);
    let bar = Style::default().fg(p.text).bg(p.panel_bg);
    let footer_y = area.bottom() - 1;
    for y in [area.y, area.y + 1, footer_y] {
        buf.set_style(Rect::new(area.x, y, area.width, 1), bar);
    }

    let limit = if l.git.width > 0 {
        l.git.x
    } else {
        area.right()
    };
    let x = put(
        buf,
        area.x + 1,
        area.y,
        limit,
        "Files changed",
        bar.add_modifier(Modifier::BOLD),
    );
    if let (Load::Ready, Some(review)) = (&s.load, &s.review) {
        let count = review.files.len();
        let label = format!("  {count} file{}", if count == 1 { "" } else { "s" });
        put(buf, x, area.y, limit, &label, bar.fg(p.overlay0));
    }
    for (rect, label, mode) in [(l.git, " Git ", Mode::Git), (l.sem, " Sem ", Mode::Sem)] {
        if rect.width == 0 {
            continue;
        }
        let style = if s.mode == mode {
            Style::default()
                .fg(p.accent_fg.unwrap_or(p.panel_bg))
                .bg(p.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.text).bg(p.surface1)
        };
        put(buf, rect.x, rect.y, rect.right(), label, style);
    }

    if s.review.is_some() {
        let branch = if s.branch.is_empty() {
            "(detached)"
        } else {
            &s.branch
        };
        let branch_style = bar.fg(p.mauve);
        let y = area.y + 1;
        let mut x = put(buf, area.x + 1, y, area.right(), &s.base, branch_style);
        x = put(buf, x, y, area.right(), " → ", bar.fg(p.overlay0));
        put(
            buf,
            x,
            y,
            area.right(),
            branch,
            branch_style.add_modifier(Modifier::BOLD),
        );
    }

    let body = Rect::new(area.x, area.y + 2, area.width, area.height - 3);
    match &s.load {
        Load::Loading => put_center(buf, body, body.height / 2, "Loading changes…", dim),
        Load::Failed(message) => {
            let hint = body.height >= 2;
            let lines = body.height.saturating_sub(hint as u16) as usize;
            for (row, line) in message.lines().take(lines).enumerate() {
                let y = body.y + row as u16;
                put(
                    buf,
                    body.x + 1,
                    y,
                    body.right(),
                    line,
                    Style::default().fg(p.red),
                );
            }
            if hint {
                let y = body.bottom() - 1;
                put(buf, body.x + 1, y, body.right(), "r retry · q quit", dim);
            }
        }
        Load::Ready if !s.has_files() => {
            put_center(buf, body, body.height / 2, "No changes", text);
            put_center(buf, body, body.height / 2 + 1, "r refresh · q quit", dim);
        }
        Load::Ready => {
            // The file tree sits on the panel color, apart from the file view.
            buf.set_style(l.filter.union(l.list), Style::default().bg(p.panel_bg));
            draw_filter(s, p, buf, l.filter);
            draw_list(s, p, buf, l.list);
            if s.entries.is_empty() && l.list.height > 0 {
                let (x, y) = (l.list.x + 2, l.list.y);
                put(buf, x, y, l.list.right(), "No matching files", dim);
            }
            if !l.narrow {
                for y in body.y..body.bottom() {
                    let x = l.list.right();
                    put(buf, x, y, x + 1, "│", Style::default().fg(p.surface_dim));
                }
            }
            draw_detail(s, p, buf, l.detail);
        }
    }

    let help = match (l.narrow, s.show_detail) {
        _ if s.editing_filter => "type to filter · ↑/↓ file · Enter done · Esc clear",
        _ if area.width < 40 => "q quit · r refresh",
        (false, _) => {
            "j/k file · / filter · PgUp/PgDn scroll · ←/→ pan · g Git · s Sem · r refresh · q quit"
        }
        (true, false) => "j/k move · / filter · Enter open · g/s mode · q quit",
        (true, true) => "↑/↓ scroll · ←/→ pan · Esc back · g/s mode · q quit",
    };
    let help_right = if s.refreshing {
        area.right().saturating_sub(13)
    } else {
        area.right()
    };
    put(
        buf,
        area.x + 1,
        footer_y,
        help_right,
        help,
        bar.fg(p.overlay1),
    );
    if s.refreshing {
        put(
            buf,
            help_right,
            footer_y,
            area.right(),
            "refreshing…",
            bar.fg(p.yellow),
        );
    }
}

/// A filter box at the head of the file list, like GitHub's file tree.
fn draw_filter(s: &State, p: &Palette, buf: &mut Buffer, rect: Rect) {
    if rect.width < 8 || rect.height == 0 {
        return;
    }
    let bg = if s.editing_filter {
        p.surface1
    } else {
        p.surface0
    };
    let style = Style::default().fg(p.text).bg(bg);
    buf.set_style(rect, style);
    let (y, right) = (rect.y, rect.right());
    let icon = if s.editing_filter {
        p.accent
    } else {
        p.overlay0
    };
    let x = put(buf, rect.x + 1, y, right, "/ ", style.fg(icon));
    if s.filter.is_empty() && !s.editing_filter {
        put(buf, x, y, right, "Filter files", style.fg(p.overlay0));
        return;
    }
    let mut limit = right.saturating_sub(1);
    if !s.filter.is_empty() {
        let total = s.review.as_ref().map_or(0, |review| review.files.len());
        let shown = s
            .entries
            .iter()
            .filter(|entry| entry.file().is_some())
            .count();
        let count = format!("{shown}/{total}");
        let count_x = right.saturating_sub(count.len() as u16 + 1);
        let tone = if shown == 0 { p.red } else { p.overlay0 };
        put(buf, count_x, y, right, &count, style.fg(tone));
        limit = count_x.saturating_sub(1);
    }
    // A long query keeps its end visible, next to the cursor.
    let cursor = u16::from(s.editing_filter);
    let room = limit.saturating_sub(x + cursor) as usize;
    let end = put(buf, x, y, limit, &clip_start(&s.filter, room), style);
    if s.editing_filter {
        put(buf, end, y, limit, "▏", style.fg(p.accent));
    }
}

fn draw_list(s: &State, p: &Palette, buf: &mut Buffer, rect: Rect) {
    if rect.width < 8 {
        return;
    }
    let visible = s
        .entries
        .iter()
        .enumerate()
        .skip(s.list_scroll)
        .take(rect.height as usize);
    for (offset, (index, entry)) in visible.enumerate() {
        let y = rect.y + offset as u16;
        let selected = s.selected == Some(index);
        let mut base = Style::default().fg(p.text).bg(p.panel_bg);
        if selected {
            base = base.bg(p.surface1);
        }
        buf.set_style(Rect::new(rect.x, y, rect.width, 1), base);
        if selected {
            put(buf, rect.x, y, rect.right(), "▎", base.fg(p.accent));
        }
        let (Entry::Dir { depth, name } | Entry::File { depth, name, .. }) = entry;
        // Deep trees still leave half the width for names.
        let x = rect.x + 2 + (depth * 2).min(rect.width as usize / 2) as u16;
        match entry {
            Entry::Dir { .. } => {
                let label = format!("{name}/");
                let label = clip_start(&label, rect.right().saturating_sub(x + 1) as usize);
                put(buf, x, y, rect.right(), &label, base.fg(p.subtext0));
            }
            Entry::File { status, .. } => {
                let status_x = rect.right() - 2;
                let mut style = base;
                if selected {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if *status == 'D' {
                    style = style.fg(p.overlay0).add_modifier(Modifier::CROSSED_OUT);
                }
                let label = clip_end(name, status_x.saturating_sub(x + 1) as usize);
                put(buf, x, y, status_x, &label, style);
                let tone = tone_style(status_tone(*status), base.add_modifier(Modifier::BOLD), p);
                put_status(buf, status_x, y, rect.right(), *status, tone);
            }
        }
    }
}

fn draw_detail(s: &State, p: &Palette, buf: &mut Buffer, rect: Rect) {
    let Some(Entry::File { status, title, .. }) = s.selected.and_then(|row| s.entries.get(row))
    else {
        return;
    };
    if rect.width < 4 || rect.height == 0 {
        return;
    }
    let text = Style::default().fg(p.text);
    let dim = Style::default().fg(p.overlay0);
    let tone = tone_style(status_tone(*status), text, p);
    put_status(buf, rect.x + 1, rect.y, rect.right(), *status, tone);
    // Row 0 is the file header; messages need at least one more row.
    let rows = rect.height.saturating_sub(1) as usize;
    let (x, right, body_y) = (rect.x + 1, rect.right(), rect.y + 1);
    let mut position = String::new();
    match &s.detail {
        _ if rows == 0 => {}
        DetailView::Empty => {}
        DetailView::Loading => {
            put(buf, x, body_y, right, "Loading diff…", dim);
        }
        DetailView::Failed(message) => {
            let style = Style::default().fg(p.red);
            for (offset, line) in message.lines().take(rows).enumerate() {
                put(buf, x, body_y + offset as u16, right, line, style);
            }
        }
        DetailView::Ready(detail) if detail.lines.is_empty() => {
            put(buf, x, body_y, right, "No textual changes", dim);
        }
        DetailView::Ready(detail) => {
            let total = detail.lines.len();
            let start = s.detail_scroll.min(total.saturating_sub(rows));
            let viewport = rect.width.saturating_sub(1) as usize;
            let pan = s.pan.min(detail.width.saturating_sub(viewport));
            for (offset, line) in detail.lines.iter().skip(start).take(rows).enumerate() {
                put_runs(buf, x, body_y + offset as u16, right, line, pan, text, p);
            }
            position = if pan > 0 {
                format!("{}/{total} +{pan}", start + 1)
            } else {
                format!("{}/{total}", start + 1)
            };
        }
    }
    let label_right = rect.right().saturating_sub(position.len() as u16 + 2);
    let label = clip_start(title, label_right.saturating_sub(rect.x + 3) as usize);
    put(
        buf,
        rect.x + 3,
        rect.y,
        label_right,
        &label,
        text.add_modifier(Modifier::BOLD),
    );
    if !position.is_empty() {
        put(buf, label_right + 1, rect.y, rect.right(), &position, dim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(width: u16, height: u16) -> State {
        let mut state = State::new(PathBuf::from("/repo"));
        state.set_area(Rect::new(0, 0, width, height));
        state
    }

    fn screen(state: &State, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        draw(state, &Palette::catppuccin(), &mut buf, area);
        buf.content().iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn layout_splits_wide_and_stacks_narrow() {
        let wide = layout(Rect::new(0, 0, 120, 30), false);
        assert!(!wide.narrow && wide.list.width > 0 && wide.detail.width > 0);
        assert_eq!(wide.list.right() + 1, wide.detail.x);
        let narrow = layout(Rect::new(0, 0, 50, 30), false);
        assert!(narrow.narrow && narrow.list.width == 50 && narrow.detail.width == 0);
        let narrow_detail = layout(Rect::new(0, 0, 50, 30), true);
        assert!(narrow_detail.list.width == 0 && narrow_detail.detail.width == 50);
    }

    #[test]
    fn clips_paths_from_the_start_and_names_from_the_end() {
        assert_eq!(clip_start("src/very/long.rs", 8), "…long.rs");
        assert!(matches!(clip_start("a.rs", 8), Cow::Borrowed(_)));
        assert_eq!(clip_end("agents_notifications.rs", 8), "agents_…");
    }

    #[test]
    fn tree_groups_directories_and_navigation_skips_them() {
        let file = |path: &str, status| ChangedFile {
            path: PathBuf::from(path),
            status,
            old_path: None,
        };
        let mut state = state(100, 20);
        state.entries = tree(
            &[
                file("README.md", 'M'),
                file("src/cli/diff.rs", 'A'),
                file("src/client/inspectors/diff.rs", 'M'),
                file("src/main.rs", 'D'),
                file("vendor/sub/", '?'),
            ],
            "",
        );
        let shape: Vec<String> = state
            .entries
            .iter()
            .map(|entry| match entry {
                Entry::Dir { depth, name } => format!("{depth} {name}/"),
                Entry::File {
                    depth, name, file, ..
                } => format!("{depth} {name} #{file}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "0 src/",
                "1 cli/",
                "2 diff.rs #1",
                "1 client/inspectors/",
                "2 diff.rs #2",
                "1 main.rs #3",
                "0 vendor/",
                "1 sub #4",
                "0 README.md #0",
            ]
        );
        state.selected = nearest_file(&state.entries, 0);
        assert_eq!(state.selected, Some(2));
        state.move_selection(1);
        assert_eq!(state.selected, Some(4));
        state.move_selection(isize::MAX);
        assert_eq!(state.selected, Some(8));
        state.move_selection(isize::MIN);
        assert_eq!(state.selected, Some(2));
        // Clicking a directory row keeps the selected file.
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: state.layout().list.y + 3,
            modifiers: KeyModifiers::NONE,
        };
        state.handle_mouse(click);
        assert_eq!(state.selected, Some(2));
    }

    #[test]
    fn pan_skips_display_cells_and_keeps_tones() {
        let p = Palette::catppuccin();
        let area = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(area);
        let line = Line::styled(&[("ab", Tone::Plain), ("日本c", Tone::Bad)], None);
        put_runs(&mut buf, 0, 0, 10, &line, 3, Style::default(), &p);
        // Skipping 3 cells cuts the first wide char in half: a blank, then 本 and c.
        assert_eq!(buf[(0, 0)].symbol(), " ");
        assert_eq!(buf[(1, 0)].symbol(), "本");
        assert_eq!(buf[(3, 0)].symbol(), "c");
        assert_eq!(buf[(0, 0)].fg, p.red);
        assert_eq!(buf[(1, 0)].fg, p.red);
    }

    #[test]
    fn resize_keeps_the_scrolled_list_position() {
        let mut state = state(100, 20);
        let files = (0..40)
            .map(|i| ChangedFile {
                path: PathBuf::from(format!("src/f{i:02}.py")),
                status: 'M',
                old_path: None,
            })
            .collect();
        let generation = state.review_generation;
        state.apply_review(generation, Ok(Review::test_new(files)));
        state.scroll_list(9);
        state.set_area(Rect::new(0, 0, 101, 20));
        assert_eq!(state.list_scroll, 9);
        state.set_area(Rect::new(0, 0, 101, 60));
        assert_eq!(
            state.list_scroll, 0,
            "a taller list clamps to its new maximum"
        );
    }
    #[test]
    fn mouse_motion_does_not_repaint() {
        let mut state = state(100, 20);
        let motion = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!state.handle_event(Event::Mouse(motion)));
        assert!(state.handle_event(Event::Key(KeyEvent::from(KeyCode::Char('x')))));
    }

    #[test]
    fn stale_review_result_is_ignored_and_refresh_supersedes() {
        let mut state = state(100, 20);
        state.request_review();
        let stale = state.review_generation - 1;
        state.apply_review(stale, Err("old".into()));
        assert!(matches!(state.load, Load::Loading));
        let latest = state.review_generation;
        state.apply_review(latest, Err("not a git repository\x1b[31m".into()));
        match &state.load {
            Load::Failed(message) => assert_eq!(message, "not a git repository[31m"),
            _ => panic!("expected failure"),
        }
        assert!(!state.refreshing);
        assert!(screen(&state, 100, 20).contains("not a git repository"));
        assert!(!screen(&state, 100, 20).contains('\x1b'));
    }

    #[test]
    fn short_heights_do_not_overwrite_the_footer() {
        let state = state(100, 3);
        assert!(!screen(&state, 100, 3).is_empty());
        let mut failed = self::state(100, 4);
        failed.load = Load::Failed("boom".into());
        let shown = screen(&failed, 100, 4);
        assert!(shown.contains("boom") && !shown.contains("r retry"));
    }

    #[test]
    fn keys_switch_mode_and_quit_without_a_review() {
        let mut state = state(100, 20);
        // No filter box is drawn before a review arrives, so `/` stays a key.
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        assert!(!state.editing_filter);
        state.handle_key(KeyEvent::from(KeyCode::Char('s')));
        assert!(state.mode == Mode::Sem);
        state.handle_key(KeyEvent::from(KeyCode::Tab));
        assert!(state.mode == Mode::Git);
        state.handle_key(KeyEvent::from(KeyCode::Char('q')));
        assert!(state.quit);
    }

    #[test]
    fn filter_lists_matching_paths_and_captures_typed_commands() {
        let file = |path: &str| ChangedFile {
            path: PathBuf::from(path),
            status: 'M',
            old_path: None,
        };
        let mut state = state(100, 20);
        let generation = state.review_generation;
        let files = [
            "README.md",
            "src/cli/diff.rs",
            "src/client/inspectors/diff.rs",
        ];
        let review = Review::test_new(files.into_iter().map(file).collect());
        state.apply_review(generation, Ok(review));
        state.move_selection(isize::MAX);
        assert_eq!(state.selected_file(), Some(0));
        let shown = |state: &State| -> Vec<usize> {
            state.entries.iter().filter_map(Entry::file).collect()
        };

        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        for c in "Diff sq".chars() {
            state.handle_key(KeyEvent::from(KeyCode::Char(c)));
        }
        assert!(shown(&state).is_empty() && state.selected.is_none());
        assert!(state.mode == Mode::Git && !state.quit);
        state.handle_key(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(shown(&state), [1, 2]);
        assert_eq!(state.selected_file(), Some(1));

        // Enter keeps the filter; then Esc clears it before it can quit.
        state.handle_key(KeyEvent::from(KeyCode::Enter));
        state.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(state.selected_file(), Some(2));
        state.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(shown(&state), [1, 2, 0]);
        assert_eq!(state.selected_file(), Some(2));
        assert!(!state.quit);
        state.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(state.quit);
    }
}
