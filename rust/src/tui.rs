use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
    fn fg(self) -> &'static str {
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

struct TermRawGuard {
    orig: Option<libc::termios>,
    in_alt: bool,
}

impl TermRawGuard {
    fn enter() -> Self {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        let saved = if unsafe { libc::tcgetattr(0, &mut orig) } == 0 {
            let mut raw = orig;
            // Keep ISIG enabled so Ctrl-C still delivers SIGINT cleanly.
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 0;
            let _ = unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) };
            Some(orig)
        } else {
            None
        };
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        let _ = out.flush();
        Self {
            orig: saved,
            in_alt: true,
        }
    }

    fn leave(&mut self) {
        if self.in_alt {
            let mut out = io::stdout();
            let _ = out.write_all(b"\x1b[?25h\x1b[?1049l\x1b[0m");
            let _ = out.flush();
            self.in_alt = false;
        }
        if let Some(orig) = self.orig.take() {
            let _ = unsafe { libc::tcsetattr(0, libc::TCSANOW, &orig) };
        }
    }
}

impl Drop for TermRawGuard {
    fn drop(&mut self) {
        self.leave();
    }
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

fn terminal_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (100, 28)
    }
}

fn poll_key(timeout_ms: i32) -> Option<u8> {
    let mut pfd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
        let mut buf = [0u8; 8];
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            if buf[0] == 0x1b && n >= 3 && buf[1] == b'[' {
                return match buf[2] {
                    b'A' => Some(b'k'),
                    b'B' => Some(b'j'),
                    _ => None,
                };
            }
            return Some(buf[0]);
        }
    }
    None
}

pub struct UpdateUi {
    interactive: bool,
    state: Arc<Mutex<UiState>>,
    stop: Arc<AtomicBool>,
    term_guard: Mutex<Option<TermRawGuard>>,
    render_thread: Mutex<Option<JoinHandle<()>>>,
}

impl UpdateUi {
    pub fn start(cancel: &Cancel, interactive: bool) -> Arc<Self> {
        let state = Arc::new(Mutex::new(UiState::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let term_guard = if interactive {
            Mutex::new(Some(TermRawGuard::enter()))
        } else {
            Mutex::new(None)
        };
        let ui = Arc::new(Self {
            interactive,
            state: state.clone(),
            stop: stop.clone(),
            term_guard,
            render_thread: Mutex::new(None),
        });
        if interactive {
            let st = state;
            let stop_flag = stop;
            let cancel_clone = cancel.clone();
            let handle = thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) && !cancel_clone.is_cancelled() {
                    let is_suspended = {
                        let s = st.lock().unwrap();
                        s.suspended
                    };
                    if is_suspended {
                        thread::sleep(Duration::from_millis(60));
                        continue;
                    }
                    if let Some(ch) = poll_key(75) {
                        let mut s = st.lock().unwrap();
                        let vis_len = s.visible_indices().len();
                        match ch {
                            b'j' => {
                                if vis_len > 0 && s.selected + 1 < vis_len {
                                    s.selected += 1;
                                }
                            }
                            b'k' => {
                                if s.selected > 0 {
                                    s.selected -= 1;
                                }
                            }
                            b'\r' | b'\n' | b'l' => {
                                s.show_logs = !s.show_logs;
                            }
                            b'\t' => {
                                s.show_done = !s.show_done;
                                s.clamp_selected();
                            }
                            b'q' | 3 => {
                                cancel_clone.cancel();
                                break;
                            }
                            _ => {}
                        }
                    }
                    let frame = {
                        let mut s = st.lock().unwrap();
                        if s.suspended {
                            None
                        } else {
                            s.tick = s.tick.wrapping_add(1);
                            let (cols, rows) = terminal_size();
                            Some(render_frame(&s, cols, rows))
                        }
                    };
                    if let Some(buf) = frame {
                        let mut out = io::stdout();
                        let _ = out.write_all(buf.as_bytes());
                        let _ = out.flush();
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
        // Auto-focus the newly active node in Whisper style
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

    /// Cleanly exit alt-screen and restore cooked terminal so interactive tools
    /// (sudo fingerprint prompt, pacman -Syu, PKGBUILD review, paru/yay) own the TTY.
    pub fn suspend(&self, banner: &str) {
        if !self.interactive {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            s.suspended = true;
        }
        thread::sleep(Duration::from_millis(20));
        if let Some(mut guard) = self.term_guard.lock().unwrap().take() {
            guard.leave();
        }
        if !banner.is_empty() {
            println!("\x1b[38;5;75m==>\x1b[0m \x1b[1m{}\x1b[0m", banner);
            let _ = io::stdout().flush();
        }
    }

    /// Re-enter the Split-Pane TUI after an interactive subprocess completes.
    pub fn resume(&self) {
        if !self.interactive {
            return;
        }
        *self.term_guard.lock().unwrap() = Some(TermRawGuard::enter());
        let mut s = self.state.lock().unwrap();
        s.suspended = false;
    }

    /// Shut down the TUI and print a permanent Waterfall + Timing receipt in normal scrollback.
    pub fn finish(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.render_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(mut guard) = self.term_guard.lock().unwrap().take() {
            guard.leave();
        }
        if self.interactive {
            let s = self.state.lock().unwrap();
            let (cols, _) = terminal_size();
            print!("{}", render_receipt(&s, cols));
            let _ = io::stdout().flush();
        }
    }
}

impl Drop for UpdateUi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut guard) = self.term_guard.lock().unwrap().take() {
            guard.leave();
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

fn status_glyph(status: NodeStatus, tick: u64) -> (&'static str, &'static str) {
    const SPIN: [&str; 4] = ["⠋", "⠙", "⠸", "⠴"];
    match status {
        NodeStatus::Queued => ("◌", "\x1b[38;5;244m"),
        NodeStatus::Running => (SPIN[(tick as usize) % SPIN.len()], "\x1b[38;5;75m"),
        NodeStatus::Done => ("✓", "\x1b[38;5;78m"),
        NodeStatus::Warn => ("!", "\x1b[38;5;221m"),
        NodeStatus::Failed => ("✗", "\x1b[38;5;203m"),
    }
}

/// Pure function rendering one Split-Pane Gantt + NOM Tree frame (easy to unit-test!).
pub fn render_frame(s: &UiState, cols: usize, rows: usize) -> String {
    let w = cols.max(64);
    let h = rows.max(14);
    let inner_w = w.saturating_sub(2);
    let left_w = ((inner_w * 48) / 100).max(30);
    let right_w = inner_w.saturating_sub(left_w + 1).max(24);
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

    let dim = "\x1b[38;5;244m";
    let bold = "\x1b[1m";
    let reset = "\x1b[0m";
    let cyan = "\x1b[38;5;75m";
    let green = "\x1b[38;5;78m";
    let sel_bg = "\x1b[48;5;236m";

    let mut out = String::with_capacity(w * h * 2);
    out.push_str("\x1b[H\x1b[2J");

    // Top border
    out.push_str(&format!("{dim}┌{}┐{reset}\r\n", "─".repeat(inner_w)));

    // Header row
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
        format!(" · {} AUR", s.aur_outdated)
    } else {
        String::new()
    };
    let left_hdr = format!(" ⚡ pacbolt update  {}{}", pkg_part, aur_part);
    let right_hdr = format!("elapsed {} ", fmt_dur_ms(now_ms));
    let hdr_gap = inner_w
        .saturating_sub(left_hdr.chars().count() + right_hdr.chars().count())
        .max(1);
    out.push_str(&format!(
        "{dim}│{reset}{bold}{cyan}{}{reset}{}{green}{}{reset}{dim}│{reset}\r\n",
        trunc_chars(
            &left_hdr,
            inner_w.saturating_sub(right_hdr.chars().count() + 1)
        ),
        " ".repeat(hdr_gap),
        right_hdr
    ));

    // Split divider
    out.push_str(&format!(
        "{dim}├{}┬{}┤{reset}\r\n",
        "─".repeat(left_w),
        "─".repeat(right_w)
    ));

    // Column headers
    let mode_tag = if s.show_done { "ALL" } else { "WHISPER" };
    let l_title = pad_right(&format!(" ACTIVE NOM TREE ({})", mode_tag), left_w);
    let r_title = pad_right(
        &format!(" LIVE WATERFALL (0s → {})", fmt_dur_ms(total_span_ms)),
        right_w,
    );
    out.push_str(&format!(
        "{dim}│{bold}{}{reset}{dim}│{bold}{}{reset}{dim}│{reset}\r\n",
        l_title, r_title
    ));

    // Log drawer height
    let log_rows = if s.show_logs && h >= 18 { 6 } else { 0 };
    let body_rows = h.saturating_sub(6 + if log_rows > 0 { log_rows + 2 } else { 0 });

    let vis = s.visible_indices();
    let mut rendered_rows = 0usize;

    let label_col = 10usize.min(right_w / 3);
    let bar_w = right_w.saturating_sub(label_col + 10).max(8);

    for (pos, &idx) in vis.iter().enumerate() {
        if rendered_rows >= body_rows {
            break;
        }
        let n = &s.nodes[idx];
        let is_sel = pos == s.selected;
        let (glyph, gcol) = status_glyph(n.status, s.tick);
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
        let left_text_w = left_w.saturating_sub(dur_str.len() + 7);
        let title_str = format!("{} {}", n.tag, n.label);
        let left_pad = pad_right(&title_str, left_text_w);
        let bg = if is_sel { sel_bg } else { "" };

        // Right waterfall bar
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
        let right_bar = format!(
            "{}{}{}{}",
            " ".repeat(start_col),
            n.accent.fg(),
            bar_ch.repeat(span_cols),
            reset
        );
        let right_trail = " ".repeat(bar_w.saturating_sub(start_col + span_cols));
        let short_tag = pad_right(n.tag.trim_matches(|c| c == '[' || c == ']'), label_col);
        let dur_pad = format!("{:>7}", dur_str);

        out.push_str(&format!(
            "{dim}│{reset}{bg} {dim}{}{reset}{bg} {gcol}{}{reset}{bg} {} {dim}{}{reset}{bg} {reset}{dim}│{reset}{bg} {dim}{}{reset}{bg} {}{} {dim}{}{reset}{bg} {reset}{dim}│{reset}\r\n",
            branch, glyph, left_pad, dur_str, short_tag, right_bar, right_trail, dur_pad
        ));
        rendered_rows += 1;

        // Show sub-detail line for running / selected / warn / failed nodes
        if rendered_rows < body_rows
            && !n.detail.is_empty()
            && (is_sel
                || n.status == NodeStatus::Running
                || n.status == NodeStatus::Warn
                || n.status == NodeStatus::Failed)
        {
            let pipe = if pos + 1 == vis.len() { "  " } else { "│ " };
            let detail_w = left_w.saturating_sub(6);
            let det = pad_right(&n.detail, detail_w);
            let r_blank = " ".repeat(right_w);
            out.push_str(&format!(
                "{dim}│{reset} {dim}{} └─ {}{reset} {dim}│{}{reset}{dim}│{reset}\r\n",
                pipe, det, r_blank
            ));
            rendered_rows += 1;
        }
    }

    // Pad remaining split body rows
    while rendered_rows < body_rows {
        out.push_str(&format!(
            "{dim}│{}│{}│{reset}\r\n",
            " ".repeat(left_w),
            " ".repeat(right_w)
        ));
        rendered_rows += 1;
    }

    // Optional log peek drawer
    if log_rows > 0 {
        out.push_str(&format!(
            "{dim}├{}┴{}┤{reset}\r\n",
            "─".repeat(left_w),
            "─".repeat(right_w)
        ));
        let sel_node = vis.get(s.selected).and_then(|&i| s.nodes.get(i));
        let hdr_lbl = match sel_node {
            Some(n) => format!(" LOG PEEK · {} {} ({} lines)", n.tag, n.label, n.logs.len()),
            None => " LOG PEEK · (no active node)".to_string(),
        };
        out.push_str(&format!(
            "{dim}│{bold}{}{reset}{dim}│{reset}\r\n",
            pad_right(&hdr_lbl, inner_w)
        ));
        let lines: Vec<&str> = match sel_node {
            Some(n) => {
                let skip = n.logs.len().saturating_sub(log_rows);
                n.logs[skip..].iter().map(|l| l.as_str()).collect()
            }
            None => Vec::new(),
        };
        for i in 0..log_rows {
            let line = lines.get(i).copied().unwrap_or("");
            out.push_str(&format!(
                "{dim}│{reset} {} {dim}│{reset}\r\n",
                pad_right(line, inner_w.saturating_sub(2))
            ));
        }
        out.push_str(&format!("{dim}├{}┤{reset}\r\n", "─".repeat(inner_w)));
    } else {
        out.push_str(&format!(
            "{dim}├{}┴{}┤{reset}\r\n",
            "─".repeat(left_w),
            "─".repeat(right_w)
        ));
    }

    // Footer keybindings
    let footer = pad_right(
        " [j/k ↑↓] select   [Enter/l] peek log   [Tab] toggle whisper   [q/Ctrl-C] cancel",
        inner_w,
    );
    out.push_str(&format!("{dim}│{}{reset}{dim}│{reset}\r\n", footer));
    out.push_str(&format!("{dim}└{}┘{reset}", "─".repeat(inner_w)));
    out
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
        "\n{bold}⚡ pacbolt update waterfall{reset} {dim}(total {}){reset}\n",
        fmt_dur_ms(total_ms)
    ));
    for n in &s.nodes {
        if n.status == NodeStatus::Queued {
            continue;
        }
        let (glyph, gcol) = status_glyph(n.status, 0);
        let st_ms = n.start_ms.unwrap_or(total_ms);
        let st_c = ((st_ms as f64 / total_ms as f64) * bar_w as f64) as usize;
        let en_ms = n.end_ms.unwrap_or(total_ms).max(st_ms);
        let en_c = (((en_ms as f64 / total_ms as f64) * bar_w as f64).ceil() as usize).min(bar_w);
        let sc = st_c.min(bar_w.saturating_sub(1));
        let sp = en_c.saturating_sub(sc).max(1).min(bar_w - sc);
        let bar = format!(
            "{}{}{}{}",
            " ".repeat(sc),
            n.accent.fg(),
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

    #[test]
    fn render_split_pane_and_receipt_contains_tree_and_waterfall() {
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
        let frame = render_frame(&s, 110, 26);
        assert!(frame.contains("pacbolt update"));
        assert!(frame.contains("ACTIVE NOM TREE"));
        assert!(frame.contains("LIVE WATERFALL"));
        assert!(frame.contains("LOG PEEK"));
        assert!(frame.contains("isolated DB"));
        assert!(frame.contains("multi-mirror"));

        let receipt = render_receipt(&s, 90);
        assert!(receipt.contains("pacbolt update waterfall"));
        assert!(receipt.contains("[sync]"));
        assert!(receipt.contains("[fetch]"));
    }
}
