use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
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
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget, Wrap};
use ratatui::{Frame, Terminal};

use crate::gfx::{
    self, GfxPhaseKind, PhaseSegment, RendererMode, Rgb, TerminalCaps, WaterfallCanvasSpec,
    WaterfallSpanSpec,
};
use crate::metrics::{current_rss_kib, system_load_1m, AurPkgMetric, SpanRecord};
use crate::ui_proto::{
    self, ExternalUiSession, MirrorProto, NdjsonSink, TraceRecorder, UiEvent, UiMode,
    PROTOCOL_VERSION,
};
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

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(NodeStatus::Queued),
            "running" => Some(NodeStatus::Running),
            "done" => Some(NodeStatus::Done),
            "warn" => Some(NodeStatus::Warn),
            "failed" => Some(NodeStatus::Failed),
            _ => None,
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
    pub fn as_str(self) -> &'static str {
        match self {
            Accent::Cyan => "cyan",
            Accent::Green => "green",
            Accent::Orange => "orange",
            Accent::Amber => "amber",
            Accent::Magenta => "magenta",
            Accent::Red => "red",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cyan" => Some(Accent::Cyan),
            "green" => Some(Accent::Green),
            "orange" => Some(Accent::Orange),
            "amber" => Some(Accent::Amber),
            "magenta" => Some(Accent::Magenta),
            "red" => Some(Accent::Red),
            _ => None,
        }
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseKind {
    Metadata,
    VerifySource,
    Build,
    Package,
    Install,
    Generic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanPhase {
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub kind: PhaseKind,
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
    pub phases: Vec<SpanPhase>,
    pub speed_timeline: Vec<(u64, u64)>, // (timestamp_ms, KiB/s sample) capped at 128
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

fn classify_node_phase(id: &str, detail: &str) -> PhaseKind {
    let d = detail.to_lowercase();
    let id_l = id.to_lowercase();
    let is_metadata_id =
        id_l == "sync" || id_l == "plan" || id_l == "aur-check" || id_l.starts_with("aur-check");
    let is_install_id =
        id_l == "syu" || id_l.starts_with("alpm:") || id_l.starts_with("aur-install");
    if is_metadata_id {
        PhaseKind::Metadata
    } else if is_install_id {
        PhaseKind::Install
    } else if d.contains("verifysource")
        || d.contains("retrieving sources")
        || d.contains("validating checksums")
        || d.contains("extracting sources")
    {
        PhaseKind::VerifySource
    } else if d.contains("prepare()")
        || d.contains("build()")
        || d.contains("check()")
        || d.contains("pkgver()")
        || d.contains("fakeroot")
        || d.contains("build ·")
        || d.contains("compiling")
    {
        PhaseKind::Build
    } else if d.contains("package()")
        || d.contains("tidying")
        || d.contains("creating .pkg.tar")
        || d.contains("finished making")
    {
        PhaseKind::Package
    } else {
        PhaseKind::Generic
    }
}

fn record_node_phase(n: &mut TaskNode, now_ms: u64, kind: PhaseKind) {
    let mut boundary = now_ms;
    if let Some(last) = n.phases.last_mut() {
        if last.end_ms.is_none() && last.kind == kind {
            return;
        }
        boundary = now_ms
            .max(last.start_ms)
            .max(last.end_ms.unwrap_or(last.start_ms));
        if last.end_ms.is_none() {
            last.end_ms = Some(boundary);
        }
    }
    if n.phases.len() >= PHASE_CAP {
        n.phases.remove(0);
    }
    n.phases.push(SpanPhase {
        start_ms: boundary,
        end_ms: None,
        kind,
    });
}

fn close_node_phases(n: &mut TaskNode, now_ms: u64) {
    if let Some(last) = n.phases.last_mut() {
        if last.end_ms.is_none() {
            last.end_ms = Some(now_ms.max(last.start_ms));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishKind {
    Complete,
    UpToDate,
    Failed,
}

impl FinishKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FinishKind::Complete => "complete",
            FinishKind::UpToDate => "up_to_date",
            FinishKind::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinishOutcome {
    pub success: bool,
    pub up_to_date: bool,
    pub error: String,
    pub official_downloaded: usize,
    pub official_cached: usize,
    pub official_failed: usize,
    pub bytes_downloaded: i64,
    pub mirror_failovers: usize,
    pub pacman_pkg_ops: usize,
    pub pacman_txn_ms: u64,
    pub aur_foreign: usize,
    pub aur_outdated: usize,
    pub aur_built: usize,
    pub aur_cached: usize,
    pub aur_failed: usize,
    pub no_install: bool,
}

impl FinishOutcome {
    pub fn kind(&self) -> FinishKind {
        if !self.success {
            FinishKind::Failed
        } else if self.up_to_date {
            FinishKind::UpToDate
        } else {
            FinishKind::Complete
        }
    }
}

const SPEED_HISTORY_CAP: usize = 256;
const SPEED_TIMELINE_CAP: usize = 512;
const NODE_SPEED_TIMELINE_CAP: usize = 128;
const PHASE_CAP: usize = 64;
const SPEED_KIB_PER_MIB: f64 = 1024.0;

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
    pub fetch_active: bool,
    pub speed_history: Vec<u64>, // throughput samples in KiB/s (1024 = 1.0 MiB/s) for Braille chart
    pub speed_timeline: Vec<(u64, u64)>, // (timestamp_ms, KiB/s sample) for measured waveform bars
    pub active_workers: usize,
    pub mirror_failovers: usize,
    pub top_mirrors: Vec<LiveMirror>,
    pub aur_packages: Vec<AurPkgMetric>,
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
    pub collapsed: HashSet<String>,
    pub selected: usize,
    pub show_logs: bool,
    pub show_done: bool,
    pub show_metrics: bool,
    pub zoom_selected: bool,
    pub suspended: bool,
    pub tick: u64,
    pub finished_ms: Option<u64>,
    pub finish_outcome: Option<FinishOutcome>,
    pub caps: TerminalCaps,
    pub prefer_kitty: bool,
    pub kitty_active: bool,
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
            fetch_active: false,
            speed_history: Vec::new(),
            speed_timeline: Vec::new(),
            active_workers: 0,
            mirror_failovers: 0,
            top_mirrors: Vec::new(),
            aur_packages: Vec::new(),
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
            collapsed: HashSet::new(),
            selected: 0,
            show_logs: false,
            show_done: true,
            show_metrics: true,
            zoom_selected: false,
            suspended: false,
            tick: 0,
            finished_ms: None,
            finish_outcome: None,
            caps: TerminalCaps::default(),
            prefer_kitty: false,
            kitty_active: false,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.finished_ms
            .unwrap_or_else(|| self.started_at.elapsed().as_millis() as u64)
    }

    pub fn is_finished(&self) -> bool {
        self.finished_ms.is_some() || self.finish_outcome.is_some()
    }

    fn node_idx_by_id(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == id)
    }

    fn node_depth(&self, id: &str) -> usize {
        let mut depth = 0usize;
        let mut cur = self
            .node_idx_by_id(id)
            .and_then(|i| self.nodes[i].parent_id.clone());
        let mut guard = 0usize;
        while let Some(pid) = cur {
            if guard >= self.nodes.len() {
                break;
            }
            guard += 1;
            depth += 1;
            cur = self
                .node_idx_by_id(&pid)
                .and_then(|i| self.nodes[i].parent_id.clone());
        }
        depth
    }

    fn has_children_in_state(&self, id: &str) -> bool {
        self.nodes
            .iter()
            .any(|n| n.parent_id.as_deref() == Some(id))
    }

    fn child_count_in_state(&self, id: &str) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.parent_id.as_deref() == Some(id))
            .count()
    }

    fn is_hidden_by_ancestor_collapse(&self, id: &str) -> bool {
        if self.collapsed.is_empty() {
            return false;
        }
        let mut cur = self
            .node_idx_by_id(id)
            .and_then(|i| self.nodes[i].parent_id.clone());
        let mut guard = 0usize;
        while let Some(pid) = cur {
            if guard >= self.nodes.len() {
                break;
            }
            guard += 1;
            if self.collapsed.contains(&pid) {
                return true;
            }
            cur = self
                .node_idx_by_id(&pid)
                .and_then(|i| self.nodes[i].parent_id.clone());
        }
        false
    }

    fn descendant_ids(&self, id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(id.to_string());
        let mut stack: Vec<String> = vec![id.to_string()];
        while let Some(parent) = stack.pop() {
            for n in &self.nodes {
                if n.parent_id.as_deref() == Some(parent.as_str()) && seen.insert(n.id.clone()) {
                    out.push(n.id.clone());
                    stack.push(n.id.clone());
                }
            }
        }
        out
    }

    fn collect_visible_subtree(&self, idx: usize, seen: &mut HashSet<usize>, out: &mut Vec<usize>) {
        if !seen.insert(idx) {
            return;
        }
        let n = &self.nodes[idx];
        if self.show_done || n.status != NodeStatus::Done {
            out.push(idx);
        }
        if self.collapsed.contains(&n.id) {
            return;
        }
        for (ci, child) in self.nodes.iter().enumerate() {
            if child.parent_id.as_deref() == Some(n.id.as_str()) {
                self.collect_visible_subtree(ci, seen, out);
            }
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut seen: HashSet<usize> = HashSet::new();
        for (i, n) in self.nodes.iter().enumerate() {
            let parent_present = n
                .parent_id
                .as_deref()
                .is_some_and(|pid| self.node_idx_by_id(pid).is_some());
            if !parent_present {
                self.collect_visible_subtree(i, &mut seen, &mut out);
            }
        }
        out.retain(|&i| !self.is_hidden_by_ancestor_collapse(&self.nodes[i].id));
        out
    }

    fn clamp_selected(&mut self) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            self.selected = 0;
        } else if self.selected >= vis.len() {
            self.selected = vis.len() - 1;
        }
    }

    fn anchor_selection(&mut self, prev_id: Option<&str>) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            self.selected = 0;
            return;
        }
        if let Some(pid) = prev_id {
            if let Some(pos) = vis.iter().position(|&i| self.nodes[i].id == pid) {
                self.selected = pos;
                return;
            }
            let mut cur = self
                .nodes
                .iter()
                .find(|n| n.id == pid)
                .and_then(|n| n.parent_id.clone());
            let mut guard = 0usize;
            while let Some(aid) = cur {
                if guard >= self.nodes.len() {
                    break;
                }
                guard += 1;
                if let Some(pos) = vis.iter().position(|&i| self.nodes[i].id == aid) {
                    self.selected = pos;
                    return;
                }
                cur = self
                    .nodes
                    .iter()
                    .find(|n| n.id == aid)
                    .and_then(|n| n.parent_id.clone());
            }
        }
        self.clamp_selected();
    }

    fn set_collapsed_preserving_selection(&mut self, id: &str, collapsed: bool) {
        let prev_id = self
            .visible_indices()
            .get(self.selected)
            .map(|&i| self.nodes[i].id.clone());
        if collapsed {
            self.collapsed.insert(id.to_string());
        } else {
            self.collapsed.remove(id);
        }
        self.anchor_selection(prev_id.as_deref());
    }
}

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: std::sync::Once = std::sync::Once::new();

const KITTY_TELEMETRY_IDS: [u32; 2] = [0x101001, 0x101002];
const KITTY_WATERFALL_IDS: [u32; 2] = [0x101011, 0x101012];
const KITTY_ALL_IMAGE_IDS: [u32; 4] = [0x101001, 0x101002, 0x101011, 0x101012];

fn env_in_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

fn write_stdout_raw(bytes: &str) {
    let mut out = io::stdout();
    let _ = out.write_all(bytes.as_bytes());
    let _ = out.flush();
}

fn kitty_cleanup_sequence() -> String {
    gfx::encode_kitty_delete_all_ids(&KITTY_ALL_IMAGE_IDS, env_in_tmux())
}

fn live_frame_wrappers(sync_output: bool, raw: &str) -> (String, &'static str) {
    if sync_output {
        (format!("{}{}", gfx::SYNC_START, raw), gfx::SYNC_END)
    } else {
        (raw.to_string(), "")
    }
}

fn install_panic_restore_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // panic="abort" in release still runs the hook even though Drop does not.
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                let mut out = io::stdout();
                if KITTY_ACTIVE.swap(false, Ordering::SeqCst) {
                    let cleanup = kitty_cleanup_sequence();
                    let _ = out.write_all(cleanup.as_bytes());
                }
                // Never leave the terminal stuck in DEC 2026 synchronized update mode.
                let _ = out.write_all(gfx::SYNC_END.as_bytes());
                let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
                let _ = out.flush();
                let _ = disable_raw_mode();
            }
            prev(info);
        }));
    });
}

type RatatuiTerm = Terminal<CrosstermBackend<io::Stdout>>;

fn enter_terminal() -> io::Result<RatatuiTerm> {
    install_panic_restore_hook();
    enable_raw_mode()?;
    TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
    KITTY_ACTIVE.store(false, Ordering::SeqCst);
    let mut stdout = io::stdout();
    if let Err(e) = stdout.execute(EnterAlternateScreen) {
        let _ = disable_raw_mode();
        let _ = stdout.flush();
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        return Err(e);
    }
    let backend = CrosstermBackend::new(stdout);
    let mut term = match Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            let _ = io::stdout().execute(LeaveAlternateScreen);
            let _ = disable_raw_mode();
            let _ = io::stdout().flush();
            TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    if let Err(e) = term.hide_cursor().and_then(|_| term.clear()) {
        let _ = io::stdout().execute(crossterm::cursor::Show);
        let _ = io::stdout().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
        let _ = io::stdout().flush();
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        return Err(e);
    }
    Ok(term)
}

fn leave_terminal(term: &mut RatatuiTerm) {
    if KITTY_ACTIVE.swap(false, Ordering::SeqCst) {
        let cleanup = kitty_cleanup_sequence();
        if !cleanup.is_empty() {
            let _ = io::stdout().write_all(cleanup.as_bytes());
        }
    }
    let _ = term.show_cursor();
    let _ = term.backend_mut().execute(LeaveAlternateScreen);
    let _ = disable_raw_mode();
    let _ = io::stdout().flush();
    TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
}

// Abstraction so unit tests can verify cancel/resume/drop terminal lifecycle without a TTY.
trait TerminalBackend: Send {
    fn draw_state(&mut self, snapshot: &UiState);
    fn restore(&mut self);
}

struct RatatuiBackend {
    term: RatatuiTerm,
    transmitted_ids: Vec<u32>,
}

impl TerminalBackend for RatatuiBackend {
    fn draw_state(&mut self, snapshot: &UiState) {
        let area = match self.term.size() {
            Ok(size) => Rect::new(0, 0, size.width, size.height),
            Err(_) => Rect::new(0, 0, 0, 0),
        };
        let plan = compute_render_plan(area, snapshot);
        let mut raw = String::new();
        let mut new_ids: Vec<u32> = Vec::new();
        // Delete old ids first (including a reused id), then transmit the new
        // ping-pong frame; all inside the same DEC 2026 sync frame.
        for old in &self.transmitted_ids {
            raw.push_str(&gfx::encode_kitty_delete(*old, snapshot.caps.in_tmux));
        }
        if snapshot.kitty_active {
            for target in plan.targets() {
                new_ids.push(target.image_id);
                raw.push_str(&gfx::encode_kitty_transmit(
                    target.image_id,
                    target.rect.width,
                    target.rect.height,
                    &target.canvas,
                    snapshot.caps.in_tmux,
                ));
            }
        }
        self.transmitted_ids = new_ids;
        KITTY_ACTIVE.store(!self.transmitted_ids.is_empty(), Ordering::SeqCst);

        let (pre, post) = live_frame_wrappers(snapshot.caps.sync_output, &raw);
        if !pre.is_empty() {
            write_stdout_raw(&pre);
        }
        let _ = self.term.draw(|f| draw_ui_with_plan(f, snapshot, &plan));
        if !post.is_empty() {
            write_stdout_raw(post);
        }
    }

    fn restore(&mut self) {
        self.transmitted_ids.clear();
        leave_terminal(&mut self.term);
    }
}

trait TerminalFactory: Send + Sync {
    fn enter(&self) -> io::Result<Box<dyn TerminalBackend>>;
    fn probe_caps(&self) -> TerminalCaps {
        TerminalCaps::default()
    }
}

struct RealTerminalFactory {
    mode: RendererMode,
    caps: std::sync::OnceLock<TerminalCaps>,
}

impl RealTerminalFactory {
    fn new(mode: RendererMode) -> Self {
        Self {
            mode,
            caps: std::sync::OnceLock::new(),
        }
    }
}

impl TerminalFactory for RealTerminalFactory {
    fn enter(&self) -> io::Result<Box<dyn TerminalBackend>> {
        enter_terminal().map(|t| {
            Box::new(RatatuiBackend {
                term: t,
                transmitted_ids: Vec::new(),
            }) as Box<dyn TerminalBackend>
        })
    }

    fn probe_caps(&self) -> TerminalCaps {
        *self
            .caps
            .get_or_init(|| gfx::probe_terminal_caps(self.mode))
    }
}

pub fn resolve_update_ui_mode(
    plain: bool,
    cli_ui: Option<&str>,
    env_ui: Option<&str>,
) -> Result<UiMode, String> {
    if plain {
        if let Some(raw) = cli_ui {
            let mode = ui_proto::resolve_ui_mode(Some(raw), env_ui)?;
            if mode != UiMode::Builtin {
                return Err(format!(
                    "--plain cannot be combined with --ui {} (plain text output and pluggable UI modes are mutually exclusive)",
                    raw
                ));
            }
        }
        return Ok(UiMode::Builtin);
    }
    ui_proto::resolve_ui_mode(cli_ui, env_ui)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    None,
    Redraw,
    CancelRun,
    ExitConfirm,
}

pub(crate) fn parse_env_truthy(val: Option<&str>) -> bool {
    match val.map(str::trim) {
        Some(v) => v == "1" || v.eq_ignore_ascii_case("true"),
        None => false,
    }
}

fn should_hold_on_finish(interactive: bool, cancelled: bool, no_hold_env: Option<&str>) -> bool {
    interactive && !cancelled && !parse_env_truthy(no_hold_env)
}

fn handle_key_event(s: &mut UiState, code: KeyCode, modifiers: KeyModifiers) -> KeyAction {
    let completed = s.is_finished();
    let vis_len = s.visible_indices().len();
    match code {
        KeyCode::Char('c' | 'C') if modifiers.contains(KeyModifiers::CONTROL) => {
            if completed {
                KeyAction::ExitConfirm
            } else {
                KeyAction::CancelRun
            }
        }
        KeyCode::Char('q') => {
            if completed {
                KeyAction::ExitConfirm
            } else {
                KeyAction::CancelRun
            }
        }
        KeyCode::Esc if completed => KeyAction::ExitConfirm,
        KeyCode::Enter => {
            if completed {
                KeyAction::ExitConfirm
            } else {
                s.show_logs = !s.show_logs;
                KeyAction::Redraw
            }
        }
        KeyCode::Char('j') | KeyCode::Down => {
            if vis_len > 0 && s.selected + 1 < vis_len {
                s.selected += 1;
                KeyAction::Redraw
            } else {
                KeyAction::None
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            if s.selected > 0 {
                s.selected -= 1;
                KeyAction::Redraw
            } else {
                KeyAction::None
            }
        }
        KeyCode::Char('l') => {
            s.show_logs = !s.show_logs;
            KeyAction::Redraw
        }
        KeyCode::Char('m') => {
            s.show_metrics = !s.show_metrics;
            KeyAction::Redraw
        }
        KeyCode::Char('z') => {
            s.zoom_selected = !s.zoom_selected;
            KeyAction::Redraw
        }
        KeyCode::Right => {
            let vis = s.visible_indices();
            if let Some(&idx) = vis.get(s.selected) {
                let id = s.nodes[idx].id.clone();
                if s.has_children_in_state(&id) && s.collapsed.contains(&id) {
                    s.set_collapsed_preserving_selection(&id, false);
                    return KeyAction::Redraw;
                }
            }
            KeyAction::None
        }
        KeyCode::Left => {
            let vis = s.visible_indices();
            if let Some(&idx) = vis.get(s.selected) {
                let id = s.nodes[idx].id.clone();
                if s.has_children_in_state(&id) && !s.collapsed.contains(&id) {
                    s.set_collapsed_preserving_selection(&id, true);
                    return KeyAction::Redraw;
                }
                if let Some(pid) = s.nodes[idx].parent_id.clone() {
                    if let Some(parent_pos) = vis.iter().position(|&i| s.nodes[i].id == pid) {
                        s.selected = parent_pos;
                        return KeyAction::Redraw;
                    }
                }
            }
            KeyAction::None
        }
        KeyCode::Char(' ') => {
            let vis = s.visible_indices();
            if let Some(&idx) = vis.get(s.selected) {
                let id = s.nodes[idx].id.clone();
                if s.has_children_in_state(&id) {
                    let collapsing = !s.collapsed.contains(&id);
                    s.set_collapsed_preserving_selection(&id, collapsing);
                    return KeyAction::Redraw;
                }
            }
            KeyAction::None
        }
        KeyCode::Char('g') => {
            if s.caps.kitty_placeholders {
                s.prefer_kitty = !s.prefer_kitty;
                s.kitty_active = s.prefer_kitty;
            } else {
                s.prefer_kitty = false;
                s.kitty_active = false;
            }
            KeyAction::Redraw
        }
        KeyCode::Tab => {
            s.show_done = !s.show_done;
            s.clamp_selected();
            KeyAction::Redraw
        }
        _ => KeyAction::None,
    }
}

#[derive(Debug, Clone)]
pub struct UiConfig {
    pub renderer: RendererMode,
    pub ui_mode: UiMode,
    pub record_path: Option<PathBuf>,
}

fn live_mirror_to_proto(m: &LiveMirror) -> MirrorProto {
    MirrorProto {
        host: sanitize_display_text(&m.host),
        status: if m.cooldown { "cooldown" } else { "active" }.to_string(),
        speed_bps: if m.ewma_mbs.is_finite() && m.ewma_mbs > 0.0 {
            (m.ewma_mbs * 1024.0 * 1024.0).round() as u64
        } else {
            0
        },
        active: !m.cooldown,
        failures: m.failures,
        done: m.downloads,
    }
}

fn telemetry_event_from_state(
    s: &UiState,
    ts_ms: u64,
    mirrors_override: Option<Vec<MirrorProto>>,
    fetch_active_override: Option<bool>,
) -> UiEvent {
    let fetch_active = fetch_active_override.unwrap_or(s.fetch_active);
    let mirrors = if fetch_active {
        mirrors_override.unwrap_or_else(|| s.top_mirrors.iter().map(live_mirror_to_proto).collect())
    } else {
        Vec::new()
    };
    let speed_bps = if s.speed_mbs.is_finite() && s.speed_mbs > 0.0 {
        (s.speed_mbs * 1024.0 * 1024.0).round() as u64
    } else {
        0
    };
    let aur_total = s
        .aur_outdated
        .max(s.aur_built + s.aur_cached + s.aur_failed);
    UiEvent::Telemetry {
        ts_ms,
        total_pkgs: s.total_pkgs,
        done_pkgs: s.done_pkgs,
        cached_pkgs: s.cached_pkgs,
        bytes_done: s.bytes_done.max(0) as u64,
        bytes_total: s.bytes_total.max(0) as u64,
        speed_bps,
        active_conns: if fetch_active { s.active_workers } else { 0 },
        mirrors,
        fetch_active: Some(fetch_active),
        aur_outdated: Some(s.aur_outdated),
        active_workers: Some(s.active_workers),
        aur_done: Some(s.aur_built),
        aur_total: Some(aur_total),
        aur_layer_cur: Some(s.aur_layer_cur),
        aur_layer_total: Some(s.aur_layer_total),
        aur_failed: Some(s.aur_failed),
        aur_skipped: Some(s.aur_cached),
        ledger_note: if s.ledger_note.is_empty() {
            None
        } else {
            Some(s.ledger_note.clone())
        },
    }
}

pub struct UpdateUi {
    interactive: bool,
    requested_interactive: bool,
    cancel: Cancel,
    state: Arc<Mutex<UiState>>,
    stop: Arc<AtomicBool>,
    terminal: Arc<Mutex<Option<Box<dyn TerminalBackend>>>>,
    factory: Arc<dyn TerminalFactory>,
    render_thread: Mutex<Option<JoinHandle<()>>>,
    ui_mode: UiMode,
    external: Option<ExternalUiSession>,
    ndjson: Option<NdjsonSink>,
    trace: Option<TraceRecorder>,
    no_hold: AtomicBool,
}

impl UpdateUi {
    #[allow(dead_code)]
    pub fn start_titled(cancel: &Cancel, interactive: bool, title: &str) -> Arc<Self> {
        Self::start_titled_with_renderer(cancel, interactive, title, RendererMode::Auto)
    }

    pub fn start_titled_with_renderer(
        cancel: &Cancel,
        interactive: bool,
        title: &str,
        renderer: RendererMode,
    ) -> Arc<Self> {
        match Self::start_with_config(
            cancel,
            interactive,
            title,
            UiConfig {
                renderer,
                ui_mode: UiMode::Builtin,
                record_path: None,
            },
        ) {
            Ok(ui) => ui,
            Err(e) => panic!("failed to initialize builtin UI: {}", e),
        }
    }

    pub fn start_with_config(
        cancel: &Cancel,
        interactive: bool,
        title: &str,
        cfg: UiConfig,
    ) -> Result<Arc<Self>, String> {
        let trace = match &cfg.record_path {
            Some(p) => {
                ui_proto::validate_record_path(p)?;
                Some(TraceRecorder::create(p)?)
            }
            None => None,
        };
        let external = match &cfg.ui_mode {
            UiMode::External { name, exec_path } => {
                let resolved =
                    ui_proto::validate_external_ui_security(exec_path, unsafe { libc::geteuid() })?;
                Some(ExternalUiSession::start(name, &resolved, cancel)?)
            }
            _ => None,
        };
        let ndjson = if matches!(cfg.ui_mode, UiMode::Ndjson) {
            Some(NdjsonSink::stdout())
        } else {
            None
        };
        let factory: Arc<dyn TerminalFactory> = Arc::new(RealTerminalFactory::new(cfg.renderer));
        Ok(Self::start_internal(
            cancel,
            interactive,
            title,
            factory,
            cfg.renderer,
            cfg.ui_mode,
            external,
            ndjson,
            trace,
        ))
    }

    #[allow(dead_code)]
    fn start_with_factory(
        cancel: &Cancel,
        interactive: bool,
        title: &str,
        factory: Arc<dyn TerminalFactory>,
    ) -> Arc<Self> {
        Self::start_with_factory_and_mode(cancel, interactive, title, factory, RendererMode::Auto)
    }

    fn start_with_factory_and_mode(
        cancel: &Cancel,
        interactive: bool,
        title: &str,
        factory: Arc<dyn TerminalFactory>,
        renderer: RendererMode,
    ) -> Arc<Self> {
        Self::start_internal(
            cancel,
            interactive,
            title,
            factory,
            renderer,
            UiMode::Builtin,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_internal(
        cancel: &Cancel,
        interactive: bool,
        title: &str,
        factory: Arc<dyn TerminalFactory>,
        renderer: RendererMode,
        ui_mode: UiMode,
        external: Option<ExternalUiSession>,
        ndjson: Option<NdjsonSink>,
        trace: Option<TraceRecorder>,
    ) -> Arc<Self> {
        let is_protocol = matches!(ui_mode, UiMode::Ndjson | UiMode::External { .. });
        let caps = if interactive && !is_protocol {
            factory.probe_caps()
        } else {
            TerminalCaps::default()
        };
        let state = Arc::new(Mutex::new(UiState::new(title)));
        {
            let mut s = state.lock().unwrap();
            s.caps = caps;
            s.prefer_kitty = match renderer {
                RendererMode::Braille => false,
                RendererMode::Kitty => true,
                RendererMode::Auto => caps.kitty_placeholders,
            };
            s.kitty_active = s.prefer_kitty && caps.kitty_placeholders;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (active, term_opt) = if interactive && !is_protocol {
            match factory.enter() {
                Ok(t) => (true, Some(t)),
                Err(_) => (false, None),
            }
        } else {
            (false, None)
        };
        let terminal = Arc::new(Mutex::new(term_opt));
        let ui = Arc::new(Self {
            interactive: active,
            requested_interactive: interactive,
            cancel: cancel.clone(),
            state: state.clone(),
            stop: stop.clone(),
            terminal: terminal.clone(),
            factory,
            render_thread: Mutex::new(None),
            ui_mode,
            external,
            ndjson,
            trace,
            no_hold: AtomicBool::new(false),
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
                                match handle_key_event(&mut s, k.code, k.modifiers) {
                                    KeyAction::CancelRun => {
                                        cancel_clone.cancel();
                                        break;
                                    }
                                    KeyAction::ExitConfirm => break,
                                    KeyAction::Redraw | KeyAction::None => {}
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
                            term.draw_state(&snapshot);
                        }
                    }
                }
                // Restore raw mode/alt-screen synchronously on cancel, before callers unwind
                // or wait on subprocess cleanup.
                if cancel_clone.is_cancelled() {
                    if let Some(mut term) = term_ref.lock().unwrap().take() {
                        term.restore();
                    }
                }
            });
            *ui.render_thread.lock().unwrap() = Some(handle);
        }
        let ts = ui.elapsed_ms();
        ui.emit_event(UiEvent::Hello {
            proto: PROTOCOL_VERSION,
            app: "pacbolt".to_string(),
            version: crate::VERSION.to_string(),
            title: sanitize_display_text(title),
            ts_ms: ts,
        });
        ui
    }

    pub fn is_interactive(&self) -> bool {
        self.interactive || self.is_protocol()
    }

    pub fn is_protocol(&self) -> bool {
        matches!(self.ui_mode, UiMode::Ndjson | UiMode::External { .. })
    }

    pub fn is_ndjson(&self) -> bool {
        matches!(self.ui_mode, UiMode::Ndjson)
    }

    pub fn set_no_hold(&self, no_hold: bool) {
        self.no_hold.store(no_hold, Ordering::SeqCst);
    }

    fn record_event(&self, ev: &UiEvent) {
        if let Some(t) = &self.trace {
            t.record(ev);
        }
    }

    fn emit_event(&self, ev: UiEvent) {
        self.record_event(&ev);
        match &self.ui_mode {
            UiMode::Ndjson => {
                if let Some(sink) = &self.ndjson {
                    sink.emit(&ev);
                }
            }
            UiMode::External { .. } => {
                if let Some(sess) = &self.external {
                    sess.send(ev);
                }
            }
            UiMode::Builtin => {}
        }
    }

    fn emit_ndjson_only(&self, ev: &UiEvent) {
        if let Some(sink) = &self.ndjson {
            sink.emit(ev);
        }
    }

    pub fn add_node(&self, id: &str, tag: &str, label: &str, accent: Accent, status: NodeStatus) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        let clean_tag = sanitize_display_text(tag);
        let clean_label = sanitize_display_text(label);
        if let Some(existing) = s.nodes.iter_mut().find(|n| n.id == id) {
            existing.tag = clean_tag;
            existing.label = clean_label;
            existing.accent = accent;
            existing.status = status;
            if status == NodeStatus::Running {
                existing.end_ms = None;
                if existing.start_ms.is_none() {
                    existing.start_ms = Some(now_ms);
                }
                let kind = classify_node_phase(id, &existing.detail);
                record_node_phase(existing, now_ms, kind);
            }
            let ev = UiEvent::NodeAdd {
                id: id.to_string(),
                parent_id: existing.parent_id.clone(),
                tag: existing.tag.clone(),
                label: existing.label.clone(),
                accent: existing.accent.as_str().to_string(),
                status: existing.status.as_str().to_string(),
                detail: existing.detail.clone(),
                after_id: None,
                ts_ms: now_ms,
            };
            drop(s);
            self.emit_event(ev);
            return;
        }
        let ev = UiEvent::NodeAdd {
            id: id.to_string(),
            parent_id: None,
            tag: clean_tag.clone(),
            label: clean_label.clone(),
            accent: accent.as_str().to_string(),
            status: status.as_str().to_string(),
            detail: String::new(),
            after_id: None,
            ts_ms: now_ms,
        };
        s.nodes.push(TaskNode {
            id: id.to_string(),
            tag: clean_tag,
            label: clean_label,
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
            phases: Vec::new(),
            speed_timeline: Vec::new(),
        });
        if status == NodeStatus::Running {
            let kind = classify_node_phase(id, "");
            if let Some(n) = s.nodes.last_mut() {
                record_node_phase(n, now_ms, kind);
            }
        }
        drop(s);
        self.emit_event(ev);
    }

    pub fn add_child_node(
        &self,
        parent_id: Option<&str>,
        id: &str,
        tag: &str,
        label: &str,
        accent: Accent,
        status: NodeStatus,
    ) -> bool {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        let clean_tag = sanitize_display_text(tag);
        let clean_label = sanitize_display_text(label);
        let parent_owned = parent_id.map(str::to_string);
        if let Some(existing) = s.nodes.iter_mut().find(|n| n.id == id) {
            existing.tag = clean_tag;
            existing.label = clean_label;
            existing.accent = accent;
            if let Some(pid) = parent_id {
                existing.parent_id = Some(pid.to_string());
            }
            existing.status = status;
            if status == NodeStatus::Running {
                if existing.start_ms.is_none() {
                    existing.start_ms = Some(now_ms);
                }
                existing.end_ms = None;
                let kind = classify_node_phase(id, &existing.detail);
                record_node_phase(existing, now_ms, kind);
            } else if status != NodeStatus::Queued && existing.end_ms.is_none() {
                existing.end_ms = Some(now_ms);
            }
            let ev = UiEvent::NodeAdd {
                id: id.to_string(),
                parent_id: existing.parent_id.clone(),
                tag: existing.tag.clone(),
                label: existing.label.clone(),
                accent: existing.accent.as_str().to_string(),
                status: existing.status.as_str().to_string(),
                detail: existing.detail.clone(),
                after_id: None,
                ts_ms: now_ms,
            };
            drop(s);
            self.emit_event(ev);
            return false;
        }
        let ev = UiEvent::NodeAdd {
            id: id.to_string(),
            parent_id: parent_owned.clone(),
            tag: clean_tag.clone(),
            label: clean_label.clone(),
            accent: accent.as_str().to_string(),
            status: status.as_str().to_string(),
            detail: String::new(),
            after_id: None,
            ts_ms: now_ms,
        };
        let (start_ms, end_ms) = match status {
            NodeStatus::Running => (Some(now_ms), None),
            NodeStatus::Queued => (None, None),
            _ => (Some(now_ms), Some(now_ms)),
        };
        s.nodes.push(TaskNode {
            id: id.to_string(),
            tag: clean_tag,
            label: clean_label,
            detail: String::new(),
            status,
            accent,
            start_ms,
            end_ms,
            logs: Vec::new(),
            parent_id: parent_owned,
            phases: Vec::new(),
            speed_timeline: Vec::new(),
        });
        if status == NodeStatus::Running {
            let kind = classify_node_phase(id, "");
            if let Some(n) = s.nodes.last_mut() {
                record_node_phase(n, now_ms, kind);
            }
        }
        drop(s);
        self.emit_event(ev);
        true
    }

    pub fn record_node_speed(&self, id: &str, speed_bps: u64) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        let sample = if speed_bps > 0 {
            ((speed_bps as f64 / 1024.0).round() as u64).max(1)
        } else {
            0
        };
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            let overflow = n
                .speed_timeline
                .len()
                .saturating_add(1)
                .saturating_sub(NODE_SPEED_TIMELINE_CAP);
            if overflow > 0 {
                n.speed_timeline.drain(..overflow);
            }
            n.speed_timeline.push((now_ms, sample));
        }
        drop(s);
        self.emit_event(UiEvent::NodeUpdate {
            id: id.to_string(),
            detail: None,
            accent: None,
            speed_bps: Some(speed_bps),
            ts_ms: now_ms,
        });
    }

    pub fn set_node_collapsed(&self, id: &str, collapsed: bool) {
        let now_ms = {
            let mut s = self.state.lock().unwrap();
            let now_ms = s.now_ms();
            s.set_collapsed_preserving_selection(id, collapsed);
            now_ms
        };
        self.emit_event(UiEvent::NodeCollapse {
            id: id.to_string(),
            collapsed,
            ts_ms: now_ms,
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
                n.detail = sanitize_display_text(detail);
            }
            let kind = classify_node_phase(id, &n.detail);
            record_node_phase(n, now_ms, kind);
        }
        if let Some(vis_pos) = s
            .visible_indices()
            .iter()
            .position(|&idx| s.nodes[idx].id == id)
        {
            s.selected = vis_pos;
        }
        drop(s);
        self.emit_event(UiEvent::NodeStart {
            id: id.to_string(),
            detail: sanitize_display_text(detail),
            ts_ms: now_ms,
        });
    }

    pub fn update_detail(&self, id: &str, detail: &str) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        let clean_detail = sanitize_display_text(detail);
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            n.detail = clean_detail.clone();
            if n.status == NodeStatus::Running {
                let kind = classify_node_phase(id, &n.detail);
                record_node_phase(n, now_ms, kind);
            }
        }
        drop(s);
        self.emit_event(UiEvent::NodeUpdate {
            id: id.to_string(),
            detail: Some(clean_detail),
            accent: None,
            speed_bps: None,
            ts_ms: now_ms,
        });
    }

    pub fn set_node_accent(&self, id: &str, accent: Accent) {
        let now_ms = {
            let mut s = self.state.lock().unwrap();
            let now_ms = s.now_ms();
            if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
                n.accent = accent;
            }
            now_ms
        };
        self.emit_event(UiEvent::NodeUpdate {
            id: id.to_string(),
            detail: None,
            accent: Some(accent.as_str().to_string()),
            speed_bps: None,
            ts_ms: now_ms,
        });
    }

    pub fn push_log(&self, id: &str, line: &str) {
        let mut s = self.state.lock().unwrap();
        let now_ms = s.now_ms();
        let mut cleaned: Vec<String> = Vec::new();
        for part in line.lines() {
            let clean = sanitize_display_text(part);
            let t = clean.trim_end();
            if t.is_empty() {
                continue;
            }
            cleaned.push(t.to_string());
            if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
                if n.logs.len() >= 120 {
                    n.logs.remove(0);
                }
                n.logs.push(t.to_string());
            }
        }
        drop(s);
        for line in cleaned {
            self.emit_event(UiEvent::Log {
                id: id.to_string(),
                line,
                ts_ms: now_ms,
            });
        }
    }

    pub fn finish_node(&self, id: &str, status: NodeStatus, detail: &str) {
        let clean_detail = if detail.is_empty() {
            None
        } else {
            Some(sanitize_display_text(detail))
        };
        let (now_ms, ev_detail) = {
            let mut s = self.state.lock().unwrap();
            let now_ms = s.now_ms();
            let mut ev_detail = clean_detail.clone().unwrap_or_default();
            if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
                if n.start_ms.is_none() {
                    n.start_ms = Some(now_ms);
                }
                n.status = status;
                n.end_ms = Some(now_ms);
                if let Some(cd) = clean_detail {
                    n.detail = cd;
                }
                ev_detail = n.detail.clone();
                close_node_phases(n, now_ms);
                if status == NodeStatus::Failed {
                    n.accent = Accent::Red;
                    s.show_logs = true;
                }
            }
            (now_ms, ev_detail)
        };
        self.emit_event(UiEvent::NodeFinish {
            id: id.to_string(),
            status: status.as_str().to_string(),
            detail: ev_detail,
            ts_ms: now_ms,
        });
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
        let now_ms = s.now_ms();
        let clamped_end = end_ms.max(start_ms);
        let clean_detail = sanitize_display_text(detail);
        let clean_tag = sanitize_display_text(tag);
        let clean_label = sanitize_display_text(label);
        let ev = UiEvent::NodeAdd {
            id: id.to_string(),
            parent_id: Some(after_id.to_string()),
            tag: clean_tag.clone(),
            label: clean_label.clone(),
            accent: accent.as_str().to_string(),
            status: status.as_str().to_string(),
            detail: clean_detail.clone(),
            after_id: Some(after_id.to_string()),
            ts_ms: now_ms,
        };
        if let Some(existing) = s.nodes.iter_mut().find(|n| n.id == id) {
            existing.tag = clean_tag;
            existing.label = clean_label;
            existing.accent = accent;
            existing.status = status;
            existing.start_ms = Some(start_ms);
            existing.end_ms = Some(clamped_end);
            existing.detail = clean_detail;
            existing.parent_id = Some(after_id.to_string());
            drop(s);
            self.emit_event(ev);
            return;
        }
        let node = TaskNode {
            id: id.to_string(),
            tag: clean_tag,
            label: clean_label,
            detail: clean_detail,
            status,
            accent,
            start_ms: Some(start_ms),
            end_ms: Some(clamped_end),
            logs: Vec::new(),
            parent_id: Some(after_id.to_string()),
            phases: Vec::new(),
            speed_timeline: Vec::new(),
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
        drop(s);
        self.emit_event(ev);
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
        let speed_mbs = if speed_mbs.is_finite() && speed_mbs > 0.0 {
            speed_mbs
        } else {
            0.0
        };
        let mirror_protos: Vec<MirrorProto> =
            top_mirrors.iter().map(live_mirror_to_proto).collect();
        let mut s = self.state.lock().unwrap();
        s.done_pkgs = done;
        s.total_pkgs = total;
        s.cached_pkgs = cached;
        s.bytes_done = bytes_done;
        s.bytes_total = bytes_total;
        s.fetch_active = true;
        s.speed_mbs = speed_mbs;
        if speed_mbs > s.peak_speed_mbs {
            s.peak_speed_mbs = speed_mbs;
        }
        // Store KiB/s; tiny positive sub-KiB/s speeds clamp to a 1 KiB/s floor so non-zero curves stay visible.
        let sample = if speed_mbs > 0.0 {
            ((speed_mbs * SPEED_KIB_PER_MIB).round() as u64).max(1)
        } else {
            0
        };
        let overflow = s
            .speed_history
            .len()
            .saturating_add(1)
            .saturating_sub(SPEED_HISTORY_CAP);
        if overflow > 0 {
            s.speed_history.drain(..overflow);
        }
        s.speed_history.push(sample);
        let timeline_now = s.now_ms();
        let overflow_timeline = s
            .speed_timeline
            .len()
            .saturating_add(1)
            .saturating_sub(SPEED_TIMELINE_CAP);
        if overflow_timeline > 0 {
            s.speed_timeline.drain(..overflow_timeline);
        }
        s.speed_timeline.push((timeline_now, sample));
        s.failed_cnt = failed;
        s.active_workers = active_workers;
        s.mirror_failovers = mirror_failovers;
        s.top_mirrors = top_mirrors;
        let ev = telemetry_event_from_state(&s, timeline_now, Some(mirror_protos), Some(true));
        drop(s);
        self.emit_event(ev);
    }

    pub fn finish_fetch_telemetry(&self) {
        let ev = {
            let mut s = self.state.lock().unwrap();
            s.fetch_active = false;
            s.speed_mbs = 0.0;
            s.active_workers = 0;
            s.top_mirrors.clear();
            let ts = s.now_ms();
            telemetry_event_from_state(&s, ts, None, Some(false))
        };
        self.emit_event(ev);
    }

    pub fn set_aur_pkg_metrics(&self, pkgs: Vec<AurPkgMetric>) {
        let mut s = self.state.lock().unwrap();
        s.aur_packages = pkgs;
    }

    pub fn set_aur_outdated(&self, count: usize) {
        let ev = {
            let mut s = self.state.lock().unwrap();
            s.aur_outdated = count;
            let ts = s.now_ms();
            telemetry_event_from_state(&s, ts, None, None)
        };
        self.emit_event(ev);
    }

    pub fn set_active_workers(&self, n: usize) {
        let ev = {
            let mut s = self.state.lock().unwrap();
            s.active_workers = n;
            let ts = s.now_ms();
            telemetry_event_from_state(&s, ts, None, None)
        };
        self.emit_event(ev);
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
        let ev = {
            let mut s = self.state.lock().unwrap();
            s.aur_layer_cur = layer_cur;
            s.aur_layer_total = layer_total;
            s.aur_built = built;
            s.aur_cached = cached;
            s.aur_failed = failed;
            s.active_workers = active_workers;
            let ts = s.now_ms();
            telemetry_event_from_state(&s, ts, None, None)
        };
        self.emit_event(ev);
    }

    pub fn set_ledger_note(&self, note: &str) {
        let ev = {
            let mut s = self.state.lock().unwrap();
            s.ledger_note = sanitize_display_text(note);
            let ts = s.now_ms();
            telemetry_event_from_state(&s, ts, None, None)
        };
        self.emit_event(ev);
    }

    pub fn info(&self, node_id: &str, msg: &str) {
        self.push_log(node_id, msg);
        if !self.is_interactive() {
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
            .filter(|n| n.status != NodeStatus::Queued && !n.id.starts_with("fetch:"))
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
        let clean_banner = sanitize_display_text(banner);
        let ts_ms = self.elapsed_ms();
        let ev = UiEvent::Suspend {
            banner: clean_banner.clone(),
            ts_ms,
        };
        self.record_event(&ev);
        if self.is_protocol() {
            match &self.ui_mode {
                UiMode::Ndjson => self.emit_ndjson_only(&ev),
                UiMode::External { .. } => {
                    if let Some(sess) = &self.external {
                        sess.suspend(&clean_banner, ts_ms, Duration::from_secs(2));
                    }
                }
                UiMode::Builtin => {}
            }
            return;
        }
        if !self.interactive {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            s.suspended = true;
        }
        thread::sleep(Duration::from_millis(80));
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            term.restore();
        }
        if !banner.is_empty() {
            println!("\x1b[38;5;75m==>\x1b[0m \x1b[1m{}\x1b[0m", banner);
            let _ = io::stdout().flush();
        }
    }

    /// Re-enter the ratatui Split-Pane TUI after an interactive subprocess completes.
    pub fn resume(&self) {
        let ts_ms = self.elapsed_ms();
        let ev = UiEvent::Resume { ts_ms };
        self.record_event(&ev);
        if self.is_protocol() {
            match &self.ui_mode {
                UiMode::Ndjson => self.emit_ndjson_only(&ev),
                UiMode::External { .. } => {
                    if let Some(sess) = &self.external {
                        sess.resume(ts_ms);
                    }
                }
                UiMode::Builtin => {}
            }
            return;
        }
        if !self.interactive {
            return;
        }
        let mut slot = self.terminal.lock().unwrap();
        if self.cancel.is_cancelled() || self.stop.load(Ordering::Relaxed) {
            return;
        }
        if slot.is_some() {
            return;
        }
        if let Ok(mut t) = self.factory.enter() {
            if self.cancel.is_cancelled() || self.stop.load(Ordering::Relaxed) {
                t.restore();
                return;
            }
            *slot = Some(t);
            drop(slot);
            let mut s = self.state.lock().unwrap();
            s.suspended = false;
        }
    }

    /// Transition to completed mode, optionally hold for explicit user exit confirmation
    /// (preserving node/log inspection and resize redraws), then leave alt-screen and print
    /// the permanent Waterfall + Observability receipt.
    pub fn finish_with_outcome(&self, mut outcome: FinishOutcome) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.render_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        let outcome_for_event = outcome.clone();

        let snap = {
            let mut s = self.state.lock().unwrap();
            let frozen = s
                .finished_ms
                .unwrap_or_else(|| s.started_at.elapsed().as_millis() as u64);
            s.finished_ms = Some(frozen);
            s.fetch_active = false;
            s.speed_mbs = 0.0;
            s.active_workers = 0;

            let cur = current_rss_kib();
            s.rss_kib = cur;
            if cur > s.peak_rss_kib {
                s.peak_rss_kib = cur;
            }

            outcome.error = sanitize_display_text(&outcome.error);

            let off_done = outcome.official_downloaded + outcome.official_cached;
            if off_done > 0 {
                s.done_pkgs = off_done;
                s.total_pkgs = s.total_pkgs.max(off_done + outcome.official_failed);
                s.cached_pkgs = outcome.official_cached;
            }
            s.failed_cnt = s.failed_cnt.max(outcome.official_failed);
            s.bytes_done = s.bytes_done.max(outcome.bytes_downloaded);
            s.mirror_failovers = s.mirror_failovers.max(outcome.mirror_failovers);

            if outcome.aur_outdated > 0
                || outcome.aur_built > 0
                || outcome.aur_cached > 0
                || outcome.aur_failed > 0
            {
                s.aur_outdated = s.aur_outdated.max(outcome.aur_outdated);
                s.aur_built = s.aur_built.max(outcome.aur_built);
                s.aur_cached = s.aur_cached.max(outcome.aur_cached);
                s.aur_failed = s.aur_failed.max(outcome.aur_failed);
            } else {
                outcome.aur_outdated = s.aur_outdated;
                outcome.aur_built = s.aur_built;
                outcome.aur_cached = s.aur_cached;
                outcome.aur_failed = s.aur_failed;
            }

            if !outcome.success {
                let vis = s.visible_indices();
                if let Some(vis_pos) = vis
                    .iter()
                    .rposition(|&idx| s.nodes[idx].status == NodeStatus::Failed)
                {
                    s.selected = vis_pos;
                }
                s.show_logs = true;
            }

            s.finish_outcome = Some(outcome);
            s.clone()
        };

        let finish_ev = build_finish_event(&snap, &outcome_for_event, snap.now_ms());
        self.record_event(&finish_ev);
        if matches!(self.ui_mode, UiMode::Ndjson) {
            self.emit_ndjson_only(&finish_ev);
            if let Some(t) = &self.trace {
                t.flush();
            }
            return;
        }
        if matches!(self.ui_mode, UiMode::External { .. }) {
            let no_hold_env = std::env::var("PACBOLT_NO_HOLD").ok();
            let hold = self.requested_interactive
                && !self.cancel.is_cancelled()
                && !self.no_hold.load(Ordering::SeqCst)
                && !parse_env_truthy(no_hold_env.as_deref());
            if let Some(sess) = &self.external {
                sess.finish(finish_ev, hold);
                sess.shutdown();
            }
            if let Some(t) = &self.trace {
                t.flush();
            }
            return;
        }

        let no_hold = std::env::var("PACBOLT_NO_HOLD").ok();
        let should_hold = should_hold_on_finish(
            self.interactive,
            self.cancel.is_cancelled(),
            no_hold.as_deref(),
        ) && !self.no_hold.load(Ordering::SeqCst);

        if should_hold && self.terminal.lock().unwrap().is_some() {
            {
                let mut tg = self.terminal.lock().unwrap();
                if let Some(term) = tg.as_mut() {
                    term.draw_state(&snap);
                }
            }
            while !self.cancel.is_cancelled() {
                if event::poll(Duration::from_millis(100)).unwrap_or(false) {
                    match event::read() {
                        Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                            let redraw_snap = {
                                let mut s = self.state.lock().unwrap();
                                match handle_key_event(&mut s, k.code, k.modifiers) {
                                    KeyAction::ExitConfirm => break,
                                    KeyAction::Redraw => Some(s.clone()),
                                    KeyAction::CancelRun | KeyAction::None => None,
                                }
                            };
                            if let Some(rs) = redraw_snap {
                                let mut tg = self.terminal.lock().unwrap();
                                if let Some(term) = tg.as_mut() {
                                    term.draw_state(&rs);
                                }
                            }
                        }
                        Ok(Event::Resize(_, _)) => {
                            let rs = self.state.lock().unwrap().clone();
                            let mut tg = self.terminal.lock().unwrap();
                            if let Some(term) = tg.as_mut() {
                                term.draw_state(&rs);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }

        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            term.restore();
        }
        if self.interactive {
            let s = self.state.lock().unwrap();
            print!("{}", render_receipt(&s, terminal_cols()));
            let _ = io::stdout().flush();
        }
        if let Some(t) = &self.trace {
            t.flush();
        }
    }

    /// Shut down ratatui cleanly and print a permanent Waterfall + Observability receipt.
    #[allow(dead_code)]
    pub fn finish(&self) {
        let outcome = {
            let s = self.state.lock().unwrap();
            let failed = s.failed_cnt > 0
                || s.aur_failed > 0
                || s.nodes.iter().any(|n| n.status == NodeStatus::Failed);
            let up_to_date = !failed
                && s.done_pkgs == 0
                && s.cached_pkgs == 0
                && s.aur_outdated == 0
                && s.aur_built == 0
                && s.aur_cached == 0;
            let error = if failed {
                s.nodes
                    .iter()
                    .rev()
                    .find(|n| n.status == NodeStatus::Failed)
                    .map(|n| n.detail.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            FinishOutcome {
                success: !failed,
                up_to_date,
                error,
                official_downloaded: s.done_pkgs.saturating_sub(s.cached_pkgs),
                official_cached: s.cached_pkgs,
                official_failed: s.failed_cnt,
                bytes_downloaded: s.bytes_done,
                mirror_failovers: s.mirror_failovers,
                aur_outdated: s.aur_outdated,
                aur_built: s.aur_built,
                aur_cached: s.aur_cached,
                aur_failed: s.aur_failed,
                ..Default::default()
            }
        };
        self.finish_with_outcome(outcome);
    }
}

impl Drop for UpdateUi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.render_thread.lock().unwrap().take() {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }
        if let Some(mut term) = self.terminal.lock().unwrap().take() {
            term.restore();
        }
        if let Some(sess) = &self.external {
            sess.shutdown();
        }
        if let Some(t) = &self.trace {
            t.flush();
        }
    }
}

fn build_finish_event(s: &UiState, outcome: &FinishOutcome, ts_ms: u64) -> UiEvent {
    let kind = outcome.kind();
    let headline = match kind {
        FinishKind::Complete => "Upgrade complete".to_string(),
        FinishKind::UpToDate => "System is up to date".to_string(),
        FinishKind::Failed => "Upgrade failed".to_string(),
    };
    let mut lines: Vec<String> = Vec::new();
    for line in build_results_summary_lines(s, outcome, 100, 8) {
        let mut text = String::new();
        for sp in &line.spans {
            text.push_str(sp.content.as_ref());
        }
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    UiEvent::Finish {
        kind: kind.as_str().to_string(),
        headline,
        lines,
        exit_code: if outcome.success { 0 } else { 1 },
        elapsed_ms: ts_ms,
        peak_speed_mbs: s.peak_speed_mbs,
        peak_rss_kib: s.peak_rss_kib,
        ts_ms,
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

fn char_display_width(c: char) -> usize {
    if c.is_control() || c == '\u{200B}' || c == '\u{200C}' || c == '\u{200D}' || c == '\u{FEFF}' {
        return 0;
    }
    let cp = c as u32;
    if (0x0300..=0x036F).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
    {
        return 0;
    }
    if (0x1100..=0x115F).contains(&cp)
        || (0x2329..=0x232A).contains(&cp)
        || (0x2E80..=0x303E).contains(&cp)
        || (0x3041..=0x33FF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0xA000..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE30..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
        || (0x20000..=0x3FFFD).contains(&cp)
    {
        2
    } else {
        1
    }
}

fn disp_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

pub(crate) fn sanitize_display_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            if matches!(chars.peek(), Some('\\')) {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    if let Some(n) = chars.next() {
                        if n == '(' || n == ')' || n == '#' || n == '%' {
                            let _ = chars.next();
                        }
                    }
                }
                None => {}
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    out
}

fn trunc_display(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if disp_width(s) <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let limit = max_w - 1;
    let mut used = 0usize;
    for c in s.chars() {
        let w = char_display_width(c);
        if used + w > limit {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

fn trunc_middle(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if disp_width(s) <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let budget = max_w - 1;
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let chars: Vec<char> = s.chars().collect();
    let mut head = String::new();
    let mut used = 0usize;
    let mut head_len = 0usize;
    for &c in &chars {
        let w = char_display_width(c);
        if used + w > head_budget {
            break;
        }
        head.push(c);
        used += w;
        head_len += 1;
    }
    let mut tail_rev: Vec<char> = Vec::new();
    let mut used_tail = 0usize;
    for &c in chars[head_len..].iter().rev() {
        let w = char_display_width(c);
        if used_tail + w > tail_budget {
            break;
        }
        tail_rev.push(c);
        used_tail += w;
    }
    let mut out = head;
    out.push('…');
    for c in tail_rev.iter().rev() {
        out.push(*c);
    }
    out
}

fn pad_display_right(s: &str, width: usize) -> String {
    let t = trunc_display(s, width);
    let len = disp_width(&t);
    if len < width {
        format!("{}{}", t, " ".repeat(width - len))
    } else {
        t
    }
}

fn pad_display_left(s: &str, width: usize) -> String {
    let t = trunc_display(s, width);
    let len = disp_width(&t);
    if len < width {
        format!("{}{}", " ".repeat(width - len), t)
    } else {
        t
    }
}

fn budget_line<'a>(line: Line<'a>, width: usize) -> Line<'a> {
    let mut remaining = width;
    let mut spans: Vec<Span<'a>> = Vec::new();
    for span in line.spans {
        if remaining == 0 {
            break;
        }
        let txt = span.content.as_ref();
        let w = disp_width(txt);
        if w <= remaining {
            spans.push(span);
            remaining -= w;
        } else {
            let t = trunc_display(txt, remaining);
            if !t.is_empty() {
                spans.push(Span::styled(t, span.style));
            }
            break;
        }
    }
    Line::from(spans)
}

fn fit_title(title: &str, inner_w: usize) -> String {
    trunc_display(title, inner_w)
}

fn take_display_prefix(s: &str, max_w: usize) -> (&str, usize) {
    if max_w == 0 {
        return ("", 0);
    }
    let mut used = 0usize;
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        let w = char_display_width(c);
        if used + w > max_w {
            if i == 0 {
                end = c.len_utf8();
                used += w;
            }
            break;
        }
        used += w;
        end = i + c.len_utf8();
        if used >= max_w {
            break;
        }
    }
    (&s[..end], used)
}

fn wrap_text_lines(text: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 {
        return Vec::new();
    }
    let mut tokens: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if word == "·" {
            if let Some(last) = tokens.last_mut() {
                last.push_str(" ·");
            } else {
                tokens.push("·".to_string());
            }
        } else {
            tokens.push(word.to_string());
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for tok in tokens {
        let tw = disp_width(&tok);
        let sep = if cur.is_empty() { 0 } else { 1 };
        if !cur.is_empty() && cur_w + sep + tw <= max_w {
            cur.push(' ');
            cur.push_str(&tok);
            cur_w += 1 + tw;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if tw <= max_w {
            cur = tok;
            cur_w = tw;
        } else {
            let mut rest = tok.as_str();
            while !rest.is_empty() {
                let (chunk, cw) = take_display_prefix(rest, max_w);
                let idx = chunk.len();
                if idx >= rest.len() {
                    cur = chunk.to_string();
                    cur_w = cw;
                    break;
                }
                lines.push(chunk.to_string());
                rest = &rest[idx..];
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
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
    if bytes_total <= 0 || bytes_done >= bytes_total || !speed_mbs.is_finite() || speed_mbs < 0.05 {
        return None;
    }
    let rem_mib = (bytes_total - bytes_done) as f64 / (1024.0 * 1024.0);
    let eta_ms = ((rem_mib / speed_mbs) * 1000.0) as u64;
    Some(fmt_dur_ms(eta_ms))
}

fn place_ruler_label(cells: &mut [char], col: usize, text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || chars.len() > cells.len() {
        return false;
    }
    let start = col.min(cells.len() - chars.len());
    if cells[start..start + chars.len()].iter().any(|&c| c != ' ') {
        return false;
    }
    for (i, c) in chars.into_iter().enumerate() {
        cells[start + i] = c;
    }
    true
}

fn place_ruler_centered(cells: &mut [char], text: &str, pct: usize) {
    let len = disp_width(text);
    if len == 0 || len > cells.len() {
        return;
    }
    let target = cells.len().saturating_mul(pct) / 100;
    let col = target
        .saturating_sub(len / 2)
        .min(cells.len().saturating_sub(len));
    let _ = place_ruler_label(cells, col, text);
}

fn build_ruler_range(bar_w: usize, view_start_ms: u64, view_end_ms: u64) -> String {
    if bar_w == 0 {
        return String::new();
    }
    let span = view_end_ms.saturating_sub(view_start_ms);
    let pct_label = |pct: u128| -> String {
        let offset = (span as u128 * pct / 100) as u64;
        fmt_dur_ms(view_start_ms.saturating_add(offset))
    };
    let start_lbl = trunc_display(&fmt_dur_ms(view_start_ms), bar_w);
    let end_lbl = trunc_display(&fmt_dur_ms(view_end_ms), bar_w);
    let mut cells = vec![' '; bar_w];
    let start_chars: Vec<char> = start_lbl.chars().collect();
    for (i, &c) in start_chars.iter().enumerate().take(bar_w) {
        cells[i] = c;
    }
    let end_w = end_lbl.chars().count();
    let _ = place_ruler_label(&mut cells, bar_w.saturating_sub(end_w), &end_lbl);
    if bar_w >= 42 {
        place_ruler_centered(&mut cells, &pct_label(25), 25);
        place_ruler_centered(&mut cells, &pct_label(50), 50);
        place_ruler_centered(&mut cells, &pct_label(75), 75);
    } else {
        place_ruler_centered(&mut cells, &pct_label(50), 50);
    }
    cells.into_iter().collect()
}

fn outcome_badge_style(kind: FinishKind) -> (&'static str, Color) {
    match kind {
        FinishKind::Complete => ("✓ COMPLETE", Color::Green),
        FinishKind::UpToDate => ("✓ UP TO DATE", Color::Cyan),
        FinishKind::Failed => ("✗ FAILED", Color::Red),
    }
}

fn build_results_summary_lines(
    s: &UiState,
    outcome: &FinishOutcome,
    inner_w: usize,
    max_lines: usize,
) -> Vec<Line<'static>> {
    if inner_w == 0 || max_lines == 0 {
        return Vec::new();
    }
    let insights = compute_run_insights(s);
    let kind = outcome.kind();
    let mut lines: Vec<Line<'static>> = Vec::new();

    if kind == FinishKind::Failed {
        let err_txt = if outcome.error.is_empty() {
            "operation failed".to_string()
        } else {
            sanitize_display_text(&outcome.error)
        };
        lines.push(budget_line(
            Line::from(vec![
                Span::styled(
                    " error: ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    trunc_display(&err_txt, inner_w.saturating_sub(8)),
                    Style::default().fg(Color::Red),
                ),
            ]),
            inner_w,
        ));
    }

    if kind == FinishKind::UpToDate {
        let msg = if outcome.aur_foreign > 0 {
            let full = format!(
                " System is up to date · 0 official upgrades · {} foreign AUR checked",
                outcome.aur_foreign
            );
            let compact = format!(
                " Up to date · 0 official · {} AUR checked",
                outcome.aur_foreign
            );
            let tiny = format!(" Up to date · 0 off · {} AUR", outcome.aur_foreign);
            if disp_width(&full) <= inner_w {
                full
            } else if disp_width(&compact) <= inner_w {
                compact
            } else {
                tiny
            }
        } else {
            let full = " System is already up to date (0 upgrades)".to_string();
            if disp_width(&full) <= inner_w {
                full
            } else {
                " Up to date (0 upgrades)".to_string()
            }
        };
        lines.push(budget_line(
            Line::from(Span::styled(msg, Style::default().fg(Color::Cyan))),
            inner_w,
        ));
    } else {
        let aur_only_ops = outcome.official_downloaded == 0
            && outcome.official_cached == 0
            && outcome.official_failed == 0
            && outcome.pacman_pkg_ops > 0;
        let off_has_ops = !aur_only_ops && outcome.pacman_pkg_ops > 0;
        let ops_suffix_full = format!(
            " · {} ops ({})",
            outcome.pacman_pkg_ops,
            fmt_dur_ms(outcome.pacman_txn_ms)
        );
        let ops_suffix_cmp = format!(" · {}op", outcome.pacman_pkg_ops);

        let off_full_txt = format!(
            "official: {} dl · {} cached{}{}{}",
            outcome.official_downloaded,
            outcome.official_cached,
            if outcome.official_failed > 0 {
                format!(" · {} fail", outcome.official_failed)
            } else {
                String::new()
            },
            if off_has_ops {
                ops_suffix_full.as_str()
            } else {
                ""
            },
            if outcome.no_install {
                " (no-install)"
            } else {
                ""
            }
        );
        let aur_full_txt = format!(
            "AUR: {} built · {} cached · {} fail{}",
            outcome.aur_built,
            outcome.aur_cached,
            outcome.aur_failed,
            if aur_only_ops {
                ops_suffix_full.as_str()
            } else {
                ""
            }
        );
        let full_width = 1 + disp_width(&off_full_txt) + 3 + disp_width(&aur_full_txt);
        if full_width <= inner_w {
            let mut spans = vec![
                Span::styled(" official: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{} dl", outcome.official_downloaded),
                    Style::default().fg(Color::Green),
                ),
                Span::styled(" · ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{} cached", outcome.official_cached),
                    Style::default().fg(Color::White),
                ),
            ];
            if outcome.official_failed > 0 {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(
                    format!("{} fail", outcome.official_failed),
                    Style::default().fg(Color::Red),
                ));
            }
            if off_has_ops {
                spans.push(Span::styled(
                    ops_suffix_full.clone(),
                    Style::default().fg(Color::Indexed(215)),
                ));
            }
            if outcome.no_install {
                spans.push(Span::styled(
                    " (no-install)",
                    Style::default().fg(Color::Yellow),
                ));
            }
            spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled("AUR: ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} built", outcome.aur_built),
                Style::default().fg(Color::Magenta),
            ));
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} cached", outcome.aur_cached),
                Style::default().fg(Color::White),
            ));
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} fail", outcome.aur_failed),
                Style::default().fg(if outcome.aur_failed > 0 {
                    Color::Red
                } else {
                    Color::DarkGray
                }),
            ));
            if aur_only_ops {
                spans.push(Span::styled(
                    ops_suffix_full,
                    Style::default().fg(Color::Indexed(215)),
                ));
            }
            lines.push(budget_line(Line::from(spans), inner_w));
        } else {
            let mut spans = vec![
                Span::styled(" off: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{}dl", outcome.official_downloaded),
                    Style::default().fg(Color::Green),
                ),
                Span::styled("·", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{}c", outcome.official_cached),
                    Style::default().fg(Color::White),
                ),
            ];
            if outcome.official_failed > 0 {
                spans.push(Span::styled("·", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(
                    format!("{}f", outcome.official_failed),
                    Style::default().fg(Color::Red),
                ));
            }
            if off_has_ops {
                spans.push(Span::styled(
                    ops_suffix_cmp.clone(),
                    Style::default().fg(Color::Indexed(215)),
                ));
            }
            spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled("AUR: ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{}b", outcome.aur_built),
                Style::default().fg(Color::Magenta),
            ));
            spans.push(Span::styled("·", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{}c", outcome.aur_cached),
                Style::default().fg(Color::White),
            ));
            spans.push(Span::styled("·", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{}f", outcome.aur_failed),
                Style::default().fg(if outcome.aur_failed > 0 {
                    Color::Red
                } else {
                    Color::DarkGray
                }),
            ));
            if aur_only_ops {
                spans.push(Span::styled(
                    ops_suffix_cmp,
                    Style::default().fg(Color::Indexed(215)),
                ));
            }
            lines.push(budget_line(Line::from(spans), inner_w));
        }
    }

    let failovers = s.mirror_failovers.max(outcome.mirror_failovers);
    let cache_pct = if s.done_pkgs > 0 {
        (s.cached_pkgs as f64 / s.done_pkgs as f64) * 100.0
    } else {
        0.0
    };
    let tp_seg = if s.peak_speed_mbs > 0.0 || failovers > 0 {
        Some(format!(
            "peak {:.1} MiB/s · cache {:.0}% · failovers {}",
            s.peak_speed_mbs, cache_pct, failovers
        ))
    } else {
        None
    };
    let bn_seg = insights
        .bottleneck
        .as_ref()
        .map(|b| format!("bottleneck {} {} ({:.0}%)", b.tag, b.label, b.share_pct));
    let rss_seg = if s.peak_rss_kib > 0 {
        Some(format!(
            "peak RSS {:.1} MiB",
            s.peak_rss_kib as f64 / 1024.0
        ))
    } else {
        None
    };

    let mut obs_parts: Vec<String> = Vec::new();
    if let Some(ref tp) = tp_seg {
        obs_parts.push(tp.clone());
    }
    if let Some(ref bn) = bn_seg {
        obs_parts.push(bn.clone());
    }
    if let Some(ref rss) = rss_seg {
        obs_parts.push(rss.clone());
    }
    if !obs_parts.is_empty() && lines.len() < max_lines {
        let joined = format!(" {}", obs_parts.join(" · "));
        if disp_width(&joined) <= inner_w {
            lines.push(budget_line(
                Line::from(Span::styled(joined, Style::default().fg(Color::Gray))),
                inner_w,
            ));
        } else if lines.len() + 2 <= max_lines && obs_parts.len() >= 2 {
            let mut row_a: Vec<String> = Vec::new();
            if let Some(tp) = tp_seg {
                row_a.push(tp);
            }
            let row_b = if let Some(bn) = bn_seg {
                if let Some(rss) = rss_seg {
                    row_a.push(rss);
                }
                Some(bn)
            } else {
                rss_seg
            };
            if !row_a.is_empty() {
                lines.push(budget_line(
                    Line::from(Span::styled(
                        format!(" {}", row_a.join(" · ")),
                        Style::default().fg(Color::Gray),
                    )),
                    inner_w,
                ));
            }
            if let Some(b) = row_b {
                lines.push(budget_line(
                    Line::from(Span::styled(
                        format!(" {}", b),
                        Style::default().fg(Color::Gray),
                    )),
                    inner_w,
                ));
            }
        } else {
            let mut cmp: Vec<String> = Vec::new();
            if s.peak_speed_mbs > 0.0 || failovers > 0 {
                cmp.push(format!(
                    "peak {:.1}M/s · {:.0}%c · {}fo",
                    s.peak_speed_mbs, cache_pct, failovers
                ));
            }
            if let Some(ref b) = insights.bottleneck {
                cmp.push(format!("bn {} ({:.0}%)", b.tag, b.share_pct));
            }
            if s.peak_rss_kib > 0 {
                cmp.push(format!("RSS {:.1}M", s.peak_rss_kib as f64 / 1024.0));
            }
            lines.push(budget_line(
                Line::from(Span::styled(
                    format!(" {}", cmp.join(" · ")),
                    Style::default().fg(Color::Gray),
                )),
                inner_w,
            ));
        }
    }

    if let Some(ref tip) = insights.tip {
        if lines.len() < max_lines {
            lines.push(budget_line(
                Line::from(vec![
                    Span::styled(
                        " tip: ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        trunc_display(tip, inner_w.saturating_sub(6)),
                        Style::default().fg(Color::Yellow),
                    ),
                ]),
                inner_w,
            ));
        }
    }

    if !s.ledger_note.is_empty() && lines.len() < max_lines {
        lines.push(budget_line(
            Line::from(vec![
                Span::styled(" ledger: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    trunc_middle(&s.ledger_note, inner_w.saturating_sub(9)),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            inner_w,
        ));
    }

    lines.truncate(max_lines);
    lines
}

const BRAILLE_BASE: u32 = 0x2800;
// Exact Unicode Braille bit layout per cell (top -> bottom, sub-rows 0..=3):
const BRAILLE_LEFT_DOTS: [u8; 4] = [0x01, 0x02, 0x04, 0x40];
const BRAILLE_RIGHT_DOTS: [u8; 4] = [0x08, 0x10, 0x20, 0x80];
// btop-style vertical gradient matching pacbolt's dark 256-color palette:
const BRAILLE_COLOR_LOW: Color = Color::Indexed(43); // cool cyan-green
const BRAILLE_COLOR_MID: Color = Color::Indexed(78); // bright green (matches Accent::Green)
const BRAILLE_COLOR_HIGH: Color = Color::Indexed(221); // yellow/amber (matches Accent::Amber)
const BRAILLE_AXIS_MIN_INNER_W: usize = 16;
const BRAILLE_AXIS_WIDTH: usize = 6; // 5-char right-aligned tick + 1-col '▏'

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BrailleCell {
    ch: char,
    color: Color,
}

fn braille_col_mask(dots_from_bottom: u8, table: &[u8; 4]) -> u8 {
    let n = dots_from_bottom.min(4) as usize;
    let mut mask = 0u8;
    for &bit in &table[4 - n..] {
        mask |= bit;
    }
    mask
}

fn braille_cell(left_dots: u8, right_dots: u8) -> char {
    let mask = braille_col_mask(left_dots, &BRAILLE_LEFT_DOTS)
        | braille_col_mask(right_dots, &BRAILLE_RIGHT_DOTS);
    char::from_u32(BRAILLE_BASE | u32::from(mask)).unwrap_or('\u{2800}')
}

fn scale_sample_to_dots(value: u64, max_val: u64, total_dot_rows: usize) -> usize {
    if value == 0 || max_val == 0 || total_dot_rows == 0 {
        return 0;
    }
    if value >= max_val {
        return total_dot_rows;
    }
    let v = u128::from(value);
    let m = u128::from(max_val);
    let n = total_dot_rows as u128;
    let scaled = ((v * n * 2 + m) / (m * 2)) as usize;
    scaled.clamp(1, total_dot_rows)
}

fn braille_gradient_color(row_from_bottom: usize, cell_dots: u8, total_dot_rows: usize) -> Color {
    if cell_dots == 0 || total_dot_rows == 0 {
        return Color::Reset;
    }
    if total_dot_rows <= 4 {
        return match cell_dots {
            1 => BRAILLE_COLOR_LOW,
            2 | 3 => BRAILLE_COLOR_MID,
            _ => BRAILLE_COLOR_HIGH,
        };
    }
    let center_twice = row_from_bottom * 8 + cell_dots as usize;
    let total_twice = total_dot_rows * 2;
    if center_twice * 3 < total_twice {
        BRAILLE_COLOR_LOW
    } else if center_twice * 3 < total_twice * 2 {
        BRAILLE_COLOR_MID
    } else {
        BRAILLE_COLOR_HIGH
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CanvasCell {
    ch: char,
    fg: Option<Color>,
    bold: bool,
}

fn blank_canvas(width: usize, bold: bool) -> Vec<CanvasCell> {
    vec![
        CanvasCell {
            ch: ' ',
            fg: None,
            bold,
        };
        width
    ]
}

fn canvas_cell_span(cell: &CanvasCell, base: Style) -> Span<'static> {
    let mut style = base;
    if let Some(fg) = cell.fg {
        style = style.fg(fg);
    }
    if cell.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    Span::styled(cell.ch.to_string(), style)
}

fn clipped_dot_range(
    st_ms: u64,
    en_ms: u64,
    view_start_ms: u64,
    view_end_ms: u64,
    total_dots: usize,
) -> Option<(usize, usize)> {
    if total_dots == 0
        || view_end_ms <= view_start_ms
        || en_ms <= view_start_ms
        || st_ms >= view_end_ms
    {
        return None;
    }
    let st = st_ms.max(view_start_ms);
    let en = en_ms.min(view_end_ms).max(st);
    let span = (view_end_ms - view_start_ms) as u128;
    let st_rel = (st - view_start_ms) as u128;
    let en_rel = (en - view_start_ms) as u128;
    let st_dot = ((st_rel * total_dots as u128) / span).min(total_dots as u128) as usize;
    if st_dot >= total_dots {
        return None;
    }
    let mut en_dot = (en_rel * total_dots as u128)
        .div_ceil(span)
        .min(total_dots as u128) as usize;
    if en_dot <= st_dot {
        en_dot = (st_dot + 1).min(total_dots);
    }
    if en_dot <= st_dot {
        return None;
    }
    Some((st_dot, en_dot))
}

fn dot_col_timestamp(k: usize, view_start_ms: u64, view_end_ms: u64, total_dots: usize) -> u64 {
    if total_dots == 0 {
        return view_start_ms;
    }
    let span = view_end_ms.saturating_sub(view_start_ms) as u128;
    let offset = (span * k as u128) / total_dots as u128;
    view_start_ms.saturating_add(offset as u64)
}

fn phase_rank(kind: PhaseKind) -> u8 {
    match kind {
        PhaseKind::Metadata => 0,
        PhaseKind::VerifySource => 1,
        PhaseKind::Build => 2,
        PhaseKind::Package => 3,
        PhaseKind::Install => 4,
        PhaseKind::Generic => 4,
    }
}

fn phase_dot_mask(kind: PhaseKind, is_left: bool) -> u8 {
    match kind {
        PhaseKind::VerifySource => {
            if is_left {
                0x44
            } else {
                0xA0
            }
        }
        PhaseKind::Build | PhaseKind::Install | PhaseKind::Generic => {
            if is_left {
                0x47
            } else {
                0xB8
            }
        }
        PhaseKind::Package => {
            if is_left {
                0x46
            } else {
                0xB0
            }
        }
        PhaseKind::Metadata => {
            if is_left {
                0x06
            } else {
                0x30
            }
        }
    }
}

fn phase_color(kind: PhaseKind, node_accent: Color) -> Color {
    match kind {
        PhaseKind::VerifySource => Accent::Amber.color(),
        PhaseKind::Build => Accent::Magenta.color(),
        PhaseKind::Package => Accent::Cyan.color(),
        PhaseKind::Metadata | PhaseKind::Install | PhaseKind::Generic => node_accent,
    }
}

fn node_phase_at(n: &TaskNode, t: u64) -> PhaseKind {
    if let Some(first) = n.phases.first() {
        if t < first.start_ms {
            return first.kind;
        }
    }
    let mut chosen = n
        .phases
        .first()
        .map(|p| p.kind)
        .unwrap_or(PhaseKind::Generic);
    for p in &n.phases {
        if p.start_ms <= t {
            chosen = p.kind;
            if p.end_ms.is_none_or(|e| t < e) {
                return p.kind;
            }
        }
    }
    chosen
}

#[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
fn build_braille_canvas_row(
    s: &UiState,
    n: &TaskNode,
    now_ms: u64,
    view_start_ms: u64,
    view_end_ms: u64,
    bar_w: usize,
    is_parent: bool,
    is_bottleneck: bool,
) -> Vec<CanvasCell> {
    if bar_w == 0 {
        return Vec::new();
    }
    if n.status == NodeStatus::Queued {
        return blank_canvas(bar_w, is_bottleneck);
    }
    let total_dots = bar_w * 2;
    let Some(start_ms) = n.start_ms else {
        return blank_canvas(bar_w, is_bottleneck);
    };
    if view_end_ms <= view_start_ms {
        return blank_canvas(bar_w, is_bottleneck);
    }
    let end_ms = n.end_ms.unwrap_or(now_ms).max(start_ms);
    let range = clipped_dot_range(start_ms, end_ms, view_start_ms, view_end_ms, total_dots);
    let mut sub_mask = vec![0u8; total_dots];
    let mut sub_color: Vec<Option<Color>> = vec![None; total_dots];
    let mut sub_rank = vec![0u8; total_dots];
    let accent_color = n.accent.color();

    if let Some((st_dot, en_dot)) = range {
        let is_fetch = n.id == "fetch";
        let use_node_waveform = !is_fetch && !is_parent && !n.speed_timeline.is_empty();
        if is_fetch || use_node_waveform {
            let active = en_dot - st_dot;
            let mut times: Vec<u64> = Vec::new();
            let mut vals: Vec<u64> = Vec::new();
            let mut use_times = false;
            if is_fetch {
                let timeline: Vec<(u64, u64)> = s
                    .speed_timeline
                    .iter()
                    .copied()
                    .filter(|&(t, _)| t >= start_ms && t <= end_ms)
                    .collect();
                let history_has_nonzero = s.speed_history.iter().any(|&v| v > 0);
                if !timeline.is_empty() {
                    for &(t, v) in &timeline {
                        times.push(t);
                        vals.push(v);
                    }
                    use_times = true;
                } else if !s.speed_timeline.is_empty() {
                    for &(t, v) in &s.speed_timeline {
                        times.push(t);
                        vals.push(v);
                    }
                    use_times = true;
                } else if history_has_nonzero {
                    vals = s.speed_history.clone();
                }
            } else {
                for &(t, v) in &n.speed_timeline {
                    times.push(t);
                    vals.push(v);
                }
                use_times = true;
            }
            let peak = vals.iter().copied().max().unwrap_or(0);
            for j in 0..active {
                let k = st_dot + j;
                let val = if vals.is_empty() || peak == 0 {
                    0
                } else if use_times && times.len() == vals.len() {
                    let t = dot_col_timestamp(k, view_start_ms, view_end_ms, total_dots)
                        .clamp(start_ms, end_ms);
                    let idx = times.iter().rposition(|&ts| ts <= t).unwrap_or(0);
                    vals[idx.min(vals.len() - 1)]
                } else {
                    let idx = ((j as u128 * vals.len() as u128) / active.max(1) as u128) as usize;
                    vals[idx.min(vals.len() - 1)]
                };
                let dots = if val == 0 {
                    1u8
                } else {
                    scale_sample_to_dots(val, peak, 4).clamp(1, 4) as u8
                };
                let is_left = k.is_multiple_of(2);
                sub_mask[k] = braille_col_mask(
                    dots,
                    if is_left {
                        &BRAILLE_LEFT_DOTS
                    } else {
                        &BRAILLE_RIGHT_DOTS
                    },
                );
                sub_color[k] = Some(braille_gradient_color(0, dots, 4));
                sub_rank[k] = dots;
            }
        } else if is_parent {
            for k in st_dot..en_dot {
                let is_left = k.is_multiple_of(2);
                let is_start = k == st_dot;
                let is_end = k + 1 == en_dot;
                let mask = if is_start || is_end {
                    if is_left {
                        0x47
                    } else {
                        0xB8
                    }
                } else if is_left {
                    0x01
                } else {
                    0x08
                };
                sub_mask[k] = mask;
                sub_color[k] = Some(accent_color);
                sub_rank[k] = 1;
            }
        } else {
            let distinct_phase_kinds = {
                let mut kinds: Vec<PhaseKind> = Vec::new();
                for p in &n.phases {
                    if !kinds.contains(&p.kind) {
                        kinds.push(p.kind);
                    }
                }
                kinds.len()
            };
            if !n.phases.is_empty() && distinct_phase_kinds >= 2 {
                for k in st_dot..en_dot {
                    let t = dot_col_timestamp(k, view_start_ms, view_end_ms, total_dots);
                    let kind = node_phase_at(n, t);
                    let is_left = k.is_multiple_of(2);
                    let is_playhead_edge = n.status == NodeStatus::Running && k + 1 == en_dot;
                    sub_mask[k] = if is_playhead_edge {
                        if is_left {
                            0x47
                        } else {
                            0xB8
                        }
                    } else {
                        phase_dot_mask(kind, is_left)
                    };
                    sub_color[k] = Some(phase_color(kind, accent_color));
                    sub_rank[k] = phase_rank(kind);
                }
            } else {
                let metadata = classify_node_phase(&n.id, &n.detail) == PhaseKind::Metadata;
                for k in st_dot..en_dot {
                    let is_left = k.is_multiple_of(2);
                    let mask = if metadata {
                        if is_left {
                            0x06
                        } else {
                            0x30
                        }
                    } else if n.status == NodeStatus::Running {
                        if k + 1 == en_dot {
                            if is_left {
                                0x47
                            } else {
                                0xB8
                            }
                        } else if is_left {
                            0x05
                        } else {
                            0x90
                        }
                    } else if is_left {
                        0x47
                    } else {
                        0xB8
                    };
                    sub_mask[k] = mask;
                    sub_color[k] = Some(accent_color);
                    sub_rank[k] = 1;
                }
            }
        }
    }

    let grid_25 = (total_dots as u128 * 25 / 100) as usize;
    let grid_50 = (total_dots as u128 * 50 / 100) as usize;
    let grid_75 = (total_dots as u128 * 75 / 100) as usize;

    let mut out = Vec::with_capacity(bar_w);
    for c in 0..bar_w {
        let lk = c * 2;
        let rk = lk + 1;
        let lm = sub_mask[lk];
        let rm = sub_mask[rk];
        let mask = lm | rm;
        if mask != 0 {
            let color = if lm != 0 && rm != 0 {
                if sub_rank[rk] > sub_rank[lk] {
                    sub_color[rk]
                } else {
                    sub_color[lk]
                }
            } else if lm != 0 {
                sub_color[lk]
            } else {
                sub_color[rk]
            };
            let ch = char::from_u32(BRAILLE_BASE | u32::from(mask)).unwrap_or('\u{2800}');
            out.push(CanvasCell {
                ch,
                fg: Some(color.unwrap_or(accent_color)),
                bold: is_bottleneck,
            });
        } else {
            let left_grid = lk == grid_25 || lk == grid_50 || lk == grid_75;
            let right_grid = rk == grid_25 || rk == grid_50 || rk == grid_75;
            if left_grid {
                out.push(CanvasCell {
                    ch: '\u{2802}',
                    fg: Some(Color::DarkGray),
                    bold: is_bottleneck,
                });
            } else if right_grid {
                out.push(CanvasCell {
                    ch: '\u{2810}',
                    fg: Some(Color::DarkGray),
                    bold: is_bottleneck,
                });
            } else {
                out.push(CanvasCell {
                    ch: ' ',
                    fg: None,
                    bold: is_bottleneck,
                });
            }
        }
    }
    out
}

#[allow(clippy::needless_range_loop)]
fn build_concurrency_strip(
    s: &UiState,
    now_ms: u64,
    view_start_ms: u64,
    view_end_ms: u64,
    bar_w: usize,
) -> (Vec<CanvasCell>, usize) {
    if bar_w == 0 {
        return (Vec::new(), 0);
    }
    let total_dots = bar_w * 2;
    let mut counts = vec![0usize; total_dots];
    let parent_ids: HashSet<&str> = s
        .nodes
        .iter()
        .filter_map(|n| n.parent_id.as_deref())
        .collect();
    for n in &s.nodes {
        if n.status == NodeStatus::Queued || parent_ids.contains(n.id.as_str()) {
            continue;
        }
        let Some(st) = n.start_ms else {
            continue;
        };
        let en = n.end_ms.unwrap_or(now_ms).max(st);
        if let Some((sd, ed)) = clipped_dot_range(st, en, view_start_ms, view_end_ms, total_dots) {
            for k in sd..ed {
                counts[k] += 1;
            }
        }
    }
    let peak = counts.iter().copied().max().unwrap_or(0);
    let mut cells = Vec::with_capacity(bar_w);
    for c in 0..bar_w {
        let ld = counts[c * 2].min(4) as u8;
        let rd = counts[c * 2 + 1].min(4) as u8;
        if ld == 0 && rd == 0 {
            cells.push(CanvasCell {
                ch: ' ',
                fg: None,
                bold: false,
            });
        } else {
            let maxd = ld.max(rd);
            cells.push(CanvasCell {
                ch: braille_cell(ld, rd),
                fg: Some(braille_gradient_color(0, maxd, 4)),
                bold: false,
            });
        }
    }
    (cells, peak)
}

fn compute_waterfall_viewport(s: &UiState, now_ms: u64, total_span_ms: u64) -> (u64, u64, bool) {
    if !s.zoom_selected || total_span_ms == 0 {
        return (0, total_span_ms, false);
    }
    let vis = s.visible_indices();
    let Some(&idx) = vis.get(s.selected) else {
        return (0, total_span_ms, false);
    };
    let node = &s.nodes[idx];
    let Some(st) = node.start_ms else {
        return (0, total_span_ms, false);
    };
    let mut min_st = st.min(total_span_ms);
    let mut max_en = node
        .end_ms
        .unwrap_or(now_ms)
        .max(st)
        .min(total_span_ms)
        .max(min_st);
    for did in s.descendant_ids(&node.id) {
        let Some(child) = s.nodes.iter().find(|n| n.id == did) else {
            continue;
        };
        if child.status == NodeStatus::Queued {
            continue;
        }
        if let Some(cst) = child.start_ms {
            let cst = cst.min(total_span_ms);
            let cen = child.end_ms.unwrap_or(now_ms).max(cst).min(total_span_ms);
            min_st = min_st.min(cst);
            max_en = max_en.max(cen);
        }
    }
    let span = max_en.saturating_sub(min_st);
    let pad = ((span as u128 * 5 / 100) as u64).max(1);
    let mut vstart = min_st.saturating_sub(pad).min(total_span_ms);
    let mut vend = max_en.saturating_add(pad).min(total_span_ms);
    if vend <= vstart {
        vend = vstart.saturating_add(1).min(total_span_ms);
        if vend <= vstart {
            vstart = total_span_ms.saturating_sub(1);
        }
    }
    let min_window = 10u64.min(total_span_ms);
    if vend.saturating_sub(vstart) < min_window {
        let center = vstart + (vend.saturating_sub(vstart)) / 2;
        vstart = center.saturating_sub(min_window / 2);
        vend = vstart.saturating_add(min_window).min(total_span_ms);
        if vend.saturating_sub(vstart) < min_window {
            vstart = vend.saturating_sub(min_window);
        }
    }
    (vstart, vend, true)
}

fn format_speed_tick(kib_s: f64, use_kib: bool) -> String {
    let kib_s = if kib_s.is_finite() && kib_s > 0.0 {
        kib_s
    } else {
        0.0
    };
    if use_kib {
        if kib_s < 99.95 {
            return format!("{:>4.1}K", kib_s);
        }
        return format!("{:>4.0}K", kib_s.min(9999.0));
    }
    let mbs = kib_s / SPEED_KIB_PER_MIB;
    let gib = mbs / 1024.0;
    if gib >= 99.95 {
        format!("{:>4.0}G", gib.min(9999.0))
    } else if mbs >= 999.5 {
        format!("{:>4.1}G", gib)
    } else if mbs >= 99.95 {
        format!("{:>4.0}M", mbs)
    } else {
        format!("{:>4.1}M", mbs)
    }
}

fn build_braille_grid(samples: &[u64], width: usize, height: usize) -> Vec<Vec<BrailleCell>> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let total_slots = width * 2;
    let total_dot_rows = height * 4;
    let visible = if samples.len() > total_slots {
        &samples[samples.len() - total_slots..]
    } else {
        samples
    };
    let pad_slots = total_slots - visible.len();
    let max_val = visible.iter().copied().max().unwrap_or(0);

    let mut dot_heights = vec![0usize; total_slots];
    if max_val > 0 {
        for (i, &val) in visible.iter().enumerate() {
            dot_heights[pad_slots + i] = scale_sample_to_dots(val, max_val, total_dot_rows);
        }
    }

    let mut rows = Vec::with_capacity(height);
    for row_idx in 0..height {
        let row_from_bottom = height - 1 - row_idx;
        let base_dot = row_from_bottom * 4;
        let mut row = Vec::with_capacity(width);
        for col in 0..width {
            let left_dots = dot_heights[col * 2].saturating_sub(base_dot).min(4) as u8;
            let right_dots = dot_heights[col * 2 + 1].saturating_sub(base_dot).min(4) as u8;
            let ch = braille_cell(left_dots, right_dots);
            let color =
                braille_gradient_color(row_from_bottom, left_dots.max(right_dots), total_dot_rows);
            row.push(BrailleCell { ch, color });
        }
        rows.push(row);
    }
    rows
}

struct BrailleChart<'a> {
    data: &'a [u64],
    block: Option<Block<'a>>,
}

impl<'a> BrailleChart<'a> {
    fn new(data: &'a [u64]) -> Self {
        Self { data, block: None }
    }

    fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }
}

impl Widget for BrailleChart<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let inner = match self.block {
            Some(block) => {
                let inner = block.inner(area);
                block.render(area, buf);
                inner
            }
            None => area,
        };
        let width = inner.width as usize;
        let height = inner.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let show_axis = width >= BRAILLE_AXIS_MIN_INNER_W;
        let axis_w = if show_axis { BRAILLE_AXIS_WIDTH } else { 0 };
        let plot_w = width - axis_w;
        let total_slots = plot_w * 2;
        let visible = if self.data.len() > total_slots {
            &self.data[self.data.len() - total_slots..]
        } else {
            self.data
        };
        let visible_max = visible.iter().copied().max().unwrap_or(0);

        if show_axis {
            let use_kib = visible_max > 0 && visible_max < 1024;
            let axis_style = Style::default().fg(Color::DarkGray);
            for row_idx in 0..height {
                let y = inner.y + row_idx as u16;
                let label = if row_idx == 0 {
                    format_speed_tick(visible_max as f64, use_kib)
                } else if row_idx + 1 == height {
                    format_speed_tick(0.0, use_kib)
                } else if height >= 3 && row_idx == height / 2 {
                    format_speed_tick(visible_max as f64 / 2.0, use_kib)
                } else {
                    "     ".to_string()
                };
                for (i, ch) in label.chars().enumerate() {
                    let dst = &mut buf[(inner.x + i as u16, y)];
                    dst.set_char(ch);
                    dst.set_style(axis_style);
                }
                let sep = &mut buf[(inner.x + 5, y)];
                sep.set_char('▏');
                sep.set_style(axis_style);
            }
        }

        let grid = build_braille_grid(self.data, plot_w, height);
        for (row_idx, row) in grid.iter().enumerate() {
            let y = inner.y + row_idx as u16;
            for (col_idx, cell) in row.iter().enumerate() {
                let x = inner.x + axis_w as u16 + col_idx as u16;
                let dst = &mut buf[(x, y)];
                dst.set_char(cell.ch);
                dst.set_fg(cell.color);
            }
        }
    }
}

fn format_mirror_health_line(prefix: &str, m: &LiveMirror, right_m_inner: usize) -> Line<'static> {
    let cd = if m.cooldown { " [cooldown]" } else { "" };
    let badge = m
        .custom_repo
        .as_deref()
        .filter(|r| !r.is_empty())
        .map(|r| format!(" [custom:{}]", sanitize_display_text(r)))
        .unwrap_or_default();
    let host_budget = 24usize
        .min(right_m_inner.saturating_sub(disp_width(prefix) + disp_width(&badge) + 8))
        .max(1);
    let mut spans = vec![
        Span::styled(prefix.to_string(), Style::default().fg(Color::DarkGray)),
        Span::styled(
            trunc_display(&m.host, host_budget),
            Style::default().fg(Color::White),
        ),
    ];
    if !badge.is_empty() {
        spans.push(Span::styled(badge, Style::default().fg(Color::Magenta)));
    }
    spans.push(Span::styled(
        format!(
            " {:.1} MiB/s ({}ok/{}f){}",
            m.ewma_mbs, m.downloads, m.failures, cd
        ),
        Style::default().fg(if m.failures > 0 {
            Color::Yellow
        } else {
            Color::Green
        }),
    ));
    budget_line(Line::from(spans), right_m_inner)
}

fn tree_ancestor_cont(s: &UiState, idx: usize, last_sib: &HashMap<usize, bool>) -> (String, bool) {
    let n = &s.nodes[idx];
    let depth = s.node_depth(&n.id);
    let mut ancestors: Vec<usize> = Vec::with_capacity(depth);
    let mut cur = n.parent_id.as_deref();
    while let Some(pid) = cur {
        if ancestors.len() >= s.nodes.len() {
            break;
        }
        let Some(pi) = s.nodes.iter().position(|m| m.id == pid) else {
            break;
        };
        ancestors.push(pi);
        cur = s.nodes[pi].parent_id.as_deref();
    }
    ancestors.reverse();
    let mut cont = String::new();
    for ai in ancestors {
        if *last_sib.get(&ai).unwrap_or(&false) {
            cont.push_str("   ");
        } else {
            cont.push_str("│  ");
        }
    }
    let this_last = *last_sib.get(&idx).unwrap_or(&true);
    (cont, this_last)
}

fn compute_total_span_ms(s: &UiState, now_ms: u64) -> u64 {
    s.nodes
        .iter()
        .filter_map(|n| match n.status {
            NodeStatus::Running => Some(now_ms),
            NodeStatus::Queued => None,
            _ => n.end_ms,
        })
        .max()
        .unwrap_or(now_ms)
        .max(1000)
}

struct UiLayout {
    header_area: Rect,
    results_area: Option<Rect>,
    metrics_area: Option<Rect>,
    main_area: Rect,
    log_area: Option<Rect>,
    footer_area: Rect,
    results_lines: Vec<Line<'static>>,
}

fn compute_ui_layout(area: Rect, s: &UiState) -> UiLayout {
    let metrics_height: u16 = if area.height >= 26 { 5 } else { 4 };
    let completed_outcome = s.finish_outcome.as_ref();
    let inner_w_full = area.width.saturating_sub(2) as usize;
    let (show_metrics_bar, results_lines, log_h, show_log_pane, main_min) =
        if let Some(outcome) = completed_outcome {
            let show_m = s.show_metrics && area.height >= if s.show_logs { 28 } else { 22 };
            let max_results_inner = if area.height >= 28 {
                5
            } else if area.height >= 22 {
                4
            } else if area.height >= 16 {
                3
            } else if area.height >= 12 {
                2
            } else if area.height >= 8 {
                1
            } else {
                0
            };
            let r_lines = if max_results_inner > 0 {
                build_results_summary_lines(s, outcome, inner_w_full, max_results_inner)
            } else {
                Vec::new()
            };
            let r_h = if r_lines.is_empty() {
                0u16
            } else {
                (r_lines.len() as u16) + 2
            };
            let lh = if area.height < 30 { 6u16 } else { 8u16 };
            let show_l = s.show_logs
                && area.height >= 3 + 1 + r_h + if show_m { metrics_height } else { 0 } + 6 + lh;
            (show_m, r_lines, lh, show_l, 4u16)
        } else {
            let show_m = s.show_metrics && area.height >= 18;
            let show_l = s.show_logs && area.height >= if show_m { 24 } else { 20 };
            (show_m, Vec::new(), 8u16, show_l, 8u16)
        };

    let mut constraints = vec![Constraint::Length(3)];
    if !results_lines.is_empty() {
        constraints.push(Constraint::Length((results_lines.len() as u16) + 2));
    }
    if show_metrics_bar {
        constraints.push(Constraint::Length(metrics_height));
    }
    constraints.push(Constraint::Min(main_min));
    if show_log_pane {
        constraints.push(Constraint::Length(log_h));
    }
    constraints.push(Constraint::Length(1));

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut slot = 0usize;
    let header_area = vertical[slot];
    slot += 1;
    let results_area = if !results_lines.is_empty() {
        let a = vertical[slot];
        slot += 1;
        Some(a)
    } else {
        None
    };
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

    UiLayout {
        header_area,
        results_area,
        metrics_area,
        main_area,
        log_area,
        footer_area,
        results_lines,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RightLineKind {
    Ruler,
    Strip,
    Span(usize),
    Blank,
}

struct KitCanvasPlan {
    rect: Rect,
    image_id: u32,
    canvas: gfx::RgbaCanvas,
    active_rows: Vec<u16>,
}

struct RenderPlan {
    layout: UiLayout,
    telemetry: Option<KitCanvasPlan>,
    waterfall: Option<KitCanvasPlan>,
}

impl RenderPlan {
    fn targets(&self) -> Vec<&KitCanvasPlan> {
        let mut out = Vec::new();
        if let Some(t) = self.telemetry.as_ref() {
            out.push(t);
        }
        if let Some(w) = self.waterfall.as_ref() {
            out.push(w);
        }
        out
    }
}

fn accent_to_rgb(accent: Accent) -> Rgb {
    match accent.color() {
        Color::Rgb(r, g, b) => Rgb::new(r, g, b),
        Color::Cyan => Rgb::new(86, 208, 208),
        Color::Green => Rgb::new(96, 210, 128),
        Color::Yellow => Rgb::new(235, 225, 110),
        Color::Magenta => Rgb::new(205, 125, 235),
        Color::Red => Rgb::new(235, 120, 120),
        Color::Indexed(215) => Rgb::new(230, 175, 80),
        Color::Indexed(221) => Rgb::new(235, 215, 95),
        Color::Indexed(177) => Rgb::new(205, 125, 235),
        Color::Indexed(203) => Rgb::new(235, 120, 120),
        _ => Rgb::new(190, 190, 190),
    }
}

fn gfx_phase_kind(kind: PhaseKind) -> GfxPhaseKind {
    match kind {
        PhaseKind::VerifySource => GfxPhaseKind::VerifySource,
        PhaseKind::Build => GfxPhaseKind::Build,
        PhaseKind::Package => GfxPhaseKind::Package,
        _ => GfxPhaseKind::Other,
    }
}

fn compute_render_plan(area: Rect, s: &UiState) -> RenderPlan {
    let layout = compute_ui_layout(area, s);
    let mut plan = RenderPlan {
        layout,
        telemetry: None,
        waterfall: None,
    };
    if !s.kitty_active {
        return plan;
    }
    let now_ms = s.now_ms().max(1);
    let total_span_ms = compute_total_span_ms(s, now_ms);
    let cs = s.caps.cell_size;
    let palette = &s.caps.palette;
    let parity = (s.tick & 1) as usize;

    if let Some(ma) = plan.layout.metrics_area {
        let m_split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(ma);
        let has_braille = !s.speed_history.is_empty() && s.speed_history.iter().any(|&v| v > 0);
        if has_braille {
            let inner = Block::default().borders(Borders::ALL).inner(m_split[0]);
            let axis_w = if inner.width as usize >= BRAILLE_AXIS_MIN_INNER_W {
                BRAILLE_AXIS_WIDTH as u16
            } else {
                0
            };
            if inner.width > axis_w && inner.height > 0 {
                let rect = Rect::new(
                    inner.x + axis_w,
                    inner.y,
                    inner.width - axis_w,
                    inner.height,
                );
                let grid_ok = rect.width as usize <= gfx::MAX_CANVAS_GRID_DIM
                    && rect.height as usize <= gfx::MAX_CANVAS_GRID_DIM;
                if grid_ok {
                    let peak = s
                        .speed_history
                        .iter()
                        .copied()
                        .max()
                        .unwrap_or(0)
                        .max((s.peak_speed_mbs * SPEED_KIB_PER_MIB).round().max(0.0) as u64);
                    let canvas = gfx::render_telemetry_canvas(
                        rect.width as usize,
                        rect.height as usize,
                        cs,
                        &s.speed_history,
                        peak,
                        palette,
                    );
                    if canvas.width > 0 && canvas.height > 0 {
                        plan.telemetry = Some(KitCanvasPlan {
                            rect,
                            image_id: KITTY_TELEMETRY_IDS[parity],
                            canvas,
                            active_rows: (0..rect.height).collect(),
                        });
                    }
                }
            }
        }
    }

    {
        let ma = plan.layout.main_area;
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(ma);
        let right = split[1];
        let inner = Block::default().borders(Borders::ALL).inner(right);
        let right_inner_w = right.width.saturating_sub(2) as usize;
        let inner_h = right.height.saturating_sub(2) as usize;
        let dur_w_col = fmt_dur_ms(total_span_ms).chars().count().max(7);
        let tag_col = 8usize.min(right_inner_w.saturating_sub(3 + dur_w_col + 1));
        let bar_w = right_inner_w.saturating_sub(tag_col + 3 + dur_w_col);
        if bar_w > 0 && inner_h > 0 && inner.width > 0 {
            let vis = s.visible_indices();
            let parent_ids: Vec<String> = vis
                .iter()
                .filter_map(|&i| s.nodes[i].parent_id.clone())
                .collect();
            let (view_start_ms, view_end_ms, _) =
                compute_waterfall_viewport(s, now_ms, total_span_ms);
            let insights = compute_run_insights(s);
            let mut right_kinds: Vec<RightLineKind> = Vec::with_capacity(inner_h + 2);
            right_kinds.push(RightLineKind::Ruler);
            right_kinds.push(RightLineKind::Strip);
            let mut left_len = 2usize;
            let mut selected_line_idx = 0usize;
            for (pos, &idx) in vis.iter().enumerate() {
                let n = &s.nodes[idx];
                if pos == s.selected {
                    selected_line_idx = left_len;
                }
                left_len += 1;
                right_kinds.push(RightLineKind::Span(idx));
                let has_detail = !n.detail.is_empty()
                    && (pos == s.selected
                        || n.status == NodeStatus::Running
                        || n.status == NodeStatus::Warn
                        || n.status == NodeStatus::Failed);
                if has_detail {
                    left_len += 1;
                    right_kinds.push(RightLineKind::Blank);
                }
            }
            let scroll_y: u16 = if inner_h > 0 && selected_line_idx + 2 >= inner_h {
                (selected_line_idx + 2 - inner_h) as u16
            } else {
                0
            };
            let total_dots = bar_w * 2;
            let mut counts = vec![0u32; total_dots];
            // Match #25 build_concurrency_strip: count deepest leaves across
            // all nodes (including collapsed descendants) and skip parent_ids.
            let all_parent_ids: std::collections::HashSet<&str> = s
                .nodes
                .iter()
                .filter_map(|n| n.parent_id.as_deref())
                .collect();
            for n in &s.nodes {
                if n.status == NodeStatus::Queued || all_parent_ids.contains(n.id.as_str()) {
                    continue;
                }
                let Some(st) = n.start_ms else { continue };
                let en = n.end_ms.unwrap_or(now_ms).max(st);
                if let Some((sd, ed)) =
                    clipped_dot_range(st, en, view_start_ms, view_end_ms, total_dots)
                {
                    for count in &mut counts[sd..ed] {
                        *count += 1;
                    }
                }
            }
            let throughput: Vec<(u64, u64)> = if !s.speed_timeline.is_empty() {
                s.speed_timeline.clone()
            } else if s.speed_history.iter().any(|&v| v > 0) {
                let n = s.speed_history.len();
                let span = view_end_ms.saturating_sub(view_start_ms);
                s.speed_history
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let t =
                            view_start_ms + ((span as u128 * i as u128) / n.max(1) as u128) as u64;
                        (t, v)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut spec = WaterfallCanvasSpec {
                view_start_ms,
                view_end_ms,
                now_ms,
                heatmap_row: None,
                concurrency: Vec::new(),
                throughput,
                spans: Vec::new(),
            };
            let mut active_rows: Vec<u16> = Vec::new();
            for row_i in 0..inner_h {
                let line_idx = scroll_y as usize + row_i;
                let Some(kind) = right_kinds.get(line_idx).copied() else {
                    continue;
                };
                match kind {
                    RightLineKind::Ruler | RightLineKind::Blank => {}
                    RightLineKind::Strip => {
                        if spec.heatmap_row.is_none() {
                            spec.heatmap_row = Some(row_i);
                            spec.concurrency = counts.clone();
                        }
                        active_rows.push(row_i as u16);
                    }
                    RightLineKind::Span(idx) => {
                        let n = &s.nodes[idx];
                        if n.status == NodeStatus::Queued {
                            continue;
                        }
                        let Some(st) = n.start_ms else { continue };
                        let end = n.end_ms;
                        let is_running = n.status == NodeStatus::Running;
                        let is_fetch = n.id == "fetch";
                        let parent = parent_ids.iter().any(|p| p == &n.id);
                        let is_bottleneck = insights.bottleneck.as_ref().is_some_and(|b| {
                            (b.tag == n.tag && b.label == n.label) || b.label == n.id
                        });
                        let mut distinct_kinds: Vec<PhaseKind> = Vec::new();
                        for p in &n.phases {
                            if !distinct_kinds.contains(&p.kind) {
                                distinct_kinds.push(p.kind);
                            }
                        }
                        let phases: Vec<PhaseSegment> =
                            if !n.phases.is_empty() && distinct_kinds.len() >= 2 {
                                n.phases
                                    .iter()
                                    .map(|p| PhaseSegment {
                                        start_ms: p.start_ms,
                                        end_ms: p
                                            .end_ms
                                            .unwrap_or(end.unwrap_or(now_ms))
                                            .max(p.start_ms),
                                        kind: gfx_phase_kind(p.kind),
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            };
                        // Match #25 per-package waveforms: non-fetch, non-parent
                        // nodes with a node-local speed timeline render their own
                        // waveform instead of a flat pill.
                        let waveform = if !is_fetch && !parent && !n.speed_timeline.is_empty() {
                            n.speed_timeline.clone()
                        } else {
                            Vec::new()
                        };
                        spec.spans.push(WaterfallSpanSpec {
                            row: row_i,
                            start_ms: st,
                            end_ms: end,
                            accent: accent_to_rgb(n.accent),
                            parent,
                            bottleneck: is_bottleneck,
                            running: is_running,
                            is_fetch,
                            waveform,
                            phases,
                        });
                        active_rows.push(row_i as u16);
                    }
                }
            }
            if !active_rows.is_empty()
                && bar_w <= gfx::MAX_CANVAS_GRID_DIM
                && inner_h <= gfx::MAX_CANVAS_GRID_DIM
            {
                let rect = Rect::new(
                    inner.x + (tag_col as u16 + 2),
                    inner.y,
                    bar_w as u16,
                    inner_h as u16,
                );
                let canvas = gfx::render_waterfall_canvas(bar_w, inner_h, cs, &spec, palette);
                if canvas.width > 0 && canvas.height > 0 {
                    plan.waterfall = Some(KitCanvasPlan {
                        rect,
                        image_id: KITTY_WATERFALL_IDS[parity],
                        canvas,
                        active_rows,
                    });
                }
            }
        }
    }
    plan
}

fn renderer_indicator_spans(s: &UiState) -> Vec<Span<'static>> {
    let (label, color) = if s.kitty_active {
        ("Kitty", Color::Green)
    } else {
        ("Braille", Color::Yellow)
    };
    vec![
        Span::styled(
            "[g]",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {} ", label),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn overlay_kitty_placeholders(buf: &mut Buffer, target: &KitCanvasPlan) {
    let fg = gfx::image_id_to_fg_color(target.image_id);
    let max_y = buf.area.y.saturating_add(buf.area.height);
    let max_x = buf.area.x.saturating_add(buf.area.width);
    for &row in &target.active_rows {
        if row >= target.rect.height {
            continue;
        }
        let y = target.rect.y.saturating_add(row);
        if y >= max_y {
            continue;
        }
        for col in 0..target.rect.width {
            let x = target.rect.x.saturating_add(col);
            if x >= max_x {
                break;
            }
            let cell = &mut buf[(x, y)];
            cell.set_symbol(&gfx::placeholder_cell_string(row as usize, col as usize));
            cell.modifier = Modifier::empty();
            cell.set_style(Style::default().fg(fg).bg(Color::Reset));
        }
    }
}

/// Ratatui cell-accurate observability dashboard renderer.
#[allow(dead_code)]
pub fn draw_ui(f: &mut Frame, s: &UiState) {
    let plan = compute_render_plan(f.area(), s);
    draw_ui_with_plan(f, s, &plan);
}

fn draw_ui_with_plan(f: &mut Frame, s: &UiState, plan: &RenderPlan) {
    let area = f.area();
    let layout = &plan.layout;
    let header_area = layout.header_area;
    let results_area = layout.results_area;
    let metrics_area = layout.metrics_area;
    let main_area = layout.main_area;
    let log_area = layout.log_area;
    let footer_area = layout.footer_area;
    let now_ms = s.now_ms().max(1);
    let total_span_ms = compute_total_span_ms(s, now_ms);
    let completed_outcome = s.finish_outcome.as_ref();
    let inner_w_full = area.width.saturating_sub(2) as usize;

    // 1. Top Header Bar
    let inner_header_w = inner_w_full;
    let header = if let Some(outcome) = completed_outcome {
        let (badge_text, badge_color) = outcome_badge_style(outcome.kind());
        let off_done = outcome.official_downloaded + outcome.official_cached;
        let ctx_text = if outcome.kind() == FinishKind::UpToDate {
            String::new()
        } else if off_done > 0 {
            let total = s.total_pkgs.max(off_done);
            if s.aur_outdated > 0 {
                format!(
                    "{}/{} pkgs · AUR {}/{}",
                    off_done,
                    total,
                    outcome.aur_built + outcome.aur_cached,
                    s.aur_outdated
                )
            } else {
                format!("{}/{} pkgs", off_done, total)
            }
        } else if s.aur_outdated > 0 {
            format!(
                "AUR {}/{}",
                outcome.aur_built + outcome.aur_cached,
                s.aur_outdated
            )
        } else {
            String::new()
        };
        let seps_w = 6usize; // "│ " + " │ " + trailing " "
        let mut title_text = format!(" {} ", sanitize_display_text(&s.title));
        let mut elapsed_text = format!("total {}", fmt_dur_ms(now_ms));
        let badge_w = disp_width(badge_text);
        let mut body_spans: Vec<Span> = Vec::new();
        if inner_header_w <= badge_w + 2 {
            body_spans.push(Span::styled(
                trunc_display(badge_text, inner_header_w),
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            let max_title = inner_header_w
                .saturating_sub(seps_w + badge_w + disp_width(&elapsed_text))
                .max(4);
            if disp_width(&title_text) > max_title {
                title_text = trunc_display(&title_text, max_title);
            }
            let max_elapsed =
                inner_header_w.saturating_sub(seps_w + badge_w + disp_width(&title_text));
            if disp_width(&elapsed_text) > max_elapsed {
                elapsed_text = trunc_display(&elapsed_text, max_elapsed);
            }
            let avail_ctx = inner_header_w.saturating_sub(
                seps_w + disp_width(&title_text) + badge_w + disp_width(&elapsed_text),
            );
            let ctx_suffix = if !ctx_text.is_empty() && disp_width(&ctx_text) + 3 <= avail_ctx {
                format!(" · {}", ctx_text)
            } else {
                String::new()
            };
            body_spans.push(Span::styled(
                title_text,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            body_spans.push(Span::styled("│ ", Style::default().fg(Color::DarkGray)));
            body_spans.push(Span::styled(
                badge_text,
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ));
            if !ctx_suffix.is_empty() {
                body_spans.push(Span::styled(ctx_suffix, Style::default().fg(Color::White)));
            }
            body_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            body_spans.push(Span::styled(
                elapsed_text,
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let hdr_line = budget_line(Line::from(body_spans), inner_header_w);
        Paragraph::new(hdr_line).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(badge_color)),
        )
    } else {
        let eta_str = if s.fetch_active {
            compute_eta(s.bytes_done, s.bytes_total, s.speed_mbs)
                .map(|e| format!(" · ETA {}", e))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let pkg_part = if s.fetch_active && s.total_pkgs > 0 {
            format!(
                "{}/{} pkgs · {:.1}/{:.1} MiB · {:.1} MiB/s",
                s.done_pkgs,
                s.total_pkgs,
                s.bytes_done as f64 / (1024.0 * 1024.0),
                s.bytes_total as f64 / (1024.0 * 1024.0),
                s.speed_mbs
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
        } else if s.total_pkgs > 0 {
            format!("{}/{} pkgs · complete", s.done_pkgs, s.total_pkgs)
        } else {
            "official + AUR".to_string()
        };
        let aur_badge = if s.fetch_active && s.total_pkgs > 0 && s.aur_outdated > 0 {
            let layer = if s.aur_layer_total > 0 {
                format!(" · L{}/{}", s.aur_layer_cur, s.aur_layer_total)
            } else {
                String::new()
            };
            format!(
                " · AUR {}/{} done{}",
                s.aur_built + s.aur_cached,
                s.aur_outdated,
                layer
            )
        } else {
            String::new()
        };
        let body_base = format!("{}{}", pkg_part, aur_badge);
        let body_with_eta = if s.fetch_active && s.total_pkgs > 0 && !eta_str.is_empty() {
            format!("{}{}{}", pkg_part, eta_str, aur_badge)
        } else {
            body_base.clone()
        };
        let mut title_text = format!(" {} ", sanitize_display_text(&s.title));
        let mut elapsed_text = format!("elapsed {}", fmt_dur_ms(now_ms));
        let seps_w = 5usize;
        if inner_header_w <= seps_w + 4 {
            title_text = trunc_display(&title_text, inner_header_w);
            elapsed_text.clear();
        } else {
            let max_title = inner_header_w
                .saturating_sub(seps_w + disp_width(&elapsed_text))
                .max(4);
            if disp_width(&title_text) > max_title {
                title_text = trunc_display(&title_text, max_title);
            }
            let max_elapsed = inner_header_w.saturating_sub(seps_w + disp_width(&title_text));
            if disp_width(&elapsed_text) > max_elapsed {
                elapsed_text = trunc_display(&elapsed_text, max_elapsed);
            }
        }
        let avail_body = inner_header_w
            .saturating_sub(disp_width(&title_text) + disp_width(&elapsed_text) + seps_w);
        let body_text = if disp_width(&body_with_eta) <= avail_body {
            body_with_eta
        } else if disp_width(&body_base) <= avail_body {
            body_base
        } else {
            trunc_middle(&body_base, avail_body)
        };
        let hdr_line = Line::from(vec![
            Span::styled(
                title_text,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("│ ", Style::default().fg(Color::DarkGray)),
            Span::styled(body_text, Style::default().fg(Color::White)),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                elapsed_text,
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        let hdr_line = budget_line(hdr_line, inner_header_w);
        Paragraph::new(hdr_line).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
    };
    f.render_widget(header, header_area);

    // 1b. Completed-mode Results Summary Panel
    if let (Some(ra), Some(outcome)) = (results_area, completed_outcome) {
        let (badge_text, outcome_color) = outcome_badge_style(outcome.kind());
        let r_title = fit_title(
            &format!(" RESULTS SUMMARY · {} ", badge_text),
            ra.width.saturating_sub(2) as usize,
        );
        let r_block = Block::default()
            .title(Span::styled(
                r_title,
                Style::default()
                    .fg(outcome_color)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(outcome_color));
        f.render_widget(
            Paragraph::new(layout.results_lines.clone()).block(r_block),
            ra,
        );
    }

    // 2. Observability Telemetry Strip (Braille chart + Mirror/System/AUR Health)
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
        let left_m_inner = m_split[0].width.saturating_sub(2) as usize;
        let right_m_inner = m_split[1].width.saturating_sub(2) as usize;
        let right_m_inner_h = m_split[1].height.saturating_sub(2) as usize;
        let has_braille = !s.speed_history.is_empty() && s.speed_history.iter().any(|&v| v > 0);
        let raw_left_title = if has_braille {
            let axis_w = if left_m_inner >= BRAILLE_AXIS_MIN_INNER_W {
                BRAILLE_AXIS_WIDTH
            } else {
                0
            };
            let plot_slots = left_m_inner.saturating_sub(axis_w) * 2;
            let vis = if plot_slots > 0 && s.speed_history.len() > plot_slots {
                &s.speed_history[s.speed_history.len() - plot_slots..]
            } else {
                &s.speed_history[..]
            };
            let avg_mbs = if vis.is_empty() {
                0.0
            } else {
                let sum: u128 = vis.iter().map(|&v| u128::from(v)).sum();
                (sum as f64 / vis.len() as f64) / SPEED_KIB_PER_MIB
            };
            if s.fetch_active {
                if left_m_inner >= 62 {
                    format!(
                        " TELEMETRY · {:.1} MiB/s · avg {:.1} · peak {:.1} · cache {:.0}% · fail {} ",
                        s.speed_mbs, avg_mbs, s.peak_speed_mbs, cache_pct, s.mirror_failovers
                    )
                } else if left_m_inner >= 42 {
                    format!(
                        " TELEMETRY · {:.1} · avg {:.1} · peak {:.1} MiB/s ",
                        s.speed_mbs, avg_mbs, s.peak_speed_mbs
                    )
                } else {
                    format!(
                        " TELEMETRY · {:.1}/{:.1} MiB/s ",
                        s.speed_mbs, s.peak_speed_mbs
                    )
                }
            } else if left_m_inner >= 56 {
                format!(
                    " TELEMETRY · avg {:.1} · peak {:.1} MiB/s · cache {:.0}% · fail {} ",
                    avg_mbs, s.peak_speed_mbs, cache_pct, s.mirror_failovers
                )
            } else if left_m_inner >= 36 {
                format!(
                    " TELEMETRY · avg {:.1} · peak {:.1} MiB/s ",
                    avg_mbs, s.peak_speed_mbs
                )
            } else {
                format!(" TELEMETRY · peak {:.1} MiB/s ", s.peak_speed_mbs)
            }
        } else {
            format!(
                " TELEMETRY · peak {:.1} MiB/s · cache {:.0}% · failovers {} ",
                s.peak_speed_mbs, cache_pct, s.mirror_failovers
            )
        };
        let left_title = fit_title(&raw_left_title, left_m_inner);
        let left_m_block = Block::default()
            .title(Span::styled(
                left_title,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));

        if has_braille {
            let chart = BrailleChart::new(&s.speed_history).block(left_m_block);
            f.render_widget(chart, m_split[0]);
            if let Some(target) = plan.telemetry.as_ref() {
                overlay_kitty_placeholders(f.buffer_mut(), target);
            }
        } else {
            let done_nodes = s
                .nodes
                .iter()
                .filter(|n| n.status == NodeStatus::Done)
                .count();
            let line_one = budget_line(
                Line::from(vec![
                    Span::styled(" workers: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{}", s.active_workers),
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
                left_m_inner,
            );
            let line_two = budget_line(
                Line::from(Span::styled(
                    " throughput Braille chart activates during network fetch",
                    Style::default().fg(Color::DarkGray),
                )),
                left_m_inner,
            );
            let info_p = Paragraph::new(vec![line_one, line_two]).block(left_m_block);
            f.render_widget(info_p, m_split[0]);
        }

        // Right health panel: top mirror(s) + process RSS + system load + AUR counters
        let mut health_lines: Vec<Line> = Vec::new();
        if s.fetch_active {
            if let Some(m) = s.top_mirrors.first() {
                health_lines.push(format_mirror_health_line(" mirror: ", m, right_m_inner));
                if right_m_inner_h >= 3 {
                    if let Some(m2) = s.top_mirrors.get(1) {
                        health_lines.push(format_mirror_health_line(
                            " mirror: ",
                            m2,
                            right_m_inner,
                        ));
                    }
                }
            } else {
                health_lines.push(budget_line(
                    Line::from(Span::styled(
                        " mirrors: awaiting fetch telemetry",
                        Style::default().fg(Color::DarkGray),
                    )),
                    right_m_inner,
                ));
            }
        } else if s.aur_outdated > 0 {
            let layer = if s.aur_layer_total > 0 {
                format!(" · L{}/{}", s.aur_layer_cur, s.aur_layer_total)
            } else {
                String::new()
            };
            health_lines.push(budget_line(
                Line::from(vec![
                    Span::styled(" AUR: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!(
                            "built {} · cached {} · fail {}{}",
                            s.aur_built, s.aur_cached, s.aur_failed, layer
                        ),
                        Style::default().fg(Color::Magenta),
                    ),
                ]),
                right_m_inner,
            ));
        } else {
            health_lines.push(budget_line(
                Line::from(Span::styled(
                    " mirrors: awaiting fetch telemetry",
                    Style::default().fg(Color::DarkGray),
                )),
                right_m_inner,
            ));
        }
        health_lines.push(budget_line(
            Line::from(vec![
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
            ]),
            right_m_inner,
        ));
        if right_m_inner_h >= 3 && health_lines.len() < 3 {
            let mut spans = vec![
                Span::styled(" peak: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("RSS {:.1} MiB", s.peak_rss_kib as f64 / 1024.0),
                    Style::default().fg(Color::Cyan),
                ),
            ];
            if s.total_pkgs > 0 {
                spans.push(Span::styled(
                    "  cache: ",
                    Style::default().fg(Color::DarkGray),
                ));
                spans.push(Span::styled(
                    format!("{}/{} pkgs", s.cached_pkgs, s.total_pkgs),
                    Style::default().fg(Color::Green),
                ));
                spans.push(Span::styled(
                    "  failovers: ",
                    Style::default().fg(Color::DarkGray),
                ));
                spans.push(Span::styled(
                    format!("{}", s.mirror_failovers),
                    Style::default().fg(if s.mirror_failovers > 0 {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    }),
                ));
            } else {
                let done_nodes = s
                    .nodes
                    .iter()
                    .filter(|n| n.status == NodeStatus::Done)
                    .count();
                spans.push(Span::styled(
                    "  spans: ",
                    Style::default().fg(Color::DarkGray),
                ));
                spans.push(Span::styled(
                    format!("{}/{} done", done_nodes, s.nodes.len()),
                    Style::default().fg(Color::Green),
                ));
            }
            health_lines.push(budget_line(Line::from(spans), right_m_inner));
        }

        let right_title = fit_title(" SYSTEM & MIRROR HEALTH ", right_m_inner);
        let right_m_block = Block::default()
            .title(Span::styled(
                right_title,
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
    let dur_w_col = fmt_dur_ms(total_span_ms).chars().count().max(7);
    let tag_col = 8usize.min(right_inner_w.saturating_sub(3 + dur_w_col + 1));
    let bar_w = right_inner_w.saturating_sub(tag_col + 3 + dur_w_col);

    let parent_ids: Vec<String> = vis
        .iter()
        .filter_map(|&i| s.nodes[i].parent_id.clone())
        .collect();
    let mut last_pos_by_parent: HashMap<Option<String>, usize> = HashMap::new();
    for (pos, &idx) in vis.iter().enumerate() {
        last_pos_by_parent.insert(s.nodes[idx].parent_id.clone(), pos);
    }
    let mut last_sib: HashMap<usize, bool> = HashMap::with_capacity(vis.len());
    for (pos, &idx) in vis.iter().enumerate() {
        let key = s.nodes[idx].parent_id.clone();
        last_sib.insert(idx, last_pos_by_parent.get(&key) == Some(&pos));
    }
    let insights = compute_run_insights(s);
    let (view_start_ms, view_end_ms, zoomed) = compute_waterfall_viewport(s, now_ms, total_span_ms);
    let ruler_text = build_ruler_range(bar_w, view_start_ms, view_end_ms);
    left_lines.push(budget_line(
        Line::from(Span::styled(
            format!(
                " Phase & AUR Tree ({})",
                if s.show_done {
                    "all"
                } else {
                    "whisper: active"
                }
            ),
            Style::default().fg(Color::DarkGray),
        )),
        left_inner_w,
    ));
    right_lines.push(budget_line(
        Line::from(vec![
            Span::raw(" ".repeat(tag_col + 2)),
            Span::styled(ruler_text, Style::default().fg(Color::DarkGray)),
        ]),
        right_inner_w,
    ));

    let (strip_cells, peak_parallel) =
        build_concurrency_strip(s, now_ms, view_start_ms, view_end_ms, bar_w);
    let pipeline_summary = if peak_parallel <= 1 {
        " Pipeline · serial".to_string()
    } else {
        format!(" Pipeline · max {}× parallel", peak_parallel)
    };
    left_lines.push(budget_line(
        Line::from(Span::styled(
            pipeline_summary,
            Style::default().fg(Color::DarkGray),
        )),
        left_inner_w,
    ));
    let mut strip_spans: Vec<Span> = vec![Span::raw(" ".repeat(tag_col + 2))];
    for cell in &strip_cells {
        strip_spans.push(canvas_cell_span(cell, Style::default()));
    }
    let strip_used = tag_col + 2 + strip_cells.len();
    let strip_pad = right_inner_w.saturating_sub(strip_used);
    if strip_pad > 0 {
        strip_spans.push(Span::raw(" ".repeat(strip_pad)));
    }
    right_lines.push(budget_line(Line::from(strip_spans), right_inner_w));

    let mut selected_line_idx = 0usize;
    for (pos, &idx) in vis.iter().enumerate() {
        let n = &s.nodes[idx];
        let is_sel = pos == s.selected;
        if is_sel {
            selected_line_idx = left_lines.len();
        }
        let (glyph, gcol, _) = status_glyph(n.status, s.tick);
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

        let dur_w = disp_width(&dur_str).max(6);
        let has_children = s.has_children_in_state(&n.id);
        let child_count = s.child_count_in_state(&n.id);
        let is_collapsed = s.collapsed.contains(&n.id);
        let marker = if has_children {
            if is_collapsed {
                "▸"
            } else {
                "▾"
            }
        } else {
            ""
        };
        let (cont, this_last) = tree_ancestor_cont(s, idx, &last_sib);
        let branch_char = if this_last { "└─" } else { "├─" };
        let branch_str = format!(" {}{}{} ", cont, branch_char, marker);
        let branch_w = disp_width(&branch_str);
        let badge = if has_children && is_collapsed {
            format!(" ({})", child_count)
        } else {
            String::new()
        };
        let raw_title = format!("{} {}{}", n.tag, n.label, badge);
        if left_inner_w < dur_w + branch_w + 6 {
            let compact = format!("{} {} {} {}{}", marker, glyph, n.tag, n.label, badge);
            left_lines.push(budget_line(
                Line::from(Span::styled(
                    trunc_display(&compact, left_inner_w),
                    row_bg.fg(if is_sel { Color::White } else { Color::Gray }),
                )),
                left_inner_w,
            ));
        } else {
            let name_budget = left_inner_w.saturating_sub(dur_w + branch_w + 4);
            let title_str = pad_display_right(&raw_title, name_budget);
            left_lines.push(budget_line(
                Line::from(vec![
                    Span::styled(branch_str, row_bg.fg(Color::DarkGray)),
                    Span::styled(format!("{} ", glyph), row_bg.fg(gcol)),
                    Span::styled(
                        title_str,
                        if is_sel {
                            row_bg.fg(Color::White).add_modifier(Modifier::BOLD)
                        } else {
                            row_bg.fg(Color::Gray)
                        },
                    ),
                    Span::styled(
                        format!(" {:>width$} ", dur_str, width = dur_w),
                        row_bg.fg(Color::DarkGray),
                    ),
                ]),
                left_inner_w,
            ));
        }

        let is_parent = parent_ids.iter().any(|p| p == &n.id);
        let is_bottleneck = insights
            .bottleneck
            .as_ref()
            .is_some_and(|b| (b.tag == n.tag && b.label == n.label) || b.label == n.id);
        let canvas = build_braille_canvas_row(
            s,
            n,
            now_ms,
            view_start_ms,
            view_end_ms,
            bar_w,
            is_parent,
            is_bottleneck,
        );
        let short_tag = pad_display_right(n.tag.trim_matches(|c| c == '[' || c == ']'), tag_col);
        let mut row_spans: Vec<Span> = vec![Span::styled(
            format!(" {} ", short_tag),
            row_bg.fg(Color::DarkGray),
        )];
        for cell in &canvas {
            row_spans.push(canvas_cell_span(cell, row_bg));
        }
        row_spans.push(Span::styled(
            format!(" {}", pad_display_left(&dur_str, dur_w_col)),
            row_bg.fg(Color::DarkGray),
        ));
        right_lines.push(budget_line(Line::from(row_spans), right_inner_w));

        if !n.detail.is_empty()
            && (is_sel
                || n.status == NodeStatus::Running
                || n.status == NodeStatus::Warn
                || n.status == NodeStatus::Failed)
        {
            let lead = format!(" {}{} └─ ", cont, if this_last { "  " } else { "│ " });
            let det_w = left_inner_w.saturating_sub(disp_width(&lead));
            left_lines.push(budget_line(
                Line::from(vec![
                    Span::styled(lead, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        trunc_display(&n.detail, det_w),
                        Style::default().fg(match n.status {
                            NodeStatus::Failed => Color::Red,
                            NodeStatus::Warn => Color::Yellow,
                            NodeStatus::Running => n.accent.color(),
                            _ => Color::DarkGray,
                        }),
                    ),
                ]),
                left_inner_w,
            ));
            right_lines.push(Line::from(Span::raw("")));
        }
    }

    // Synchronized scroll offset so selected row stays in view and left/right stay 1:1 aligned
    let scroll_y: u16 = if inner_h > 0 && selected_line_idx + 2 >= inner_h {
        (selected_line_idx + 2 - inner_h) as u16
    } else {
        0
    };

    let left_pane_title = if completed_outcome.is_some() {
        " COMPLETED NOM TREE "
    } else {
        " ACTIVE NOM TREE "
    };
    let right_pane_title = if completed_outcome.is_some() {
        if zoomed {
            format!(
                " FINAL WATERFALL · ZOOM {} → {} ",
                fmt_dur_ms(view_start_ms),
                fmt_dur_ms(view_end_ms)
            )
        } else {
            format!(" FINAL WATERFALL (0s → {}) ", fmt_dur_ms(total_span_ms))
        }
    } else if zoomed {
        format!(
            " LIVE WATERFALL · ZOOM {} → {} ",
            fmt_dur_ms(view_start_ms),
            fmt_dur_ms(view_end_ms)
        )
    } else {
        format!(" LIVE WATERFALL (0s → {}) ", fmt_dur_ms(total_span_ms))
    };
    let left_block = Block::default()
        .title(Span::styled(
            fit_title(left_pane_title, left_inner_w),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let right_block = Block::default()
        .title(Span::styled(
            fit_title(&right_pane_title, right_inner_w),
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
    if let Some(target) = plan.waterfall.as_ref() {
        overlay_kitty_placeholders(f.buffer_mut(), target);
    }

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
                            format!(" {}", sanitize_display_text(l)),
                            Style::default().fg(Color::Gray),
                        ))
                    })
                    .collect();
                (
                    fit_title(
                        &format!(
                            " LOG PEEK · {} {} ({} lines) ",
                            n.tag,
                            n.label,
                            n.logs.len()
                        ),
                        la.width.saturating_sub(2) as usize,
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
    let zoom_label = if s.zoom_selected {
        " unzoom "
    } else {
        " zoom "
    };
    let width = area.width as usize;
    let key_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(Color::DarkGray);
    let indicator = renderer_indicator_spans(s);
    let mk_group = |key: &'static str, label: &'static str| -> Vec<Span<'static>> {
        vec![
            Span::styled(key, key_style),
            Span::styled(label, desc_style),
        ]
    };
    let mut groups: Vec<(Vec<Span<'static>>, bool)> = Vec::new();
    if let Some(outcome) = completed_outcome {
        let (_, exit_color) = outcome_badge_style(outcome.kind());
        let lead = if area.width >= 81 {
            " [Enter/q/Esc]"
        } else {
            "[Enter/q/Esc]"
        };
        groups.push((
            vec![
                Span::styled(
                    lead,
                    Style::default().fg(exit_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" exit  ", Style::default().fg(Color::White)),
            ],
            true,
        ));
        let full = area.width >= 115;
        if full {
            groups.push((mk_group("[j/k ↑↓]", " nav "), false));
        } else {
            groups.push((mk_group("[j/k]", " nav "), false));
        }
        groups.push((mk_group("[l]", " log  "), false));
        groups.push((mk_group("[m]", " telem  "), false));
        groups.push((mk_group("[←→␣]", " fold "), true));
        groups.push((indicator, true));
        groups.push((mk_group("[z]", zoom_label), true));
    } else {
        let full = area.width >= 115;
        if full {
            groups.push((mk_group(" [j/k ↑↓]", " sel "), false));
            groups.push((mk_group("[Enter/l]", " log "), false));
        } else {
            groups.push((mk_group(" [j/k]", " sel "), false));
            groups.push((mk_group("[l]", " log "), false));
        }
        groups.push((mk_group("[m]", " telem "), false));
        groups.push((mk_group("[←→␣]", " fold "), true));
        groups.push((indicator, true));
        groups.push((mk_group("[q/Ctrl-C]", " cancel "), true));
        groups.push((mk_group("[z]", zoom_label), true));
    }
    let group_w =
        |g: &[Span<'static>]| -> usize { g.iter().map(|sp| disp_width(sp.content.as_ref())).sum() };
    let mandatory_w: usize = groups
        .iter()
        .filter(|(_, mandatory)| *mandatory)
        .map(|(spans, _)| group_w(spans))
        .sum();
    let mut optional_budget = width.saturating_sub(mandatory_w);
    let mut footer_spans: Vec<Span<'static>> = Vec::new();
    for (spans, mandatory) in groups {
        if mandatory {
            footer_spans.extend(spans);
        } else {
            let w = group_w(&spans);
            if w <= optional_budget {
                optional_budget -= w;
                footer_spans.extend(spans);
            }
        }
    }
    let whisper = vec![
        Span::styled("[Tab]", key_style),
        Span::styled(" whisper  ", desc_style),
    ];
    let used_w: usize = footer_spans
        .iter()
        .map(|sp| disp_width(sp.content.as_ref()))
        .sum();
    if used_w + group_w(&whisper) <= width {
        footer_spans.extend(whisper);
    }
    let footer_line = budget_line(Line::from(footer_spans), width);
    let footer = Paragraph::new(footer_line);
    f.render_widget(footer, footer_area);
}

#[derive(Clone, Debug, PartialEq)]
struct BottleneckInfo {
    tag: String,
    label: String,
    duration_ms: u64,
    share_pct: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RunInsights {
    bottleneck: Option<BottleneckInfo>,
    tip: Option<String>,
}

fn compute_run_insights(s: &UiState) -> RunInsights {
    let total_ms = s.now_ms().max(1);
    let syu_dur_ms = s
        .nodes
        .iter()
        .find(|n| n.id == "syu" && n.status != NodeStatus::Queued)
        .map(|n| n.elapsed_ms(total_ms))
        .unwrap_or(0);
    let mut top_node: Option<(&TaskNode, u64)> = None;
    let mut dominant_hook: Option<(&TaskNode, u64)> = None;
    let mut slow_mkinitcpio: Option<(&TaskNode, u64)> = None;

    for n in &s.nodes {
        if n.status == NodeStatus::Queued {
            continue;
        }
        let dur_ms = n.elapsed_ms(total_ms);
        let is_child =
            n.id.starts_with("alpm:") || n.id.starts_with("hook:") || n.id == "aur-review";
        if !is_child && top_node.map(|(_, d)| dur_ms > d).unwrap_or(true) {
            top_node = Some((n, dur_ms));
        }
        if n.id.starts_with("hook:") {
            if n.parent_id.as_deref().unwrap_or("syu") == "syu"
                && dominant_hook.map(|(_, d)| dur_ms > d).unwrap_or(true)
            {
                dominant_hook = Some((n, dur_ms));
            }
            if dur_ms >= 8_000
                && n.label.to_ascii_lowercase().contains("mkinitcpio")
                && slow_mkinitcpio.map(|(_, d)| dur_ms > d).unwrap_or(true)
            {
                slow_mkinitcpio = Some((n, dur_ms));
            }
        }
    }

    if let (Some((bn, _)), Some((hk, hd))) = (top_node, dominant_hook) {
        if bn.id == "syu"
            && syu_dur_ms > 0
            && hd.saturating_mul(100) >= syu_dur_ms.saturating_mul(40)
        {
            top_node = Some((hk, hd));
        }
    }

    let bottleneck = top_node.map(|(bn, d)| BottleneckInfo {
        tag: bn.tag.clone(),
        label: bn.label.clone(),
        duration_ms: d,
        share_pct: ((d as f64 / total_ms as f64) * 100.0).min(100.0),
    });

    let slowest_built_src = s
        .aur_packages
        .iter()
        .filter(|p| p.status == "built" && p.kind != "bin" && p.duration_ms >= 25_000)
        .max_by_key(|p| p.duration_ms);
    let tip = if s.mirror_failovers >= 2 {
        let all_custom =
            !s.top_mirrors.is_empty() && s.top_mirrors.iter().all(|m| m.custom_repo.is_some());
        Some(if all_custom {
            format!(
                "{} mirror failovers observed — check custom repo server availability (reflector manages only /etc/pacman.d/mirrorlist)",
                s.mirror_failovers
            )
        } else {
            format!(
                "{} mirror failovers observed — run `pacbolt mirrors --apply` to refresh slow/flaky mirrors",
                s.mirror_failovers
            )
        })
    } else if let Some((hk, d)) = slow_mkinitcpio {
        Some(format!(
            "{} spent {} — check /etc/mkinitcpio.conf (COMPRESSION=\"zstd\", COMPRESSION_OPTIONS=(-T0))",
            hk.label,
            fmt_dur_ms(d)
        ))
    } else {
        slowest_built_src.map(|slow| {
            let pkg_name = if slow.package_base.is_empty() {
                slow.name.as_str()
            } else {
                slow.package_base.as_str()
            };
            format!(
                "{} [{}] spent {} building from source — check `pacbolt aur --bin-alts` for prebuilt -bin faster updates",
                pkg_name,
                slow.kind,
                fmt_dur_ms(slow.duration_ms)
            )
        })
    };

    RunInsights { bottleneck, tip }
}

/// Compact permanent Waterfall + Observability receipt printed into normal scrollback on TUI exit.
pub fn render_receipt(s: &UiState, cols: usize) -> String {
    if s.nodes.is_empty() {
        return String::new();
    }
    let w = cols.min(108);
    let total_ms = s.now_ms().max(1);
    let dur_w = fmt_dur_ms(total_ms).chars().count().max(7);
    let lbl_w = 28usize.min(w.saturating_sub(8 + dur_w));
    let bar_w = if lbl_w == 28 {
        w.saturating_sub(36 + dur_w)
    } else {
        w.saturating_sub(8 + lbl_w + dur_w)
    };
    let dim = "\x1b[38;5;244m";
    let bold = "\x1b[1m";
    let cyan = "\x1b[38;5;75m";
    let yellow = "\x1b[38;5;221m";
    let reset = "\x1b[0m";

    let mut out = String::new();
    let title_text = trunc_display(
        &format!(
            "{} waterfall (total {})",
            sanitize_display_text(&s.title),
            fmt_dur_ms(total_ms)
        ),
        w,
    );
    out.push_str(&format!("\n{bold}{title_text}{reset}\n"));

    for n in &s.nodes {
        if n.status == NodeStatus::Queued || n.id.starts_with("fetch:") {
            continue;
        }
        let dur_ms = n.elapsed_ms(total_ms);
        let (glyph, _, gcol) = status_glyph(n.status, 0);
        let st_ms = n.start_ms.unwrap_or(total_ms);
        let (sc, sp) = if bar_w > 0 {
            let st_c = ((st_ms as f64 / total_ms as f64) * bar_w as f64) as usize;
            let en_ms = n.end_ms.unwrap_or(total_ms).max(st_ms);
            let en_c =
                (((en_ms as f64 / total_ms as f64) * bar_w as f64).ceil() as usize).min(bar_w);
            let sc = st_c.min(bar_w.saturating_sub(1));
            let sp = en_c.saturating_sub(sc).max(1).min(bar_w - sc);
            (sc, sp)
        } else {
            (0, 0)
        };
        let bar = format!(
            "{}{}{}{}",
            " ".repeat(sc),
            n.accent.ansi_fg(),
            "█".repeat(sp),
            reset
        );
        let trail = " ".repeat(bar_w.saturating_sub(sc + sp));
        let lbl = pad_display_right(&format!("{} {}", n.tag, n.label), lbl_w);
        let dur = pad_display_left(&fmt_dur_ms(dur_ms), dur_w);
        out.push_str(&format!(
            "  {gcol}{glyph}{reset} {lbl} {dim}│{reset}{bar}{trail}{dim}│{reset} {dur}\n"
        ));
    }

    let insights = compute_run_insights(s);

    // Actionable observability summary line (helps both user and developers)
    let mut parts: Vec<String> = Vec::new();
    if let Some(bn) = insights.bottleneck {
        parts.push(format!(
            "bottleneck {} {} ({:.0}%)",
            bn.tag, bn.label, bn.share_pct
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
    let prefix_w = 8usize;
    if !parts.is_empty() {
        let body = parts.join(" · ");
        for (i, line) in wrap_text_lines(&body, w.saturating_sub(prefix_w))
            .into_iter()
            .enumerate()
        {
            if i == 0 {
                out.push_str(&format!("  {cyan}obs{reset} {dim}│{reset} {line}\n"));
            } else {
                out.push_str(&format!("        {line}\n"));
            }
        }
    }
    if let Some(tip) = insights.tip {
        for (i, line) in wrap_text_lines(&tip, w.saturating_sub(prefix_w))
            .into_iter()
            .enumerate()
        {
            if i == 0 {
                out.push_str(&format!("  {yellow}tip{reset} {dim}│{reset} {line}\n"));
            } else {
                out.push_str(&format!("        {line}\n"));
            }
        }
    }
    if !s.ledger_note.is_empty() {
        for line in wrap_text_lines(&s.ledger_note, w.saturating_sub(2)) {
            out.push_str(&format!("  {dim}{}{reset}\n", line));
        }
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
        s.speed_history = vec![4_096, 12_288, 18_432, 25_395, 19_866];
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
            phases: Vec::new(),
            speed_timeline: Vec::new(),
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
            phases: Vec::new(),
            speed_timeline: Vec::new(),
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

    fn test_node(
        id: &str,
        tag: &str,
        label: &str,
        status: NodeStatus,
        start: Option<u64>,
        end: Option<u64>,
    ) -> TaskNode {
        TaskNode {
            id: id.to_string(),
            tag: tag.to_string(),
            label: label.to_string(),
            detail: String::new(),
            status,
            accent: Accent::Cyan,
            start_ms: start,
            end_ms: end,
            logs: Vec::new(),
            parent_id: None,
            phases: Vec::new(),
            speed_timeline: Vec::new(),
        }
    }

    fn render_buf(s: &UiState, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, s)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn buf_text(buf: &ratatui::buffer::Buffer) -> String {
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn buf_row(buf: &ratatui::buffer::Buffer, y: u16) -> String {
        let mut row = String::new();
        for x in 0..buf.area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        row
    }

    #[test]
    fn short_durations_and_wait_render_unclipped_at_145_cols() {
        let mut s = UiState::new("pacbolt update");
        s.nodes = vec![
            test_node(
                "a",
                "[sync]",
                "two seconds",
                NodeStatus::Done,
                Some(0),
                Some(2_200),
            ),
            test_node(
                "b",
                "[plan]",
                "one second",
                NodeStatus::Done,
                Some(0),
                Some(1_000),
            ),
            test_node(
                "c",
                "[fetch]",
                "five seconds",
                NodeStatus::Done,
                Some(0),
                Some(5_300),
            ),
            test_node("q", "[aur]", "queued pkg", NodeStatus::Queued, None, None),
        ];
        s.selected = 3;
        let buf = render_buf(&s, 145, 36);
        let text = buf_text(&buf);
        assert!(text.contains("2.2s"), "{}", text);
        assert!(text.contains("1.0s"));
        assert!(text.contains("5.3s"));
        assert!(text.contains("wait"));

        // Left pane right border stays a border, never overwritten by duration digits.
        let rows: Vec<String> = (0..buf.area.height).map(|y| buf_row(&buf, y)).collect();
        let top_row = rows
            .iter()
            .position(|r| r.contains("ACTIVE NOM TREE"))
            .unwrap() as u16;
        let top_line = &rows[top_row as usize];
        let left_border = top_line.chars().position(|c| c == '╮').unwrap() as u16;
        assert_eq!(buf[(left_border, top_row)].symbol(), "╮");
        assert_eq!(buf[(144, top_row)].symbol(), "╮");
        let bottom_row = (top_row..rows.len() as u16)
            .find(|&y| buf[(left_border, y)].symbol() == "╯")
            .expect("main bottom border");
        for y in (top_row + 1)..bottom_row {
            let sym = buf[(left_border, y)].symbol();
            assert_eq!(sym, "│", "left border corrupted at y={} sym={:?}", y, sym);
        }
    }

    #[test]
    fn narrow_80_col_draw_keeps_all_borders_intact() {
        let mut s = UiState::new("pacbolt update --aur-only custom-repo-dogfood");
        s.total_pkgs = 12;
        s.done_pkgs = 9;
        s.cached_pkgs = 2;
        s.bytes_done = 80 * 1024 * 1024;
        s.bytes_total = 120 * 1024 * 1024;
        s.speed_mbs = 18.2;
        s.peak_speed_mbs = 22.7;
        s.speed_history = vec![2_048, 8_192, 18_637];
        s.fetch_active = true;
        s.active_workers = 4;
        s.mirror_failovers = 1;
        s.top_mirrors = vec![LiveMirror {
            host: "geo.mirror.pkgbuild.com".to_string(),
            custom_repo: Some("rex".to_string()),
            downloads: 12,
            failures: 1,
            ewma_mbs: 17.4,
            cooldown: false,
        }];
        s.aur_outdated = 2;
        s.aur_built = 1;
        s.aur_cached = 1;
        s.aur_layer_cur = 1;
        s.aur_layer_total = 2;
        s.nodes.push(TaskNode {
            id: "fetch".to_string(),
            tag: "[fetch]".to_string(),
            label: "multi-mirror \u{4e2d}\u{6587} wide label".to_string(),
            detail: "long detail with wide chars \u{4e2d}\u{6587} and more words".to_string(),
            status: NodeStatus::Running,
            accent: Accent::Green,
            start_ms: Some(0),
            end_ms: None,
            logs: vec!["log line with control \x1b[31mred\x1b[0m chars".to_string()],
            parent_id: None,
            phases: Vec::new(),
            speed_timeline: Vec::new(),
        });
        s.show_logs = true;
        s.selected = 0;
        let buf = render_buf(&s, 80, 30);
        let text = buf_text(&buf);
        assert!(text.contains("TELEMETRY"));
        assert!(text.contains("ACTIVE NOM TREE"));
        assert!(text.contains("LIVE WATERFALL"));
        // All block right borders on x=79 stay intact.
        for y in 0..29u16 {
            let sym = buf[(79, y)].symbol();
            assert!(
                matches!(sym, "│" | "╮" | "╯"),
                "corrupted right border at y={}: {:?}",
                y,
                sym
            );
        }
        // Footer is budgeted to full width and never panics at 80 cols.
        let footer = sanitize_display_text(&buf_row(&buf, 29));
        assert!(disp_width(&footer) <= 80);
    }

    #[test]
    fn fetch_active_switchover_to_aur_health_and_unified_workers() {
        let mut s = UiState::new("pacbolt update");
        s.total_pkgs = 4;
        s.done_pkgs = 2;
        s.bytes_done = 50 * 1024 * 1024;
        s.bytes_total = 100 * 1024 * 1024;
        s.speed_mbs = 19.4;
        s.peak_speed_mbs = 21.0;
        s.fetch_active = true;
        s.active_workers = 1;
        s.top_mirrors = vec![LiveMirror {
            host: "geo.mirror.example".to_string(),
            custom_repo: Some("rex".to_string()),
            downloads: 5,
            failures: 0,
            ewma_mbs: 19.4,
            cooldown: false,
        }];
        s.speed_history = vec![5_120, 19_866];
        s.aur_outdated = 2;
        s.aur_built = 1;
        s.aur_cached = 1;
        s.aur_failed = 0;
        s.aur_layer_cur = 1;
        s.aur_layer_total = 2;
        s.nodes = vec![
            test_node(
                "r1",
                "[L1:aur]",
                "pkg one",
                NodeStatus::Running,
                Some(0),
                None,
            ),
            test_node(
                "r2",
                "[L1:aur]",
                "pkg two",
                NodeStatus::Running,
                Some(0),
                None,
            ),
            test_node(
                "r3",
                "[L2:dep]",
                "pkg three",
                NodeStatus::Running,
                Some(0),
                None,
            ),
        ];

        let buf = render_buf(&s, 145, 36);
        let text = buf_text(&buf);
        assert!(text.contains("[custom:rex]"), "{}", text);
        let header_row = buf_row(&buf, 1);
        assert!(header_row.contains("MiB/s"), "{}", header_row);
        assert!(!text.contains("AUR: built"));

        s.fetch_active = false;
        s.speed_mbs = 19.4; // stale speed must not be shown next to the persisted chart
        let buf = render_buf(&s, 145, 36);
        let text = buf_text(&buf);
        assert!(
            text.contains("AUR: built 1 \u{b7} cached 1 \u{b7} fail 0 \u{b7} L1/2"),
            "{}",
            text
        );
        let header_row = buf_row(&buf, 1);
        assert!(header_row.contains("L1/2"), "{}", header_row);
        assert!(!header_row.contains("MiB/s"), "{}", header_row);
        assert!(text.contains("TELEMETRY \u{b7} avg 12.2"), "{}", text);
        assert!(text.contains("peak 21.0 MiB/s"), "{}", text);
        assert!(!text.contains("19.4 MiB/s"), "{}", text);
        assert!(
            text.chars().any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)),
            "persisted Braille telemetry chart missing:\n{}",
            text
        );
        assert_eq!(text.matches("workers: 1").count(), 1);
        assert!(!text.contains("workers: 3"));

        // Empty speed_history still falls back to the workers placeholder on both panels.
        let saved_history = s.speed_history.clone();
        s.speed_history.clear();
        let buf = render_buf(&s, 145, 36);
        let text = buf_text(&buf);
        assert!(text.matches("workers: 1").count() >= 2, "{}", text);
        s.speed_history = saved_history;

        // When aur_layer_total is 0, never fabricate L0/1.
        s.aur_layer_total = 0;
        s.aur_layer_cur = 0;
        let buf = render_buf(&s, 145, 36);
        let text = buf_text(&buf);
        assert!(text.contains("AUR: built 1 \u{b7} cached 1 \u{b7} fail 0"));
        assert!(!text.contains("L0/1"));
        assert!(!text.contains("layer 0/1"));

        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "test");
        ui.set_download_telemetry(1, 2, 0, 10, 20, 3.5, 0, 4, 1, Vec::new());
        {
            let st = ui.state.lock().unwrap();
            assert!(st.fetch_active);
            assert_eq!(st.active_workers, 4);
            assert_eq!(st.speed_mbs, 3.5);
        }
        ui.finish_fetch_telemetry();
        {
            let st = ui.state.lock().unwrap();
            assert!(!st.fetch_active);
            assert_eq!(st.speed_mbs, 0.0);
            assert_eq!(st.active_workers, 0);
        }

        // Details and logs strip ANSI/control bytes at push time.
        ui.add_node("n", "[t]", "lbl", Accent::Cyan, NodeStatus::Running);
        ui.update_detail("n", "clean\x07\x1b[2Jdetail");
        ui.push_log("n", "\x1b[31mred\x1b[0m\tline\x07");
        let st = ui.state.lock().unwrap();
        let node = st.nodes.iter().find(|n| n.id == "n").unwrap();
        assert_eq!(node.detail, "cleandetail");
        assert_eq!(node.logs, vec!["red line".to_string()]);
    }

    #[test]
    fn receipt_rows_fit_width_and_wrap_obs_without_splitting_numbers() {
        let mut s = UiState::new("pacbolt update");
        s.started_at = Instant::now() - Duration::from_secs(65);
        s.total_pkgs = 18;
        s.done_pkgs = 14;
        s.cached_pkgs = 4;
        s.bytes_done = 90 * 1024 * 1024;
        s.bytes_total = 140 * 1024 * 1024;
        s.speed_mbs = 119.4;
        s.peak_speed_mbs = 121.0;
        s.done_pkgs = 14;
        s.aur_outdated = 3;
        s.aur_built = 1;
        s.aur_cached = 1;
        s.aur_failed = 0;
        s.peak_rss_kib = 548 * 1024;
        s.ledger_note =
            "metrics saved with 21.0 MiB payload and several extra words to force wrapping cleanly"
                .to_string();
        s.nodes = vec![
            test_node(
                "fetch",
                "[fetch]",
                "multi-mirror x12",
                NodeStatus::Done,
                Some(0),
                Some(30_000),
            ),
            test_node(
                "aur-pkg:app",
                "[L1:aur]",
                "app [src]",
                NodeStatus::Done,
                Some(30_000),
                Some(60_000),
            ),
        ];
        s.selected = 0;

        let receipt = render_receipt(&s, 72);
        let clean_lines: Vec<String> = receipt.lines().map(sanitize_display_text).collect();
        for line in &clean_lines {
            assert!(
                disp_width(line) <= 72,
                "line exceeds w=72 ({}): {:?}",
                disp_width(line),
                line
            );
        }
        let row_line = clean_lines
            .iter()
            .find(|l| l.contains("multi-mirror x12"))
            .expect("waterfall row");
        assert_eq!(disp_width(row_line), 72, "row={:?}", row_line);

        assert!(
            clean_lines.iter().any(|l| l.starts_with("  obs \u{2502} ")),
            "{}",
            receipt
        );
        let obs_idx = clean_lines
            .iter()
            .position(|l| l.starts_with("  obs \u{2502} "))
            .expect("obs line");
        assert!(
            clean_lines
                .get(obs_idx + 1)
                .map(|l| l.starts_with("        ") && !l.trim().is_empty())
                .unwrap_or(false),
            "obs continuation prefix missing: {:?}",
            clean_lines.get(obs_idx..obs_idx + 3)
        );
        assert!(
            clean_lines.iter().any(|l| l.contains("21.0")),
            "number 21.0 must stay intact: {:?}",
            clean_lines
        );
        for pair in clean_lines.windows(2) {
            assert!(
                !(pair[0].trim_end().ends_with("21") && pair[1].trim_start().starts_with(".0")),
                "number split across lines: {:?} / {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn receipt_bin_alts_tip_uses_build_fields_and_review_is_not_bottleneck() {
        let mut s = UiState::new("pacbolt update");
        s.started_at = Instant::now() - Duration::from_secs(70);
        s.nodes = vec![test_node(
            "aur-pkg:heavy-app",
            "[L1:aur]",
            "heavy-app [src]",
            NodeStatus::Done,
            Some(0),
            Some(70_000),
        )];
        s.aur_packages = vec![AurPkgMetric {
            name: "heavy-app".to_string(),
            package_base: "heavy-app".to_string(),
            kind: "src".to_string(),
            status: "built".to_string(),
            duration_ms: 10_000,
            ..Default::default()
        }];
        let suppressed = render_receipt(&s, 96);
        assert!(!suppressed.contains("--bin-alts"), "{}", suppressed);

        // Bin kind is never suggested regardless of duration.
        s.aur_packages[0].kind = "bin".to_string();
        s.aur_packages[0].duration_ms = 40_000;
        assert!(!render_receipt(&s, 96).contains("--bin-alts"));

        // Cached builds are not source builds.
        s.aur_packages[0].kind = "src".to_string();
        s.aur_packages[0].status = "cached".to_string();
        s.aur_packages[0].duration_ms = 40_000;
        assert!(!render_receipt(&s, 96).contains("--bin-alts"));

        // Real built source >=25s triggers even when the package name contains "-bin".
        s.aur_packages[0].name = "surface-bin".to_string();
        s.aur_packages[0].package_base = "surface-bin".to_string();
        s.aur_packages[0].status = "built".to_string();
        s.aur_packages[0].duration_ms = 30_000;
        let tipped = render_receipt(&s, 96);
        assert!(tipped.contains("--bin-alts"), "{}", tipped);

        // aur-review must not win bottleneck selection over syu.
        let mut s2 = UiState::new("pacbolt update");
        s2.started_at = Instant::now() - Duration::from_secs(30);
        s2.nodes = vec![
            test_node(
                "syu",
                "[syu]",
                "sudo pacman -Syu",
                NodeStatus::Done,
                Some(0),
                Some(10_000),
            ),
            test_node(
                "aur-review",
                "[aur:rev]",
                "PKGBUILD review",
                NodeStatus::Done,
                Some(0),
                Some(20_000),
            ),
        ];
        let receipt = render_receipt(&s2, 96);
        assert!(receipt.contains("bottleneck [syu]"), "{}", receipt);
        assert!(!receipt.contains("bottleneck [aur:rev]"));
    }

    fn assert_rounded_borders_intact(buf: &ratatui::buffer::Buffer) {
        let w = buf.area.width;
        let h = buf.area.height;
        assert!(w >= 2 && h >= 2);
        // Header block corners
        assert_eq!(buf[(0, 0)].symbol(), "╭", "header TL");
        assert_eq!(buf[(w - 1, 0)].symbol(), "╮", "header TR");
        assert_eq!(buf[(0, 2)].symbol(), "╰", "header BL");
        assert_eq!(buf[(w - 1, 2)].symbol(), "╯", "header BR");
        // Every bordered row (above footer) keeps outer borders intact
        for y in 0..h.saturating_sub(1) {
            let left = buf[(0, y)].symbol();
            let right = buf[(w - 1, y)].symbol();
            assert!(
                matches!(left, "│" | "╭" | "╰"),
                "corrupted left border at {}x{} y={}: {:?}",
                w,
                h,
                y,
                left
            );
            assert!(
                matches!(right, "│" | "╮" | "╯"),
                "corrupted right border at {}x{} y={}: {:?}",
                w,
                h,
                y,
                right
            );
        }
        // Main split internal border stays intact
        let rows: Vec<String> = (0..h).map(|y| buf_row(buf, y)).collect();
        if let Some(top_row) = rows
            .iter()
            .position(|r| r.contains("COMPLETED NOM TREE") || r.contains("ACTIVE NOM TREE"))
        {
            let top_y = top_row as u16;
            if let Some(left_border) = rows[top_row].chars().position(|c| c == '╮') {
                let bx = left_border as u16;
                assert_eq!(buf[(bx, top_y)].symbol(), "╮");
                let bottom_y = (top_y..h)
                    .find(|&y| buf[(bx, y)].symbol() == "╯")
                    .expect("main split bottom border");
                for y in (top_y + 1)..bottom_y {
                    let sym = buf[(bx, y)].symbol();
                    assert_eq!(
                        sym, "│",
                        "corrupted split border at {}x{} x={} y={}: {:?}",
                        w, h, bx, y, sym
                    );
                }
            }
        }
        // Footer fits width exactly
        let footer = sanitize_display_text(&buf_row(buf, h - 1));
        assert!(
            disp_width(&footer) <= w as usize,
            "footer overflow at {}: {} > {}",
            w,
            disp_width(&footer),
            w
        );
    }

    #[test]
    fn completed_clock_freezes_elapsed_time() {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(12_345);
        assert_eq!(s.now_ms(), 12_345);
        thread::sleep(Duration::from_millis(15));
        assert_eq!(s.now_ms(), 12_345);
        assert!(s.is_finished());

        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "pacbolt update");
        ui.finish_with_outcome(FinishOutcome {
            success: true,
            up_to_date: true,
            ..Default::default()
        });
        let frozen = ui.elapsed_ms();
        thread::sleep(Duration::from_millis(15));
        assert_eq!(ui.elapsed_ms(), frozen);
        assert!(ui.state.lock().unwrap().finished_ms.is_some());

        // Backwards-compatible finish() also freezes clock and infers outcome.
        let ui2 = UpdateUi::start_titled(&cancel, false, "pacbolt aur");
        ui2.finish();
        let frozen2 = ui2.elapsed_ms();
        thread::sleep(Duration::from_millis(15));
        assert_eq!(ui2.elapsed_ms(), frozen2);
        assert_eq!(
            ui2.state
                .lock()
                .unwrap()
                .finish_outcome
                .as_ref()
                .map(|o| o.kind()),
            Some(FinishKind::UpToDate)
        );
    }

    #[test]
    fn key_handler_running_vs_completed_state_machine() {
        let mut s = UiState::new("pacbolt update");
        s.nodes = vec![
            test_node(
                "a",
                "[sync]",
                "sync",
                NodeStatus::Done,
                Some(0),
                Some(1_000),
            ),
            test_node(
                "b",
                "[fetch]",
                "fetch",
                NodeStatus::Running,
                Some(1_000),
                None,
            ),
            test_node("c", "[syu]", "syu", NodeStatus::Queued, None, None),
        ];

        // Running mode: Enter toggles log peek; j/k/l/m/Tab mutate state; Esc ignored; q/Ctrl-C cancel.
        assert!(!s.show_logs);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Enter, KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.show_logs);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('l'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.show_logs);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('j'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 1);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Down, KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 2);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Down, KeyModifiers::NONE),
            KeyAction::None
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('k'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 1);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Up, KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 0);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('m'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.show_metrics);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Tab, KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.show_done);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Esc, KeyModifiers::NONE),
            KeyAction::None
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('q'), KeyModifiers::NONE),
            KeyAction::CancelRun
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyAction::CancelRun
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('C'), KeyModifiers::CONTROL),
            KeyAction::CancelRun
        );

        // Completed mode: inspection keys keep holding; Enter/q/Esc/Ctrl-C exit without toggling logs.
        s.show_done = true;
        s.show_logs = false;
        s.selected = 0;
        s.finished_ms = Some(5_000);
        s.finish_outcome = Some(FinishOutcome {
            success: true,
            ..Default::default()
        });
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('j'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 1);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('k'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert_eq!(s.selected, 0);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('l'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.show_logs);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('m'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.show_metrics);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Tab, KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.show_done);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('x'), KeyModifiers::NONE),
            KeyAction::None
        );

        let logs_before = s.show_logs;
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Enter, KeyModifiers::NONE),
            KeyAction::ExitConfirm
        );
        assert_eq!(s.show_logs, logs_before);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('q'), KeyModifiers::NONE),
            KeyAction::ExitConfirm
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Esc, KeyModifiers::NONE),
            KeyAction::ExitConfirm
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyAction::ExitConfirm
        );
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('C'), KeyModifiers::CONTROL),
            KeyAction::ExitConfirm
        );
    }

    #[test]
    fn hold_on_finish_bypass_rules() {
        assert!(should_hold_on_finish(true, false, None));
        assert!(should_hold_on_finish(true, false, Some("0")));
        assert!(should_hold_on_finish(true, false, Some("false")));
        assert!(should_hold_on_finish(true, false, Some("")));

        assert!(!should_hold_on_finish(false, false, None));
        assert!(!should_hold_on_finish(true, true, None));
        assert!(!should_hold_on_finish(true, false, Some("1")));
        assert!(!should_hold_on_finish(true, false, Some(" 1 ")));
        assert!(!should_hold_on_finish(true, false, Some("true")));
        assert!(!should_hold_on_finish(true, false, Some("TRUE")));
        assert!(!should_hold_on_finish(true, false, Some("True")));
    }

    #[test]
    fn shared_insights_match_between_results_summary_and_receipt() {
        let base_state = |title: &str| {
            let mut s = UiState::new(title);
            s.finished_ms = Some(40_000);
            s.done_pkgs = 10;
            s.total_pkgs = 10;
            s.cached_pkgs = 2;
            s.peak_speed_mbs = 24.5;
            s.peak_rss_kib = 32 * 1024;
            s.finish_outcome = Some(FinishOutcome {
                success: true,
                official_downloaded: 8,
                official_cached: 2,
                pacman_pkg_ops: 10,
                pacman_txn_ms: 8_000,
                ..Default::default()
            });
            s
        };

        // Case 1: mirror failovers tip
        let mut s1 = base_state("pacbolt update");
        s1.mirror_failovers = 3;
        s1.nodes = vec![test_node(
            "fetch",
            "[fetch]",
            "multi-mirror x12",
            NodeStatus::Done,
            Some(0),
            Some(25_000),
        )];
        let ins1 = compute_run_insights(&s1);
        let tip1 = ins1.tip.as_deref().expect("mirror tip");
        let rec1 = sanitize_display_text(&render_receipt(&s1, 108));
        let tui1 = buf_text(&render_buf(&s1, 145, 34));
        assert!(rec1.contains("pacbolt mirrors --apply"), "{}", rec1);
        assert!(!rec1.contains("sudo pacbolt mirrors --apply"), "{}", rec1);
        assert!(tui1.contains("pacbolt mirrors --apply"), "{}", tui1);
        assert!(!tui1.contains("sudo pacbolt mirrors --apply"), "{}", tui1);
        assert!(tip1.contains("3 mirror failovers"));

        // Case 2: slow mkinitcpio hook dominates syu and sets hook tip
        let mut s2 = base_state("pacbolt update");
        s2.nodes = vec![
            test_node(
                "syu",
                "[syu]",
                "sudo pacman -Syu",
                NodeStatus::Done,
                Some(0),
                Some(30_000),
            ),
            TaskNode {
                id: "hook:0:mkinitcpio".to_string(),
                tag: "[hook]".to_string(),
                label: "90-mkinitcpio-install.hook".to_string(),
                detail: "post hook".to_string(),
                status: NodeStatus::Done,
                accent: Accent::Amber,
                start_ms: Some(10_000),
                end_ms: Some(25_000),
                logs: Vec::new(),
                parent_id: Some("syu".to_string()),
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
        ];
        let ins2 = compute_run_insights(&s2);
        assert_eq!(ins2.bottleneck.as_ref().unwrap().tag, "[hook]");
        let rec2 = sanitize_display_text(&render_receipt(&s2, 108));
        let tui2 = buf_text(&render_buf(&s2, 145, 34));
        assert!(rec2.contains("90-mkinitcpio-install.hook"), "{}", rec2);
        assert!(tui2.contains("90-mkinitcpio-install.hook"), "{}", tui2);
        assert!(rec2.contains("/etc/mkinitcpio.conf"), "{}", rec2);
        assert!(tui2.contains("/etc/mkinitcpio.conf"), "{}", tui2);

        // Case 3: slow AUR source build triggers --bin-alts tip
        let mut s3 = base_state("pacbolt aur");
        s3.nodes = vec![test_node(
            "aur-pkg:heavy",
            "[L1:aur]",
            "heavy [src]",
            NodeStatus::Done,
            Some(0),
            Some(32_000),
        )];
        s3.aur_packages = vec![AurPkgMetric {
            name: "heavy".to_string(),
            package_base: "heavy".to_string(),
            kind: "src".to_string(),
            status: "built".to_string(),
            duration_ms: 32_000,
            ..Default::default()
        }];
        let rec3 = sanitize_display_text(&render_receipt(&s3, 108));
        let tui3 = buf_text(&render_buf(&s3, 145, 34));
        assert!(rec3.contains("--bin-alts"), "{}", rec3);
        assert!(tui3.contains("--bin-alts"), "{}", tui3);
    }

    #[test]
    fn completed_success_renders_cleanly_at_60_80_100_145_cols_and_short() {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(18_400);
        s.done_pkgs = 14;
        s.total_pkgs = 14;
        s.cached_pkgs = 3;
        s.bytes_done = 142 * 1024 * 1024;
        s.bytes_total = 142 * 1024 * 1024;
        s.peak_speed_mbs = 28.4;
        s.mirror_failovers = 2;
        s.peak_rss_kib = 24 * 1024;
        s.rss_kib = 22 * 1024;
        s.load_1m = 1.42;
        s.cpu_cores = 8;
        s.aur_outdated = 2;
        s.aur_built = 1;
        s.aur_cached = 1;
        s.aur_failed = 0;
        s.aur_layer_cur = 1;
        s.aur_layer_total = 1;
        s.ledger_note =
            "telemetry recorded (/home/user/.local/share/pacbolt/metrics.jsonl) · inspect with `pacbolt metrics`"
                .to_string();
        s.nodes = vec![
            TaskNode {
                id: "sync".to_string(),
                tag: "[sync]".to_string(),
                label: "isolated DB sync".to_string(),
                detail: "3 repo(s) synced cleanly".to_string(),
                status: NodeStatus::Done,
                accent: Accent::Cyan,
                start_ms: Some(0),
                end_ms: Some(1_100),
                logs: vec!["synced core, extra, multilib".to_string()],
                parent_id: None,
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
            TaskNode {
                id: "fetch".to_string(),
                tag: "[fetch]".to_string(),
                label: "multi-mirror ×12".to_string(),
                detail: "11 dl · 3 cached · 142.0 MiB".to_string(),
                status: NodeStatus::Done,
                accent: Accent::Green,
                start_ms: Some(1_100),
                end_ms: Some(7_200),
                logs: vec!["Done in 6.1s: 11 downloaded, 3 cached".to_string()],
                parent_id: None,
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
            TaskNode {
                id: "syu".to_string(),
                tag: "[syu]".to_string(),
                label: "sudo pacman -Syu".to_string(),
                detail: "14 pkg(s) · 3 hook(s)".to_string(),
                status: NodeStatus::Done,
                accent: Accent::Orange,
                start_ms: Some(7_200),
                end_ms: Some(14_600),
                logs: vec!["atomic install complete".to_string()],
                parent_id: None,
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
            TaskNode {
                id: "aur-pkg:paru-bin".to_string(),
                tag: "[L1:aur]".to_string(),
                label: "paru-bin 2.0→2.1".to_string(),
                detail: "installed".to_string(),
                status: NodeStatus::Done,
                accent: Accent::Magenta,
                start_ms: Some(14_600),
                end_ms: Some(18_400),
                logs: vec!["built and installed".to_string()],
                parent_id: None,
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
        ];
        s.selected = 2;
        s.finish_outcome = Some(FinishOutcome {
            success: true,
            official_downloaded: 11,
            official_cached: 3,
            bytes_downloaded: 142 * 1024 * 1024,
            mirror_failovers: 2,
            pacman_pkg_ops: 14,
            pacman_txn_ms: 5_200,
            aur_foreign: 12,
            aur_outdated: 2,
            aur_built: 1,
            aur_cached: 1,
            ..Default::default()
        });

        for &(w, h) in &[(60, 28), (80, 24), (80, 30), (100, 30), (145, 36)] {
            let buf = render_buf(&s, w, h);
            assert_rounded_borders_intact(&buf);
            let text = buf_text(&buf);
            assert!(
                text.contains("✓ COMPLETE"),
                "{}x{} missing badge:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("RESULTS SUMMARY"),
                "{}x{} missing summary:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("AUR:"),
                "{}x{} missing AUR totals:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("[Enter/q/Esc] exit"),
                "{}x{} missing exit prompt:\n{}",
                w,
                h,
                text
            );
            if w >= 80 && h >= 28 {
                assert!(
                    text.contains("peak 28.4 MiB/s"),
                    "{}x{} missing throughput:\n{}",
                    w,
                    h,
                    text
                );
                assert!(
                    text.contains("bottleneck"),
                    "{}x{} missing bottleneck:\n{}",
                    w,
                    h,
                    text
                );
                assert!(text.contains("tip:"), "{}x{} missing tip:\n{}", w, h, text);
                assert!(text.contains("RSS"), "{}x{} missing RSS:\n{}", w, h, text);
                assert!(
                    text.contains("pacbolt metrics"),
                    "{}x{} missing ledger note:\n{}",
                    w,
                    h,
                    text
                );
            }
            if w == 100 && h == 30 && std::env::var_os("PACBOLT_PRINT_PREVIEW").is_some() {
                println!("=== PREVIEW 100x30 ===\n{}=== END PREVIEW ===", text);
            }
        }

        // Ultra-short terminal still renders intact borders and exit prompt.
        let short_buf = render_buf(&s, 80, 16);
        assert_rounded_borders_intact(&short_buf);
        let short_text = buf_text(&short_buf);
        assert!(short_text.contains("✓ COMPLETE"), "{}", short_text);
        assert!(short_text.contains("RESULTS SUMMARY"), "{}", short_text);
        assert!(short_text.contains("[Enter/q/Esc] exit"), "{}", short_text);
    }

    #[test]
    fn completed_up_to_date_renders_cleanly_at_60_80_100_145_cols() {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(1_800);
        s.peak_rss_kib = 14 * 1024;
        s.nodes = vec![
            test_node(
                "sync",
                "[sync]",
                "isolated DB sync",
                NodeStatus::Done,
                Some(0),
                Some(900),
            ),
            test_node(
                "plan",
                "[plan]",
                "upgrade plan",
                NodeStatus::Done,
                Some(900),
                Some(1_400),
            ),
            test_node(
                "aur-check",
                "[aur:rpc]",
                "AUR RPC v5 + clone",
                NodeStatus::Done,
                Some(0),
                Some(1_800),
            ),
        ];
        s.finish_outcome = Some(FinishOutcome {
            success: true,
            up_to_date: true,
            aur_foreign: 18,
            ..Default::default()
        });

        for &(w, h) in &[(60, 26), (80, 24), (100, 28), (145, 34)] {
            let buf = render_buf(&s, w, h);
            assert_rounded_borders_intact(&buf);
            let text = buf_text(&buf);
            assert!(
                text.contains("✓ UP TO DATE"),
                "{}x{} missing badge:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("Up to date") || text.contains("up to date"),
                "{}x{} missing up-to-date text:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("[Enter/q/Esc] exit"),
                "{}x{} missing exit footer:\n{}",
                w,
                h,
                text
            );
        }
    }

    #[test]
    fn completed_failure_renders_cleanly_and_sanitizes_error_at_60_80_100_145_cols() {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(9_200);
        s.peak_rss_kib = 19 * 1024;
        s.aur_outdated = 2;
        s.aur_built = 1;
        s.aur_failed = 1;
        s.show_logs = true;
        s.selected = 1;
        s.nodes = vec![
            test_node(
                "sync",
                "[sync]",
                "isolated DB sync",
                NodeStatus::Done,
                Some(0),
                Some(1_000),
            ),
            TaskNode {
                id: "aur-pkg:broken".to_string(),
                tag: "[L1:aur]".to_string(),
                label: "broken-pkg 1.0→1.1".to_string(),
                detail: "makepkg failed".to_string(),
                status: NodeStatus::Failed,
                accent: Accent::Red,
                start_ms: Some(1_000),
                end_ms: Some(9_200),
                logs: vec!["ERROR: A failure occurred in build().".to_string()],
                parent_id: None,
                phases: Vec::new(),
                speed_timeline: Vec::new(),
            },
        ];
        s.finish_outcome = Some(FinishOutcome {
            success: false,
            error: "\x1b[31m1 AUR package(s) failed\x1b[0m\x07".to_string(),
            aur_foreign: 10,
            aur_outdated: 2,
            aur_built: 1,
            aur_failed: 1,
            ..Default::default()
        });

        for &(w, h) in &[(60, 28), (80, 24), (100, 30), (145, 36)] {
            let buf = render_buf(&s, w, h);
            assert_rounded_borders_intact(&buf);
            let text = buf_text(&buf);
            assert!(
                text.contains("✗ FAILED"),
                "{}x{} missing badge:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("error:"),
                "{}x{} missing error label:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("1 AUR package(s) failed"),
                "{}x{} missing error message:\n{}",
                w,
                h,
                text
            );
            assert!(!text.contains('\x1b'), "{}x{} leaked ANSI escape", w, h);
            assert!(!text.contains('\x07'), "{}x{} leaked BEL control", w, h);
            assert!(
                text.contains("LOG PEEK"),
                "{}x{} missing log peek:\n{}",
                w,
                h,
                text
            );
            assert!(
                text.contains("[Enter/q/Esc] exit"),
                "{}x{} missing exit footer:\n{}",
                w,
                h,
                text
            );
        }
    }

    #[test]
    fn braille_bitmask_encoding_and_display_width() {
        assert_eq!(BRAILLE_LEFT_DOTS, [0x01, 0x02, 0x04, 0x40]);
        assert_eq!(BRAILLE_RIGHT_DOTS, [0x08, 0x10, 0x20, 0x80]);
        for cp in 0x2800u32..=0x28FFu32 {
            let ch = char::from_u32(cp).expect("valid braille scalar");
            assert_eq!(char_display_width(ch), 1, "U+{:04X}", cp);
        }

        let cases = [
            ((0, 0), '\u{2800}'),
            ((1, 0), '\u{2840}'),
            ((2, 0), '\u{2844}'),
            ((3, 0), '\u{2846}'),
            ((4, 0), '\u{2847}'),
            ((0, 1), '\u{2880}'),
            ((0, 2), '\u{28A0}'),
            ((0, 3), '\u{28B0}'),
            ((0, 4), '\u{28B8}'),
            ((1, 1), '\u{28C0}'),
            ((1, 2), '\u{28E0}'),
            ((3, 4), '\u{28FE}'),
            ((1, 4), '\u{28F8}'),
            ((4, 1), '\u{28C7}'),
            ((4, 4), '\u{28FF}'),
        ];
        for ((l, r), expected) in cases {
            assert_eq!(
                braille_cell(l, r),
                expected,
                "braille_cell({}, {}) expected U+{:04X}",
                l,
                r,
                expected as u32
            );
        }
    }

    #[test]
    fn braille_scaling_accuracy_zero_tiny_flat_and_spike() {
        // Empty and all-zero stay completely blank with Color::Reset.
        for samples in [&[][..], &[0, 0, 0, 0][..]] {
            let grid = build_braille_grid(samples, 2, 2);
            assert_eq!(grid.len(), 2);
            for row in grid {
                assert_eq!(row.len(), 2);
                for cell in row {
                    assert_eq!(cell.ch, '\u{2800}');
                    assert_eq!(cell.color, Color::Reset);
                }
            }
        }

        // Exact sub-dot percentage accuracy for 12-dot (3-row) and 8-dot (2-row).
        let pct_12 = [
            (0, 0),
            (1, 1),
            (20, 2),
            (25, 3),
            (50, 6),
            (75, 9),
            (100, 12),
        ];
        for (pct, expected) in pct_12 {
            assert_eq!(
                scale_sample_to_dots(pct, 100, 12),
                expected,
                "{}% of 12 dots",
                pct
            );
        }
        let pct_8 = [(0, 0), (1, 1), (20, 2), (25, 2), (50, 4), (75, 6), (100, 8)];
        for (pct, expected) in pct_8 {
            assert_eq!(
                scale_sample_to_dots(pct, 100, 8),
                expected,
                "{}% of 8 dots",
                pct
            );
        }

        // Tiny non-zero next to huge spike still lights bottom-left dot.
        let tiny_spike = build_braille_grid(&[1, 1_000_000], 1, 2);
        assert_eq!(tiny_spike[0][0].ch, '\u{28B8}');
        assert_eq!(tiny_spike[1][0].ch, '\u{28F8}');

        // Zero next to huge spike stays blank in the left column.
        let zero_spike = build_braille_grid(&[0, 1_000_000], 1, 2);
        assert_eq!(zero_spike[0][0].ch, '\u{28B8}');
        assert_eq!(zero_spike[1][0].ch, '\u{28B8}');

        // Flat positive samples fill full height.
        for h in [2usize, 3usize] {
            let flat = build_braille_grid(&[50, 50, 50, 50], 2, h);
            for row in flat {
                for cell in row {
                    assert_eq!(cell.ch, '\u{28FF}');
                }
            }
        }

        // Linear ramp 1..=8 across (4, 2).
        let ramp8 = build_braille_grid(&[1, 2, 3, 4, 5, 6, 7, 8], 4, 2);
        let top8: String = ramp8[0].iter().map(|c| c.ch).collect();
        let bot8: String = ramp8[1].iter().map(|c| c.ch).collect();
        assert_eq!(top8, "\u{2800}\u{2800}\u{28E0}\u{28FE}");
        assert_eq!(bot8, "\u{28E0}\u{28FE}\u{28FF}\u{28FF}");

        // Linear ramp 1..=12 across (6, 3).
        let ramp12 = build_braille_grid(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12], 6, 3);
        let top12: String = ramp12[0].iter().map(|c| c.ch).collect();
        let mid12: String = ramp12[1].iter().map(|c| c.ch).collect();
        let bot12: String = ramp12[2].iter().map(|c| c.ch).collect();
        assert_eq!(top12, "\u{2800}\u{2800}\u{2800}\u{2800}\u{28E0}\u{28FE}");
        assert_eq!(mid12, "\u{2800}\u{2800}\u{28E0}\u{28FE}\u{28FF}\u{28FF}");
        assert_eq!(bot12, "\u{28E0}\u{28FE}\u{28FF}\u{28FF}\u{28FF}\u{28FF}");

        // Y-axis tick formatter always emits exactly 5 ASCII chars.
        let ticks = [
            (0.0, true, " 0.0K"),
            (0.5, true, " 0.5K"),
            (1.0, true, " 1.0K"),
            (99.9, true, "99.9K"),
            (100.0, true, " 100K"),
            (512.0, true, " 512K"),
            (1023.0, true, "1023K"),
            (0.0, false, " 0.0M"),
            (1024.0, false, " 1.0M"),
            (2151.0 / 2.0, false, " 1.1M"),
            (102_348.0, false, "99.9M"),
            (102_349.0, false, " 100M"),
            (102_400.0, false, " 100M"),
            (1_023_487.0, false, " 999M"),
            (1_023_488.0, false, " 1.0G"),
            (1_024_000.0, false, " 1.0G"),
            (10_905_190.0, false, "10.4G"),
            (104_805_171.0, false, "99.9G"),
            (104_857_600.0, false, " 100G"),
            (u64::MAX as f64, false, "9999G"),
            (f64::NAN, false, " 0.0M"),
            (f64::INFINITY, true, " 0.0K"),
            (-5.0, false, " 0.0M"),
        ];
        for (kib, use_kib, expected) in ticks {
            let formatted = format_speed_tick(kib, use_kib);
            assert_eq!(formatted.len(), 5, "tick len for ({}, {})", kib, use_kib);
            assert!(formatted.is_ascii(), "tick ASCII for {:?}", formatted);
            assert_eq!(formatted, expected, "tick ({}, {})", kib, use_kib);
        }
    }

    #[test]
    fn braille_right_aligned_scrolling_and_256_history_cap() {
        // Single sample lands in rightmost dot-column of rightmost cell.
        let g1 = build_braille_grid(&[100], 4, 2);
        assert_eq!(g1[0][0].ch, '\u{2800}');
        assert_eq!(g1[0][1].ch, '\u{2800}');
        assert_eq!(g1[0][2].ch, '\u{2800}');
        assert_eq!(g1[0][3].ch, '\u{28B8}');
        assert_eq!(g1[1][3].ch, '\u{28B8}');

        // Appending shifts previous samples left by 1 dot-column per sample.
        let g2 = build_braille_grid(&[100, 0], 4, 2);
        assert_eq!(g2[0][3].ch, '\u{2847}');
        assert_eq!(g2[1][3].ch, '\u{2847}');
        let g3 = build_braille_grid(&[100, 0, 0], 4, 2);
        assert_eq!(g3[0][2].ch, '\u{28B8}');
        assert_eq!(g3[0][3].ch, '\u{2800}');

        // 60 samples (> old 36 cap) fill all 30 columns cleanly.
        let s60: Vec<u64> = (1..=60).collect();
        let g60 = build_braille_grid(&s60, 30, 2);
        assert!(
            g60[1].iter().all(|c| c.ch != '\u{2800}'),
            "expected all 30 columns populated with 60 samples"
        );

        // 260 samples in 128 cols renders only newest 256 samples.
        let mut s260 = vec![10_000u64; 4];
        s260.extend(vec![100u64; 256]);
        let g260 = build_braille_grid(&s260, 128, 3);
        assert!(
            g260.iter()
                .all(|row| row.iter().all(|c| c.ch == '\u{28FF}')),
            "old 4 spikes must scroll off past 256 visible slots"
        );

        // set_download_telemetry keeps 256 samples in KiB/s precision.
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "cap test");
        for i in 0..300u64 {
            let speed_mbs = if i == 297 {
                0.0
            } else if i == 298 {
                0.0002
            } else if i == 299 {
                0.25
            } else {
                (i + 1) as f64 / 100.0
            };
            ui.set_download_telemetry(1, 2, 0, 10, 20, speed_mbs, 0, 1, 0, Vec::new());
        }
        let st = ui.state.lock().unwrap();
        assert_eq!(st.speed_history.len(), 256);
        assert_eq!(st.speed_history[253], 0);
        assert_eq!(st.speed_history[254], 1);
        assert_eq!(st.speed_history[255], 256); // 0.25 MiB/s = 256 KiB/s
        assert_eq!(
            st.speed_history[0],
            ((45.0 / 100.0) * 1024.0_f64).round() as u64
        );
        drop(st);
        ui.set_download_telemetry(1, 2, 0, 10, 20, 0.5, 0, 1, 0, Vec::new());
        {
            let st2 = ui.state.lock().unwrap();
            assert_eq!(st2.speed_history.len(), 256);
            assert_eq!(st2.speed_history[255], 512); // 0.50 MiB/s = 512 KiB/s
        }

        // Non-finite and negative speeds sanitize to 0.0 without corrupting peak or ETA.
        for bad in [f64::NAN, f64::INFINITY, -5.0] {
            ui.set_download_telemetry(1, 2, 0, 10, 20, bad, 0, 1, 0, Vec::new());
            let st_bad = ui.state.lock().unwrap();
            assert_eq!(st_bad.speed_mbs, 0.0, "bad speed={:?}", bad);
            assert!(st_bad.peak_speed_mbs.is_finite());
            assert_eq!(st_bad.speed_history[255], 0);
        }
        assert_eq!(compute_eta(0, 100, f64::NAN), None);
        assert_eq!(compute_eta(0, 100, f64::INFINITY), None);

        // Sub-KiB/s positive speed intentionally records at the 1 KiB/s floor.
        ui.set_download_telemetry(1, 2, 0, 10, 20, 0.0001, 0, 1, 0, Vec::new());
        assert_eq!(ui.state.lock().unwrap().speed_history[255], 1);
        assert_eq!(format_speed_tick(1.0, true), " 1.0K");
        assert_eq!(format_speed_tick(0.5, true), " 0.5K");
        assert_eq!(format_speed_tick(0.0, true), " 0.0K");
    }

    #[test]
    fn braille_vertical_color_gradient() {
        // 3-row chart (12 dots): bottom=LOW, middle=MID, top=HIGH.
        let g3 = build_braille_grid(&[12, 12], 1, 3);
        assert_eq!(g3[2][0].color, BRAILLE_COLOR_LOW);
        assert_eq!(g3[1][0].color, BRAILLE_COLOR_MID);
        assert_eq!(g3[0][0].color, BRAILLE_COLOR_HIGH);

        // 2-row chart (8 dots) ramp 1..=8: bottom=LOW, top dots 1..=2=MID, top dots 3..=4=HIGH.
        let g2 = build_braille_grid(&[1, 2, 3, 4, 5, 6, 7, 8], 4, 2);
        for cell in &g2[1] {
            assert_eq!(cell.color, BRAILLE_COLOR_LOW);
        }
        assert_eq!(g2[0][0].color, Color::Reset);
        assert_eq!(g2[0][1].color, Color::Reset);
        assert_eq!(g2[0][2].color, BRAILLE_COLOR_MID);
        assert_eq!(g2[0][3].color, BRAILLE_COLOR_HIGH);
    }

    #[test]
    fn braille_telemetry_borders_y_axis_and_heights_across_widths() {
        let history: Vec<u64> = (0..160u64)
            .map(|i| {
                let wave = ((i as f64 / 8.0).sin() * 0.45 + 0.55) * 20_480.0;
                wave.round() as u64
            })
            .collect();

        let make_state = |two_mirrors: bool| {
            let mut s = UiState::new("pacbolt update");
            s.total_pkgs = 24;
            s.done_pkgs = 16;
            s.cached_pkgs = 6;
            s.bytes_done = 120 * 1024 * 1024;
            s.bytes_total = 180 * 1024 * 1024;
            s.speed_mbs = 18.4;
            s.peak_speed_mbs = 20.0;
            s.fetch_active = true;
            s.speed_history = history.clone();
            s.active_workers = 4;
            s.mirror_failovers = 1;
            s.peak_rss_kib = 64 * 1024;
            s.top_mirrors = vec![LiveMirror {
                host: "geo.mirror.pkgbuild.com".to_string(),
                custom_repo: Some("rex".to_string()),
                downloads: 12,
                failures: 0,
                ewma_mbs: 19.2,
                cooldown: false,
            }];
            if two_mirrors {
                s.top_mirrors.push(LiveMirror {
                    host: "mirror.rackspace.com".to_string(),
                    custom_repo: None,
                    downloads: 4,
                    failures: 1,
                    ewma_mbs: 11.5,
                    cooldown: false,
                });
            }
            s.nodes.push(test_node(
                "fetch",
                "[fetch]",
                "downloading packages",
                NodeStatus::Running,
                Some(0),
                None,
            ));
            s.show_logs = true;
            s
        };

        let s_two = make_state(true);
        for w in [60u16, 80u16, 100u16, 145u16] {
            for h in [18u16, 22u16, 23u16, 24u16, 25u16, 26u16, 32u16] {
                let buf = render_buf(&s_two, w, h);
                let expected_inner_h = if h >= 26 { 3u16 } else { 2u16 };
                let expected_bottom = 3 + expected_inner_h + 1;
                let text = buf_text(&buf);
                assert_eq!(
                    text.contains("LOG PEEK"),
                    h >= 24,
                    "LOG PEEK gate mismatch at {}x{}",
                    w,
                    h
                );

                // Header and outer telemetry corners intact.
                assert_eq!(buf[(0, 0)].symbol(), "╭", "{}x{}", w, h);
                assert_eq!(buf[(w - 1, 0)].symbol(), "╮", "{}x{}", w, h);
                assert_eq!(buf[(0, 2)].symbol(), "╰", "{}x{}", w, h);
                assert_eq!(buf[(w - 1, 2)].symbol(), "╯", "{}x{}", w, h);
                assert_eq!(buf[(0, 3)].symbol(), "╭", "{}x{}", w, h);
                assert_eq!(buf[(w - 1, 3)].symbol(), "╮", "{}x{}", w, h);
                assert_eq!(buf[(0, expected_bottom)].symbol(), "╰", "{}x{}", w, h);
                assert_eq!(buf[(w - 1, expected_bottom)].symbol(), "╯", "{}x{}", w, h);

                // Find split border between left Braille chart and right health panel.
                let split_r = (1..w - 1)
                    .find(|&x| buf[(x, 3)].symbol() == "╮")
                    .expect("left telemetry pane right corner");
                assert_eq!(buf[(split_r + 1, 3)].symbol(), "╭", "{}x{}", w, h);
                assert_eq!(buf[(split_r, expected_bottom)].symbol(), "╯", "{}x{}", w, h);
                assert_eq!(
                    buf[(split_r + 1, expected_bottom)].symbol(),
                    "╰",
                    "{}x{}",
                    w,
                    h
                );
                for y in 4..expected_bottom {
                    assert_eq!(buf[(split_r, y)].symbol(), "│", "{}x{} y={}", w, h, y);
                    assert_eq!(buf[(split_r + 1, y)].symbol(), "│", "{}x{} y={}", w, h, y);
                }

                // Every outer right border cell stays intact.
                for y in 0..h - 1 {
                    let sym = buf[(w - 1, y)].symbol();
                    assert!(
                        matches!(sym, "│" | "╮" | "╯"),
                        "outer right border at {}x{} y={}: {:?}",
                        w,
                        h,
                        y,
                        sym
                    );
                }

                // Check Y-axis gutter and Braille cells inside left telemetry pane.
                let left_inner_w = (split_r - 1) as usize;
                assert!(left_inner_w >= BRAILLE_AXIS_MIN_INNER_W);
                let plot_w = left_inner_w - BRAILLE_AXIS_WIDTH;
                let plot_slots = plot_w * 2;
                let vis = &history[history.len().saturating_sub(plot_slots)..];
                let vis_max = vis.iter().copied().max().unwrap_or(0);
                let use_kib = vis_max > 0 && vis_max < 1024;
                let top_tick: String = (1..6).map(|x| buf[(x, 4)].symbol()).collect();
                let bot_tick: String = (1..6)
                    .map(|x| buf[(x, expected_bottom - 1)].symbol())
                    .collect();
                assert_eq!(top_tick, format_speed_tick(vis_max as f64, use_kib));
                assert_eq!(bot_tick, format_speed_tick(0.0, use_kib));
                if expected_inner_h == 3 {
                    let mid_tick: String = (1..6).map(|x| buf[(x, 5)].symbol()).collect();
                    assert_eq!(mid_tick, format_speed_tick(vis_max as f64 / 2.0, use_kib));
                }

                let mut saw_non_blank = false;
                let mut saw_low = false;
                let mut saw_mid = false;
                let mut saw_high = false;
                for y in 4..expected_bottom {
                    assert_eq!(buf[(6, y)].symbol(), "▏", "{}x{} y={}", w, h, y);
                    for x in 7..split_r {
                        let cell = &buf[(x, y)];
                        let ch = cell.symbol().chars().next().expect("braille char");
                        assert!(
                            ('\u{2800}'..='\u{28FF}').contains(&ch),
                            "non-braille cell {:?} at {}x{} ({},{})",
                            ch,
                            w,
                            h,
                            x,
                            y
                        );
                        if ch > '\u{2800}' {
                            saw_non_blank = true;
                        }
                        match cell.fg {
                            BRAILLE_COLOR_LOW => saw_low = true,
                            BRAILLE_COLOR_MID => saw_mid = true,
                            BRAILLE_COLOR_HIGH => saw_high = true,
                            _ => {}
                        }
                    }
                }
                assert!(saw_non_blank, "empty braille plot at {}x{}", w, h);
                assert!(saw_low && saw_high, "missing gradient at {}x{}", w, h);
                if h >= 26 {
                    assert!(saw_mid, "missing mid gradient at {}x{}", w, h);
                    assert!(
                        text.contains("mirror.rack"),
                        "2nd mirror missing at {}x{}: {}",
                        w,
                        h,
                        text
                    );
                }
            }
        }

        // With metrics hidden, LOG PEEK requires height >= 20 to avoid crushing borders/footer.
        let mut s_no_metrics = make_state(false);
        s_no_metrics.show_metrics = false;
        let buf_h19 = render_buf(&s_no_metrics, 80, 19);
        assert!(!buf_text(&buf_h19).contains("LOG PEEK"));
        let buf_h20 = render_buf(&s_no_metrics, 80, 20);
        assert!(buf_text(&buf_h20).contains("LOG PEEK"));
        assert_eq!(buf_h20[(0, 18)].symbol(), "╰");
        assert_eq!(buf_h20[(79, 18)].symbol(), "╯");

        // Ultra-narrow widths hide the Y-axis gutter and render pure Braille without panics.
        for w in [24u16, 30u16] {
            let buf = render_buf(&s_two, w, 26);
            assert_eq!(buf[(0, 3)].symbol(), "╭", "narrow w={}", w);
            assert_eq!(buf[(w - 1, 3)].symbol(), "╮", "narrow w={}", w);
            let split_r = (1..w - 1)
                .find(|&x| buf[(x, 3)].symbol() == "╮")
                .expect("narrow split border");
            assert!((split_r - 1) as usize <= BRAILLE_AXIS_MIN_INNER_W);
            for y in 4..7 {
                for x in 1..split_r {
                    let sym = buf[(x, y)].symbol();
                    assert_ne!(sym, "▏", "unexpected axis sep at w={}", w);
                    let ch = sym.chars().next().expect("braille char");
                    assert!(
                        ('\u{2800}'..='\u{28FF}').contains(&ch),
                        "non-braille {:?} at w={} ({},{})",
                        ch,
                        w,
                        x,
                        y
                    );
                }
            }
        }

        // Single-mirror tall terminal renders fallback 3rd row ("peak: RSS ...").
        let s_one = make_state(false);
        let buf_one = render_buf(&s_one, 100, 28);
        assert!(buf_text(&buf_one).contains("peak: RSS 64.0 MiB"));

        // Slow KiB/s mirror renders exact KiB/s Y-axis ticks.
        let mut s_slow = make_state(false);
        s_slow.speed_history = vec![200, 500, 800];
        let buf_slow = render_buf(&s_slow, 100, 28);
        let slow_top: String = (1..6).map(|x| buf_slow[(x, 4)].symbol()).collect();
        let slow_mid: String = (1..6).map(|x| buf_slow[(x, 5)].symbol()).collect();
        let slow_bot: String = (1..6).map(|x| buf_slow[(x, 6)].symbol()).collect();
        assert_eq!(slow_top, " 800K");
        assert_eq!(slow_mid, " 400K");
        assert_eq!(slow_bot, " 0.0K");

        // Off-screen spike does not inflate visible Y-axis ceiling.
        let mut s_honest = make_state(false);
        let mut spikes = vec![100_000u64];
        spikes.extend(vec![10_240u64; 200]); // 10.0 MiB/s
        s_honest.speed_history = spikes;
        let buf_honest = render_buf(&s_honest, 100, 28);
        let honest_top: String = (1..6).map(|x| buf_honest[(x, 4)].symbol()).collect();
        assert_eq!(honest_top, "10.0M");

        // --plain mode and render_receipt remain intact.
        assert!(!should_enable_tui(true, false));
        let receipt = render_receipt(&s_one, 96);
        assert!(receipt.contains("pacbolt update waterfall"));
    }

    struct FakeTerminalState {
        restored: AtomicBool,
        draws: std::sync::atomic::AtomicUsize,
        enters: std::sync::atomic::AtomicUsize,
    }

    struct FakeBackend {
        state: Arc<FakeTerminalState>,
    }

    impl TerminalBackend for FakeBackend {
        fn draw_state(&mut self, _snapshot: &UiState) {
            self.state.draws.fetch_add(1, Ordering::SeqCst);
        }

        fn restore(&mut self) {
            self.state.restored.store(true, Ordering::SeqCst);
        }
    }

    struct FakeFactory {
        state: Arc<FakeTerminalState>,
    }

    impl TerminalFactory for FakeFactory {
        fn enter(&self) -> io::Result<Box<dyn TerminalBackend>> {
            self.state.enters.fetch_add(1, Ordering::SeqCst);
            self.state.restored.store(false, Ordering::SeqCst);
            Ok(Box::new(FakeBackend {
                state: self.state.clone(),
            }))
        }
    }

    #[derive(Clone, Copy)]
    enum EnterFlip {
        Cancel,
        Stop,
    }

    struct FlipOnEnterFactory {
        state: Arc<FakeTerminalState>,
        cancel: Cancel,
        stop_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
        flip: EnterFlip,
    }

    impl TerminalFactory for FlipOnEnterFactory {
        fn enter(&self) -> io::Result<Box<dyn TerminalBackend>> {
            let attempt = self.state.enters.fetch_add(1, Ordering::SeqCst) + 1;
            self.state.restored.store(false, Ordering::SeqCst);
            if attempt >= 2 {
                match self.flip {
                    EnterFlip::Cancel => self.cancel.cancel(),
                    EnterFlip::Stop => {
                        if let Some(stop) = self.stop_slot.lock().unwrap().as_ref() {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
            Ok(Box::new(FakeBackend {
                state: self.state.clone(),
            }))
        }
    }

    fn fake_state() -> Arc<FakeTerminalState> {
        Arc::new(FakeTerminalState {
            restored: AtomicBool::new(false),
            draws: std::sync::atomic::AtomicUsize::new(0),
            enters: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[test]
    fn cancel_restores_terminal_immediately_while_ui_running() {
        let state = fake_state();
        let factory: Arc<dyn TerminalFactory> = Arc::new(FakeFactory {
            state: state.clone(),
        });
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_factory(&cancel, true, "cancel-test", factory);
        assert_eq!(state.enters.load(Ordering::SeqCst), 1);
        assert!(!state.restored.load(Ordering::SeqCst));
        assert!(ui.render_thread.lock().unwrap().is_some());
        cancel.cancel();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.restored.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "terminal was not restored on cancel"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Restored before finish_with_outcome: slot empty while UI is still alive.
        assert!(ui.terminal.lock().unwrap().is_none());
        drop(ui);
    }

    #[test]
    fn resume_after_cancel_or_stop_does_not_reenter_terminal() {
        let state = fake_state();
        let factory: Arc<dyn TerminalFactory> = Arc::new(FakeFactory {
            state: state.clone(),
        });
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_factory(&cancel, true, "resume-test", factory);
        assert_eq!(state.enters.load(Ordering::SeqCst), 1);
        ui.suspend("");
        assert!(ui.terminal.lock().unwrap().is_none());
        cancel.cancel();
        ui.resume();
        assert_eq!(state.enters.load(Ordering::SeqCst), 1);
        assert!(ui.terminal.lock().unwrap().is_none());
        drop(ui);

        let state2 = fake_state();
        let factory2: Arc<dyn TerminalFactory> = Arc::new(FakeFactory {
            state: state2.clone(),
        });
        let cancel2 = Cancel::new();
        let ui2 = UpdateUi::start_with_factory(&cancel2, true, "resume-stop-test", factory2);
        assert_eq!(state2.enters.load(Ordering::SeqCst), 1);
        ui2.suspend("");
        assert!(ui2.terminal.lock().unwrap().is_none());
        ui2.stop.store(true, Ordering::Relaxed);
        ui2.resume();
        assert_eq!(state2.enters.load(Ordering::SeqCst), 1);
        assert!(ui2.terminal.lock().unwrap().is_none());
        drop(ui2);
    }

    fn assert_resume_flip_during_enter(flip: EnterFlip) {
        let state = fake_state();
        let cancel = Cancel::new();
        let stop_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
        let factory = Arc::new(FlipOnEnterFactory {
            state: state.clone(),
            cancel: cancel.clone(),
            stop_slot: stop_slot.clone(),
            flip,
        });
        let trait_factory: Arc<dyn TerminalFactory> = factory.clone();
        let ui = UpdateUi::start_with_factory(&cancel, true, "resume-flip", trait_factory);
        assert_eq!(state.enters.load(Ordering::SeqCst), 1);
        ui.suspend("");
        assert!(ui.terminal.lock().unwrap().is_none());
        assert!(ui.state.lock().unwrap().suspended);
        *stop_slot.lock().unwrap() = Some(ui.stop.clone());
        ui.resume();
        assert_eq!(state.enters.load(Ordering::SeqCst), 2);
        assert!(state.restored.load(Ordering::SeqCst));
        assert!(ui.terminal.lock().unwrap().is_none());
        assert!(ui.state.lock().unwrap().suspended);
        drop(ui);
    }

    #[test]
    fn resume_leaves_new_terminal_when_cancel_or_stop_flips_during_enter() {
        assert_resume_flip_during_enter(EnterFlip::Cancel);
        assert_resume_flip_during_enter(EnterFlip::Stop);
    }

    #[test]
    fn drop_joins_render_thread_and_restores_terminal() {
        let state = fake_state();
        let factory: Arc<dyn TerminalFactory> = Arc::new(FakeFactory {
            state: state.clone(),
        });
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_factory(&cancel, true, "drop-test", factory);
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.draws.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "render thread never drew");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!state.restored.load(Ordering::SeqCst));
        drop(ui);
        assert!(state.restored.load(Ordering::SeqCst));
        let draws_after_drop = state.draws.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(state.draws.load(Ordering::SeqCst), draws_after_drop);
    }

    fn waterfall_feature_state(final_screen: bool) -> UiState {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(12_000);
        s.total_pkgs = 2;
        s.done_pkgs = 2;
        s.cached_pkgs = 1;
        s.peak_speed_mbs = 21.5;
        s.speed_mbs = if final_screen { 0.0 } else { 19.4 };
        s.fetch_active = false;
        s.aur_outdated = 1;
        s.aur_built = 1;
        s.aur_layer_cur = 1;
        s.aur_layer_total = 1;
        s.speed_history = (0..96u64)
            .map(|i| (((i as f64 / 9.0).sin() * 0.45 + 0.55) * 20_480.0).round() as u64)
            .collect();
        s.speed_timeline = vec![
            (0, 2048),
            (500, 8192),
            (1000, 16384),
            (1500, 24576),
            (2000, 12288),
            (2500, 4096),
            (3000, 2048),
        ];
        let mut fetch = test_node(
            "fetch",
            "[fetch]",
            "multi-mirror ×12",
            NodeStatus::Done,
            Some(0),
            Some(3000),
        );
        fetch.accent = Accent::Green;
        let sync = test_node(
            "sync",
            "[sync]",
            "isolated DB sync",
            NodeStatus::Done,
            Some(0),
            Some(500),
        );
        let mut syu = test_node(
            "syu",
            "[syu]",
            "sudo pacman -Syu",
            NodeStatus::Done,
            Some(3000),
            Some(8000),
        );
        syu.accent = Accent::Orange;
        let mut alpm = test_node(
            "alpm:0",
            "[alpm]",
            "install 12 pkgs",
            NodeStatus::Done,
            Some(3000),
            Some(5500),
        );
        alpm.parent_id = Some("syu".to_string());
        let mut hook = test_node(
            "hook:0:mkinitcpio",
            "[hook]",
            "90-mkinitcpio-install.hook",
            NodeStatus::Done,
            Some(5500),
            Some(8000),
        );
        hook.parent_id = Some("syu".to_string());
        let mut aur = test_node(
            "aur-pkg:paru-bin",
            "[L1:aur]",
            "paru-bin 2.0→2.1",
            NodeStatus::Done,
            Some(8000),
            Some(12000),
        );
        aur.accent = Accent::Magenta;
        aur.phases = vec![
            SpanPhase {
                start_ms: 8000,
                end_ms: Some(9000),
                kind: PhaseKind::VerifySource,
            },
            SpanPhase {
                start_ms: 9000,
                end_ms: Some(10500),
                kind: PhaseKind::Build,
            },
            SpanPhase {
                start_ms: 10500,
                end_ms: Some(12000),
                kind: PhaseKind::Package,
            },
        ];
        s.nodes = vec![fetch, sync, syu, alpm, hook, aur];
        s.show_logs = false;
        s.selected = 2;
        if final_screen {
            s.finish_outcome = Some(FinishOutcome {
                success: true,
                official_downloaded: 1,
                official_cached: 1,
                pacman_pkg_ops: 2,
                ..Default::default()
            });
        }
        s
    }

    #[test]
    fn phase_classification_and_update_recording_caps() {
        assert_eq!(
            classify_node_phase("x", "verifysource · fetching"),
            PhaseKind::VerifySource
        );
        for d in [
            "retrieving sources",
            "validating checksums",
            "extracting sources",
        ] {
            assert_eq!(
                classify_node_phase("x", d),
                PhaseKind::VerifySource,
                "detail={}",
                d
            );
        }
        assert_eq!(
            classify_node_phase("aur-pkg:x", "pkgver()"),
            PhaseKind::Build
        );
        assert_eq!(
            classify_node_phase("sync", "fakeroot pacman -Sy --disable-sandbox --dbpath ..."),
            PhaseKind::Metadata
        );
        assert_eq!(
            classify_node_phase("syu", "fakeroot pacman -Syu"),
            PhaseKind::Install
        );
        assert_eq!(
            classify_node_phase("alpm:1", "verifysource · fetching"),
            PhaseKind::Install
        );
        assert_eq!(
            classify_node_phase("aur-install:pkg", "build()"),
            PhaseKind::Install
        );
        assert_eq!(
            classify_node_phase("aur-check", "fakeroot pacman"),
            PhaseKind::Metadata
        );
        for d in [
            "prepare()",
            "build()",
            "check()",
            "fakeroot pacman",
            "build · makepkg",
            "Compiling foo",
        ] {
            assert_eq!(
                classify_node_phase("x", d),
                PhaseKind::Build,
                "detail={}",
                d
            );
        }
        for d in [
            "package()",
            "tidying",
            "creating .pkg.tar",
            "finished making",
        ] {
            assert_eq!(
                classify_node_phase("x", d),
                PhaseKind::Package,
                "detail={}",
                d
            );
        }
        for id in ["sync", "plan", "aur-check", "aur-check:extra"] {
            assert_eq!(
                classify_node_phase(id, ""),
                PhaseKind::Metadata,
                "id={}",
                id
            );
        }
        for id in ["syu", "alpm:1", "aur-install:pkg"] {
            assert_eq!(classify_node_phase(id, ""), PhaseKind::Install, "id={}", id);
        }
        assert_eq!(classify_node_phase("misc", "nothing"), PhaseKind::Generic);

        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "pacbolt aur");
        ui.add_node(
            "aur-pkg:foo",
            "[L1:aur]",
            "foo",
            Accent::Magenta,
            NodeStatus::Queued,
        );
        ui.start_node("aur-pkg:foo", "verifysource · fetching sources");
        ui.update_detail("aur-pkg:foo", "build · compiling...");
        ui.update_detail("aur-pkg:foo", "build · compiling more");
        ui.update_detail("aur-pkg:foo", "package() · creating .pkg.tar");
        ui.finish_node("aur-pkg:foo", NodeStatus::Done, "installed");
        {
            let s = ui.state.lock().unwrap();
            let n = s.nodes.iter().find(|n| n.id == "aur-pkg:foo").unwrap();
            let kinds: Vec<PhaseKind> = n.phases.iter().map(|p| p.kind).collect();
            assert_eq!(
                kinds,
                vec![
                    PhaseKind::VerifySource,
                    PhaseKind::Build,
                    PhaseKind::Package
                ]
            );
            assert!(n.phases.iter().all(|p| p.end_ms.is_some()));
            assert!(n.phases[0].end_ms.unwrap() >= n.phases[0].start_ms);
            assert!(n.phases.last().unwrap().end_ms.is_some());
        }
        // add_node Running records a phase too.
        ui.add_node(
            "syu",
            "[syu]",
            "update",
            Accent::Orange,
            NodeStatus::Running,
        );
        {
            let s = ui.state.lock().unwrap();
            let n = s.nodes.iter().find(|n| n.id == "syu").unwrap();
            assert_eq!(n.phases.last().unwrap().kind, PhaseKind::Install);
            assert_eq!(n.phases.last().unwrap().end_ms, None);
        }
        ui.finish_node("syu", NodeStatus::Done, "done");
        {
            let s = ui.state.lock().unwrap();
            let n = s.nodes.iter().find(|n| n.id == "syu").unwrap();
            assert!(n.end_ms.is_some());
        }
        ui.add_node(
            "syu",
            "[syu]",
            "update",
            Accent::Orange,
            NodeStatus::Running,
        );
        {
            let s = ui.state.lock().unwrap();
            let n = s.nodes.iter().find(|n| n.id == "syu").unwrap();
            assert_eq!(n.end_ms, None);
            assert_eq!(n.phases.last().unwrap().kind, PhaseKind::Install);
            assert_eq!(n.phases.last().unwrap().end_ms, None);
        }
        // open-phase split and 64-entry cap
        let mut node = test_node("x", "[x]", "x", NodeStatus::Running, Some(0), None);
        for i in 0..70u64 {
            let kind = if i % 2 == 0 {
                PhaseKind::Build
            } else {
                PhaseKind::Package
            };
            record_node_phase(&mut node, i * 10, kind);
        }
        assert_eq!(node.phases.len(), PHASE_CAP);
        assert_eq!(node.phases.len(), 64);
        assert_eq!(node.phases.last().unwrap().kind, PhaseKind::Package);
        assert!(node.phases.last().unwrap().end_ms.is_none());
        close_node_phases(&mut node, 9999);
        assert_eq!(node.phases.last().unwrap().end_ms, Some(9999));
        // same-kind updates keep one open phase
        let mut node2 = test_node("x", "[x]", "x", NodeStatus::Running, Some(0), None);
        record_node_phase(&mut node2, 10, PhaseKind::Build);
        record_node_phase(&mut node2, 20, PhaseKind::Build);
        assert_eq!(node2.phases.len(), 1);
    }

    #[test]
    fn record_node_phase_reversed_timestamps_stay_monotonic() {
        let mut node = test_node("rev", "[x]", "x", NodeStatus::Running, Some(0), None);
        record_node_phase(&mut node, 100, PhaseKind::Build);
        record_node_phase(&mut node, 20, PhaseKind::Package);
        assert_eq!(node.phases.len(), 2);
        assert_eq!(node.phases[0].start_ms, 100);
        assert_eq!(node.phases[0].end_ms, Some(100));
        assert_eq!(node.phases[1].start_ms, 100);
        assert_eq!(node.phases[1].end_ms, None);
        assert!(node
            .phases
            .windows(2)
            .all(|w| w[0].start_ms <= w[1].start_ms
                && w[0].end_ms.unwrap_or(w[0].start_ms) <= w[1].start_ms));
        assert_eq!(node_phase_at(&node, 50), PhaseKind::Build);
        assert_eq!(node_phase_at(&node, 100), PhaseKind::Package);
        assert_eq!(node_phase_at(&node, 150), PhaseKind::Package);

        // A third reversed timestamp stays at the monotonic boundary too.
        record_node_phase(&mut node, 10, PhaseKind::VerifySource);
        assert_eq!(node.phases.len(), 3);
        assert_eq!(node.phases[1].end_ms, Some(100));
        assert_eq!(node.phases[2].start_ms, 100);
        assert!(node
            .phases
            .windows(2)
            .all(|w| w[0].start_ms <= w[1].start_ms
                && w[0].end_ms.unwrap_or(w[0].start_ms) <= w[1].start_ms));
        assert_eq!(node_phase_at(&node, 200), PhaseKind::VerifySource);
    }

    #[test]
    fn speed_timeline_records_and_caps_at_512() {
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "pacbolt update");
        for i in 0..600u64 {
            ui.set_download_telemetry(0, 10, 0, 0, 0, (i % 8 + 1) as f64, 0, 1, 0, Vec::new());
        }
        let s = ui.state.lock().unwrap();
        assert_eq!(s.speed_history.len(), SPEED_HISTORY_CAP);
        assert_eq!(s.speed_timeline.len(), SPEED_TIMELINE_CAP);
        assert_eq!(s.speed_timeline.len(), 512);
        let (first_ts, _) = s.speed_timeline[0];
        let (last_ts, _) = *s.speed_timeline.last().unwrap();
        assert!(last_ts >= first_ts);
        assert!(s
            .speed_timeline
            .iter()
            .all(|&(_, v)| (1..=8192).contains(&v)));
    }

    #[test]
    fn concurrency_strip_stacks_parallel_leaves_and_excludes_parent() {
        let mut s = UiState::new("test");
        let mut leaf1 = test_node(
            "alpm:a",
            "[alpm]",
            "a",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        leaf1.parent_id = Some("syu".to_string());
        let leaf2 = test_node(
            "alpm:b",
            "[alpm]",
            "b",
            NodeStatus::Done,
            Some(0),
            Some(750),
        );
        let leaf3 = test_node(
            "hook:0",
            "[hook]",
            "h",
            NodeStatus::Done,
            Some(0),
            Some(500),
        );
        let parent = test_node("syu", "[syu]", "p", NodeStatus::Done, Some(0), Some(1000));
        s.nodes = vec![parent, leaf1, leaf2, leaf3];
        let (cells, peak) = build_concurrency_strip(&s, 1000, 0, 1000, 10);
        assert_eq!(cells.len(), 10);
        assert_eq!(peak, 3);
        // first 5 cells (dots 0..9) have all three leaves active.
        assert_eq!(cells[0].ch, braille_cell(3, 3));
        assert_eq!(cells[4].ch, braille_cell(3, 3));
        // dots 12..13 (cell 6) have leaf1+leaf2 active.
        assert_eq!(cells[6].ch, braille_cell(2, 2));
        // last dot pair has only leaf1 active.
        assert_eq!(cells[9].ch, braille_cell(1, 1));
        assert_eq!(cells[0].fg, Some(braille_gradient_color(0, 3, 4)));
        assert_eq!(cells[6].fg, Some(braille_gradient_color(0, 2, 4)));
        assert_eq!(cells[9].fg, Some(braille_gradient_color(0, 1, 4)));

        let mut s5 = UiState::new("test");
        s5.nodes = (0..5)
            .map(|i| {
                test_node(
                    &format!("l{}", i),
                    "[x]",
                    "x",
                    NodeStatus::Done,
                    Some(0),
                    Some(1000),
                )
            })
            .collect();
        let (cells5, peak5) = build_concurrency_strip(&s5, 1000, 0, 1000, 10);
        assert_eq!(peak5, 5);
        assert_eq!(cells5[0].ch, braille_cell(4, 4));
        assert_eq!(cells5[0].fg, Some(braille_gradient_color(0, 4, 4)));

        let mut s1 = UiState::new("test");
        s1.nodes = vec![test_node(
            "a",
            "[x]",
            "x",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        )];
        let (_, peak1) = build_concurrency_strip(&s1, 1000, 0, 1000, 10);
        assert_eq!(peak1, 1);
    }

    #[test]
    fn fetch_waveform_timeline_varies_heights_and_colors() {
        let mut s = UiState::new("test");
        s.speed_timeline = vec![(0, 100), (250, 200), (500, 400), (750, 800), (1000, 100)];
        let node = test_node(
            "fetch",
            "[fetch]",
            "fetch",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        let cells = build_braille_canvas_row(&s, &node, 1000, 0, 1000, 20, false, false);
        assert_eq!(cells.len(), 20);
        let chars: Vec<char> = cells.iter().map(|c| c.ch).collect();
        assert!(
            chars.windows(2).any(|w| w[0] != w[1]),
            "waveform should vary: {:?}",
            chars
        );
        assert!(chars.contains(&braille_cell(4, 4)));
        let colors: Vec<Color> = cells.iter().filter_map(|c| c.fg).collect();
        assert!(colors.contains(&BRAILLE_COLOR_LOW));
        assert!(colors.contains(&BRAILLE_COLOR_MID));
        assert!(colors.contains(&BRAILLE_COLOR_HIGH));

        // speed_history fallback when speed_timeline is empty and history has non-zero samples.
        let mut s2 = UiState::new("test");
        s2.speed_history = vec![100, 200, 400, 800];
        let cells2 = build_braille_canvas_row(&s2, &node, 1000, 0, 1000, 20, false, false);
        assert!(cells2.iter().any(|c| c.ch == braille_cell(4, 4)));
        assert!(cells2.iter().any(|c| c.fg == Some(BRAILLE_COLOR_HIGH)));
        assert!(cells2.iter().any(|c| c.ch != cells2[0].ch));

        // zero-network / all-cached baseline plots one bottom dot ⣀.
        let mut s3 = UiState::new("test");
        s3.speed_timeline = vec![(0, 0), (500, 0), (1000, 0)];
        let cells3 = build_braille_canvas_row(&s3, &node, 1000, 0, 1000, 20, false, false);
        assert!(cells3.iter().all(|c| c.ch == '\u{28C0}'));
        assert!(cells3.iter().all(|c| c.fg == Some(BRAILLE_COLOR_LOW)));

        let mut s4 = UiState::new("test");
        s4.speed_history = vec![0, 0, 0];
        let cells4 = build_braille_canvas_row(&s4, &node, 1000, 0, 1000, 10, false, false);
        assert!(cells4.iter().all(|c| c.ch == '\u{28C0}'));
    }

    #[test]
    fn parent_bracket_envelope_glyphs_and_single_dot_span() {
        let mut s = UiState::new("test");
        let mut parent = test_node(
            "syu",
            "[syu]",
            "sudo pacman -Syu",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        parent.accent = Accent::Orange;
        let child = test_node(
            "alpm:0",
            "[alpm]",
            "x",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        s.nodes = vec![parent, child];
        let cells = build_braille_canvas_row(&s, &s.nodes[0], 1000, 0, 1000, 10, true, false);
        assert_eq!(cells.len(), 10);
        assert_eq!(cells[0].ch, '\u{284F}');
        for cell in &cells[1..9] {
            assert_eq!(cell.ch, '\u{2809}');
        }
        assert_eq!(cells[9].ch, '\u{28B9}');
        assert_eq!(cells[0].fg, Some(Accent::Orange.color()));

        let mut single_left = test_node("syu", "[syu]", "p", NodeStatus::Done, Some(0), Some(25));
        single_left.accent = Accent::Orange;
        let cl = build_braille_canvas_row(&s, &single_left, 1000, 0, 1000, 10, true, false);
        assert_eq!(cl[0].ch, '\u{2847}');
        let mut single_right = test_node("syu", "[syu]", "p", NodeStatus::Done, Some(50), Some(75));
        single_right.accent = Accent::Orange;
        let cr = build_braille_canvas_row(&s, &single_right, 1000, 0, 1000, 10, true, false);
        assert_eq!(cr[0].ch, '\u{28B8}');
    }

    #[test]
    fn multi_phase_aur_distinct_masks_and_colors() {
        assert_eq!(phase_dot_mask(PhaseKind::VerifySource, true), 0x44);
        assert_eq!(phase_dot_mask(PhaseKind::VerifySource, false), 0xA0);
        assert_eq!(phase_dot_mask(PhaseKind::Build, true), 0x47);
        assert_eq!(phase_dot_mask(PhaseKind::Build, false), 0xB8);
        assert_eq!(phase_dot_mask(PhaseKind::Package, true), 0x46);
        assert_eq!(phase_dot_mask(PhaseKind::Package, false), 0xB0);
        assert_eq!(phase_dot_mask(PhaseKind::Metadata, true), 0x06);
        assert_eq!(phase_dot_mask(PhaseKind::Metadata, false), 0x30);
        assert_eq!(phase_dot_mask(PhaseKind::Install, true), 0x47);
        assert_eq!(
            phase_color(PhaseKind::VerifySource, Color::White),
            Accent::Amber.color()
        );
        assert_eq!(
            phase_color(PhaseKind::Build, Color::White),
            Accent::Magenta.color()
        );
        assert_eq!(
            phase_color(PhaseKind::Package, Color::White),
            Accent::Cyan.color()
        );
        assert_eq!(phase_color(PhaseKind::Metadata, Color::Green), Color::Green);

        let s = UiState::new("test");
        let mut node = test_node(
            "aur-pkg:paru-bin",
            "[L1:aur]",
            "paru-bin 2.0→2.1",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        node.accent = Accent::Orange;
        node.phases = vec![
            SpanPhase {
                start_ms: 0,
                end_ms: Some(250),
                kind: PhaseKind::VerifySource,
            },
            SpanPhase {
                start_ms: 250,
                end_ms: Some(600),
                kind: PhaseKind::Build,
            },
            SpanPhase {
                start_ms: 600,
                end_ms: Some(1000),
                kind: PhaseKind::Package,
            },
        ];
        let cells = build_braille_canvas_row(&s, &node, 1000, 0, 1000, 20, false, false);
        assert_eq!(cells.len(), 20);
        for cell in &cells[0..5] {
            assert_eq!(cell.ch, braille_cell(2, 2));
            assert_eq!(cell.fg, Some(Accent::Amber.color()));
        }
        for cell in &cells[5..12] {
            assert_eq!(cell.ch, braille_cell(4, 4));
            assert_eq!(cell.fg, Some(Accent::Magenta.color()));
        }
        for cell in &cells[12..20] {
            assert_eq!(cell.ch, braille_cell(3, 3));
            assert_eq!(cell.fg, Some(Accent::Cyan.color()));
        }

        // Half-cell phase boundary: higher-phase color dominates the merged cell.
        let mut mixed = test_node(
            "aur-pkg:mixed",
            "[L1:aur]",
            "mixed",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        mixed.phases = vec![
            SpanPhase {
                start_ms: 0,
                end_ms: Some(262),
                kind: PhaseKind::VerifySource,
            },
            SpanPhase {
                start_ms: 262,
                end_ms: Some(1000),
                kind: PhaseKind::Build,
            },
        ];
        let mixed_cells = build_braille_canvas_row(&s, &mixed, 1000, 0, 1000, 20, false, false);
        // dot 10 (t=250ms) VerifySource, dot 11 (t=275ms) Build -> cell 5 mixed.
        assert_eq!(mixed_cells[5].ch, '\u{28FC}');
        assert_eq!(mixed_cells[5].fg, Some(Accent::Magenta.color()));

        // Metadata + Install phases use centered track then solid accent.
        let mut meta = test_node(
            "aur-pkg:meta",
            "[L1:aur]",
            "meta",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        meta.accent = Accent::Green;
        meta.phases = vec![
            SpanPhase {
                start_ms: 0,
                end_ms: Some(500),
                kind: PhaseKind::Metadata,
            },
            SpanPhase {
                start_ms: 500,
                end_ms: Some(1000),
                kind: PhaseKind::Install,
            },
        ];
        let meta_cells = build_braille_canvas_row(&s, &meta, 1000, 0, 1000, 10, false, false);
        for cell in &meta_cells[0..5] {
            assert_eq!(cell.ch, '\u{2836}');
            assert_eq!(cell.fg, Some(Accent::Green.color()));
        }
        for cell in &meta_cells[5..10] {
            assert_eq!(cell.ch, braille_cell(4, 4));
            assert_eq!(cell.fg, Some(Accent::Green.color()));
        }
    }

    #[test]
    fn running_multi_phase_has_solid_playhead_edge() {
        let s = UiState::new("test");
        let mut node = test_node(
            "aur-pkg:run",
            "[L1:aur]",
            "run",
            NodeStatus::Running,
            Some(0),
            None,
        );
        node.phases = vec![
            SpanPhase {
                start_ms: 0,
                end_ms: Some(400),
                kind: PhaseKind::VerifySource,
            },
            SpanPhase {
                start_ms: 400,
                end_ms: None,
                kind: PhaseKind::Package,
            },
        ];
        let cells = build_braille_canvas_row(&s, &node, 1000, 0, 1000, 20, false, false);
        // Package phase normally uses bottom-three-dot cells.
        assert_eq!(cells[14].ch, braille_cell(3, 3));
        assert_eq!(cells[14].fg, Some(Accent::Cyan.color()));
        // Rightmost active dot-column on a Running multi-phase node is a solid playhead.
        assert_ne!(cells[19].ch, braille_cell(3, 3));
        assert_eq!(cells[19].ch, '\u{28FE}');
        assert_eq!(cells[19].fg, Some(Accent::Cyan.color()));
    }

    #[test]
    fn grid_dots_only_in_empty_cells() {
        let s = UiState::new("test");
        // bar_w=10 => 20 dots; 25%/50%/75% are dots 5 (right), 10 (left), 15 (right).
        let node = test_node(
            "sync",
            "[sync]",
            "center",
            NodeStatus::Done,
            Some(400),
            Some(600),
        );
        let cells = build_braille_canvas_row(&s, &node, 1000, 0, 1000, 10, false, false);
        assert_eq!(cells.len(), 10);
        assert_eq!(cells[2].ch, '\u{2810}');
        assert_eq!(cells[2].fg, Some(Color::DarkGray));
        assert_eq!(cells[7].ch, '\u{2810}');
        assert_eq!(cells[7].fg, Some(Color::DarkGray));
        // Cell 5 holds the metadata bar across dot 10; grid must not overwrite it.
        assert_ne!(cells[5].fg, Some(Color::DarkGray));
        assert!(('\u{2801}'..='\u{28FF}').contains(&cells[5].ch));
        assert_eq!(cells[0].ch, ' ');

        let node_left = test_node(
            "sync",
            "[sync]",
            "left",
            NodeStatus::Done,
            Some(0),
            Some(100),
        );
        let cells_left = build_braille_canvas_row(&s, &node_left, 1000, 0, 1000, 20, false, false);
        // bar_w=20 => 40 dots; 25/50/75% are dots 10,20,30 (all even/left).
        assert_eq!(cells_left[5].ch, '\u{2802}');
        assert_eq!(cells_left[10].ch, '\u{2802}');
        assert_eq!(cells_left[15].ch, '\u{2802}');
        assert!(cells_left[5..]
            .iter()
            .filter(|c| c.ch != ' ')
            .all(|c| c.fg == Some(Color::DarkGray)));
    }

    #[test]
    fn zoom_hotkey_and_viewport_bounds_and_clamping() {
        let mut s = UiState::new("test");
        s.nodes = vec![test_node(
            "a",
            "[x]",
            "a",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        )];
        assert!(!s.zoom_selected);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('z'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.zoom_selected);
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('z'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.zoom_selected);
        s.finished_ms = Some(1000);
        s.finish_outcome = Some(FinishOutcome {
            success: true,
            ..Default::default()
        });
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('z'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.zoom_selected);

        let mut s2 = UiState::new("test");
        let mut syu = test_node(
            "syu",
            "[syu]",
            "p",
            NodeStatus::Done,
            Some(1000),
            Some(2000),
        );
        syu.accent = Accent::Orange;
        let mut c1 = test_node(
            "alpm:0",
            "[alpm]",
            "c1",
            NodeStatus::Done,
            Some(500),
            Some(1200),
        );
        c1.parent_id = Some("syu".to_string());
        let mut c2 = test_node(
            "hook:0",
            "[hook]",
            "c2",
            NodeStatus::Done,
            Some(2500),
            Some(3000),
        );
        c2.parent_id = Some("syu".to_string());
        let mut q = test_node("alpm:q", "[alpm]", "q", NodeStatus::Queued, None, None);
        q.parent_id = Some("syu".to_string());
        s2.nodes = vec![syu, c1, c2, q];
        s2.selected = 0;
        assert_eq!(
            compute_waterfall_viewport(&s2, 10_000, 10_000),
            (0, 10_000, false)
        );
        s2.zoom_selected = true;
        assert_eq!(
            compute_waterfall_viewport(&s2, 10_000, 10_000),
            (375, 3125, true)
        );

        // Clamp near the end of the total span.
        let mut s_end = UiState::new("test");
        s_end.nodes = vec![test_node(
            "e",
            "[x]",
            "e",
            NodeStatus::Done,
            Some(9950),
            Some(10_000),
        )];
        s_end.zoom_selected = true;
        let (vs, ve, zoomed) = compute_waterfall_viewport(&s_end, 10_000, 10_000);
        assert!(zoomed);
        assert_eq!((vs, ve), (9948, 10_000));

        // Minimum 10ms window around a zero-duration node.
        let mut s_mid = UiState::new("test");
        s_mid.nodes = vec![test_node(
            "m",
            "[x]",
            "m",
            NodeStatus::Done,
            Some(5000),
            Some(5000),
        )];
        s_mid.zoom_selected = true;
        let (vs, ve, zoomed) = compute_waterfall_viewport(&s_mid, 10_000, 10_000);
        assert!(zoomed);
        assert!(ve - vs >= 10);
        assert_eq!((vs, ve), (4995, 5005));

        // Selected queued node without start_ms falls back to unzoomed.
        let mut s_q = UiState::new("test");
        s_q.nodes = vec![test_node("q", "[x]", "q", NodeStatus::Queued, None, None)];
        s_q.zoom_selected = true;
        assert_eq!(
            compute_waterfall_viewport(&s_q, 10_000, 10_000),
            (0, 10_000, false)
        );
        // Small total span never produces an inverted/out-of-bounds window.
        let (vs, ve, zoomed) = compute_waterfall_viewport(&s_mid, 6, 6);
        assert!(zoomed);
        assert!(vs <= ve && ve <= 6);
    }

    #[test]
    fn canvas_and_ruler_width_invariant_across_widths() {
        let mut s = UiState::new("test");
        s.speed_timeline = vec![(0, 100), (500, 800), (1000, 200)];
        let mut parent = test_node("syu", "[syu]", "p", NodeStatus::Done, Some(0), Some(1000));
        parent.accent = Accent::Orange;
        let mut child = test_node(
            "alpm:0",
            "[alpm]",
            "c",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        child.parent_id = Some("syu".to_string());
        let mut fetch = test_node(
            "fetch",
            "[fetch]",
            "f",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        fetch.accent = Accent::Green;
        let mut phase_node = test_node(
            "aur-pkg:x",
            "[L1:aur]",
            "a",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        phase_node.phases = vec![
            SpanPhase {
                start_ms: 0,
                end_ms: Some(400),
                kind: PhaseKind::VerifySource,
            },
            SpanPhase {
                start_ms: 400,
                end_ms: Some(1000),
                kind: PhaseKind::Build,
            },
        ];
        let running = test_node("run", "[x]", "r", NodeStatus::Running, Some(200), None);
        let metadata = test_node(
            "sync",
            "[sync]",
            "m",
            NodeStatus::Done,
            Some(100),
            Some(900),
        );
        let queued = test_node("q", "[x]", "q", NodeStatus::Queued, None, None);
        s.nodes = vec![parent, child, fetch, phase_node, running, metadata, queued];
        for &bar_w in &[0usize, 1, 2, 10, 25, 50, 70] {
            for &(vs, ve) in &[(0u64, 1000u64), (200, 800)] {
                for (i, n) in s.nodes.iter().enumerate() {
                    let is_parent = i == 0;
                    let cells =
                        build_braille_canvas_row(&s, n, 1000, vs, ve, bar_w, is_parent, i == 2);
                    assert_eq!(
                        cells.len(),
                        bar_w,
                        "bar_w={} vs={} node={}",
                        bar_w,
                        vs,
                        n.id
                    );
                    for cell in &cells {
                        assert_eq!(
                            char_display_width(cell.ch),
                            1,
                            "cell {:?} width for bar_w={}",
                            cell.ch,
                            bar_w
                        );
                        assert!(
                            cell.ch == ' ' || ('\u{2801}'..='\u{28FF}').contains(&cell.ch),
                            "bad glyph {:?}",
                            cell.ch
                        );
                    }
                }
                let (strip, _) = build_concurrency_strip(&s, 1000, vs, ve, bar_w);
                assert_eq!(strip.len(), bar_w);
                let ruler = build_ruler_range(bar_w, vs, ve);
                assert_eq!(
                    disp_width(&ruler),
                    bar_w,
                    "ruler width bar_w={} vs={}",
                    bar_w,
                    vs
                );
            }
        }
        let wide = build_ruler_range(50, 0, 10_000);
        for lbl in ["0ms", "2.5s", "5.0s", "7.5s", "10.0s"] {
            assert!(wide.contains(lbl), "wide ruler missing {}: {:?}", lbl, wide);
        }
        let narrow = build_ruler_range(25, 0, 10_000);
        assert!(
            narrow.contains("0ms") && narrow.contains("5.0s") && narrow.contains("10.0s"),
            "{:?}",
            narrow
        );
        assert_eq!(disp_width(&wide), 50);
        assert_eq!(disp_width(&narrow), 25);
    }

    #[test]
    fn waterfall_canvas_features_across_widths() {
        for final_screen in [false, true] {
            let s = waterfall_feature_state(final_screen);
            for &w in &[60u16, 80, 100, 145] {
                let buf = render_buf(&s, w, 36);
                assert_rounded_borders_intact(&buf);
                let text = buf_text(&buf);
                let expected_title = if final_screen {
                    "FINAL WATERFALL"
                } else {
                    "LIVE WATERFALL"
                };
                assert!(
                    text.contains(expected_title),
                    "w={} final={} missing title:\n{}",
                    w,
                    final_screen,
                    text
                );
                let rows: Vec<String> = (0..buf.area.height).map(|y| buf_row(&buf, y)).collect();
                let header_y = rows
                    .iter()
                    .position(|r| r.contains(expected_title))
                    .expect("waterfall header row") as u16;
                let split_r = (1..w - 1)
                    .find(|&x| buf[(x, header_y)].symbol() == "╮")
                    .expect("left waterfall pane right corner");
                assert_eq!(buf[(split_r + 1, header_y)].symbol(), "╭");
                let strip_y = rows
                    .iter()
                    .position(|r| r.contains("Pipeline ·"))
                    .expect("pipeline summary row") as u16;
                assert_eq!(strip_y, header_y + 2);
                let left_strip: String = (1..split_r).map(|x| buf[(x, strip_y)].symbol()).collect();
                let right_strip: String = (split_r + 2..w - 1)
                    .map(|x| buf[(x, strip_y)].symbol())
                    .collect();
                assert!(
                    left_strip.contains("Pipeline ·"),
                    "w={} strip row {:?}",
                    w,
                    left_strip
                );
                if w >= 80 {
                    assert!(
                        left_strip.contains("max 2× parallel"),
                        "w={} strip {:?}",
                        w,
                        left_strip
                    );
                } else {
                    assert!(
                        left_strip.contains("max 2×"),
                        "w={} strip {:?}",
                        w,
                        left_strip
                    );
                }
                let strip_braille: Vec<char> = right_strip
                    .chars()
                    .filter(|c| ('\u{2801}'..='\u{28FF}').contains(c))
                    .collect();
                assert!(
                    !strip_braille.is_empty(),
                    "w={} final={} concurrency strip missing:\n{}",
                    w,
                    final_screen,
                    text
                );

                // fetch waveform row uses measured gradient colors.
                let fetch_y = rows
                    .iter()
                    .position(|r| r.contains("[fetch]"))
                    .expect("fetch row") as u16;
                let mut fetch_cells: Vec<(&str, Color)> = Vec::new();
                for x in split_r + 2..w - 1 {
                    let cell = &buf[(x, fetch_y)];
                    let ch = cell.symbol().chars().next().unwrap_or(' ');
                    if ('\u{2801}'..='\u{28FF}').contains(&ch) {
                        fetch_cells.push((cell.symbol(), cell.fg));
                    }
                }
                assert!(
                    fetch_cells.len() >= 2,
                    "w={} fetch cells {:?}",
                    w,
                    fetch_cells
                );
                assert!(
                    fetch_cells.iter().any(|(_, fg)| matches!(
                        fg,
                        Color::Indexed(43) | Color::Indexed(78) | Color::Indexed(221)
                    )),
                    "w={} fetch gradient {:?}",
                    w,
                    fetch_cells
                );

                // syu parent bracket top rail.
                let syu_y = rows
                    .iter()
                    .position(|r| r.contains("[syu]"))
                    .expect("syu row") as u16;
                let syu_right: String = (split_r + 2..w - 1)
                    .map(|x| buf[(x, syu_y)].symbol())
                    .collect();
                assert!(
                    syu_right.contains('\u{2809}'),
                    "w={} syu bracket {:?}",
                    w,
                    syu_right
                );

                // multi-phase AUR row shows amber/magenta/cyan phases.
                let aur_y = rows
                    .iter()
                    .position(|r| r.contains("[L1:aur]"))
                    .expect("aur row") as u16;
                let aur_colors: Vec<Color> = (split_r + 2..w - 1)
                    .filter_map(|x| {
                        let cell = &buf[(x, aur_y)];
                        let ch = cell.symbol().chars().next().unwrap_or(' ');
                        if ('\u{2801}'..='\u{28FF}').contains(&ch)
                            && ch != '\u{2802}'
                            && ch != '\u{2810}'
                        {
                            Some(cell.fg)
                        } else {
                            None
                        }
                    })
                    .collect();
                assert!(
                    aur_colors.contains(&Accent::Amber.color()),
                    "w={} no amber {:?}",
                    w,
                    aur_colors
                );
                assert!(
                    aur_colors.contains(&Accent::Magenta.color()),
                    "w={} no magenta {:?}",
                    w,
                    aur_colors
                );
                assert!(
                    aur_colors.contains(&Accent::Cyan.color()),
                    "w={} no cyan {:?}",
                    w,
                    aur_colors
                );

                // persisted Braille telemetry chart remains non-blank.
                let y_tele = rows
                    .iter()
                    .position(|r| r.contains("TELEMETRY"))
                    .expect("telemetry title") as u16;
                let mut tele_braille = false;
                for y in (y_tele + 1)..(y_tele + 4) {
                    for x in 7..split_r.saturating_sub(1) {
                        let ch = buf[(x, y)].symbol().chars().next().unwrap_or(' ');
                        if ('\u{2801}'..='\u{28FF}').contains(&ch) && ch > '\u{2800}' {
                            tele_braille = true;
                        }
                    }
                }
                assert!(
                    tele_braille,
                    "w={} final={} telemetry chart missing:\n{}",
                    w, final_screen, text
                );

                let footer = sanitize_display_text(&buf_row(&buf, buf.area.height - 1));
                assert!(disp_width(&footer) <= w as usize);
                if w >= 80 {
                    assert!(footer.contains("[z] zoom"), "w={} footer {:?}", w, footer);
                }

                // unchanged render_receipt block bars (no Braille in receipt).
                let receipt = render_receipt(&s, 96);
                assert!(
                    receipt.contains('\u{2588}'),
                    "w={} receipt block bars missing",
                    w
                );
                assert!(
                    !receipt
                        .chars()
                        .any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)),
                    "w={} receipt unexpectedly braille",
                    w
                );
            }
        }
    }

    #[test]
    fn waterfall_zoom_rendering_across_widths() {
        for final_screen in [false, true] {
            for &w in &[60u16, 80, 100, 145] {
                let mut s = waterfall_feature_state(final_screen);
                s.zoom_selected = true;
                s.selected = 2; // syu parent with alpm/hook children
                let buf = render_buf(&s, w, 36);
                assert_rounded_borders_intact(&buf);
                let text = buf_text(&buf);
                let expected_title = if final_screen {
                    "FINAL WATERFALL · ZOOM"
                } else {
                    "LIVE WATERFALL · ZOOM"
                };
                assert!(text.contains(expected_title), "w={}\n{}", w, text);
                if w >= 80 {
                    assert!(text.contains("WATERFALL · ZOOM"), "w={}", w);
                    assert!(text.contains('→'), "w={}", w);
                }
                let footer = sanitize_display_text(&buf_row(&buf, buf.area.height - 1));
                assert!(disp_width(&footer) <= w as usize);
                if w >= 80 {
                    assert!(
                        footer.contains("[z] unzoom"),
                        "w={} final={} footer {:?}",
                        w,
                        final_screen,
                        footer
                    );
                }
            }
        }
    }

    #[test]
    fn running_footer_keeps_cancel_and_zoom_visible_at_80_cols() {
        let s = waterfall_feature_state(false);
        let buf = render_buf(&s, 80, 30);
        let footer = sanitize_display_text(&buf_row(&buf, buf.area.height - 1));
        assert!(disp_width(&footer) <= 80);
        assert!(footer.contains("[q/Ctrl-C] cancel"), "footer {:?}", footer);
        assert!(footer.contains("[z] zoom"), "footer {:?}", footer);
        assert!(!footer.contains("[q/Ctrl-C…"), "footer {:?}", footer);

        let mut zs = waterfall_feature_state(false);
        zs.zoom_selected = true;
        zs.selected = 2;
        let zbuf = render_buf(&zs, 80, 30);
        let zfooter = sanitize_display_text(&buf_row(&zbuf, zbuf.area.height - 1));
        assert!(disp_width(&zfooter) <= 80);
        assert!(
            zfooter.contains("[q/Ctrl-C] cancel"),
            "footer {:?}",
            zfooter
        );
        assert!(zfooter.contains("[z] unzoom"), "footer {:?}", zfooter);
    }

    #[test]
    fn running_footer_at_80_keeps_cancel_zoom_and_renderer_indicator() {
        for kitty in [false, true] {
            let mut s = waterfall_feature_state(false);
            s.caps.kitty_placeholders = true;
            s.prefer_kitty = kitty;
            s.kitty_active = kitty;
            let buf = render_buf(&s, 80, 30);
            let footer = sanitize_display_text(&buf_row(&buf, buf.area.height - 1));
            assert!(disp_width(&footer) <= 80, "footer {:?}", footer);
            assert!(footer.contains("[q/Ctrl-C] cancel"), "footer {:?}", footer);
            assert!(footer.contains("[z] zoom"), "footer {:?}", footer);
            assert!(footer.contains("[g]"), "footer {:?}", footer);
            assert!(
                footer.contains(if kitty { "Kitty" } else { "Braille" }),
                "footer {:?}",
                footer
            );
        }
    }

    #[test]
    fn kitty_active_emits_placeholder_cells_and_g_toggles_to_braille() {
        let mut s = waterfall_feature_state(false);
        s.caps.kitty_placeholders = true;
        s.prefer_kitty = true;
        s.kitty_active = true;
        s.tick = 0;
        let buf = render_buf(&s, 100, 30);
        let ph = gfx::PLACEHOLDER;
        let tele_img = gfx::image_id_to_fg_color(KITTY_TELEMETRY_IDS[0]);
        let wf_img = gfx::image_id_to_fg_color(KITTY_WATERFALL_IDS[0]);
        let mut total = 0usize;
        let mut tele = 0usize;
        let mut wf = 0usize;
        let mut saw_tele_fg = false;
        let mut saw_wf_fg = false;
        let mut clean_modifier = true;
        let rows: Vec<String> = (0..buf.area.height).map(|y| buf_row(&buf, y)).collect();
        let main_row = rows
            .iter()
            .position(|r| r.contains("LIVE WATERFALL"))
            .expect("LIVE WATERFALL title") as u16;
        let tele_row = rows
            .iter()
            .position(|r| r.contains("TELEMETRY"))
            .unwrap_or(3) as u16;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                if cell.symbol().starts_with(ph) {
                    total += 1;
                    if y > tele_row && y < main_row {
                        tele += 1;
                    }
                    if y >= main_row {
                        wf += 1;
                    }
                    if cell.fg == tele_img {
                        saw_tele_fg = true;
                    }
                    if cell.fg == wf_img {
                        saw_wf_fg = true;
                    }
                    if cell.modifier != ratatui::style::Modifier::empty() {
                        clean_modifier = false;
                    }
                }
            }
        }
        assert!(total > 50, "placeholder cells: {}", total);
        assert!(tele > 0, "telemetry placeholder cells: {}", tele);
        assert!(wf > 0, "waterfall placeholder cells: {}", wf);
        assert!(saw_tele_fg && saw_wf_fg, "image-id fg colors missing");
        assert!(clean_modifier, "placeholder cells kept residual modifiers");
        assert!(buf_text(&buf).contains(ph));

        // [g] toggles live from Kitty placeholders to 2x4 Braille.
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('g'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!s.prefer_kitty);
        assert!(!s.kitty_active);
        let braille_buf = render_buf(&s, 100, 30);
        let braille_text = buf_text(&braille_buf);
        assert!(!braille_text.contains(ph));
        assert!(braille_text
            .chars()
            .any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)));

        // [g] toggles back on, and a non-Kitty terminal safely stays Braille.
        assert_eq!(
            handle_key_event(&mut s, KeyCode::Char('g'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(s.prefer_kitty && s.kitty_active);
        assert!(buf_text(&render_buf(&s, 100, 30)).contains(ph));

        let mut no_caps = waterfall_feature_state(false);
        no_caps.caps.kitty_placeholders = false;
        no_caps.prefer_kitty = false;
        no_caps.kitty_active = false;
        assert_eq!(
            handle_key_event(&mut no_caps, KeyCode::Char('g'), KeyModifiers::NONE),
            KeyAction::Redraw
        );
        assert!(!no_caps.prefer_kitty);
        assert!(!no_caps.kitty_active);
    }

    fn row_band_pixels(canvas: &gfx::RgbaCanvas, row: usize, cell_h: u16) -> Vec<u8> {
        let y0 = row * cell_h as usize;
        let y1 = ((row + 1) * cell_h as usize).min(canvas.height);
        if y0 >= y1 || canvas.width == 0 {
            return Vec::new();
        }
        canvas.pixels[y0 * canvas.width * 4..y1 * canvas.width * 4].to_vec()
    }

    fn enable_kitty(s: &mut UiState) {
        s.caps.kitty_placeholders = true;
        s.prefer_kitty = true;
        s.kitty_active = true;
        s.tick = 0;
    }

    #[test]
    fn kitty_waterfall_flows_recursive_pkg_waveforms_and_parent_brackets() {
        let area = Rect::new(0, 0, 100, 30);
        let cell_h = UiState::new("t").caps.cell_size.height_px;

        // Expanded [pkg] is a parent bracket: its own waveform is suppressed,
        // just like #25 build_braille_canvas_row.
        let mut expanded = recursive_fetch_tree_state(false);
        enable_kitty(&mut expanded);
        let plan_expanded = compute_render_plan(area, &expanded);
        let wf_expanded = plan_expanded.waterfall.as_ref().expect("waterfall canvas");
        assert!(wf_expanded.canvas.width > 0 && wf_expanded.canvas.height > 0);
        let mut expanded_no_tl = recursive_fetch_tree_state(false);
        enable_kitty(&mut expanded_no_tl);
        expanded_no_tl
            .nodes
            .iter_mut()
            .find(|n| n.id == "fetch:pkg:0")
            .unwrap()
            .speed_timeline
            .clear();
        let plan_no_tl = compute_render_plan(area, &expanded_no_tl);
        assert_eq!(
            wf_expanded.canvas.pixels,
            plan_no_tl.waterfall.as_ref().unwrap().canvas.pixels,
            "expanded [pkg] parent bracket must take precedence over pkg waveform"
        );

        // Removing pkg parent bracket changes the expanded pkg row band.
        let mut nonparent = recursive_fetch_tree_state(false);
        enable_kitty(&mut nonparent);
        for n in &mut nonparent.nodes {
            if n.parent_id.as_deref() == Some("fetch:pkg:0") {
                n.parent_id = Some("fetch".to_string());
            }
        }
        let plan_nonparent = compute_render_plan(area, &nonparent);
        let band_expanded = row_band_pixels(&wf_expanded.canvas, 4, cell_h);
        let band_nonparent = row_band_pixels(
            &plan_nonparent.waterfall.as_ref().unwrap().canvas,
            4,
            cell_h,
        );
        assert_ne!(
            band_expanded, band_nonparent,
            "[pkg] parent bracket and per-pkg waveform must differ on row band"
        );

        // Once [pkg] is collapsed (no visible try/sig children), its own
        // speed timeline renders as a per-package waveform in the Kitty canvas.
        let mut collapsed = recursive_fetch_tree_state(false);
        enable_kitty(&mut collapsed);
        collapsed.collapsed.insert("fetch:pkg:0".to_string());
        let plan_collapsed = compute_render_plan(area, &collapsed);
        let mut collapsed_no_tl = recursive_fetch_tree_state(false);
        enable_kitty(&mut collapsed_no_tl);
        collapsed_no_tl.collapsed.insert("fetch:pkg:0".to_string());
        collapsed_no_tl
            .nodes
            .iter_mut()
            .find(|n| n.id == "fetch:pkg:0")
            .unwrap()
            .speed_timeline
            .clear();
        let plan_collapsed_no_tl = compute_render_plan(area, &collapsed_no_tl);
        assert_ne!(
            plan_collapsed.waterfall.as_ref().unwrap().canvas.pixels,
            plan_collapsed_no_tl
                .waterfall
                .as_ref()
                .unwrap()
                .canvas
                .pixels,
            "collapsed [pkg] per-package waveform must flow into Kitty canvas"
        );
    }

    #[test]
    fn kitty_waterfall_uses_deepest_leaf_concurrency_when_collapsed() {
        let area = Rect::new(0, 0, 100, 30);
        let cell_h = UiState::new("t").caps.cell_size.height_px;
        let mut full = recursive_fetch_tree_state(false);
        enable_kitty(&mut full);
        full.collapsed.insert("fetch".to_string());
        let plan_full = compute_render_plan(area, &full);

        let mut fewer = recursive_fetch_tree_state(false);
        enable_kitty(&mut fewer);
        fewer.collapsed.insert("fetch".to_string());
        fewer
            .nodes
            .retain(|n| n.id != "fetch:try:0:2" && n.id != "fetch:try:1:1");
        let plan_fewer = compute_render_plan(area, &fewer);

        let band_full = row_band_pixels(&plan_full.waterfall.as_ref().unwrap().canvas, 1, cell_h);
        let band_fewer = row_band_pixels(&plan_fewer.waterfall.as_ref().unwrap().canvas, 1, cell_h);
        assert_ne!(
            band_full, band_fewer,
            "collapsed fetch heatmap must count deepest leaves across hidden descendants"
        );
    }

    #[test]
    fn braille_fallback_zero_regression_across_widths_when_kitty_pref_off() {
        for &w in &[60u16, 80, 100, 145] {
            let mut s = waterfall_feature_state(false);
            s.caps.kitty_placeholders = true;
            s.prefer_kitty = false;
            s.kitty_active = false;
            let buf = render_buf(&s, w, 30);
            assert_rounded_borders_intact(&buf);
            let text = buf_text(&buf);
            assert!(!text.contains(gfx::PLACEHOLDER), "w={}", w);
            assert!(
                text.chars().any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)),
                "w={} missing Braille fallback",
                w
            );
        }
    }

    #[test]
    fn dec_2026_sync_framing_helper_wraps_live_flush() {
        let body = "raw-kitty-and-cells";
        let (pre, post) = live_frame_wrappers(true, body);
        assert_eq!(pre, format!("{}{}", gfx::SYNC_START, body));
        assert_eq!(post, gfx::SYNC_END);
        assert!(pre.starts_with("\x1b[?2026h"));
        assert!(post.ends_with("\x1b[?2026l"));
        // sync_output=false emits no DEC 2026 markers.
        let (pre_off, post_off) = live_frame_wrappers(false, body);
        assert_eq!(pre_off, body);
        assert!(post_off.is_empty());

        let wrapped = gfx::wrap_sync_output(body);
        assert_eq!(
            wrapped,
            format!("{}{}{}", gfx::SYNC_START, body, gfx::SYNC_END)
        );
    }

    #[test]
    fn waterfall_guards_for_degenerate_spans() {
        let mut s = UiState::new("test");
        s.nodes = vec![test_node(
            "n",
            "[x]",
            "n",
            NodeStatus::Done,
            Some(5000),
            Some(1000),
        )];
        s.zoom_selected = true;
        s.selected = 0;
        // start_ms > end_ms collapses to a zero-span window expanded to 10ms.
        let (vs, ve, zoomed) = compute_waterfall_viewport(&s, 10_000, 10_000);
        assert!(zoomed);
        assert_eq!((vs, ve), (4995, 5005));
        // total_span_ms == 0 returns the unzoomed empty viewport.
        assert_eq!(compute_waterfall_viewport(&s, 10_000, 0), (0, 0, false));

        // view_start == view_end direct guards.
        let mut s2 = UiState::new("test");
        s2.nodes = vec![test_node(
            "fetch",
            "[fetch]",
            "f",
            NodeStatus::Running,
            Some(0),
            None,
        )];
        let cells = build_braille_canvas_row(&s2, &s2.nodes[0], 1000, 500, 500, 10, false, false);
        assert_eq!(cells.len(), 10);
        assert!(cells
            .iter()
            .all(|c| c.ch == ' ' && c.fg.is_none() && !c.bold));
        let (strip, peak) = build_concurrency_strip(&s2, 1000, 500, 500, 10);
        assert_eq!(strip.len(), 10);
        assert_eq!(peak, 0);
        assert!(strip.iter().all(|c| c.ch == ' '));
        let ruler = build_ruler_range(10, 500, 500);
        assert_eq!(disp_width(&ruler), 10);
        assert_eq!(clipped_dot_range(0, 1000, 500, 500, 20), None);
        assert_eq!(dot_col_timestamp(3, 500, 500, 20), 500);
    }

    #[test]
    fn waterfall_canvas_preview_100_cols() {
        let s = waterfall_feature_state(false);
        let buf = render_buf(&s, 100, 30);
        let text = buf_text(&buf);
        assert!(text.contains("LIVE WATERFALL"));
        assert!(text.contains("Pipeline ·"));
        assert!(text.contains("[fetch]"));
    }

    #[test]
    fn telemetry_chart_persists_after_fetch_and_on_completion_across_widths() {
        let history: Vec<u64> = (0..160u64)
            .map(|i| {
                let wave = ((i as f64 / 8.0).sin() * 0.45 + 0.55) * 20_480.0;
                wave.round() as u64
            })
            .collect();

        let make_state = |final_screen: bool| {
            let mut s = UiState::new("pacbolt update");
            s.finished_ms = Some(40_000);
            s.total_pkgs = 10;
            s.done_pkgs = 4;
            s.cached_pkgs = 2;
            s.peak_speed_mbs = 21.5;
            s.speed_mbs = if final_screen { 0.0 } else { 19.4 };
            s.fetch_active = false;
            s.speed_history = history.clone();
            s.active_workers = 0;
            s.aur_outdated = 2;
            s.aur_built = 1;
            s.aur_layer_cur = 1;
            s.aur_layer_total = 2;
            s.show_logs = false;
            s.nodes = vec![
                test_node(
                    "d",
                    "[sync]",
                    "alpha",
                    NodeStatus::Done,
                    Some(0),
                    Some(20_000),
                ),
                test_node(
                    "r",
                    "[aur]",
                    "bravo",
                    NodeStatus::Done,
                    Some(20_000),
                    Some(40_000),
                ),
            ];
            if final_screen {
                s.finish_outcome = Some(FinishOutcome {
                    success: true,
                    official_downloaded: 8,
                    official_cached: 2,
                    pacman_pkg_ops: 10,
                    pacman_txn_ms: 5_000,
                    ..Default::default()
                });
            }
            s
        };

        for final_screen in [false, true] {
            let s = make_state(final_screen);
            for &w in &[60u16, 80, 100, 145] {
                let buf = render_buf(&s, w, 36);
                assert_rounded_borders_intact(&buf);
                let text = buf_text(&buf);
                assert!(
                    text.contains("TELEMETRY"),
                    "w={} final={} missing telemetry:\n{}",
                    w,
                    final_screen,
                    text
                );
                assert!(
                    !text.contains("0.0 MiB/s"),
                    "w={} final={} stale 0.0 MiB/s:\n{}",
                    w,
                    final_screen,
                    text
                );
                assert!(
                    !text.contains("19.4 MiB/s"),
                    "w={} final={} stale 19.4 MiB/s:\n{}",
                    w,
                    final_screen,
                    text
                );
                assert!(
                    text.contains("peak 21.5"),
                    "w={} final={}\n{}",
                    w,
                    final_screen,
                    text
                );

                let rows: Vec<String> = (0..buf.area.height).map(|y| buf_row(&buf, y)).collect();
                let y_tele = rows
                    .iter()
                    .position(|r| r.contains("TELEMETRY"))
                    .expect("telemetry top row") as u16;
                let title_row = &rows[y_tele as usize];
                let split_r = (1..w - 1)
                    .find(|&x| buf[(x, y_tele)].symbol() == "╮")
                    .expect("left telemetry right corner");
                assert_eq!(buf[(split_r + 1, y_tele)].symbol(), "╭");
                assert_eq!(buf[(split_r, y_tele + 4)].symbol(), "╯");
                assert_eq!(buf[(split_r + 1, y_tele + 4)].symbol(), "╰");
                let left_inner_w = (split_r - 1) as usize;
                assert!(
                    left_inner_w >= BRAILLE_AXIS_MIN_INNER_W,
                    "w={} left_inner_w={}",
                    w,
                    left_inner_w
                );
                if left_inner_w >= 56 {
                    assert!(title_row.contains("avg "), "w={} {:?}", w, title_row);
                    assert!(
                        title_row.contains("peak 21.5 MiB/s"),
                        "w={} {:?}",
                        w,
                        title_row
                    );
                } else if left_inner_w >= 36 {
                    assert!(title_row.contains("avg "), "w={} {:?}", w, title_row);
                    assert!(title_row.contains("peak 21.5"), "w={} {:?}", w, title_row);
                } else {
                    assert!(!title_row.contains("avg "), "w={} {:?}", w, title_row);
                    assert!(title_row.contains("peak 21.5"), "w={} {:?}", w, title_row);
                }

                let plot_w = left_inner_w - BRAILLE_AXIS_WIDTH;
                let plot_slots = plot_w * 2;
                let vis = &s.speed_history[s.speed_history.len().saturating_sub(plot_slots)..];
                let vis_max = vis.iter().copied().max().unwrap_or(0);
                let use_kib = vis_max > 0 && vis_max < 1024;
                let top_tick: String = (1..6).map(|x| buf[(x, y_tele + 1)].symbol()).collect();
                let mid_tick: String = (1..6).map(|x| buf[(x, y_tele + 2)].symbol()).collect();
                let bot_tick: String = (1..6).map(|x| buf[(x, y_tele + 3)].symbol()).collect();
                assert_eq!(top_tick, format_speed_tick(vis_max as f64, use_kib));
                assert_eq!(mid_tick, format_speed_tick(vis_max as f64 / 2.0, use_kib));
                assert_eq!(bot_tick, format_speed_tick(0.0, use_kib));

                let mut saw_non_blank = false;
                for y in (y_tele + 1)..(y_tele + 4) {
                    assert_eq!(buf[(6, y)].symbol(), "▏", "w={} y={}", w, y);
                    for x in 7..split_r {
                        let ch = buf[(x, y)].symbol().chars().next().expect("braille char");
                        assert!(
                            ('\u{2800}'..='\u{28FF}').contains(&ch),
                            "non-braille {:?} at w={} ({},{})",
                            ch,
                            w,
                            x,
                            y
                        );
                        if ch > '\u{2800}' {
                            saw_non_blank = true;
                        }
                    }
                }
                assert!(saw_non_blank, "w={} final={}", w, final_screen);
            }
        }

        // Empty or all-zero speed history falls back to the placeholder text.
        for zero_history in [Vec::new(), vec![0u64, 0, 0]] {
            let mut s = UiState::new("pacbolt update");
            s.fetch_active = false;
            s.speed_mbs = 12.3;
            s.peak_speed_mbs = 21.5;
            s.speed_history = zero_history;
            s.active_workers = 1;
            s.show_logs = false;
            s.nodes = vec![test_node(
                "q",
                "[aur]",
                "queued",
                NodeStatus::Queued,
                None,
                None,
            )];
            let buf = render_buf(&s, 100, 30);
            let text = buf_text(&buf);
            assert!(
                text.contains("throughput Braille chart activates"),
                "{}\n",
                text
            );
            assert!(!text.contains("0.0 MiB/s"), "{}", text);
            assert!(!text.contains("19.4 MiB/s"), "{}", text);
            assert!(!text.contains("12.3 MiB/s"), "{}", text);
            assert!(
                !text.chars().any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)),
                "unexpected braille fallback:\n{}",
                text
            );
            assert!(text.matches("workers: 1").count() >= 2, "{}", text);
        }
    }

    #[test]
    fn receipt_keeps_block_bars_after_waterfall_braille_upgrade() {
        let mut s = UiState::new("pacbolt update");
        s.finished_ms = Some(66_000);
        s.peak_speed_mbs = 21.5;
        s.nodes = vec![
            test_node(
                "d",
                "[sync]",
                "alpha",
                NodeStatus::Done,
                Some(0),
                Some(33_000),
            ),
            test_node(
                "r",
                "[aur]",
                "bravo",
                NodeStatus::Running,
                Some(33_000),
                Some(66_000),
            ),
        ];
        let receipt = render_receipt(&s, 96);
        assert!(receipt.contains("pacbolt update waterfall"));
        assert!(receipt.contains('\u{2588}'), "receipt block bars missing");
        assert!(!receipt.contains('\u{2593}'));
        assert!(!receipt.contains('\u{28ff}'));
        assert!(!receipt.contains('\u{2895}'));
    }

    fn recursive_fetch_tree_state(final_screen: bool) -> UiState {
        let mut s = UiState::new("pacbolt update");
        s.total_pkgs = 3;
        s.done_pkgs = 3;
        s.cached_pkgs = 1;
        s.bytes_done = 142 * 1024 * 1024;
        s.bytes_total = 142 * 1024 * 1024;
        s.speed_mbs = 42.1;
        s.peak_speed_mbs = 42.1;
        s.fetch_active = !final_screen;
        s.speed_timeline = vec![
            (0, 10_000),
            (250, 30_000),
            (500, 42_000),
            (750, 25_000),
            (1000, 38_000),
        ];
        s.speed_history = vec![10_000, 30_000, 42_000, 25_000, 38_000];
        let mut fetch = test_node(
            "fetch",
            "[fetch]",
            "multi-mirror ×12",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        fetch.accent = Accent::Green;
        fetch.detail = "3 dl · 1 cached · 142.0 MiB".to_string();
        let mut pkg0 = test_node(
            "fetch:pkg:0",
            "[pkg]",
            "linux-6.12.1",
            NodeStatus::Done,
            Some(100),
            Some(900),
        );
        pkg0.parent_id = Some("fetch".to_string());
        pkg0.detail = "142.0 MiB @ geo.mirror · 42.1 MiB/s".to_string();
        pkg0.speed_timeline = vec![
            (100, 4096),
            (300, 20_480),
            (500, 12_288),
            (700, 30_720),
            (900, 8192),
        ];
        let mut try1 = test_node(
            "fetch:try:0:1",
            "[try 1]",
            "geo.mirror",
            NodeStatus::Done,
            Some(120),
            Some(800),
        );
        try1.parent_id = Some("fetch:pkg:0".to_string());
        try1.detail = "200 OK · 42.1 MiB/s".to_string();
        let mut sig0 = test_node(
            "fetch:sig:0",
            "[sig]",
            ".sig",
            NodeStatus::Done,
            Some(820),
            Some(900),
        );
        sig0.parent_id = Some("fetch:pkg:0".to_string());
        sig0.detail = "saved".to_string();
        let mut pkg1 = test_node(
            "fetch:pkg:1",
            "[pkg]",
            "mesa-24.3.4",
            NodeStatus::Done,
            Some(150),
            Some(950),
        );
        pkg1.parent_id = Some("fetch".to_string());
        pkg1.detail = "12.4 MiB @ mirror · 18.2 MiB/s".to_string();
        pkg1.speed_timeline = vec![(150, 2048), (500, 18_432), (950, 4096)];
        let mut try11 = test_node(
            "fetch:try:1:1",
            "[try 1]",
            "mirror.example",
            NodeStatus::Done,
            Some(160),
            Some(900),
        );
        try11.parent_id = Some("fetch:pkg:1".to_string());
        try11.detail = "200 OK · 18.2 MiB/s".to_string();
        let mut cache = test_node(
            "fetch:pkg:2",
            "[cache]",
            "zlib-1.3.1",
            NodeStatus::Done,
            Some(90),
            Some(90),
        );
        cache.parent_id = Some("fetch".to_string());
        cache.accent = Accent::Amber;
        cache.detail = "cached · 1.2 MiB".to_string();
        s.nodes = vec![fetch, pkg0, try1, sig0, pkg1, try11, cache];
        if final_screen {
            s.finished_ms = Some(1200);
            s.finish_outcome = Some(FinishOutcome {
                success: true,
                official_downloaded: 2,
                official_cached: 1,
                bytes_downloaded: 142 * 1024 * 1024,
                mirror_failovers: 0,
                ..Default::default()
            });
        }
        s
    }

    #[test]
    fn recursive_fetch_tree_arbitrary_depth_across_widths() {
        let mut s = UiState::new("pacbolt update");
        let fetch = test_node(
            "fetch",
            "[fetch]",
            "multi-mirror",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        let mut pkg0 = test_node(
            "fetch:pkg:0",
            "[pkg]",
            "linux-6.12.1",
            NodeStatus::Done,
            Some(100),
            Some(900),
        );
        pkg0.parent_id = Some("fetch".to_string());
        let mut try_a = test_node(
            "fetch:try:0:1",
            "[try 1]",
            "geo.mirror",
            NodeStatus::Done,
            Some(120),
            Some(500),
        );
        try_a.parent_id = Some("fetch:pkg:0".to_string());
        let mut try_b = test_node(
            "fetch:try:0:2",
            "[try 2]",
            "mirror.two",
            NodeStatus::Done,
            Some(520),
            Some(800),
        );
        try_b.parent_id = Some("fetch:pkg:0".to_string());
        let mut deep = test_node(
            "fetch:deep",
            "[deep]",
            "nested span",
            NodeStatus::Done,
            Some(300),
            Some(450),
        );
        deep.parent_id = Some("fetch:try:0:1".to_string());
        let mut pkg1 = test_node(
            "fetch:pkg:1",
            "[pkg]",
            "mesa-24.3.4",
            NodeStatus::Done,
            Some(200),
            Some(850),
        );
        pkg1.parent_id = Some("fetch".to_string());
        s.nodes = vec![fetch, pkg0, try_a, deep, try_b, pkg1];
        assert_eq!(s.node_depth("fetch"), 0);
        assert_eq!(s.node_depth("fetch:pkg:0"), 1);
        assert_eq!(s.node_depth("fetch:try:0:1"), 2);
        assert_eq!(s.node_depth("fetch:deep"), 3);
        assert!(s.has_children_in_state("fetch:pkg:0"));
        assert!(!s.has_children_in_state("fetch:deep"));
        for &(w, h) in &[(60u16, 28u16), (80, 26), (100, 30), (145, 36)] {
            let buf = render_buf(&s, w, h);
            let text = buf_text(&buf);
            assert!(text.contains("fetch"), "w={} missing fetch:\n{}", w, text);
            assert!(text.contains("[pkg]"), "w={} missing pkg:\n{}", w, text);
            assert!(
                text.contains("▾"),
                "w={} missing expand marker:\n{}",
                w,
                text
            );
        }
        let wide = buf_text(&render_buf(&s, 145, 36));
        assert!(
            wide.contains("│  │  └─"),
            "arbitrary depth indentation missing:\n{}",
            wide
        );
    }

    #[test]
    fn recursive_tree_left_right_space_expand_collapse_running_and_completed() {
        for final_screen in [false, true] {
            let mut s = recursive_fetch_tree_state(final_screen);
            s.collapsed.insert("fetch".to_string());
            s.clamp_selected();
            assert_eq!(s.visible_indices().len(), 1);
            assert!(s.is_hidden_by_ancestor_collapse("fetch:pkg:0"));
            assert_eq!(s.descendant_ids("fetch").len(), 6);
            s.selected = 0;
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Right, KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert!(!s.collapsed.contains("fetch"));
            assert!(s.visible_indices().len() > 1);
            let vis = s.visible_indices();
            let pkg_pos = vis
                .iter()
                .position(|&i| s.nodes[i].id == "fetch:pkg:0")
                .unwrap();
            s.selected = pkg_pos;
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Left, KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert!(s.collapsed.contains("fetch:pkg:0"));
            let vis = s.visible_indices();
            s.selected = vis
                .iter()
                .position(|&i| s.nodes[i].id == "fetch:pkg:0")
                .unwrap();
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Right, KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert!(!s.collapsed.contains("fetch:pkg:0"));
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Char(' '), KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert!(s.collapsed.contains("fetch:pkg:0"));
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Char(' '), KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert!(!s.collapsed.contains("fetch:pkg:0"));
            let vis = s.visible_indices();
            let try_pos = vis
                .iter()
                .position(|&i| s.nodes[i].id == "fetch:try:0:1")
                .unwrap();
            let pkg_pos = vis
                .iter()
                .position(|&i| s.nodes[i].id == "fetch:pkg:0")
                .unwrap();
            s.selected = try_pos;
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Left, KeyModifiers::NONE),
                KeyAction::Redraw
            );
            assert_eq!(s.selected, pkg_pos);
            let vis = s.visible_indices();
            s.selected = vis
                .iter()
                .position(|&i| s.nodes[i].id == "fetch:sig:0")
                .unwrap();
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Right, KeyModifiers::NONE),
                KeyAction::None
            );
            assert_eq!(
                handle_key_event(&mut s, KeyCode::Char(' '), KeyModifiers::NONE),
                KeyAction::None
            );
        }
    }

    #[test]
    fn recursive_zoom_covers_all_descendants() {
        let mut s = UiState::new("test");
        let fetch = test_node(
            "fetch",
            "[fetch]",
            "f",
            NodeStatus::Done,
            Some(800),
            Some(1000),
        );
        let mut pkg = test_node(
            "fetch:pkg:0",
            "[pkg]",
            "p",
            NodeStatus::Done,
            Some(700),
            Some(900),
        );
        pkg.parent_id = Some("fetch".to_string());
        let mut attempt = test_node(
            "fetch:try:0:1",
            "[try 1]",
            "m",
            NodeStatus::Done,
            Some(600),
            Some(950),
        );
        attempt.parent_id = Some("fetch:pkg:0".to_string());
        let mut deep = test_node(
            "fetch:deep",
            "[deep]",
            "d",
            NodeStatus::Done,
            Some(400),
            Some(1200),
        );
        deep.parent_id = Some("fetch:try:0:1".to_string());
        s.nodes = vec![fetch, pkg, attempt, deep];
        s.selected = 0;
        s.zoom_selected = true;
        let (vs, ve, zoomed) = compute_waterfall_viewport(&s, 5000, 5000);
        assert!(zoomed);
        assert!(vs <= 400 && ve >= 1200, "viewport=({}, {})", vs, ve);
        for &(w, h) in &[(60u16, 28u16), (80, 26), (100, 30), (145, 36)] {
            let buf = render_buf(&s, w, h);
            let text = buf_text(&buf);
            assert!(text.contains("WATERFALL"), "w={}:\n{}", w, text);
            if w >= 80 {
                assert!(text.contains("WATERFALL · ZOOM"), "w={}:\n{}", w, text);
            }
        }
    }

    #[test]
    fn collapsed_fetch_pipeline_counts_deepest_leaf_concurrency() {
        let mut s = UiState::new("test");
        let fetch = test_node(
            "fetch",
            "[fetch]",
            "f",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        let mut p0 = test_node(
            "fetch:pkg:0",
            "[pkg]",
            "p0",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        p0.parent_id = Some("fetch".to_string());
        let mut t01 = test_node(
            "fetch:try:0:1",
            "[try 1]",
            "m1",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        t01.parent_id = Some("fetch:pkg:0".to_string());
        let mut t02 = test_node(
            "fetch:try:0:2",
            "[try 2]",
            "m2",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        t02.parent_id = Some("fetch:pkg:0".to_string());
        let mut p1 = test_node(
            "fetch:pkg:1",
            "[pkg]",
            "p1",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        p1.parent_id = Some("fetch".to_string());
        let mut t11 = test_node(
            "fetch:try:1:1",
            "[try 1]",
            "m3",
            NodeStatus::Done,
            Some(0),
            Some(1000),
        );
        t11.parent_id = Some("fetch:pkg:1".to_string());
        s.nodes = vec![fetch, p0, t01, t02, p1, t11];
        s.collapsed.insert("fetch".to_string());
        let (_, peak) = build_concurrency_strip(&s, 1000, 0, 1000, 10);
        assert_eq!(peak, 3);
        let buf = render_buf(&s, 100, 30);
        let text = buf_text(&buf);
        assert!(text.contains("Pipeline · max 3× parallel"), "{}", text);
        assert!(text.contains("▸"), "{}", text);
        assert!(text.contains("(2)"), "{}", text);
    }

    #[test]
    fn per_package_waveform_and_failover_bracket() {
        let s = recursive_fetch_tree_state(false);
        let pkg0 = s.nodes.iter().find(|n| n.id == "fetch:pkg:0").unwrap();
        let bracket_cells = build_braille_canvas_row(&s, pkg0, 1000, 0, 1000, 20, true, false);
        assert!(bracket_cells.iter().any(|c| c.ch == '\u{284F}'));
        assert!(bracket_cells.iter().any(|c| c.ch == '\u{2809}'));
        assert!(bracket_cells.iter().any(|c| c.ch == '\u{28B9}'));
        let wave_cells = build_braille_canvas_row(&s, pkg0, 1000, 0, 1000, 20, false, false);
        let chars: Vec<char> = wave_cells.iter().map(|c| c.ch).collect();
        assert!(
            chars.windows(2).any(|w| w[0] != w[1]),
            "per-package waveform should vary: {:?}",
            chars
        );
        let buf = render_buf(&s, 100, 30);
        let text = buf_text(&buf);
        assert!(text.contains('\u{284F}'), "{}", text);
        assert!(text.contains('\u{28B9}'), "{}", text);
    }

    #[test]
    fn running_and_completed_footer_fold_hint_keeps_cancel_and_zoom_at_80() {
        let s = recursive_fetch_tree_state(false);
        let buf = render_buf(&s, 80, 30);
        let footer = sanitize_display_text(&buf_row(&buf, buf.area.height - 1));
        assert!(disp_width(&footer) <= 80);
        assert!(footer.contains("[←→␣] fold"), "footer {:?}", footer);
        assert!(footer.contains("[q/Ctrl-C] cancel"), "footer {:?}", footer);
        assert!(footer.contains("[z] zoom"), "footer {:?}", footer);
        assert!(!footer.contains("[Tab]"), "footer {:?}", footer);
        assert!(
            !footer.contains("[Ta"),
            "mid-token truncation: {:?}",
            footer
        );

        let mut zs = recursive_fetch_tree_state(false);
        zs.zoom_selected = true;
        let zbuf = render_buf(&zs, 80, 30);
        let zfooter = sanitize_display_text(&buf_row(&zbuf, zbuf.area.height - 1));
        assert!(disp_width(&zfooter) <= 80);
        assert!(zfooter.contains("[←→␣] fold"), "footer {:?}", zfooter);
        assert!(
            zfooter.contains("[q/Ctrl-C] cancel"),
            "footer {:?}",
            zfooter
        );
        assert!(zfooter.contains("[z] unzoom"), "footer {:?}", zfooter);
        assert!(!zfooter.contains("[Tab]"), "footer {:?}", zfooter);
        assert!(
            !zfooter.contains("[Ta"),
            "mid-token truncation: {:?}",
            zfooter
        );

        let mut cs = recursive_fetch_tree_state(true);
        cs.zoom_selected = true;
        let cbuf = render_buf(&cs, 80, 30);
        let cfooter = sanitize_display_text(&buf_row(&cbuf, cbuf.area.height - 1));
        assert!(disp_width(&cfooter) <= 80);
        assert!(
            cfooter.contains("[Enter/q/Esc] exit"),
            "footer {:?}",
            cfooter
        );
        assert!(cfooter.contains("[←→␣] fold"), "footer {:?}", cfooter);
        assert!(cfooter.contains("[z] unzoom"), "footer {:?}", cfooter);
        assert!(!cfooter.contains("[Tab]"), "footer {:?}", cfooter);
        assert!(
            !cfooter.contains("[Ta"),
            "mid-token truncation: {:?}",
            cfooter
        );

        let wide = recursive_fetch_tree_state(false);
        let wbuf = render_buf(&wide, 100, 30);
        let wfooter = sanitize_display_text(&buf_row(&wbuf, wbuf.area.height - 1));
        assert!(wfooter.contains("[Tab] whisper"), "footer {:?}", wfooter);
    }

    #[test]
    fn receipt_keeps_concise_without_fetch_children() {
        let s = recursive_fetch_tree_state(true);
        let receipt = render_receipt(&s, 108);
        assert!(receipt.contains("[fetch]"), "{}", receipt);
        assert!(!receipt.contains("[pkg]"), "{}", receipt);
        assert!(!receipt.contains("[try 1]"), "{}", receipt);
        assert!(!receipt.contains("[sig]"), "{}", receipt);
        assert!(!receipt.contains("[cache]"), "{}", receipt);
    }

    #[test]
    fn snapshot_spans_excludes_fetch_children_but_keeps_phase_spans() {
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "pacbolt update");
        ui.add_node(
            "fetch",
            "[fetch]",
            "multi-mirror",
            Accent::Green,
            NodeStatus::Done,
        );
        ui.add_node("sync", "[sync]", "repos", Accent::Cyan, NodeStatus::Done);
        ui.add_child_node(
            Some("fetch"),
            "fetch:pkg:0",
            "[pkg]",
            "linux-6.12.1",
            Accent::Cyan,
            NodeStatus::Done,
        );
        ui.add_child_node(
            Some("fetch:pkg:0"),
            "fetch:try:0:1",
            "[try 1]",
            "geo.mirror",
            Accent::Cyan,
            NodeStatus::Done,
        );
        ui.add_child_node(
            Some("fetch:pkg:0"),
            "fetch:sig:0",
            "[sig]",
            ".sig",
            Accent::Cyan,
            NodeStatus::Done,
        );
        let spans = ui.snapshot_spans();
        let ids: Vec<&str> = spans.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"fetch"), "ids={:?}", ids);
        assert!(ids.contains(&"sync"), "ids={:?}", ids);
        assert!(
            !ids.iter().any(|id| id.starts_with("fetch:")),
            "ids={:?}",
            ids
        );
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn collapse_anchors_selection_to_nearest_visible_ancestor() {
        let mut s = recursive_fetch_tree_state(false);
        let vis = s.visible_indices();
        let try_pos = vis
            .iter()
            .position(|&i| s.nodes[i].id == "fetch:try:0:1")
            .unwrap();
        s.selected = try_pos;
        s.set_collapsed_preserving_selection("fetch:pkg:0", true);
        let vis = s.visible_indices();
        let sel_idx = vis[s.selected];
        assert_eq!(s.nodes[sel_idx].id, "fetch:pkg:0");

        let try11_pos = vis
            .iter()
            .position(|&i| s.nodes[i].id == "fetch:try:1:1")
            .unwrap();
        s.selected = try11_pos;
        s.set_collapsed_preserving_selection("fetch", true);
        let vis = s.visible_indices();
        let sel_idx = vis[s.selected];
        assert_eq!(s.nodes[sel_idx].id, "fetch");
    }

    #[test]
    fn update_ui_child_nodes_speed_timeline_cap_and_collapse() {
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "pacbolt update");
        assert!(ui.add_child_node(
            Some("fetch"),
            "fetch:pkg:0",
            "[pkg]",
            "linux-6.12.1",
            Accent::Cyan,
            NodeStatus::Running
        ));
        assert!(!ui.add_child_node(
            Some("fetch"),
            "fetch:pkg:0",
            "[pkg]",
            "linux-6.12.1",
            Accent::Cyan,
            NodeStatus::Done
        ));
        for i in 0..200u64 {
            ui.record_node_speed("fetch:pkg:0", (i + 1) * 4096);
        }
        ui.set_node_collapsed("fetch", true);
        let s = ui.state.lock().unwrap();
        let pkg = s.nodes.iter().find(|n| n.id == "fetch:pkg:0").unwrap();
        assert_eq!(pkg.speed_timeline.len(), NODE_SPEED_TIMELINE_CAP);
        assert!(pkg.speed_timeline.iter().all(|&(_, v)| v >= 1));
        assert!(s.collapsed.contains("fetch"));
        assert!(s.is_hidden_by_ancestor_collapse("fetch:pkg:0"));
    }
}

#[cfg(test)]
mod ui_proto_tests {
    use super::*;
    use crate::testutil::temp_dir;
    use crate::ui_proto::load_trace;

    #[test]
    fn plain_and_ui_mode_conflict_helper() {
        let err = resolve_update_ui_mode(true, Some("ndjson"), None).unwrap_err();
        assert!(err.contains("--plain"), "{}", err);
        assert!(err.contains("--ui"), "{}", err);
        assert!(resolve_update_ui_mode(true, Some("builtin"), None).is_ok());
        assert!(resolve_update_ui_mode(true, Some("default"), None).is_ok());
        assert!(resolve_update_ui_mode(false, Some("ndjson"), None).is_ok());
        assert!(resolve_update_ui_mode(true, None, Some("builtin")).is_ok());
        assert_eq!(
            resolve_update_ui_mode(true, None, Some("ndjson")).unwrap(),
            UiMode::Builtin
        );
        assert_eq!(
            resolve_update_ui_mode(true, Some("builtin"), Some("ndjson")).unwrap(),
            UiMode::Builtin
        );
        assert!(resolve_update_ui_mode(false, None, Some("ndjson")).is_ok());
        assert!(resolve_update_ui_mode(false, Some("no-such-skin-xyz"), None).is_err());
    }

    #[test]
    fn ndjson_mode_records_lifecycle_without_terminal_init() {
        let dir = temp_dir("tui-ndjson");
        let trace = dir.join("trace.jsonl");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_config(
            &cancel,
            true,
            "ndjson test",
            UiConfig {
                renderer: RendererMode::Braille,
                ui_mode: UiMode::Ndjson,
                record_path: Some(trace.clone()),
            },
        )
        .unwrap();
        assert!(ui.is_protocol());
        assert!(ui.is_ndjson());
        assert!(ui.is_interactive());
        assert!(ui.terminal.lock().unwrap().is_none());
        ui.add_node(
            "sync",
            "[sync]",
            "isolated DB",
            Accent::Cyan,
            NodeStatus::Running,
        );
        ui.start_node("sync", "syncing repos");
        ui.add_child_span_after(
            "sync",
            "alpm:linux",
            "[alpm]",
            "linux",
            Accent::Orange,
            NodeStatus::Done,
            10,
            20,
            "upgrade",
        );
        ui.update_detail("sync", "almost done");
        ui.set_node_accent("sync", Accent::Green);
        ui.record_node_speed("sync", 123456);
        ui.add_child_node(
            Some("sync"),
            "hook:mk",
            "[hook]",
            "mkinitcpio",
            Accent::Orange,
            NodeStatus::Done,
        );
        ui.set_node_collapsed("hook:mk", true);
        ui.set_download_telemetry(
            7,
            14,
            2,
            1000,
            2000,
            12.5,
            1,
            4,
            1,
            vec![LiveMirror {
                host: "geo.mirror.pkgbuild.com".to_string(),
                custom_repo: None,
                downloads: 4,
                failures: 1,
                ewma_mbs: 10.5,
                cooldown: false,
            }],
        );
        ui.push_log("sync", "hello log");
        ui.info("sync", "info log");
        ui.finish_fetch_telemetry();
        ui.set_aur_outdated(2);
        ui.set_active_workers(3);
        ui.set_aur_progress(1, 2, 1, 0, 0, 2);
        ui.set_ledger_note("ledger note");
        ui.suspend("suspend banner");
        ui.resume();
        ui.finish_node("sync", NodeStatus::Done, "all synced");
        ui.finish_with_outcome(FinishOutcome {
            success: true,
            up_to_date: false,
            error: String::new(),
            official_downloaded: 1,
            official_cached: 0,
            official_failed: 0,
            bytes_downloaded: 1000,
            mirror_failovers: 1,
            pacman_pkg_ops: 2,
            pacman_txn_ms: 100,
            aur_foreign: 1,
            aur_outdated: 1,
            aur_built: 1,
            aur_cached: 0,
            aur_failed: 0,
            no_install: false,
        });
        drop(ui);

        let events = load_trace(&trace).unwrap();
        assert_eq!(
            events.first(),
            Some(&UiEvent::Hello {
                proto: PROTOCOL_VERSION,
                app: "pacbolt".to_string(),
                version: crate::VERSION.to_string(),
                title: "ndjson test".to_string(),
                ts_ms: 0,
            })
        );
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeAdd { id, parent_id, after_id, .. }
                if id == "alpm:linux" && parent_id.as_deref() == Some("sync") && after_id.as_deref() == Some("sync")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeStart { id, .. } if id == "sync"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeUpdate { id, accent: Some(a), .. } if id == "sync" && a == "green"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeUpdate { id, speed_bps: Some(b), .. } if id == "sync" && *b == 123456
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeCollapse { id, collapsed: true, .. } if id == "hook:mk"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeFinish { id, status, .. } if id == "sync" && status == "done"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Telemetry { mirrors, fetch_active: Some(true), .. }
                if mirrors.iter().any(|m| m.host == "geo.mirror.pkgbuild.com")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Telemetry {
                fetch_active: Some(false),
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Log { id, line, .. } if id == "sync" && line == "hello log"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Log { id, line, .. } if id == "sync" && line == "info log"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Suspend { banner, .. } if banner == "suspend banner"
        )));
        assert!(events.iter().any(|e| matches!(e, UiEvent::Resume { .. })));
        match events.last() {
            Some(UiEvent::Finish {
                kind,
                exit_code,
                peak_speed_mbs,
                ..
            }) => {
                assert_eq!(kind, "complete");
                assert_eq!(*exit_code, 0);
                assert!(*peak_speed_mbs > 0.0);
            }
            other => panic!("expected Finish last, got {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_plain_mode_records_trace_alongside_output() {
        let dir = temp_dir("tui-builtin-record");
        let trace = dir.join("builtin.jsonl");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_config(
            &cancel,
            false,
            "plain record",
            UiConfig {
                renderer: RendererMode::Auto,
                ui_mode: UiMode::Builtin,
                record_path: Some(trace.clone()),
            },
        )
        .unwrap();
        assert!(!ui.is_protocol());
        assert!(!ui.is_interactive());
        assert!(ui.terminal.lock().unwrap().is_none());
        ui.add_node("a", "[a]", "node a", Accent::Cyan, NodeStatus::Running);
        ui.info("a", "plain log line");
        ui.finish_with_outcome(FinishOutcome {
            success: true,
            up_to_date: true,
            ..Default::default()
        });
        drop(ui);

        let events = load_trace(&trace).unwrap();
        assert!(
            matches!(events.first(), Some(UiEvent::Hello { title, .. }) if title == "plain record")
        );
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::NodeAdd { id, tag, label, .. }
                if id == "a" && tag == "[a]" && label == "node a"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Log { id, line, .. } if id == "a" && line == "plain log line"
        )));
        match events.last() {
            Some(UiEvent::Finish {
                kind,
                exit_code,
                headline,
                ..
            }) => {
                assert_eq!(kind, "up_to_date");
                assert_eq!(*exit_code, 0);
                assert_eq!(headline, "System is up to date");
            }
            other => panic!("expected Finish last, got {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_semantics_mirror_clearing_and_sanitization() {
        let dir = temp_dir("tui-telemetry-semantics");
        let trace = dir.join("trace.jsonl");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_config(
            &cancel,
            false,
            "Bad\u{1b}]0;pwn\u{7}Title",
            UiConfig {
                renderer: RendererMode::Auto,
                ui_mode: UiMode::Builtin,
                record_path: Some(trace.clone()),
            },
        )
        .unwrap();
        ui.add_node("sync", "[sync]", "sync", Accent::Cyan, NodeStatus::Running);
        ui.set_aur_outdated(3);
        ui.set_download_telemetry(
            7,
            14,
            2,
            1000,
            2000,
            12.5,
            0,
            4,
            1,
            vec![LiveMirror {
                host: "evil\u{1b}]0;host\u{7}mirror.example".to_string(),
                custom_repo: None,
                downloads: 4,
                failures: 0,
                ewma_mbs: 10.0,
                cooldown: false,
            }],
        );
        ui.set_aur_progress(1, 4, 2, 1, 0, 3);
        ui.finish_fetch_telemetry();
        ui.suspend("Bad\u{1b}]0;banner\u{7}Banner");
        ui.finish_with_outcome(FinishOutcome {
            success: true,
            ..Default::default()
        });
        drop(ui);

        let events = load_trace(&trace).unwrap();
        match events.first() {
            Some(UiEvent::Hello { title, .. }) => {
                assert!(!title.contains('\u{1b}'), "title escaped: {:?}", title);
                assert!(!title.contains("pwn"), "title leaked OSC: {:?}", title);
                assert!(title.contains("Title"), "title={:?}", title);
            }
            other => panic!("expected hello, got {:?}", other),
        }
        let fetch_active_tel = events
            .iter()
            .find_map(|e| match e {
                UiEvent::Telemetry {
                    fetch_active: Some(true),
                    mirrors,
                    active_conns,
                    ..
                } if !mirrors.is_empty() => Some((mirrors.clone(), *active_conns)),
                _ => None,
            })
            .expect("active telemetry");
        assert_eq!(fetch_active_tel.1, 4);
        assert!(!fetch_active_tel.0[0].host.contains('\u{1b}'));
        assert!(!fetch_active_tel.0[0].host.contains("host"));
        assert!(fetch_active_tel.0[0].host.contains("mirror.example"));

        let aur_tel = events
            .iter()
            .find_map(|e| match e {
                UiEvent::Telemetry {
                    aur_done: Some(2),
                    aur_total,
                    aur_layer_cur,
                    aur_layer_total,
                    ..
                } => Some((*aur_total, *aur_layer_cur, *aur_layer_total)),
                _ => None,
            })
            .expect("aur telemetry");
        assert_eq!(aur_tel.0, Some(3));
        assert_eq!(aur_tel.1, Some(1));
        assert_eq!(aur_tel.2, Some(4));

        let cleared_tel = events
            .iter()
            .find_map(|e| match e {
                UiEvent::Telemetry {
                    fetch_active: Some(false),
                    active_conns,
                    mirrors,
                    aur_total,
                    ..
                } => Some((*active_conns, mirrors.clone(), *aur_total)),
                _ => None,
            })
            .expect("finish_fetch telemetry");
        assert_eq!(cleared_tel.0, 0);
        assert!(cleared_tel.1.is_empty());
        assert_eq!(cleared_tel.2, Some(3));

        let suspend_ev = events
            .iter()
            .find_map(|e| match e {
                UiEvent::Suspend { banner, .. } => Some(banner.clone()),
                _ => None,
            })
            .expect("suspend recorded");
        assert!(
            !suspend_ev.contains('\u{1b}'),
            "banner escaped: {:?}",
            suspend_ev
        );
        assert!(
            !suspend_ev.contains("banner"),
            "banner leaked OSC: {:?}",
            suspend_ev
        );
        assert!(suspend_ev.contains("Banner"), "banner={:?}", suspend_ev);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_finish_lines_have_no_duplicate_error_line() {
        let dir = temp_dir("tui-failed-lines");
        let trace = dir.join("trace.jsonl");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_config(
            &cancel,
            false,
            "failed test",
            UiConfig {
                renderer: RendererMode::Auto,
                ui_mode: UiMode::Builtin,
                record_path: Some(trace.clone()),
            },
        )
        .unwrap();
        ui.finish_with_outcome(FinishOutcome {
            success: false,
            error: "boom failed".to_string(),
            ..Default::default()
        });
        drop(ui);

        let events = load_trace(&trace).unwrap();
        match events.last() {
            Some(UiEvent::Finish { kind, lines, .. }) => {
                assert_eq!(kind, "failed");
                let error_lines: Vec<&String> = lines
                    .iter()
                    .filter(|l| l.trim_start().starts_with("error:"))
                    .collect();
                assert_eq!(
                    error_lines.len(),
                    1,
                    "expected single error line, lines={:?}",
                    lines
                );
                assert!(error_lines[0].contains("boom failed"), "{:?}", error_lines);
            }
            other => panic!("expected finish, got {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
