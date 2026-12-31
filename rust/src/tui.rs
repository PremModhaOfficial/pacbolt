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
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Sparkline, Wrap};
use ratatui::{Frame, Terminal};

use crate::metrics::{current_rss_kib, system_load_1m, SpanRecord};
use crate::util::{num_cpus, Cancel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStatus {
    Queued,
    Running,
    Done,
    Warn,
    Failed,
}

impl NodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeStatus::Queued => "queued",
            NodeStatus::Running => "running",
            NodeStatus::Done => "done",
            NodeStatus::Warn => "warn",
            NodeStatus::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accent {
    Cyan,
    Green,
    Orange,
    Amber,
    Magenta,
    Red,
}

impl Accent {
    fn color(self) -> Color {
        match self {
            Accent::Cyan => Color::Cyan,
            Accent::Green => Color::Green,
            Accent::Orange => Color::Indexed(215),
            Accent::Amber => Color::Yellow,
            Accent::Magenta => Color::Magenta,
            Accent::Red => Color::Red,
        }
    }

    fn ansi_fg(self) -> &'static str {
        match self {
            Accent::Cyan => "\x1b[38;5;75m",
            Accent::Green => "\x1b[38;5;78m",
            Accent::Orange => "\x1b[38;5;215m",
            Accent::Amber => "\x1b[38;5;221m",
            Accent::Magenta => "\x1b[38;5;177m",
            Accent::Red => "\x1b[38;5;203m",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LiveMirror {
    pub host: String,
    #[allow(dead_code)]
    pub custom_repo: Option<String>,
    pub downloads: usize,
    pub failures: usize,
    pub ewma_mbs: f64,
    pub cooldown: bool,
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
    pub parent_id: Option<String>,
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
    pub title: String,
    pub started_at: Instant,
    pub done_pkgs: usize,
    pub total_pkgs: usize,
    pub cached_pkgs: usize,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub speed_mbs: f64,
    pub peak_speed_mbs: f64,
    pub speed_history: Vec<u64>, // scaled 0.1 MiB/s units for ratatui Sparkline
    pub active_workers: usize,
    pub mirror_failovers: usize,
    pub top_mirrors: Vec<LiveMirror>,
    pub aur_outdated: usize,
    pub aur_built: usize,
    pub aur_cached: usize,
    pub aur_failed: usize,
    pub aur_layer_cur: usize,
    pub aur_layer_total: usize,
    pub failed_cnt: usize,
    pub rss_kib: u64,
    pub peak_rss_kib: u64,
    pub load_1m: f64,
    pub cpu_cores: usize,
    pub ledger_note: String,
    pub nodes: Vec<TaskNode>,
    pub selected: usize,
    pub show_logs: bool,
    pub show_done: bool,
    pub show_metrics: bool,
    pub suspended: bool,
    pub tick: u64,
}

impl UiState {
    fn new(title: &str) -> Self {
        let rss = current_rss_kib();
        Self {
            title: title.to_string(),
            started_at: Instant::now(),
            done_pkgs: 0,
            total_pkgs: 0,
            cached_pkgs: 0,
            bytes_done: 0,
            bytes_total: 0,
            speed_mbs: 0.0,
            peak_speed_mbs: 0.0,
            speed_history: Vec::new(),
            active_workers: 0,
            mirror_failovers: 0,
            top_mirrors: Vec::new(),
            aur_outdated: 0,
            aur_built: 0,
            aur_cached: 0,
            aur_failed: 0,
            aur_layer_cur: 0,
            aur_layer_total: 0,
            failed_cnt: 0,
            rss_kib: rss,
            peak_rss_kib: rss,
            load_1m: system_load_1m(),
            cpu_cores: num_cpus(),
            ledger_note: String::new(),
            nodes: Vec::new(),
            selected: 0,
            show_logs: false,
            show_done: true,
            show_metrics: true,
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
    pub fn start_titled(cancel: &Cancel, interactive: bool, title: &str) -> Arc<Self> {
        let state = Arc::new(Mutex::new(UiState::new(title)));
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
                                    KeyCode::Char('m') => {
                                        s.show_metrics = !s.show_metrics;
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
                            // Sample /proc health ~2x/sec to keep overhead negligible
                            if s.tick.is_multiple_of(8) {
                                let rss = current_rss_kib();
                                s.rss_kib = rss;
                                if rss > s.peak_rss_kib {
                                    s.peak_rss_kib = rss;
                                }
                                s.load_1m = system_load_1m();
                            }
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
            parent_id: None,
        });
    }

    pub fn start_node(&self, id: &str, detail: &str) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            n.status = NodeStatus::Running;
            if n.start_ms.is_none() {
                n.start_ms = Some(now_ms);
            }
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

    pub fn set_node_accent(&self, id: &str, accent: Accent) {
        let mut s = self.state.lock().unwrap();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            n.accent = accent;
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
                if n.logs.len() >= 120 {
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

    /// Insert or update a completed child span directly after `after_id` (and any existing
    /// `alpm:`/`hook:` sibling spans) so waterfall receipts keep ALPM breakdown grouped under `[syu]`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_child_span_after(
        &self,
        after_id: &str,
        id: &str,
        tag: &str,
        label: &str,
        accent: Accent,
        status: NodeStatus,
        start_ms: u64,
        end_ms: u64,
        detail: &str,
    ) {
        let mut s = self.state.lock().unwrap();
        let clamped_end = end_ms.max(start_ms);
        if let Some(existing) = s.nodes.iter_mut().find(|n| n.id == id) {
            existing.tag = tag.to_string();
            existing.label = label.to_string();
            existing.accent = accent;
            existing.status = status;
            existing.start_ms = Some(start_ms);
            existing.end_ms = Some(clamped_end);
            existing.detail = detail.to_string();
            existing.parent_id = Some(after_id.to_string());
            return;
        }
        let node = TaskNode {
            id: id.to_string(),
            tag: tag.to_string(),
            label: label.to_string(),
            detail: detail.to_string(),
            status,
            accent,
            start_ms: Some(start_ms),
            end_ms: Some(clamped_end),
            logs: Vec::new(),
            parent_id: Some(after_id.to_string()),
        };
        if let Some(anchor) = s.nodes.iter().position(|n| n.id == after_id) {
            let mut insert_at = anchor + 1;
            while insert_at < s.nodes.len()
                && (s.nodes[insert_at].id.starts_with("alpm:")
                    || s.nodes[insert_at].id.starts_with("hook:"))
            {
                insert_at += 1;
            }
            s.nodes.insert(insert_at, node);
        } else {
            s.nodes.push(node);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_download_telemetry(
        &self,
        done: usize,
        total: usize,
        cached: usize,
        bytes_done: i64,
        bytes_total: i64,
        speed_mbs: f64,
        failed: usize,
        active_workers: usize,
        mirror_failovers: usize,
        top_mirrors: Vec<LiveMirror>,
    ) {
        let mut s = self.state.lock().unwrap();
        s.done_pkgs = done;
        s.total_pkgs = total;
        s.cached_pkgs = cached;
        s.bytes_done = bytes_done;
        s.bytes_total = bytes_total;
        s.speed_mbs = speed_mbs;
        if speed_mbs > s.peak_speed_mbs {
            s.peak_speed_mbs = speed_mbs;
        }
        let sample = (speed_mbs * 10.0).round().max(0.0) as u64;
        if s.speed_history.len() >= 36 {
            s.speed_history.remove(0);
        }
        s.speed_history.push(sample);
        s.failed_cnt = failed;
        s.active_workers = active_workers;
        s.mirror_failovers = mirror_failovers;
        s.top_mirrors = top_mirrors;
    }

    pub fn set_aur_outdated(&self, count: usize) {
        let mut s = self.state.lock().unwrap();
        s.aur_outdated = count;
    }

    pub fn set_active_workers(&self, n: usize) {
        let mut s = self.state.lock().unwrap();
        s.active_workers = n;
    }

    pub fn set_aur_progress(
        &self,
        layer_cur: usize,
        layer_total: usize,
        built: usize,
        cached: usize,
        failed: usize,
        active_workers: usize,
    ) {
        let mut s = self.state.lock().unwrap();
        s.aur_layer_cur = layer_cur;
        s.aur_layer_total = layer_total;
        s.aur_built = built;
        s.aur_cached = cached;
        s.aur_failed = failed;
        s.active_workers = active_workers;
    }

    pub fn set_ledger_note(&self, note: &str) {
        let mut s = self.state.lock().unwrap();
        s.ledger_note = note.to_string();
    }

    pub fn info(&self, node_id: &str, msg: &str) {
        self.push_log(node_id, msg);
        if !self.interactive {
            println!("{}", msg);
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.state.lock().unwrap().now_ms()
    }

    pub fn peak_speed_mbs(&self) -> f64 {
        self.state.lock().unwrap().peak_speed_mbs
    }

    pub fn peak_rss_kib(&self) -> u64 {
        let mut s = self.state.lock().unwrap();
        let cur = current_rss_kib();
        if cur > s.peak_rss_kib {
            s.peak_rss_kib = cur;
        }
        s.peak_rss_kib
    }

    pub fn snapshot_spans(&self) -> Vec<SpanRecord> {
        let s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        s.nodes
            .iter()
            .filter(|n| n.status != NodeStatus::Queued)
            .map(|n| {
                let st = n.start_ms.unwrap_or(now_ms);
                let en = n.end_ms.unwrap_or(now_ms).max(st);
                SpanRecord {
                    id: n.id.clone(),
                    tag: n.tag.clone(),
                    label: n.label.clone(),
                    status: n.status.as_str().to_string(),
                    start_ms: st,
                    end_ms: en,
                    duration_ms: en.saturating_sub(st),
                    detail: n.detail.clone(),
                    parent_id: n.parent_id.clone(),
                }
            })
            .collect()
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

    /// Shut down ratatui cleanly and print a permanent Waterfall + Observability receipt.
    pub fn finish(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.render_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            leave_terminal(&mut term);
        }
        if self.interactive {
            let mut s = self.state.lock().unwrap();
            let cur = current_rss_kib();
            if cur > s.peak_rss_kib {
                s.peak_rss_kib = cur;
            }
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

fn compute_eta(bytes_done: i64, bytes_total: i64, speed_mbs: f64) -> Option<String> {
    if bytes_total <= 0 || bytes_done >= bytes_total || speed_mbs < 0.05 {
        return None;
    }
    let rem_mib = (bytes_total - bytes_done) as f64 / (1024.0 * 1024.0);
    let eta_ms = ((rem_mib / speed_mbs) * 1000.0) as u64;
    Some(fmt_dur_ms(eta_ms))
}

/// Ratatui cell-accurate observability dashboard renderer.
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

    let show_metrics_bar = s.show_metrics && area.height >= 18;
    let show_log_pane = s.show_logs && area.height >= if show_metrics_bar { 22 } else { 16 };

    let mut constraints = vec![Constraint::Length(3)];
    if show_metrics_bar {
        constraints.push(Constraint::Length(4));
    }
    constraints.push(Constraint::Min(8));
    if show_log_pane {
        constraints.push(Constraint::Length(8));
    }
    constraints.push(Constraint::Length(1));

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut slot = 0usize;
    let header_area = vertical[slot];
    slot += 1;
    let metrics_area = if show_metrics_bar {
        let a = vertical[slot];
        slot += 1;
        Some(a)
    } else {
        None
    };
    let main_area = vertical[slot];
    slot += 1;
    let log_area = if show_log_pane {
        let a = vertical[slot];
        slot += 1;
        Some(a)
    } else {
        None
    };
    let footer_area = vertical[slot];

    // 1. Top Header Bar
    let eta_str = compute_eta(s.bytes_done, s.bytes_total, s.speed_mbs)
        .map(|e| format!(" · ETA {}", e))
        .unwrap_or_default();
    let pkg_part = if s.total_pkgs > 0 {
        format!(
            "{}/{} pkgs · {:.1}/{:.1} MiB · {:.1} MiB/s{}",
            s.done_pkgs,
            s.total_pkgs,
            s.bytes_done as f64 / (1024.0 * 1024.0),
            s.bytes_total as f64 / (1024.0 * 1024.0),
            s.speed_mbs,
            eta_str
        )
    } else if s.aur_outdated > 0 {
        format!(
            "AUR {}/{} done{}",
            s.aur_built + s.aur_cached,
            s.aur_outdated,
            if s.aur_layer_total > 0 {
                format!(" · L{}/{}", s.aur_layer_cur, s.aur_layer_total)
            } else {
                String::new()
            }
        )
    } else {
        "official + AUR".to_string()
    };
    let aur_badge = if s.total_pkgs > 0 && s.aur_outdated > 0 {
        format!(" · AUR {}/{}", s.aur_built + s.aur_cached, s.aur_outdated)
    } else {
        String::new()
    };
    let hdr_line = Line::from(vec![
        Span::styled(
            format!(" {} ", s.title),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{}{}", pkg_part, aur_badge),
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
    f.render_widget(header, header_area);

    // 2. Observability Telemetry Strip (Sparkline + Mirror/System/AUR Health)
    if let Some(ma) = metrics_area {
        let m_split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(ma);

        let cache_pct = if s.done_pkgs > 0 {
            (s.cached_pkgs as f64 / s.done_pkgs as f64) * 100.0
        } else {
            0.0
        };
        let left_m_block = Block::default()
            .title(Span::styled(
                format!(
                    " TELEMETRY · peak {:.1} MiB/s · cache {:.0}% · failovers {} ",
                    s.peak_speed_mbs, cache_pct, s.mirror_failovers
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));

        if !s.speed_history.is_empty() && s.speed_history.iter().any(|&v| v > 0) {
            let spark = Sparkline::default()
                .block(left_m_block)
                .data(&s.speed_history)
                .style(Style::default().fg(Color::Green));
            f.render_widget(spark, m_split[0]);
        } else {
            let active_nodes = s
                .nodes
                .iter()
                .filter(|n| n.status == NodeStatus::Running)
                .count();
            let done_nodes = s
                .nodes
                .iter()
                .filter(|n| n.status == NodeStatus::Done)
                .count();
            let info_p = Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(" workers: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{}", s.active_workers.max(active_nodes)),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled("  spans: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{}/{} done", done_nodes, s.nodes.len()),
                        Style::default().fg(Color::Green),
                    ),
                    Span::styled("  fail: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{}", s.failed_cnt + s.aur_failed),
                        Style::default().fg(if s.failed_cnt + s.aur_failed > 0 {
                            Color::Red
                        } else {
                            Color::DarkGray
                        }),
                    ),
                ]),
                Line::from(Span::styled(
                    " throughput sparkline activates during network fetch",
                    Style::default().fg(Color::DarkGray),
                )),
            ])
            .block(left_m_block);
            f.render_widget(info_p, m_split[0]);
        }

        // Right health panel: top mirror(s) + process RSS + system load + AUR counters
        let mut health_lines: Vec<Line> = Vec::new();
        if let Some(m) = s.top_mirrors.first() {
            let cd = if m.cooldown { " [cooldown]" } else { "" };
            health_lines.push(Line::from(vec![
                Span::styled(" mirror: ", Style::default().fg(Color::DarkGray)),
                Span::styled(trunc_chars(&m.host, 24), Style::default().fg(Color::White)),
                Span::styled(
                    format!(
                        " {:.1} MiB/s ({}ok/{}f){}",
                        m.ewma_mbs, m.downloads, m.failures, cd
                    ),
                    Style::default().fg(if m.failures > 0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
            ]));
        } else if s.aur_outdated > 0 {
            health_lines.push(Line::from(vec![
                Span::styled(" AUR: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!(
                        "built {} · cached {} · fail {} · layer {}/{}",
                        s.aur_built,
                        s.aur_cached,
                        s.aur_failed,
                        s.aur_layer_cur,
                        s.aur_layer_total.max(1)
                    ),
                    Style::default().fg(Color::Magenta),
                ),
            ]));
        } else {
            health_lines.push(Line::from(Span::styled(
                " mirrors: awaiting fetch telemetry",
                Style::default().fg(Color::DarkGray),
            )));
        }
        health_lines.push(Line::from(vec![
            Span::styled(" proc: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("RSS {:.1} MiB", s.rss_kib as f64 / 1024.0),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled("  load: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:.2} / {}c", s.load_1m, s.cpu_cores),
                Style::default().fg(Color::White),
            ),
            Span::styled("  workers: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}", s.active_workers),
                Style::default().fg(Color::Green),
            ),
        ]));

        let right_m_block = Block::default()
            .title(Span::styled(
                " SYSTEM & MIRROR HEALTH ",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        f.render_widget(
            Paragraph::new(health_lines).block(right_m_block),
            m_split[1],
        );
    }

    // 3. Main Split Panes: Left = Active NOM Tree (48%), Right = Live Waterfall Gantt (52%)
    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(main_area);

    let vis = s.visible_indices();
    let mut left_lines: Vec<Line> = Vec::new();
    let mut right_lines: Vec<Line> = Vec::new();

    let left_inner_w = split[0].width.saturating_sub(2) as usize;
    let right_inner_w = split[1].width.saturating_sub(2) as usize;
    let inner_h = split[0].height.saturating_sub(2) as usize;
    let tag_col = 8usize.min(right_inner_w / 4);
    let dur_col = 8usize;
    let bar_w = right_inner_w.saturating_sub(tag_col + dur_col + 4).max(6);

    let mid_lbl = fmt_dur_ms(total_span_ms / 2);
    let end_lbl = fmt_dur_ms(total_span_ms);
    let ruler_pad1 = (bar_w / 2).saturating_sub(2);
    let ruler_pad2 = bar_w
        .saturating_sub(2 + ruler_pad1 + mid_lbl.len() + end_lbl.len())
        .max(1);
    left_lines.push(Line::from(Span::styled(
        format!(
            " Phase & AUR Tree ({})",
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

    let mut selected_line_idx = 0usize;
    for (pos, &idx) in vis.iter().enumerate() {
        let n = &s.nodes[idx];
        let is_sel = pos == s.selected;
        if is_sel {
            selected_line_idx = left_lines.len();
        }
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

    // Synchronized scroll offset so selected row stays in view and left/right stay 1:1 aligned
    let scroll_y: u16 = if inner_h > 0 && selected_line_idx + 2 >= inner_h {
        (selected_line_idx + 2 - inner_h) as u16
    } else {
        0
    };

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

    f.render_widget(
        Paragraph::new(left_lines)
            .scroll((scroll_y, 0))
            .block(left_block),
        split[0],
    );
    f.render_widget(
        Paragraph::new(right_lines)
            .scroll((scroll_y, 0))
            .block(right_block),
        split[1],
    );

    // 4. Optional Bottom Log Peek Drawer
    if let Some(la) = log_area {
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
        f.render_widget(log_widget, la);
    }

    // 5. Footer Keybinding Strip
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
            "[m]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" telemetry  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            "[Tab]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" whisper  ", Style::default().fg(Color::DarkGray)),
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

/// Compact permanent Waterfall + Observability receipt printed into normal scrollback on TUI exit.
pub fn render_receipt(s: &UiState, cols: usize) -> String {
    if s.nodes.is_empty() {
        return String::new();
    }
    let w = cols.clamp(68, 108);
    let total_ms = s.now_ms().max(1);
    let bar_w = w.saturating_sub(42).max(16);
    let dim = "\x1b[38;5;244m";
    let bold = "\x1b[1m";
    let cyan = "\x1b[38;5;75m";
    let yellow = "\x1b[38;5;221m";
    let reset = "\x1b[0m";

    let mut out = String::new();
    out.push_str(&format!(
        "\n{bold}{} waterfall{reset} {dim}(total {}){reset}\n",
        s.title,
        fmt_dur_ms(total_ms)
    ));

    let syu_dur_ms = s
        .nodes
        .iter()
        .find(|n| n.id == "syu" && n.status != NodeStatus::Queued)
        .map(|n| n.elapsed_ms(total_ms))
        .unwrap_or(0);
    let mut top_node: Option<(&TaskNode, u64)> = None;
    let mut dominant_hook: Option<(&TaskNode, u64)> = None;
    let mut slow_mkinitcpio: Option<(&TaskNode, u64)> = None;
    let mut slowest_aur_src: Option<(&TaskNode, u64)> = None;

    for n in &s.nodes {
        if n.status == NodeStatus::Queued {
            continue;
        }
        let dur_ms = n.elapsed_ms(total_ms);
        let is_child = n.id.starts_with("alpm:") || n.id.starts_with("hook:");
        if !is_child && top_node.map(|(_, d)| dur_ms > d).unwrap_or(true) {
            top_node = Some((n, dur_ms));
        }
        if n.id.starts_with("hook:") {
            if dominant_hook.map(|(_, d)| dur_ms > d).unwrap_or(true) {
                dominant_hook = Some((n, dur_ms));
            }
            if dur_ms >= 8_000
                && n.label.to_ascii_lowercase().contains("mkinitcpio")
                && slow_mkinitcpio.map(|(_, d)| dur_ms > d).unwrap_or(true)
            {
                slow_mkinitcpio = Some((n, dur_ms));
            }
        }
        if n.id.starts_with("aur-pkg:")
            && !n.label.contains("-bin")
            && slowest_aur_src.map(|(_, d)| dur_ms > d).unwrap_or(true)
        {
            slowest_aur_src = Some((n, dur_ms));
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
        let dur = format!("{:>7}", fmt_dur_ms(dur_ms));
        out.push_str(&format!(
            "  {gcol}{glyph}{reset} {lbl} {dim}│{reset}{bar}{trail}{dim}│{reset} {dur}\n"
        ));
    }

    if let (Some((bn, _)), Some((hk, hd))) = (top_node, dominant_hook) {
        if bn.id == "syu"
            && syu_dur_ms > 0
            && hd.saturating_mul(100) >= syu_dur_ms.saturating_mul(40)
        {
            top_node = Some((hk, hd));
        }
    }

    // Actionable observability summary line (helps both user and developers)
    let mut parts: Vec<String> = Vec::new();
    if let Some((bn, d)) = top_node {
        let share = ((d as f64 / total_ms as f64) * 100.0).min(100.0);
        parts.push(format!(
            "bottleneck {} {} ({:.0}%)",
            bn.tag, bn.label, share
        ));
    }
    if s.peak_speed_mbs > 0.0 {
        let cache_pct = if s.done_pkgs > 0 {
            (s.cached_pkgs as f64 / s.done_pkgs as f64) * 100.0
        } else {
            0.0
        };
        parts.push(format!(
            "peak {:.1} MiB/s · cache {:.0}% · failovers {}",
            s.peak_speed_mbs, cache_pct, s.mirror_failovers
        ));
    }
    if s.aur_outdated > 0 {
        parts.push(format!(
            "AUR {} built/{} cached/{} fail",
            s.aur_built, s.aur_cached, s.aur_failed
        ));
    }
    if s.peak_rss_kib > 0 {
        parts.push(format!(
            "peak RSS {:.1} MiB",
            s.peak_rss_kib as f64 / 1024.0
        ));
    }
    if !parts.is_empty() {
        out.push_str(&format!(
            "  {cyan}obs{reset} {dim}│{reset} {}\n",
            parts.join(" · ")
        ));
    }
    if s.mirror_failovers >= 2 {
        out.push_str(&format!(
            "  {yellow}tip{reset} {dim}│{reset} {} mirror failovers observed — run `sudo pacbolt mirrors --apply` to refresh slow/flaky mirrors\n",
            s.mirror_failovers
        ));
    } else if let Some((hk, d)) = slow_mkinitcpio {
        out.push_str(&format!(
            "  {yellow}tip{reset} {dim}│{reset} {} spent {} — check /etc/mkinitcpio.conf (COMPRESSION=\"zstd\", COMPRESSION_OPTIONS=(-T0))\n",
            hk.label,
            fmt_dur_ms(d)
        ));
    } else if let Some((slow_aur, d)) = slowest_aur_src {
        if d >= 25_000 {
            out.push_str(&format!(
                "  {yellow}tip{reset} {dim}│{reset} {} spent {} building from source — check `pacbolt aur --bin-alts` for prebuilt -bin faster updates\n",
                slow_aur.label,
                fmt_dur_ms(d)
            ));
        }
    }
    if !s.ledger_note.is_empty() {
        out.push_str(&format!("  {dim}{}{reset}\n", s.ledger_note));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn ratatui_split_pane_with_telemetry_and_aur_renders_clean_aligned_cells() {
        let mut s = UiState::new("pacbolt update");
        s.total_pkgs = 18;
        s.done_pkgs = 14;
        s.cached_pkgs = 4;
        s.bytes_done = 100 * 1024 * 1024;
        s.bytes_total = 140 * 1024 * 1024;
        s.speed_mbs = 19.4;
        s.peak_speed_mbs = 24.8;
        s.speed_history = vec![40, 120, 180, 248, 194];
        s.mirror_failovers = 2;
        s.active_workers = 6;
        s.top_mirrors = vec![LiveMirror {
            host: "geo.mirror.pkgbuild.com".to_string(),
            custom_repo: None,
            downloads: 10,
            failures: 0,
            ewma_mbs: 21.3,
            cooldown: false,
        }];
        s.aur_outdated = 2;
        s.aur_built = 1;
        s.aur_layer_cur = 1;
        s.aur_layer_total = 2;
        s.ledger_note = "metrics saved -> pacbolt metrics".to_string();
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
            parent_id: None,
        });
        s.nodes.push(TaskNode {
            id: "aur-pkg:paru-bin".to_string(),
            tag: "[L1:aur]".to_string(),
            label: "paru-bin 2.0→2.1".to_string(),
            detail: "build() · compiling...".to_string(),
            status: NodeStatus::Running,
            accent: Accent::Magenta,
            start_ms: Some(1200),
            end_ms: None,
            logs: vec!["==> Starting build()...".to_string()],
            parent_id: None,
        });
        s.show_logs = true;
        s.selected = 1;

        let backend = TestBackend::new(112, 30);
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
        assert!(text.contains("TELEMETRY"));
        assert!(text.contains("SYSTEM & MIRROR HEALTH"));
        assert!(text.contains("ACTIVE NOM TREE"));
        assert!(text.contains("LIVE WATERFALL"));
        assert!(text.contains("LOG PEEK"));
        assert!(text.contains("paru-bin"));

        // Exact rounded corner alignment on header and telemetry blocks
        assert_eq!(buf[(0, 0)].symbol(), "╭");
        assert_eq!(buf[(111, 0)].symbol(), "╮");
        assert_eq!(buf[(0, 2)].symbol(), "╰");
        assert_eq!(buf[(111, 2)].symbol(), "╯");
        assert_eq!(buf[(0, 3)].symbol(), "╭");
        assert_eq!(buf[(111, 3)].symbol(), "╮");

        let receipt = render_receipt(&s, 96);
        assert!(receipt.contains("pacbolt update waterfall"));
        assert!(receipt.contains("paru-bin"));
        assert!(receipt.contains("obs"));
        assert!(receipt.contains("tip"));
    }
}
