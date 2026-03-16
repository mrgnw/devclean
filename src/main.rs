use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use bytesize::ByteSize;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{prelude::*, widgets::*};

const TARGET_DIRS: &[&str] = &["node_modules", ".venv", "target", ".git", "docker"];
const MIN_SIZE_MB: u64 = 50;

#[derive(Clone)]
struct DirInfo {
    path: PathBuf,
    rel_path: String,
    size: u64,
    dtype: String,
}

enum ScanMsg {
    Scanning(String),
    Found(DirInfo),
    Done,
}

struct App {
    dirs: Vec<DirInfo>,
    selected: Vec<bool>,
    table_state: TableState,
    results: Vec<(String, bool)>,
    total_freed: u64,
    phase: Phase,
    scan_rx: Option<mpsc::Receiver<ScanMsg>>,
    scan_status: String,
}

#[derive(PartialEq)]
enum Phase {
    Scanning,
    Selecting,
    Confirming,
    Deleting,
    Done,
}

fn dir_size(path: &Path) -> u64 {
    if cfg!(target_os = "macos") {
        if let Ok(output) = Command::new("du").args(["-A", "-s"]).arg(path).output() {
            if output.status.success() {
                let s = String::from_utf8_lossy(&output.stdout);
                if let Some(n) = s
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    return n * 512;
                }
            }
        }
    }
    if cfg!(target_os = "linux") {
        if let Ok(output) = Command::new("du").args(["-sb"]).arg(path).output() {
            if output.status.success() {
                let s = String::from_utf8_lossy(&output.stdout);
                if let Some(n) = s
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    return n;
                }
            }
        }
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_file() {
                if let Ok(m) = entry.metadata() {
                    total += m.len();
                }
            } else if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}

fn scan_bg(root: PathBuf, tx: mpsc::Sender<ScanMsg>) {
    let targets: HashSet<&str> = TARGET_DIRS.iter().copied().collect();
    let mut stack = vec![root.clone()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }

            let name = entry.file_name();
            let name_str = name.to_str().unwrap_or("");

            if targets.contains(name_str) {
                let path = entry.path();
                let _ = tx.send(ScanMsg::Scanning(path.display().to_string()));
                let size = dir_size(&path);
                if size >= MIN_SIZE_MB * 1024 * 1024 {
                    let rel_path = path
                        .strip_prefix(&root)
                        .unwrap_or(&path)
                        .display()
                        .to_string();
                    let _ = tx.send(ScanMsg::Found(DirInfo {
                        path,
                        rel_path,
                        size,
                        dtype: name_str.to_string(),
                    }));
                }
            } else if !name_str.starts_with('.') {
                stack.push(entry.path());
            }
        }
    }

    let _ = tx.send(ScanMsg::Done);
}

impl App {
    fn new(scan_rx: mpsc::Receiver<ScanMsg>) -> Self {
        Self {
            dirs: Vec::new(),
            selected: Vec::new(),
            table_state: TableState::default(),
            results: Vec::new(),
            total_freed: 0,
            phase: Phase::Scanning,
            scan_rx: Some(scan_rx),
            scan_status: "Starting scan...".into(),
        }
    }

    fn poll_scan(&mut self) {
        if self.scan_rx.is_none() {
            return;
        }
        let mut need_resort = false;
        let mut finished = false;

        loop {
            let msg = self.scan_rx.as_ref().unwrap().try_recv();
            match msg {
                Ok(ScanMsg::Scanning(path)) => {
                    self.scan_status = path;
                }
                Ok(ScanMsg::Found(dir)) => {
                    self.dirs.push(dir);
                    self.selected.push(false);
                    need_resort = true;
                }
                Ok(ScanMsg::Done) => {
                    finished = true;
                    break;
                }
                Err(_) => {
                    if matches!(
                        self.scan_rx.as_ref().unwrap().try_recv(),
                        Err(mpsc::TryRecvError::Disconnected)
                    ) {
                        finished = true;
                    }
                    break;
                }
            }
        }

        if need_resort {
            self.resort();
            if self.table_state.selected().is_none() {
                self.table_state.select(Some(0));
            }
        }
        if finished {
            self.scan_rx = None;
            if self.dirs.is_empty() {
                self.phase = Phase::Done;
                self.results
                    .push(("No directories found larger than 50MB".into(), false));
            } else {
                self.phase = Phase::Selecting;
            }
        }
    }

    fn resort(&mut self) {
        let cursor_path = self
            .table_state
            .selected()
            .and_then(|i| self.dirs.get(i))
            .map(|d| d.path.clone());

        let mut indices: Vec<usize> = (0..self.dirs.len()).collect();
        indices.sort_by(|&a, &b| {
            self.dirs[a]
                .dtype
                .cmp(&self.dirs[b].dtype)
                .then(self.dirs[b].size.cmp(&self.dirs[a].size))
        });

        let old_dirs = self.dirs.clone();
        let old_selected = self.selected.clone();
        for (new_i, &old_i) in indices.iter().enumerate() {
            self.dirs[new_i] = old_dirs[old_i].clone();
            self.selected[new_i] = old_selected[old_i];
        }

        if let Some(ref path) = cursor_path {
            if let Some(pos) = self.dirs.iter().position(|d| &d.path == path) {
                self.table_state.select(Some(pos));
            }
        }
    }

    fn cursor(&self) -> usize {
        self.table_state.selected().unwrap_or(0)
    }

    fn selected_count(&self) -> usize {
        self.selected.iter().filter(|&&s| s).count()
    }

    fn selected_size(&self) -> u64 {
        self.dirs
            .iter()
            .zip(&self.selected)
            .filter(|&(_, s)| *s)
            .map(|(d, _)| d.size)
            .sum()
    }

    fn total_size(&self) -> u64 {
        self.dirs.iter().map(|d| d.size).sum()
    }

    fn toggle(&mut self) {
        let i = self.cursor();
        if i < self.selected.len() {
            self.selected[i] = !self.selected[i];
        }
    }

    fn move_up(&mut self) {
        let i = self.cursor();
        if i > 0 {
            self.table_state.select(Some(i - 1));
        }
    }

    fn move_down(&mut self) {
        let i = self.cursor();
        if i + 1 < self.dirs.len() {
            self.table_state.select(Some(i + 1));
        }
    }

    fn select_all(&mut self) {
        self.selected.fill(true);
    }

    fn select_none(&mut self) {
        self.selected.fill(false);
    }

    fn toggle_type(&mut self) {
        let Some(cur) = self.dirs.get(self.cursor()) else {
            return;
        };
        let dtype = cur.dtype.clone();
        let all_selected = self
            .dirs
            .iter()
            .zip(&self.selected)
            .all(|(d, &s)| d.dtype != dtype || s);
        let new_val = !all_selected;
        for (i, dir) in self.dirs.iter().enumerate() {
            if dir.dtype == dtype {
                self.selected[i] = new_val;
            }
        }
    }

    fn toggle_folder(&mut self) {
        let Some(cur) = self.dirs.get(self.cursor()) else {
            return;
        };
        let folder = top_folder(&cur.rel_path).to_string();
        let all_selected = self
            .dirs
            .iter()
            .zip(&self.selected)
            .all(|(d, &s)| top_folder(&d.rel_path) != folder || s);
        let new_val = !all_selected;
        for (i, dir) in self.dirs.iter().enumerate() {
            if top_folder(&dir.rel_path) == folder {
                self.selected[i] = new_val;
            }
        }
    }

    fn delete_selected(&mut self) {
        self.phase = Phase::Deleting;
        for (i, dir) in self.dirs.iter().enumerate() {
            if !self.selected[i] {
                continue;
            }
            if dir.dtype == ".git" {
                match Command::new("git")
                    .args(["gc", "--aggressive", "--prune"])
                    .current_dir(dir.path.parent().unwrap_or(&dir.path))
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        let new_size = dir_size(&dir.path);
                        self.total_freed += dir.size.saturating_sub(new_size);
                        self.results
                            .push((format!("Cleaned {}", dir.rel_path), true));
                    }
                    _ => {
                        self.results
                            .push((format!("Failed to clean {}", dir.rel_path), false));
                    }
                }
            } else {
                match fs::remove_dir_all(&dir.path) {
                    Ok(_) => {
                        self.total_freed += dir.size;
                        self.results
                            .push((format!("Deleted {}", dir.rel_path), true));
                    }
                    Err(e) => {
                        self.results
                            .push((format!("{}: {}", dir.rel_path, e), false));
                    }
                }
            }
        }
        self.phase = Phase::Done;
    }
}

fn top_folder(rel_path: &str) -> &str {
    rel_path.split('/').next().unwrap_or(rel_path)
}

fn type_color(dtype: &str) -> Color {
    match dtype {
        "node_modules" => Color::Green,
        "target" => Color::Yellow,
        ".venv" => Color::Blue,
        ".git" => Color::Magenta,
        "docker" => Color::Cyan,
        _ => Color::White,
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    match app.phase {
        Phase::Done => draw_done(frame, area, app),
        _ => draw_main(frame, area, app),
    }
}

fn draw_main(frame: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(area);

    let scanning = app.phase == Phase::Scanning;

    // Header
    let sel_text = if app.selected_count() > 0 {
        format!(
            " | Selected: {} ({})",
            app.selected_count(),
            ByteSize(app.selected_size())
        )
    } else {
        String::new()
    };
    let scan_indicator = if scanning { " ◐ scanning" } else { "" };
    let header = Paragraph::new(format!(
        " {} dirs found ({}){}{}",
        app.dirs.len(),
        ByteSize(app.total_size()),
        sel_text,
        scan_indicator,
    ))
    .block(
        Block::bordered()
            .title(" devclean ")
            .title_style(Style::default().bold().fg(Color::Cyan)),
    );
    frame.render_widget(header, chunks[0]);

    if app.dirs.is_empty() && scanning {
        let scanning_text = Paragraph::new(format!("\n  {}", app.scan_status))
            .block(Block::bordered())
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(scanning_text, chunks[1]);
    } else {
        let max_size = app.dirs.iter().map(|d| d.size).max().unwrap_or(1);

        let rows: Vec<Row> = app
            .dirs
            .iter()
            .enumerate()
            .map(|(i, dir)| {
                let check = if app.selected[i] { "✓" } else { " " };
                let bar_w = 15;
                let filled = (dir.size as f64 / max_size as f64 * bar_w as f64) as usize;
                let bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled));
                let pct = if app.total_size() > 0 {
                    dir.size as f64 / app.total_size() as f64 * 100.0
                } else {
                    0.0
                };
                let action = if dir.dtype == ".git" { "gc" } else { "rm" };

                Row::new(vec![
                    Cell::from(format!("[{}]", check)).style(if app.selected[i] {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    }),
                    Cell::from(format!("{:13}", dir.dtype))
                        .style(Style::default().fg(type_color(&dir.dtype))),
                    Cell::from(dir.rel_path.clone()),
                    Cell::from(bar).style(Style::default().fg(Color::Cyan)),
                    Cell::from(format!("{:>9}", ByteSize(dir.size).to_string())),
                    Cell::from(format!("{:>5.1}%", pct)),
                    Cell::from(action).style(Style::default().fg(Color::DarkGray)),
                ])
            })
            .collect();

        let widths = [
            Constraint::Length(3),
            Constraint::Length(14),
            Constraint::Min(20),
            Constraint::Length(17),
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Length(3),
        ];

        let table = Table::new(rows, widths)
            .header(
                Row::new(["", "Type", "Path", "", "Size", "%", ""])
                    .style(Style::default().bold().fg(Color::DarkGray)),
            )
            .block(Block::bordered())
            .row_highlight_style(Style::default().bg(Color::DarkGray));

        frame.render_stateful_widget(table, chunks[1], &mut app.table_state);
    }

    // Footer
    let footer_text = match app.phase {
        Phase::Scanning => format!(" {}", app.scan_status),
        Phase::Confirming => format!(
            " Delete {} dirs ({})? [y]es / [n]o / [q]uit",
            app.selected_count(),
            ByteSize(app.selected_size())
        ),
        _ => {
            " ↑↓/jk move | Space sel | t type | f folder | a all | n none | Enter confirm | q quit"
                .to_string()
        }
    };
    let footer_color = match app.phase {
        Phase::Scanning => Color::DarkGray,
        Phase::Confirming => Color::Red,
        _ => Color::DarkGray,
    };
    let footer = Paragraph::new(footer_text)
        .block(Block::bordered())
        .style(Style::default().fg(footer_color));
    frame.render_widget(footer, chunks[2]);
}

fn draw_done(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(area);

    let header = Paragraph::new(format!(" Freed {}", ByteSize(app.total_freed))).block(
        Block::bordered()
            .title(" devclean — Done ")
            .title_style(Style::default().bold().fg(Color::Green)),
    );
    frame.render_widget(header, chunks[0]);

    let items: Vec<ListItem> = app
        .results
        .iter()
        .map(|(msg, ok)| {
            let color = if *ok { Color::Green } else { Color::Red };
            ListItem::new(format!(" {}", msg)).style(Style::default().fg(color))
        })
        .collect();
    let list = List::new(items).block(Block::bordered());
    frame.render_widget(list, chunks[1]);

    let footer = Paragraph::new(" Press q to exit")
        .block(Block::bordered())
        .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, chunks[2]);
}

fn main() -> io::Result<()> {
    let root = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap());

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;

    let (tx, rx) = mpsc::channel();
    let scan_root = root.clone();
    thread::spawn(move || scan_bg(scan_root, tx));

    let mut app = App::new(rx);

    loop {
        app.poll_scan();
        terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match app.phase {
                    Phase::Scanning => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        _ => {}
                    },
                    Phase::Selecting => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
                        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
                        KeyCode::Char(' ') => app.toggle(),
                        KeyCode::Char('t') => app.toggle_type(),
                        KeyCode::Char('f') => app.toggle_folder(),
                        KeyCode::Char('a') => app.select_all(),
                        KeyCode::Char('n') => app.select_none(),
                        KeyCode::Enter => {
                            if app.selected_count() > 0 {
                                app.phase = Phase::Confirming;
                            }
                        }
                        _ => {}
                    },
                    Phase::Confirming => match key.code {
                        KeyCode::Char('y') | KeyCode::Enter => app.delete_selected(),
                        KeyCode::Char('n') | KeyCode::Esc => app.phase = Phase::Selecting,
                        KeyCode::Char('q') => break,
                        _ => {}
                    },
                    Phase::Done | Phase::Deleting => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => break,
                        _ => {}
                    },
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(stdout(), LeaveAlternateScreen)?;
    Ok(())
}
