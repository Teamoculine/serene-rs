// Serene v3 — Rust/ratatui rewrite
// Compile: cargo build --release
// Usage:   serene [files...]

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};
use serde::Deserialize;
use std::{
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawConfig {
    theme: Option<ThemeConfig>,
    keys: Option<KeysConfig>,
}

#[derive(Debug, Deserialize)]
struct ThemeConfig {
    browser_width: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct KeysConfig {
    toggle_browser: Option<String>,
}

#[derive(Debug, Clone)]
struct Config {
    browser_width: u16,
    /// Ctrl key char for toggling browser, default 'e'
    toggle_browser_char: char,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            browser_width: 20,
            toggle_browser_char: 'e',
        }
    }
}

impl Config {
    fn load() -> Self {
        let mut cfg = Config::default();
        let path = match std::env::var("HOME") {
            Ok(h) => PathBuf::from(h).join(".config/serene.toml"),
            Err(_) => return cfg,
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return cfg;
        };
        let Ok(raw) = toml::from_str::<RawConfig>(&text) else {
            return cfg;
        };
        if let Some(theme) = raw.theme {
            if let Some(w) = theme.browser_width {
                cfg.browser_width = w.max(8);
            }
        }
        if let Some(keys) = raw.keys {
            if let Some(tb) = keys.toggle_browser {
                // Accept "C-X" format
                if tb.starts_with("C-") || tb.starts_with("c-") {
                    if let Some(c) = tb.chars().nth(2) {
                        cfg.toggle_browser_char = c.to_ascii_lowercase();
                    }
                }
            }
        }
        cfg
    }
}

// ---------------------------------------------------------------------------
// File tree
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FileEntry {
    name: String,
    full_path: PathBuf,
    is_dir: bool,
    depth: usize,
    expanded: bool,
}

fn read_dir_entries(path: &Path, depth: usize, show_hidden: bool) -> Vec<FileEntry> {
    let Ok(iter) = fs::read_dir(path) else {
        return vec![];
    };
    let mut entries: Vec<FileEntry> = iter
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                return None;
            }
            let full_path = e.path().canonicalize().unwrap_or(e.path());
            let is_dir = full_path.is_dir();
            Some(FileEntry {
                name,
                full_path,
                is_dir,
                depth,
                expanded: false,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries
}

/// Flat tree: root-level entries. Children are inserted inline after their
/// parent when expanded, so depth encodes the hierarchy.
struct FileTree {
    entries: Vec<FileEntry>,
    show_hidden: bool,
}

impl FileTree {
    fn new(show_hidden: bool) -> Self {
        let mut tree = Self {
            entries: vec![],
            show_hidden,
        };
        tree.reload();
        tree
    }

    fn reload(&mut self) {
        // Preserve expanded state.
        let expanded: std::collections::HashSet<PathBuf> = self
            .entries
            .iter()
            .filter(|e| e.is_dir && e.expanded)
            .map(|e| e.full_path.clone())
            .collect();

        self.entries = read_dir_entries(Path::new("."), 0, self.show_hidden);

        // Re-expand previously expanded dirs (one level deep; deeper levels
        // will be re-expanded by rebuild_visible).
        for e in &mut self.entries {
            if expanded.contains(&e.full_path) {
                e.expanded = true;
            }
        }

        self.materialise_expanded();
    }

    /// Insert children for all expanded dirs that don't yet have them loaded.
    fn materialise_expanded(&mut self) {
        let mut i = 0;
        while i < self.entries.len() {
            let entry = self.entries[i].clone();
            if entry.is_dir && entry.expanded {
                let already_loaded = self
                    .entries
                    .get(i + 1)
                    .map(|next| {
                        next.depth == entry.depth + 1
                            && next
                                .full_path
                                .parent()
                                .map(|p| p == entry.full_path)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !already_loaded {
                    let children =
                        read_dir_entries(&entry.full_path, entry.depth + 1, self.show_hidden);
                    let insert_pos = i + 1;
                    for (j, child) in children.into_iter().enumerate() {
                        self.entries.insert(insert_pos + j, child);
                    }
                }
            }
            i += 1;
        }
    }

    /// Visible entries: skip children of collapsed dirs.
    fn visible(&self) -> Vec<&FileEntry> {
        let mut out = vec![];
        let mut skip_below: Option<usize> = None;
        for entry in &self.entries {
            if let Some(skip_depth) = skip_below {
                if entry.depth > skip_depth {
                    continue;
                } else {
                    skip_below = None;
                }
            }
            out.push(entry);
            if entry.is_dir && !entry.expanded {
                skip_below = Some(entry.depth);
            }
        }
        out
    }

    fn toggle_expand(&mut self, full_path: &Path) {
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.full_path == full_path)
        {
            e.expanded = !e.expanded;
        }
        self.materialise_expanded();
    }

    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.reload();
    }
}

// ---------------------------------------------------------------------------
// Editor tab
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Tab {
    /// Canonical path (or raw input name for new unsaved files).
    filename: PathBuf,
    lines: Vec<String>,
    cursor_x: usize,
    cursor_y: usize,
    scroll_y: usize,
    modified: bool,
}

impl Tab {
    fn open(path: &Path) -> Self {
        let filename = path.canonicalize().unwrap_or(path.to_path_buf());
        let lines = if let Ok(file) = fs::File::open(&filename) {
            io::BufReader::new(file)
                .lines()
                .map(|l| l.unwrap_or_default())
                .collect()
        } else {
            vec![]
        };
        let lines = if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        };
        Tab {
            filename,
            lines,
            cursor_x: 0,
            cursor_y: 0,
            scroll_y: 0,
            modified: false,
        }
    }

    fn new_empty(name: &str) -> Self {
        Tab {
            filename: PathBuf::from(name),
            lines: vec![String::new()],
            cursor_x: 0,
            cursor_y: 0,
            scroll_y: 0,
            modified: false,
        }
    }

    fn save(&mut self) -> Result<()> {
        let mut file = fs::File::create(&self.filename)?;
        for line in &self.lines {
            writeln!(file, "{}", line)?;
        }
        self.modified = false;
        Ok(())
    }

    fn clamp_cursor(&mut self) {
        self.cursor_y = self.cursor_y.min(self.lines.len().saturating_sub(1));
        self.cursor_x = self
            .cursor_x
            .min(self.lines[self.cursor_y].len());
    }

    fn scroll_to_cursor(&mut self, view_height: usize) {
        if self.cursor_y < self.scroll_y {
            self.scroll_y = self.cursor_y;
        } else if self.cursor_y >= self.scroll_y + view_height {
            self.scroll_y = self.cursor_y - view_height + 1;
        }
    }

    // -- editing --

    fn insert_char(&mut self, c: char) {
        let line = &mut self.lines[self.cursor_y];
        line.insert(self.cursor_x, c);
        self.cursor_x += 1;
        self.modified = true;
    }

    fn backspace(&mut self) {
        if self.cursor_x > 0 {
            self.lines[self.cursor_y].remove(self.cursor_x - 1);
            self.cursor_x -= 1;
            self.modified = true;
        } else if self.cursor_y > 0 {
            let current = self.lines.remove(self.cursor_y);
            self.cursor_y -= 1;
            self.cursor_x = self.lines[self.cursor_y].len();
            self.lines[self.cursor_y].push_str(&current);
            self.modified = true;
        }
    }

    fn newline(&mut self) {
        let rest = self.lines[self.cursor_y].split_off(self.cursor_x);
        self.cursor_y += 1;
        self.cursor_x = 0;
        self.lines.insert(self.cursor_y, rest);
        self.modified = true;
    }

    fn move_up(&mut self) {
        if self.cursor_y > 0 {
            self.cursor_y -= 1;
            self.cursor_x = self.cursor_x.min(self.lines[self.cursor_y].len());
        }
    }

    fn move_down(&mut self) {
        if self.cursor_y + 1 < self.lines.len() {
            self.cursor_y += 1;
            self.cursor_x = self.cursor_x.min(self.lines[self.cursor_y].len());
        }
    }

    fn move_left(&mut self) {
        if self.cursor_x > 0 {
            self.cursor_x -= 1;
        } else if self.cursor_y > 0 {
            self.cursor_y -= 1;
            self.cursor_x = self.lines[self.cursor_y].len();
        }
    }

    fn move_right(&mut self) {
        let line_len = self.lines[self.cursor_y].len();
        if self.cursor_x < line_len {
            self.cursor_x += 1;
        } else if self.cursor_y + 1 < self.lines.len() {
            self.cursor_y += 1;
            self.cursor_x = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Editor modes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Edit,
    Command { waiting: bool },
    Input,
    QuitConfirm,
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

struct App {
    config: Config,
    tree: FileTree,
    tabs: Vec<Tab>,
    active_tab: usize,
    focus_browser: bool,
    mode: Mode,
    input_buffer: String,
    browser_selected: usize,
    browser_scroll: usize,
    list_state: ListState,
}

impl App {
    fn new(config: Config, initial_files: &[String]) -> Self {
        let tree = FileTree::new(false);
        let mut app = App {
            config,
            tree,
            tabs: vec![],
            active_tab: 0,
            focus_browser: false,
            mode: Mode::Edit,
            input_buffer: String::new(),
            browser_selected: 0,
            browser_scroll: 0,
            list_state: ListState::default(),
        };
        for f in initial_files {
            app.open_file(Path::new(f));
        }
        app
    }

    fn open_file(&mut self, path: &Path) {
        let canonical = path.canonicalize().unwrap_or(path.to_path_buf());
        if let Some(i) = self.tabs.iter().position(|t| t.filename == canonical) {
            self.active_tab = i;
            return;
        }
        self.tabs.push(Tab::open(path));
        self.active_tab = self.tabs.len() - 1;
    }

    fn save_current(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let _ = tab.save();
        }
    }

    fn close_current(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.tabs.remove(self.active_tab);
        if self.active_tab > 0 && self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
    }

    fn any_modified(&self) -> bool {
        self.tabs.iter().any(|t| t.modified)
    }

    fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
        }
    }

    fn prev_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active_tab =
                (self.active_tab + self.tabs.len() - 1) % self.tabs.len();
        }
    }
}

// ---------------------------------------------------------------------------
// Input handling
// ---------------------------------------------------------------------------

fn handle_key(app: &mut App, key: KeyEvent, view_height: usize) -> bool {
    // Ctrl-E always toggles browser focus regardless of mode.
    if key.modifiers == KeyModifiers::CONTROL {
        let c = match key.code {
            KeyCode::Char(c) => c,
            _ => '\0',
        };
        if c == app.config.toggle_browser_char {
            app.focus_browser = !app.focus_browser;
            return false;
        }
    }

    match &app.mode.clone() {
        Mode::QuitConfirm => {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => return true,
                _ => {
                    app.mode = Mode::Edit;
                }
            }
        }

        Mode::Input => match key.code {
            KeyCode::Enter => {
                if !app.input_buffer.is_empty() {
                    let name = app.input_buffer.clone();
                    // Create empty file on disk.
                    let _ = fs::File::create(&name);
                    app.tree.reload();
                    app.open_file(Path::new(&name));
                    app.mode = Mode::Edit;
                    app.input_buffer.clear();
                }
            }
            KeyCode::Esc => {
                app.mode = Mode::Edit;
                app.input_buffer.clear();
            }
            KeyCode::Backspace => {
                app.input_buffer.pop();
            }
            KeyCode::Char(c) => {
                app.input_buffer.push(c);
            }
            _ => {}
        },

        Mode::Command { waiting } => {
            let waiting = *waiting;
            match key.code {
                KeyCode::Esc => {
                    app.mode = Mode::Edit;
                }
                KeyCode::Char('.') if !waiting => {
                    app.mode = Mode::Command { waiting: true };
                }
                KeyCode::Char(c) if waiting => {
                    match c {
                        's' => app.save_current(),
                        'q' => {
                            if app.any_modified() {
                                app.mode = Mode::QuitConfirm;
                                return false;
                            } else {
                                return true;
                            }
                        }
                        'n' => {
                            app.mode = Mode::Input;
                            app.input_buffer.clear();
                            return false;
                        }
                        'x' => app.close_current(),
                        'p' => app.next_tab(),
                        'o' => app.prev_tab(),
                        _ => {}
                    }
                    app.mode = Mode::Edit;
                }
                _ => {}
            }
        }

        Mode::Edit => {
            // ESC enters command mode.
            if key.code == KeyCode::Esc {
                app.mode = Mode::Command { waiting: false };
                return false;
            }

            if app.focus_browser {
                handle_browser_key(app, key);
            } else {
                handle_editor_key(app, key, view_height);
            }
        }
    }

    false
}

fn handle_browser_key(app: &mut App, key: KeyEvent) {
    let visible_len = app.tree.visible().len();

    match key.code {
        KeyCode::Char('h') | KeyCode::Char('H') => {
            app.tree.toggle_hidden();
            app.browser_selected = 0;
            app.browser_scroll = 0;
        }
        KeyCode::Up => {
            if app.browser_selected > 0 {
                app.browser_selected -= 1;
                if app.browser_selected < app.browser_scroll {
                    app.browser_scroll = app.browser_selected;
                }
            }
        }
        KeyCode::Down => {
            if app.browser_selected + 1 < visible_len {
                app.browser_selected += 1;
            }
        }
        KeyCode::Enter => {
            let visible = app.tree.visible();
            if let Some(entry) = visible.get(app.browser_selected) {
                let path = entry.full_path.clone();
                let is_dir = entry.is_dir;
                if is_dir {
                    app.tree.toggle_expand(&path);
                } else {
                    app.open_file(&path);
                    app.focus_browser = false;
                }
            }
        }
        _ => {}
    }
}

fn handle_editor_key(app: &mut App, key: KeyEvent, view_height: usize) {
    if app.tabs.is_empty() {
        return;
    }
    let tab = &mut app.tabs[app.active_tab];
    match key.code {
        KeyCode::Up => tab.move_up(),
        KeyCode::Down => tab.move_down(),
        KeyCode::Left => tab.move_left(),
        KeyCode::Right => tab.move_right(),
        KeyCode::Backspace => tab.backspace(),
        KeyCode::Enter => tab.newline(),
        KeyCode::Char(c) => tab.insert_char(c),
        _ => {}
    }
    tab.clamp_cursor();
    tab.scroll_to_cursor(view_height);
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn render(f: &mut Frame, app: &mut App) {
    let size = f.area();

    // Layout: tab bar (1) | body (rest) | status (1)
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0), Constraint::Length(1)])
        .split(size);

    let tab_area = root[0];
    let body_area = root[1];
    let status_area = root[2];

    let bw = app.config.browser_width;
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(bw), Constraint::Min(0)])
        .split(body_area);

    let browser_area = body[0];
    let editor_area = body[1];

    draw_tab_bar(f, app, tab_area);
    draw_browser(f, app, browser_area);
    draw_editor(f, app, editor_area);
    draw_status(f, app, status_area);
}

fn draw_tab_bar(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::raw("Serene v3 | ")];
    for (i, tab) in app.tabs.iter().enumerate() {
        let name = tab
            .filename
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| tab.filename.to_string_lossy().into_owned());
        let label = if tab.modified {
            format!("{}*", name)
        } else {
            name
        };
        if i == app.active_tab {
            spans.push(Span::styled(
                format!("[{}] ", label),
                Style::default().add_modifier(Modifier::REVERSED),
            ));
        } else {
            spans.push(Span::raw(format!("{} ", label)));
        }
    }
    let line = Line::from(spans);
    f.render_widget(Paragraph::new(line), area);
}

fn draw_browser(f: &mut Frame, app: &mut App, area: Rect) {
    let visible = app.tree.visible();
    let show_hidden = app.tree.show_hidden;

    let header = if app.focus_browser {
        if show_hidden { "---OPEN---[H]" } else { "---OPEN---" }
    } else {
        if show_hidden { "---EDIT---[H]" } else { "---EDIT---" }
    };

    let max_name = (area.width as usize).saturating_sub(3);

    let items: Vec<ListItem> = visible
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let indent = "| ".repeat(entry.depth);
            let suffix = if entry.is_dir { "/" } else { "" };
            let raw = format!("{}{}{}", indent, entry.name, suffix);
            let label = if raw.len() > max_name {
                format!("{}...", &raw[..max_name.saturating_sub(3)])
            } else {
                raw
            };
            let style = if i == app.browser_selected && app.focus_browser {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            ListItem::new(Span::styled(label, style))
        })
        .collect();

    // Scroll browser_scroll so selected is always visible.
    let inner_h = area.height.saturating_sub(2) as usize; // subtract block borders
    if app.browser_selected >= app.browser_scroll + inner_h {
        app.browser_scroll = app.browser_selected - inner_h + 1;
    }
    if app.browser_selected < app.browser_scroll {
        app.browser_scroll = app.browser_selected;
    }

    let items_scrolled: Vec<ListItem> = items
        .into_iter()
        .skip(app.browser_scroll)
        .collect();

    app.list_state.select(Some(
        app.browser_selected.saturating_sub(app.browser_scroll),
    ));

    let block_style = if app.focus_browser {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };

    let list = List::new(items_scrolled).block(
        Block::default()
            .title(header)
            .borders(Borders::RIGHT)
            .border_style(block_style),
    );

    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_editor(f: &mut Frame, app: &App, area: Rect) {
    if app.tabs.is_empty() {
        let help = Paragraph::new(vec![
            Line::from("Serene v3 — No file open"),
            Line::from("ESC .n:new  C-E:browse  ESC .q:quit"),
        ]);
        f.render_widget(help, area);
        return;
    }

    let tab = &app.tabs[app.active_tab];
    let view_height = area.height as usize;
    let line_count = tab.lines.len();
    let ln_width = line_count.to_string().len() + 1; // digits + space

    let text_width = (area.width as usize).saturating_sub(ln_width);

    let text: Vec<Line> = (tab.scroll_y..(tab.scroll_y + view_height).min(line_count))
        .map(|i| {
            let num_str = format!("{:>width$} ", i + 1, width = ln_width - 1);
            let content = &tab.lines[i];
            let display: String = content.chars().take(text_width).collect();

            let cursor_on_this_line = i == tab.cursor_y;

            if cursor_on_this_line {
                // Highlight cursor character (or end of line).
                let cx = tab.cursor_x.min(display.len());
                let before: String = display.chars().take(cx).collect();
                let cur_char: String = display
                    .chars()
                    .nth(cx)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| " ".to_string());
                let after: String = display.chars().skip(cx + 1).collect();
                Line::from(vec![
                    Span::styled(num_str, Style::default().add_modifier(Modifier::DIM)),
                    Span::raw(before),
                    Span::styled(cur_char, Style::default().add_modifier(Modifier::REVERSED)),
                    Span::raw(after),
                ])
            } else {
                Line::from(vec![
                    Span::styled(num_str, Style::default().add_modifier(Modifier::DIM)),
                    Span::raw(display),
                ])
            }
        })
        .collect();

    f.render_widget(Paragraph::new(text), area);
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let text = match &app.mode {
        Mode::Input => Line::from(format!("> New file: {}", app.input_buffer)),
        Mode::Command { waiting: true } => Line::from("> ."),
        Mode::Command { waiting: false } => {
            Line::from("> ESC:back | .q:quit | .s:save | .n:new | .x:close | .p/.o:tabs")
        }
        Mode::QuitConfirm => Line::from(
            Span::styled(
                "Unsaved changes — quit anyway? (y/N)",
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ),
        Mode::Edit => {
            if let Some(tab) = app.tabs.get(app.active_tab) {
                let name = tab.filename.to_string_lossy();
                let modified = if tab.modified { " *" } else { "" };
                Line::from(format!(
                    "{}{} [{}:{}] | ESC:cmd  C-E:browse",
                    name,
                    modified,
                    tab.cursor_y + 1,
                    tab.cursor_x + 1,
                ))
            } else {
                Line::from("ESC:cmd | C-E:browse")
            }
        }
    };
    f.render_widget(Paragraph::new(text), area);
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = Config::load();
    let mut app = App::new(config, &args);

    // Terminal setup.
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Spawn crossterm event reader in a task, feed into channel.
    let (tx, mut rx) = mpsc::channel::<Event>(64);
    tokio::spawn(async move {
        loop {
            if event::poll(Duration::from_millis(16)).unwrap_or(false) {
                if let Ok(ev) = event::read() {
                    if tx.send(ev).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    loop {
        // Draw.
        let view_height = terminal.size().map(|s| s.height as usize).unwrap_or(24);
        // Subtract tab bar + status bar.
        let editor_view_height = view_height.saturating_sub(2);

        terminal.draw(|f| render(f, &mut app))?;

        // Wait for next event (with a short timeout so redraws stay snappy).
        let event = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await;

        if let Ok(Some(Event::Key(key))) = event {
            if handle_key(&mut app, key, editor_view_height) {
                break;
            }
        }
        // Resize events are handled automatically by ratatui on next draw.
    }

    // Restore terminal.
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    Ok(())
}
