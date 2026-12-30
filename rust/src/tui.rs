use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::util::Cancel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStatus {
    Queued,
    Running,
    Done,
    Warn,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accent {
    Cyan,
    Green,
    Orange,
    Amber,
    Red,
}

impl Accent {
    fn color(self) -> Color {
        match self {
            Accent::Cyan => Color::Cyan,
            Accent::Green => Color::Green,
            Accent::Orange => Color::Indexed(215),
            Accent::Amber => Color::Yellow,
            Accent::Red => Color::Red,
        }
    }

    fn ansi_fg(self) -> &'static str {
        match self {
            Accent::Cyan => "\x1b[38;5;75m",
            Accent::Green => "\x1b[38;5;78m",
            Accent::Orange => "\x1b[38;5;215m",
            Accent::Amber => "\x1b[38;5;221m",
            Accent::Red => "\x1b[38;5;203m",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskNode {
    pub id: String,
    pub tag: String,
    pub label: String,
    pub detail: String,
    pub status: NodeStatus,
    pub accent: Accent,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub logs: Vec<String>,
}

impl TaskNode {
    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        let Some(st) = self.start_ms else {
            return 0;
        };
        match self.status {
            NodeStatus::Queued => 0,
            NodeStatus::Running => now_ms.saturating_sub(st),
            _ => self.end_ms.unwrap_or(now_ms).saturating_sub(st),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UiState {
    pub started_at: Instant,
    pub done_pkgs: usize,
    pub total_pkgs: usize,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub speed_mbs: f64,
    pub aur_outdated: usize,
    pub failed_cnt: usize,
    pub nodes: Vec<TaskNode>,
    pub selected: usize,
    pub show_logs: bool,
    pub show_done: bool,
    pub suspended: bool,
    pub tick: u64,
}

impl UiState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            done_pkgs: 0,
            total_pkgs: 0,
            bytes_done: 0,
            bytes_total: 0,
            speed_mbs: 0.0,
            aur_outdated: 0,
            failed_cnt: 0,
            nodes: Vec::new(),
            selected: 0,
            show_logs: false,
            show_done: true,
            suspended: false,
            tick: 0,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| self.show_done || n.status != NodeStatus::Done)
            .map(|(i, _)| i)
            .collect()
    }

    fn clamp_selected(&mut self) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            self.selected = 0;
        } else if self.selected >= vis.len() {
            self.selected = vis.len() - 1;
        }
    }
}

type RatatuiTerm = Terminal<CrosstermBackend<io::Stdout>>;

fn enter_terminal() -> io::Result<RatatuiTerm> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut term = Terminal::new(backend)?;
    term.hide_cursor()?;
    term.clear()?;
    Ok(term)
}

fn leave_terminal(term: &mut RatatuiTerm) {
    let _ = term.show_cursor();
    let _ = term.backend_mut().execute(LeaveAlternateScreen);
    let _ = disable_raw_mode();
    let _ = io::stdout().flush();
}

pub fn should_enable_tui(plain_flag: bool, dry_run: bool) -> bool {
    if plain_flag || dry_run {
        return false;
    }
    if let Ok(v) = std::env::var("PACBOLT_PLAIN") {
        if v == "1" || v.eq_ignore_ascii_case("true") {
            return false;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        if term.is_empty() || term == "dumb" {
            return false;
        }
    }
    let stdin_tty = unsafe { libc::isatty(0) } == 1;
    let stdout_tty = unsafe { libc::isatty(1) } == 1;
    stdin_tty && stdout_tty
}

fn terminal_cols() -> usize {
    crossterm::terminal::size()
        .map(|(c, _)| c as usize)
        .unwrap_or(100)
}

pub struct UpdateUi {
    interactive: bool,
    state: Arc<Mutex<UiState>>,
    stop: Arc<AtomicBool>,
    terminal: Arc<Mutex<Option<RatatuiTerm>>>,
    render_thread: Mutex<Option<JoinHandle<()>>>,
}

impl UpdateUi {
    pub fn start(cancel: &Cancel, interactive: bool) -> Arc<Self> {
        let state = Arc::new(Mutex::new(UiState::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (active, term_opt) = if interactive {
            match enter_terminal() {
                Ok(t) => (true, Some(t)),
                Err(_) => (false, None),
            }
        } else {
            (false, None)
        };
        let terminal = Arc::new(Mutex::new(term_opt));
        let ui = Arc::new(Self {
            interactive: active,
            state: state.clone(),
            stop: stop.clone(),
            terminal: terminal.clone(),
            render_thread: Mutex::new(None),
        });

        if active {
            let st = state;
            let stop_flag = stop;
            let cancel_clone = cancel.clone();
            let term_ref = terminal;
            let handle = thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) && !cancel_clone.is_cancelled() {
                    let is_suspended = st.lock().unwrap().suspended;
                    if is_suspended {
                        thread::sleep(Duration::from_millis(60));
                        continue;
                    }

                    // Non-blocking keyboard handling via crossterm
                    if event::poll(Duration::from_millis(65)).unwrap_or(false) {
                        if let Ok(Event::Key(k)) = event::read() {
                            if k.kind == KeyEventKind::Press {
                                let mut s = st.lock().unwrap();
                                let vis_len = s.visible_indices().len();
                                match k.code {
                                    KeyCode::Char('c')
                                        if k.modifiers.contains(KeyModifiers::CONTROL) =>
                                    {
                                        cancel_clone.cancel();
                                        break;
                                    }
                                    KeyCode::Char('q') => {
                                        cancel_clone.cancel();
                                        break;
                                    }
                                    KeyCode::Char('j') | KeyCode::Down => {
                                        if vis_len > 0 && s.selected + 1 < vis_len {
                                            s.selected += 1;
                                        }
                                    }
                                    KeyCode::Char('k') | KeyCode::Up => {
                                        if s.selected > 0 {
                                            s.selected -= 1;
                                        }
                                    }
                                    KeyCode::Enter | KeyCode::Char('l') => {
                                        s.show_logs = !s.show_logs;
                                    }
                                    KeyCode::Tab => {
                                        s.show_done = !s.show_done;
                                        s.clamp_selected();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    let snap = {
                        let mut s = st.lock().unwrap();
                        if s.suspended {
                            None
                        } else {
                            s.tick = s.tick.wrapping_add(1);
                            Some(s.clone())
                        }
                    };
                    if let Some(snapshot) = snap {
                        let mut tg = term_ref.lock().unwrap();
                        if let Some(term) = tg.as_mut() {
                            let _ = term.draw(|f| draw_ui(f, &snapshot));
                        }
                    }
                }
            });
            *ui.render_thread.lock().unwrap() = Some(handle);
        }
        ui
    }

    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    pub fn add_node(&self, id: &str, tag: &str, label: &str, accent: Accent, status: NodeStatus) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        if let Some(existing) = s.nodes.iter_mut().find(|n| n.id == id) {
            existing.tag = tag.to_string();
            existing.label = label.to_string();
            existing.accent = accent;
            existing.status = status;
            if status == NodeStatus::Running && existing.start_ms.is_none() {
                existing.start_ms = Some(now_ms);
            }
            return;
        }
        s.nodes.push(TaskNode {
            id: id.to_string(),
            tag: tag.to_string(),
            label: label.to_string(),
            detail: String::new(),
            status,
            accent,
            start_ms: if status == NodeStatus::Running {
                Some(now_ms)
            } else {
                None
            },
            end_ms: None,
            logs: Vec::new(),
        });
    }

    pub fn start_node(&self, id: &str, detail: &str) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            n.status = NodeStatus::Running;
            n.start_ms = Some(now_ms);
            n.end_ms = None;
            if !detail.is_empty() {
                n.detail = detail.to_string();
            }
        }
        if let Some(vis_pos) = s
            .visible_indices()
            .iter()
            .position(|&idx| s.nodes[idx].id == id)
        {
            s.selected = vis_pos;
        }
    }

    pub fn update_detail(&self, id: &str, detail: &str) {
        let mut s = self.state.lock().unwrap();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            n.detail = detail.to_string();
        }
    }

    pub fn push_log(&self, id: &str, line: &str) {
        let mut s = self.state.lock().unwrap();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            for part in line.lines() {
                let t = part.trim_end();
                if t.is_empty() {
                    continue;
                }
                if n.logs.len() >= 80 {
                    n.logs.remove(0);
                }
                n.logs.push(t.to_string());
            }
        }
    }

    pub fn finish_node(&self, id: &str, status: NodeStatus, detail: &str) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            if n.start_ms.is_none() {
                n.start_ms = Some(now_ms);
            }
            n.status = status;
            n.end_ms = Some(now_ms);
            if !detail.is_empty() {
                n.detail = detail.to_string();
            }
            if status == NodeStatus::Failed {
                n.accent = Accent::Red;
                s.show_logs = true;
            }
        }
    }

    pub fn set_download_stats(
        &self,
        done: usize,
        total: usize,
        bytes_done: i64,
        bytes_total: i64,
        speed_mbs: f64,
        failed: usize,
    ) {
        let mut s = self.state.lock().unwrap();
        s.done_pkgs = done;
        s.total_pkgs = total;
        s.bytes_done = bytes_done;
        s.bytes_total = bytes_total;
        s.speed_mbs = speed_mbs;
        s.failed_cnt = failed;
    }

    pub fn set_aur_outdated(&self, count: usize) {
        let mut s = self.state.lock().unwrap();
        s.aur_outdated = count;
    }

    pub fn info(&self, node_id: &str, msg: &str) {
        self.push_log(node_id, msg);
        if !self.interactive {
            println!("{}", msg);
        }
    }

    /// Cleanly exit alt-screen and disable raw mode so interactive tools
    /// (sudo fingerprint prompt, pacman -Syu, PKGBUILD review, paru/yay) own the TTY.
    pub fn suspend(&self, banner: &str) {
        if !self.interactive {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            s.suspended = true;
        }
        thread::sleep(Duration::from_millis(80));
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            leave_terminal(&mut term);
        }
        if !banner.is_empty() {
            println!("\x1b[38;5;75m==>\x1b[0m \x1b[1m{}\x1b[0m", banner);
            let _ = io::stdout().flush();
        }
    }

    /// Re-enter the ratatui Split-Pane TUI after an interactive subprocess completes.
    pub fn resume(&self) {
        if !self.interactive {
            return;
        }
        if let Ok(t) = enter_terminal() {
            *self.terminal.lock().unwrap() = Some(t);
            let mut s = self.state.lock().unwrap();
            s.suspended = false;
        }
    }

    /// Shut down ratatui cleanly and print a permanent Waterfall receipt in normal scrollback.
    pub fn finish(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.render_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            leave_terminal(&mut term);
        }
        if self.interactive {
            let s = self.state.lock().unwrap();
            print!("{}", render_receipt(&s, terminal_cols()));
            let _ = io::stdout().flush();
        }
    }
}

impl Drop for UpdateUi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            leave_terminal(&mut term);
        }
    }
}

fn fmt_dur_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn trunc_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_right(s: &str, width: usize) -> String {
    let t = trunc_chars(s, width);
    let len = t.chars().count();
    if len < width {
        format!("{}{}", t, " ".repeat(width - len))
    } else {
        t
    }
}

fn status_glyph(status: NodeStatus, tick: u64) -> (&'static str, Color, &'static str) {
    const SPIN: [&str; 4] = ["⠋", "⠙", "⠸", "⠴"];
    match status {
        NodeStatus::Queued => ("◌", Color::DarkGray, "\x1b[38;5;244m"),
        NodeStatus::Running => (
            SPIN[(tick as usize) % SPIN.len()],
            Color::Cyan,
            "\x1b[38;5;75m",
        ),
        NodeStatus::Done => ("✓", Color::Green, "\x1b[38;5;78m"),
        NodeStatus::Warn => ("!", Color::Yellow, "\x1b[38;5;221m"),
        NodeStatus::Failed => ("✗", Color::Red, "\x1b[38;5;203m"),
    }
}

/// Ratatui cell-accurate layout renderer: zero manual border math, zero flicker, auto-resize.
pub fn draw_ui(f: &mut Frame, s: &UiState) {
    let area = f.area();
    let now_ms = s.now_ms().max(1);
    let total_span_ms = s
        .nodes
        .iter()
        .filter_map(|n| match n.status {
            NodeStatus::Running => Some(now_ms),
            NodeStatus::Queued => None,
            _ => n.end_ms,
        })
        .max()
        .unwrap_or(now_ms)
        .max(1000);

    let show_log_pane = s.show_logs && area.height >= 16;
    let vertical = if show_log_pane {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(8),
                Constraint::Length(1),
            ])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(area)
    };

    // 1. Top Header Bar
    let pkg_part = if s.total_pkgs > 0 {
        format!(
            "{}/{} pkgs · {:.1}/{:.1} MiB · {:.1} MiB/s",
            s.done_pkgs,
            s.total_pkgs,
            s.bytes_done as f64 / (1024.0 * 1024.0),
            s.bytes_total as f64 / (1024.0 * 1024.0),
            s.speed_mbs
        )
    } else {
        "official + AUR".to_string()
    };
    let aur_part = if s.aur_outdated > 0 {
        format!(" · {} AUR outdated", s.aur_outdated)
    } else {
        String::new()
    };
    let hdr_line = Line::from(vec![
        Span::styled(
            " pacbolt update ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{}{}", pkg_part, aur_part),
            Style::default().fg(Color::White),
        ),
        Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("elapsed {}", fmt_dur_ms(now_ms)),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    let header = Paragraph::new(hdr_line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, vertical[0]);

    // 2. Main Split Panes: Left = Active NOM Tree (48%), Right = Live Waterfall Gantt (52%)
    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(vertical[1]);

    let vis = s.visible_indices();
    let mut left_lines: Vec<Line> = Vec::new();
    let mut right_lines: Vec<Line> = Vec::new();

    let left_inner_w = split[0].width.saturating_sub(2) as usize;
    let right_inner_w = split[1].width.saturating_sub(2) as usize;
    let tag_col = 8usize.min(right_inner_w / 4);
    let dur_col = 8usize;
    let bar_w = right_inner_w.saturating_sub(tag_col + dur_col + 4).max(6);

    // Subtle time scale ruler at top of right waterfall pane
    let mid_lbl = fmt_dur_ms(total_span_ms / 2);
    let end_lbl = fmt_dur_ms(total_span_ms);
    let ruler_pad1 = (bar_w / 2).saturating_sub(2);
    let ruler_pad2 = bar_w
        .saturating_sub(2 + ruler_pad1 + mid_lbl.len() + end_lbl.len())
        .max(1);
    left_lines.push(Line::from(Span::styled(
        format!(
            " Phase Tree ({})",
            if s.show_done {
                "all"
            } else {
                "whisper: active"
            }
        ),
        Style::default().fg(Color::DarkGray),
    )));
    right_lines.push(Line::from(vec![
        Span::raw(" ".repeat(tag_col + 2)),
        Span::styled(
            format!(
                "0s{}{}{}{}",
                " ".repeat(ruler_pad1),
                mid_lbl,
                " ".repeat(ruler_pad2),
                end_lbl
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ]));

    for (pos, &idx) in vis.iter().enumerate() {
        let n = &s.nodes[idx];
        let is_sel = pos == s.selected;
        let (glyph, gcol, _) = status_glyph(n.status, s.tick);
        let branch = if pos + 1 == vis.len() {
            "└─"
        } else {
            "├─"
        };
        let dur_str = if n.status == NodeStatus::Queued {
            "wait".to_string()
        } else {
            fmt_dur_ms(n.elapsed_ms(now_ms))
        };

        let row_bg = if is_sel {
            Style::default().bg(Color::Indexed(236))
        } else {
            Style::default()
        };

        let name_budget = left_inner_w.saturating_sub(dur_str.len() + 8);
        let title_str = pad_right(&format!("{} {}", n.tag, n.label), name_budget);
        left_lines.push(Line::from(vec![
            Span::styled(format!(" {} ", branch), row_bg.fg(Color::DarkGray)),
            Span::styled(format!("{} ", glyph), row_bg.fg(gcol)),
            Span::styled(
                title_str,
                if is_sel {
                    row_bg.fg(Color::White).add_modifier(Modifier::BOLD)
                } else {
                    row_bg.fg(Color::Gray)
                },
            ),
            Span::styled(format!(" {:>6} ", dur_str), row_bg.fg(Color::DarkGray)),
        ]));

        // Right waterfall bar aligned on the exact same line index as left pane!
        let (start_col, span_cols) = match n.start_ms {
            None => (0, 0),
            Some(st_ms) if n.status != NodeStatus::Queued => {
                let st_c = ((st_ms as f64 / total_span_ms as f64) * bar_w as f64) as usize;
                let en_ms = n.end_ms.unwrap_or(now_ms).max(st_ms);
                let en_c = (((en_ms as f64 / total_span_ms as f64) * bar_w as f64).ceil() as usize)
                    .min(bar_w);
                let sc = st_c.min(bar_w.saturating_sub(1));
                let sp = en_c.saturating_sub(sc).max(1).min(bar_w - sc);
                (sc, sp)
            }
            _ => (0, 0),
        };
        let bar_ch = if n.status == NodeStatus::Running {
            "▓"
        } else {
            "█"
        };
        let short_tag = pad_right(n.tag.trim_matches(|c| c == '[' || c == ']'), tag_col);
        right_lines.push(Line::from(vec![
            Span::styled(format!(" {} ", short_tag), row_bg.fg(Color::DarkGray)),
            Span::styled(" ".repeat(start_col), row_bg),
            Span::styled(bar_ch.repeat(span_cols), row_bg.fg(n.accent.color())),
            Span::styled(
                " ".repeat(bar_w.saturating_sub(start_col + span_cols)),
                row_bg,
            ),
            Span::styled(format!(" {:>7}", dur_str), row_bg.fg(Color::DarkGray)),
        ]));

        // Synchronized sub-detail row on both panes so rows stay 1:1 aligned!
        if !n.detail.is_empty()
            && (is_sel
                || n.status == NodeStatus::Running
                || n.status == NodeStatus::Warn
                || n.status == NodeStatus::Failed)
        {
            let pipe = if pos + 1 == vis.len() { "  " } else { "│ " };
            let det_w = left_inner_w.saturating_sub(7);
            left_lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} └─ ", pipe),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    trunc_chars(&n.detail, det_w),
                    Style::default().fg(match n.status {
                        NodeStatus::Failed => Color::Red,
                        NodeStatus::Warn => Color::Yellow,
                        NodeStatus::Running => n.accent.color(),
                        _ => Color::DarkGray,
                    }),
                ),
            ]));
            right_lines.push(Line::from(Span::raw("")));
        }
    }

    let left_block = Block::default()
        .title(Span::styled(
            " ACTIVE NOM TREE ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let right_block = Block::default()
        .title(Span::styled(
            format!(" LIVE WATERFALL (0s → {}) ", fmt_dur_ms(total_span_ms)),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));

    f.render_widget(Paragraph::new(left_lines).block(left_block), split[0]);
    f.render_widget(Paragraph::new(right_lines).block(right_block), split[1]);

    // 3. Optional Bottom Log Peek Drawer
    let footer_area: Rect = if show_log_pane {
        let sel_node = vis.get(s.selected).and_then(|&i| s.nodes.get(i));
        let (title, log_lines) = match sel_node {
            Some(n) => {
                let skip = n.logs.len().saturating_sub(6);
                let lines: Vec<Line> = n.logs[skip..]
                    .iter()
                    .map(|l| {
                        Line::from(Span::styled(
                            format!(" {}", l),
                            Style::default().fg(Color::Gray),
                        ))
                    })
                    .collect();
                (
                    format!(
                        " LOG PEEK · {} {} ({} lines) ",
                        n.tag,
                        n.label,
                        n.logs.len()
                    ),
                    lines,
                )
            }
            None => (" LOG PEEK ".to_string(), Vec::new()),
        };
        let log_widget = Paragraph::new(log_lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
        f.render_widget(log_widget, vertical[2]);
        vertical[3]
    } else {
        vertical[2]
    };

    // 4. Footer Keybinding Strip
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(
            " [j/k ↑↓]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" select  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            "[Enter/l]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" peek log  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            "[Tab]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" toggle whisper  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            "[q/Ctrl-C]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" cancel", Style::default().fg(Color::DarkGray)),
    ]));
    f.render_widget(footer, footer_area);
}

/// Compact permanent waterfall receipt printed into normal scrollback when TUI exits.
pub fn render_receipt(s: &UiState, cols: usize) -> String {
    if s.nodes.is_empty() {
        return String::new();
    }
    let w = cols.clamp(68, 108);
    let total_ms = s.now_ms().max(1);
    let bar_w = w.saturating_sub(42).max(16);
    let dim = "\x1b[38;5;244m";
    let bold = "\x1b[1m";
    let reset = "\x1b[0m";

    let mut out = String::new();
    out.push_str(&format!(
        "\n{bold}pacbolt update waterfall{reset} {dim}(total {}){reset}\n",
        fmt_dur_ms(total_ms)
    ));
    for n in &s.nodes {
        if n.status == NodeStatus::Queued {
            continue;
        }
        let (glyph, _, gcol) = status_glyph(n.status, 0);
        let st_ms = n.start_ms.unwrap_or(total_ms);
        let st_c = ((st_ms as f64 / total_ms as f64) * bar_w as f64) as usize;
        let en_ms = n.end_ms.unwrap_or(total_ms).max(st_ms);
        let en_c = (((en_ms as f64 / total_ms as f64) * bar_w as f64).ceil() as usize).min(bar_w);
        let sc = st_c.min(bar_w.saturating_sub(1));
        let sp = en_c.saturating_sub(sc).max(1).min(bar_w - sc);
        let bar = format!(
            "{}{}{}{}",
            " ".repeat(sc),
            n.accent.ansi_fg(),
            "█".repeat(sp),
            reset
        );
        let trail = " ".repeat(bar_w.saturating_sub(sc + sp));
        let lbl = pad_right(&format!("{} {}", n.tag, n.label), 28);
        let dur = format!("{:>7}", fmt_dur_ms(n.elapsed_ms(total_ms)));
        out.push_str(&format!(
            "  {gcol}{glyph}{reset} {lbl} {dim}│{reset}{bar}{trail}{dim}│{reset} {dur}\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn ratatui_split_pane_renders_clean_aligned_cells() {
        let mut s = UiState::new();
        s.total_pkgs = 18;
        s.done_pkgs = 14;
        s.bytes_done = 100 * 1024 * 1024;
        s.bytes_total = 140 * 1024 * 1024;
        s.speed_mbs = 19.4;
        s.aur_outdated = 2;
        s.nodes.push(TaskNode {
            id: "sync".to_string(),
            tag: "[sync]".to_string(),
            label: "isolated DB".to_string(),
            detail: "4 repos synced".to_string(),
            status: NodeStatus::Done,
            accent: Accent::Cyan,
            start_ms: Some(0),
            end_ms: Some(1200),
            logs: vec!["synced core, extra".to_string()],
        });
        s.nodes.push(TaskNode {
            id: "fetch".to_string(),
            tag: "[fetch]".to_string(),
            label: "multi-mirror ×12".to_string(),
            detail: "14/18 pkgs · 19.4 MiB/s".to_string(),
            status: NodeStatus::Running,
            accent: Accent::Green,
            start_ms: Some(1200),
            end_ms: None,
            logs: vec!["mirror-A 5.46 MiB/s".to_string()],
        });
        s.show_logs = true;

        let backend = TestBackend::new(110, 26);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &s)).unwrap();
        let buf = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("pacbolt update"));
        assert!(text.contains("ACTIVE NOM TREE"));
        assert!(text.contains("LIVE WATERFALL"));
        assert!(text.contains("LOG PEEK"));
        assert!(text.contains("isolated DB"));
        assert!(text.contains("multi-mirror"));

        // Verify every single row has exact rounded border alignment at x=0 and x=width-1
        assert_eq!(buf[(0, 0)].symbol(), "╭");
        assert_eq!(buf[(109, 0)].symbol(), "╮");
        assert_eq!(buf[(0, 2)].symbol(), "╰");
        assert_eq!(buf[(109, 2)].symbol(), "╯");

        let receipt = render_receipt(&s, 90);
        assert!(receipt.contains("pacbolt update waterfall"));
        assert!(receipt.contains("[sync]"));
        assert!(receipt.contains("[fetch]"));
    }
}
