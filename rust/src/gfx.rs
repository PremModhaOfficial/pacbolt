//! Zero-crate terminal graphics engine for pacbolt's TUI.
//!
//! Implements a pure-Rust RGBA canvas, stored-block zlib + base64 + Kitty
//! graphics protocol encoder, DEC 2026 synchronized output, and a non-blocking
//! in-band terminal capability/palette prober.

use std::borrow::Borrow;
use std::fs::OpenOptions;
use std::io::{self, IsTerminal, Write};
use std::os::unix::io::AsRawFd;
use std::process::Command;
use std::time::{Duration, Instant};

use ratatui::style::Color;

// ---------------------------------------------------------------------------
// Renderer mode & terminal capabilities
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererMode {
    Auto,
    Kitty,
    Braille,
}

impl RendererMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "kitty" => Some(Self::Kitty),
            "braille" => Some(Self::Braille),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Kitty => "kitty",
            Self::Braille => "braille",
        }
    }
}

/// Resolve renderer mode with CLI flag precedence over env var, default Auto.
pub fn parse_renderer_mode(cli: Option<&str>, env: Option<&str>) -> RendererMode {
    cli.and_then(RendererMode::parse)
        .or_else(|| env.and_then(RendererMode::parse))
        .unwrap_or(RendererMode::Auto)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalPalette {
    pub fg: Rgb,
    pub bg: Rgb,
    pub ansi: [Option<Rgb>; 16],
    pub is_light: bool,
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self {
            fg: Rgb::new(230, 230, 230),
            bg: Rgb::new(16, 18, 22),
            ansi: [None; 16],
            is_light: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellSize {
    pub width_px: u16,
    pub height_px: u16,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width_px: 8,
            height_px: 16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCaps {
    pub kitty_placeholders: bool,
    pub in_tmux: bool,
    pub cell_size: CellSize,
    pub palette: TerminalPalette,
    pub sync_output: bool,
}

impl Default for TerminalCaps {
    fn default() -> Self {
        Self {
            kitty_placeholders: false,
            in_tmux: false,
            cell_size: CellSize::default(),
            palette: TerminalPalette::default(),
            sync_output: true,
        }
    }
}

pub const SYNC_START: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";

/// Wrap an already-serialized frame payload in DEC 2026 synchronized-output
/// begin/end markers.
#[cfg(test)]
pub fn wrap_sync_output(body: &str) -> String {
    format!("{}{}{}", SYNC_START, body, SYNC_END)
}

fn term_is_dumb() -> bool {
    match std::env::var("TERM") {
        Ok(t) => t.is_empty() || t.eq_ignore_ascii_case("dumb"),
        Err(_) => false,
    }
}

fn tmux_env_present() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

pub fn relative_luminance(c: Rgb) -> f64 {
    fn linear(v: u8) -> f64 {
        let s = f64::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

pub fn is_light_background(bg: Rgb) -> bool {
    relative_luminance(bg) > 0.5
}

// ---------------------------------------------------------------------------
// Pure parsers for probe / tmux / OSC responses
// ---------------------------------------------------------------------------

/// Parse a tmux `-V` style string (`tmux 3.4`, `tmux next-3.5`, `3.3a`).
pub fn parse_tmux_version(output: &str) -> Option<(u32, u32)> {
    let bytes = output.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'.' {
                return None;
            }
            let major = std::str::from_utf8(&bytes[start..i]).ok()?.parse().ok()?;
            i += 1;
            let minor_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == minor_start {
                return None;
            }
            let minor = std::str::from_utf8(&bytes[minor_start..i])
                .ok()?
                .parse()
                .ok()?;
            return Some((major, minor));
        }
        i += 1;
    }
    None
}

pub fn tmux_version_at_least(output: &str, major: u32, minor: u32) -> bool {
    parse_tmux_version(output).is_some_and(|(maj, min)| (maj, min) >= (major, minor))
}

pub fn parse_allow_passthrough(output: &str) -> bool {
    let first = output.lines().next().unwrap_or("").trim();
    first.eq_ignore_ascii_case("on") || first.eq_ignore_ascii_case("all")
}

pub fn client_is_kitty_like(term_program: Option<&str>, term: Option<&str>) -> bool {
    let check = |s: Option<&str>| {
        s.map(|v| {
            let l = v.to_ascii_lowercase();
            l.contains("kitty") || l.contains("ghostty") || l.contains("rex")
        })
        .unwrap_or(false)
    };
    check(term_program) || check(term)
}

/// Wrap a Kitty escape sequence in tmux DCS passthrough, doubling every ESC.
pub fn tmux_passthrough(seq: &str) -> String {
    let mut out = String::with_capacity(seq.len() + 16);
    out.push_str("\x1bPtmux;");
    for ch in seq.chars() {
        if ch == '\x1b' {
            out.push('\x1b');
            out.push('\x1b');
        } else {
            out.push(ch);
        }
    }
    out.push_str("\x1b\\");
    out
}

pub fn wrap_tmux_if(seq: &str, in_tmux: bool) -> String {
    if in_tmux {
        tmux_passthrough(seq)
    } else {
        seq.to_string()
    }
}

fn parse_hex_component(hex: &str) -> Option<u8> {
    let h = hex.trim();
    if h.is_empty()
        || h.len() > 4
        || h.starts_with('+')
        || h.starts_with('-')
        || !h.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let val = u32::from_str_radix(h, 16).ok()?;
    let max = (1u32 << (4 * h.len())) - 1;
    Some(((val * 255 + max / 2) / max) as u8)
}

/// Parse `rgb:RRRR/GGGG/BBBB`, `rgb:RR/GG/BB`, or `#RRGGBB` into 8-bit RGB.
pub fn parse_rgb_spec(spec: &str) -> Option<Rgb> {
    let s = spec.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Rgb::new(r, g, b));
        }
        return None;
    }
    let rest = if s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("rgb:")) {
        &s[4..]
    } else {
        s
    };
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    Some(Rgb::new(
        parse_hex_component(parts[0])?,
        parse_hex_component(parts[1])?,
        parse_hex_component(parts[2])?,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OscColorTarget {
    Foreground,
    Background,
    Palette(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OscColorReply {
    pub target: OscColorTarget,
    pub color: Rgb,
}

fn extract_osc_bodies(input: &str) -> Vec<String> {
    let bytes = input.as_bytes();
    let mut bodies = Vec::new();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b']' {
            let start = i + 2;
            let mut j = start;
            let mut done = false;
            while j < bytes.len() {
                match bytes[j] {
                    0x07 => {
                        bodies.push(String::from_utf8_lossy(&bytes[start..j]).into_owned());
                        i = j + 1;
                        done = true;
                        break;
                    }
                    0x1b => {
                        if j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            bodies.push(String::from_utf8_lossy(&bytes[start..j]).into_owned());
                            i = j + 2;
                        } else {
                            // Stray ESC: abort this malformed OSC and resume there.
                            i = j;
                        }
                        done = true;
                        break;
                    }
                    _ => j += 1,
                }
            }
            if !done {
                break;
            }
        } else {
            i += 1;
        }
    }
    bodies
}

fn parse_osc_body(body: &str) -> Vec<OscColorReply> {
    let mut parts = body.split(';');
    let Some(code) = parts.next() else {
        return Vec::new();
    };
    match code.trim() {
        "10" => parts
            .next()
            .and_then(parse_rgb_spec)
            .map(|color| OscColorReply {
                target: OscColorTarget::Foreground,
                color,
            })
            .into_iter()
            .collect(),
        "11" => parts
            .next()
            .and_then(parse_rgb_spec)
            .map(|color| OscColorReply {
                target: OscColorTarget::Background,
                color,
            })
            .into_iter()
            .collect(),
        "4" => {
            let rest: Vec<&str> = parts.collect();
            let mut out = Vec::new();
            let mut i = 0usize;
            while i + 1 < rest.len() {
                if let Ok(idx) = rest[i].trim().parse::<u8>() {
                    if let Some(color) = parse_rgb_spec(rest[i + 1]) {
                        out.push(OscColorReply {
                            target: OscColorTarget::Palette(idx),
                            color,
                        });
                    }
                }
                i += 2;
            }
            out
        }
        _ => Vec::new(),
    }
}

pub fn parse_osc_color_replies(buf: &[u8]) -> Vec<OscColorReply> {
    let text = String::from_utf8_lossy(buf);
    extract_osc_bodies(&text)
        .iter()
        .flat_map(|b| parse_osc_body(b))
        .collect()
}

#[cfg(test)]
pub fn parse_osc10_response(buf: &str) -> Option<Rgb> {
    parse_osc_color_replies(buf.as_bytes())
        .into_iter()
        .find_map(|r| (r.target == OscColorTarget::Foreground).then_some(r.color))
}

#[cfg(test)]
pub fn parse_osc11_response(buf: &str) -> Option<Rgb> {
    parse_osc_color_replies(buf.as_bytes())
        .into_iter()
        .find_map(|r| (r.target == OscColorTarget::Background).then_some(r.color))
}

#[cfg(test)]
pub fn parse_osc4_response(buf: &str) -> Vec<(u8, Rgb)> {
    parse_osc_color_replies(buf.as_bytes())
        .into_iter()
        .filter_map(|r| match r.target {
            OscColorTarget::Palette(i) => Some((i, r.color)),
            _ => None,
        })
        .collect()
}

fn iter_apc_bodies(buf: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 2 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'_' && buf[i + 2] == b'G' {
            let start = i + 3;
            let mut j = start;
            while j < buf.len() {
                if buf[j] == 0x1b && j + 1 < buf.len() && buf[j + 1] == b'\\' {
                    out.push(String::from_utf8_lossy(&buf[start..j]).into_owned());
                    i = j + 2;
                    break;
                }
                j += 1;
            }
            if j >= buf.len() {
                break;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn control_has_key(control: &str, key: &str) -> bool {
    control.split(',').any(|part| part.trim() == key)
}

/// True if the probe reply contains an exact `OK` for our base Kitty query id 31.
pub fn parse_kitty_ok_reply(buf: &[u8]) -> bool {
    iter_apc_bodies(buf).iter().any(|body| {
        body.split_once(';').is_some_and(|(control, payload)| {
            control_has_key(control, "i=31") && payload.trim() == "OK"
        })
    })
}

/// True if the feature query reply confirms Unicode placeholders (`e=T`, `U=1`).
pub fn parse_kitty_feature_placeholder_reply(buf: &[u8]) -> bool {
    iter_apc_bodies(buf).iter().any(|body| {
        body.split_once(';').is_some_and(|(control, payload)| {
            control_has_key(control, "i=32")
                && control_has_key(control, "e=T")
                && control_has_key(control, "U=1")
                && payload.trim() == "OK"
        })
    })
}

/// Accept confirmed feature support or an old/new Kitty/Ghostty-like environment
/// after the base query replies OK. Basic-only terminals (WezTerm/Konsole) stay off.
pub fn kitty_placeholder_confirmed(base_ok: bool, feature_ok: bool, env_kitty_like: bool) -> bool {
    feature_ok || (base_ok && env_kitty_like)
}

#[cfg(test)]
pub fn parse_kitty_reply_ok(buf: &[u8]) -> bool {
    parse_kitty_ok_reply(buf)
}

/// Detect a DA1 (`CSI ? ... c` or `CSI ... c`) response to our sentinel query.
pub fn contains_da1_reply(buf: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 2 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' {
            let mut j = i + 2;
            if j < buf.len() && buf[j] == b'?' {
                j += 1;
            }
            let params_start = j;
            while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';') {
                j += 1;
            }
            if j > params_start && j < buf.len() && buf[j] == b'c' {
                return true;
            }
            if j == params_start && j < buf.len() && buf[j] == b'c' {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

/// Build the single-round-trip in-band query sequence (Kitty query + OSC 10/11/4
/// + DA1 sentinel).
pub fn in_band_probe_sequence() -> Vec<u8> {
    let mut s = String::new();
    s.push_str("\x1b_Gi=31,s=1,v=1,a=q,U=1,t=d,f=24;AAAA\x1b\\");
    s.push_str("\x1b_Ga=q,i=32,e=T,U=1\x1b\\");
    s.push_str("\x1b]10;?\x1b\\");
    s.push_str("\x1b]11;?\x1b\\");
    for i in 0..16 {
        s.push_str(&format!("\x1b]4;{};?\x1b\\", i));
    }
    s.push_str("\x1b[c");
    s.into_bytes()
}

struct TermiosGuard {
    fd: libc::c_int,
    orig: libc::termios,
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        unsafe {
            // Discard late probe replies so they cannot leak into crossterm key reads.
            libc::tcflush(self.fd, libc::TCIFLUSH);
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

pub fn sanitize_cell_size(cell: CellSize) -> CellSize {
    let width_px = if cell.width_px == 0 { 8 } else { cell.width_px }.clamp(4, 64);
    let height_px = if cell.height_px == 0 {
        16
    } else {
        cell.height_px
    }
    .clamp(8, 128);
    CellSize {
        width_px,
        height_px,
    }
}

fn cell_size_from_fd(fd: libc::c_int) -> Option<CellSize> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc != 0 || ws.ws_col == 0 || ws.ws_row == 0 {
        return None;
    }
    if ws.ws_xpixel == 0 || ws.ws_ypixel == 0 {
        return None;
    }
    let w = ws.ws_xpixel / ws.ws_col;
    let h = ws.ws_ypixel / ws.ws_row;
    Some(sanitize_cell_size(CellSize {
        width_px: w,
        height_px: h,
    }))
}

fn query_cell_size(tty_fd: Option<libc::c_int>) -> CellSize {
    tty_fd
        .and_then(cell_size_from_fd)
        .or_else(|| cell_size_from_fd(1))
        .unwrap_or_default()
}

fn refresh_palette_luminance(palette: &mut TerminalPalette) {
    palette.is_light = is_light_background(palette.bg);
}

fn apply_palette_replies(buf: &[u8], palette: &mut TerminalPalette) {
    for r in parse_osc_color_replies(buf) {
        match r.target {
            OscColorTarget::Foreground => palette.fg = r.color,
            OscColorTarget::Background => palette.bg = r.color,
            OscColorTarget::Palette(idx) if (idx as usize) < palette.ansi.len() => {
                palette.ansi[idx as usize] = Some(r.color);
            }
            OscColorTarget::Palette(_) => {}
        }
    }
    refresh_palette_luminance(palette);
}

fn probe_tty_in_band() -> Option<(bool, Option<TerminalPalette>, Option<CellSize>)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let fd = file.as_raw_fd();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return None;
    }
    let guard = TermiosGuard { fd, orig };
    let cell_size = cell_size_from_fd(fd);
    let mut raw = orig;
    unsafe {
        libc::cfmakeraw(&mut raw);
    }
    raw.c_cc[libc::VMIN] = 0;
    raw.c_cc[libc::VTIME] = 0;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
        drop(guard);
        return None;
    }

    let query = in_band_probe_sequence();
    if file.write_all(&query).is_err() || file.flush().is_err() {
        drop(guard);
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(60);
    let mut buf: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        if ms <= 0 {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, ms) };
        if pr < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if pr == 0 {
            break;
        }
        let revents = pfd.revents;
        if revents & libc::POLLIN != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if n > 0 {
                buf.extend_from_slice(&chunk[..n as usize]);
                if contains_da1_reply(&buf) {
                    break;
                }
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
        }
        if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
    }
    drop(guard);

    let base_ok = parse_kitty_ok_reply(&buf);
    let feature_ok = parse_kitty_feature_placeholder_reply(&buf);
    let kitty = kitty_placeholder_confirmed(base_ok, feature_ok, env_kitty_placeholders_likely());
    let mut palette = TerminalPalette::default();
    let had_palette = !parse_osc_color_replies(&buf).is_empty();
    if had_palette {
        apply_palette_replies(&buf, &mut palette);
    }
    Some((kitty, had_palette.then_some(palette), cell_size))
}

fn tmux_supports_kitty() -> bool {
    let version_ok = Command::new("tmux")
        .arg("-V")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .is_some_and(|v| tmux_version_at_least(&v, 3, 3));
    if !version_ok {
        return false;
    }
    let allow = Command::new("tmux")
        .args(["show", "-gv", "allow-passthrough"])
        .output()
        .ok()
        .map(|o| parse_allow_passthrough(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or(false);
    if !allow {
        return false;
    }
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    let client_term = Command::new("tmux")
        .args(["display-message", "-p", "#{client_termname}"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    client_is_kitty_like(term_program.as_deref(), term.as_deref())
        || client_is_kitty_like(client_term.as_deref(), None)
}

fn env_kitty_markers(
    has_window_id: bool,
    has_resources_dir: bool,
    term_program: Option<&str>,
    term: Option<&str>,
) -> bool {
    let check_term = |s: Option<&str>| {
        s.map(|v| {
            let l = v.to_ascii_lowercase();
            l.contains("kitty") || l.contains("ghostty") || l.contains("rex")
        })
        .unwrap_or(false)
    };
    has_window_id || has_resources_dir || check_term(term_program) || check_term(term)
}

fn env_kitty_placeholders_likely() -> bool {
    let has = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    env_kitty_markers(
        has("KITTY_WINDOW_ID"),
        has("GHOSTTY_RESOURCES_DIR"),
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    )
}

/// Probe Kitty placeholder support, cell size, palette, tmux status and sync
/// output support. Never blocks in non-TTY/test contexts.
pub fn probe_terminal_caps(mode: RendererMode) -> TerminalCaps {
    probe_terminal_caps_with_tty(mode, io::stdout().is_terminal())
}

pub fn probe_terminal_caps_with_tty(mode: RendererMode, is_tty: bool) -> TerminalCaps {
    let mut caps = TerminalCaps {
        in_tmux: tmux_env_present(),
        sync_output: !term_is_dumb(),
        ..Default::default()
    };

    if mode == RendererMode::Braille || !is_tty {
        caps.cell_size = query_cell_size(None);
        caps.kitty_placeholders = mode == RendererMode::Kitty;
        return caps;
    }

    caps.cell_size = query_cell_size(None);
    let mut detected = false;
    let mut palette = TerminalPalette::default();
    let mut palette_detected = false;

    if caps.in_tmux {
        detected = tmux_supports_kitty();
    } else if mode != RendererMode::Braille {
        if let Some((kitty, pal, cell)) = probe_tty_in_band() {
            detected = kitty;
            if let Some(p) = pal {
                palette = p;
                palette_detected = true;
            }
            if let Some(cs) = cell {
                caps.cell_size = cs;
            }
        }
    }

    caps.kitty_placeholders = match mode {
        RendererMode::Braille => false,
        RendererMode::Kitty => true,
        RendererMode::Auto => detected,
    };
    if palette_detected {
        caps.palette = palette;
    }
    refresh_palette_luminance(&mut caps.palette);
    caps
}

// ---------------------------------------------------------------------------
// Pure-Rust RGBA canvas
// ---------------------------------------------------------------------------

fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let l =
        |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8 };
    Rgb::new(l(a.r, b.r), l(a.g, b.g), l(a.b, b.b))
}

fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

pub const MAX_CANVAS_PIXELS: usize = 4_194_304;
pub const MAX_CANVAS_GRID_DIM: usize = 297;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaCanvas {
    pub width: usize,
    pub height: usize,
    /// RGBA32 pixels, row-major.
    pub pixels: Vec<u8>,
}

impl RgbaCanvas {
    pub fn new(width: usize, height: usize) -> Self {
        let Some(pixels) = width.checked_mul(height) else {
            return Self {
                width: 0,
                height: 0,
                pixels: Vec::new(),
            };
        };
        if pixels > MAX_CANVAS_PIXELS {
            return Self {
                width: 0,
                height: 0,
                pixels: Vec::new(),
            };
        }
        let Some(bytes) = pixels.checked_mul(4) else {
            return Self {
                width: 0,
                height: 0,
                pixels: Vec::new(),
            };
        };
        Self {
            width,
            height,
            pixels: vec![0u8; bytes],
        }
    }

    pub fn filled(width: usize, height: usize, color: Rgb, alpha: u8) -> Self {
        let mut c = Self::new(width, height);
        c.fill_rect(0, 0, c.width as i32, c.height as i32, color, alpha);
        c
    }

    /// Porter-Duff source-over blend of one RGBA pixel.
    pub fn blend_pixel(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || a == 0 {
            return;
        }
        let idx = ((y as usize) * self.width + x as usize) * 4;
        if a == 255 {
            self.pixels[idx] = r;
            self.pixels[idx + 1] = g;
            self.pixels[idx + 2] = b;
            self.pixels[idx + 3] = 255;
            return;
        }
        let dr = self.pixels[idx] as u32;
        let dg = self.pixels[idx + 1] as u32;
        let db = self.pixels[idx + 2] as u32;
        let da = self.pixels[idx + 3] as u32;
        let sa = a as u32;
        let out_a_num = sa * 255 + da * (255 - sa);
        if out_a_num == 0 {
            return;
        }
        let blend = |src: u8, dst: u32| -> u8 {
            ((src as u32 * sa * 255 + dst * da * (255 - sa) + out_a_num / 2) / out_a_num) as u8
        };
        self.pixels[idx] = blend(r, dr);
        self.pixels[idx + 1] = blend(g, dg);
        self.pixels[idx + 2] = blend(b, db);
        self.pixels[idx + 3] = ((out_a_num + 127) / 255) as u8;
    }

    pub fn blend_rgb(&mut self, x: i32, y: i32, color: Rgb, alpha: u8) {
        self.blend_pixel(x, y, color.r, color.g, color.b, alpha);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgb, alpha: u8) {
        if w <= 0 || h <= 0 || alpha == 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        if alpha == 255 {
            for yy in y0..y1 {
                let base = ((yy as usize) * self.width + x0 as usize) * 4;
                for xx in x0..x1 {
                    let idx = base + (xx - x0) as usize * 4;
                    self.pixels[idx] = color.r;
                    self.pixels[idx + 1] = color.g;
                    self.pixels[idx + 2] = color.b;
                    self.pixels[idx + 3] = 255;
                }
            }
        } else {
            for yy in y0..y1 {
                for xx in x0..x1 {
                    self.blend_rgb(xx, yy, color, alpha);
                }
            }
        }
    }

    pub fn draw_hline(&mut self, x0: i32, x1: i32, y: i32, color: Rgb, alpha: u8) {
        let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        for x in lo..=hi {
            self.blend_rgb(x, y, color, alpha);
        }
    }

    pub fn draw_vline(&mut self, x: i32, y0: i32, y1: i32, color: Rgb, alpha: u8) {
        let (lo, hi) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        for y in lo..=hi {
            self.blend_rgb(x, y, color, alpha);
        }
    }

    pub fn draw_dotted_vline(&mut self, x: i32, y0: i32, y1: i32, color: Rgb, alpha: u8) {
        let (lo, hi) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        for y in lo..=hi {
            if (y - lo).rem_euclid(2) == 0 {
                self.blend_rgb(x, y, color, alpha);
            }
        }
    }

    /// 1px top bar + 1px vertical end-caps (parent span envelope).
    pub fn draw_bracket(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgb, alpha: u8) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.draw_hline(x, x + w - 1, y, color, alpha);
        for yy in (y + 1)..(y + h) {
            self.blend_rgb(x, yy, color, alpha);
        }
        if w > 1 {
            for yy in (y + 1)..(y + h) {
                self.blend_rgb(x + w - 1, yy, color, alpha);
            }
        }
    }

    /// Anti-aliased rounded pill/rect using a signed distance field.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_rounded_pill(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: f32,
        color: Rgb,
        alpha: u8,
    ) {
        if w <= 0 || h <= 0 || alpha == 0 {
            return;
        }
        let radius = radius.clamp(0.0, (w.min(h) as f32) / 2.0);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let half_w = w as f32 / 2.0;
        let half_h = h as f32 / 2.0;
        for yy in y0..y1 {
            for xx in x0..x1 {
                let px = (xx - x) as f32 + 0.5 - half_w;
                let py = (yy - y) as f32 + 0.5 - half_h;
                let qx = px.abs() - (half_w - radius);
                let qy = py.abs() - (half_h - radius);
                let dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0)
                    - radius;
                let coverage = (0.5 - dist).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    let a = (f32::from(alpha) * coverage).round() as u8;
                    self.blend_rgb(xx, yy, color, a);
                }
            }
        }
    }

    /// Smooth anti-aliased Catmull-Rom area curve with translucent vertical fill.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_area_curve(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        samples: &[u64],
        peak: u64,
        color: Rgb,
        fill_alpha: u8,
    ) {
        if w <= 0 || h <= 1 || samples.is_empty() || peak == 0 {
            return;
        }
        let peak_f = peak as f32;
        let n = samples.len();
        let value_at = |col: i32| -> f32 {
            if n == 1 {
                return samples[0].min(peak) as f32;
            }
            let t = col as f32 / (w - 1).max(1) as f32;
            let f = t * (n - 1) as f32;
            let i = (f.floor() as usize).min(n.saturating_sub(2));
            let frac = f - i as f32;
            let p1 = samples[i].min(peak) as f32;
            let p2 = samples[i + 1].min(peak) as f32;
            let p0 = if i == 0 {
                p1
            } else {
                samples[i - 1].min(peak) as f32
            };
            let p3 = if i + 2 < n {
                samples[i + 2].min(peak) as f32
            } else {
                p2
            };
            catmull_rom(p0, p1, p2, p3, frac).clamp(0.0, peak_f)
        };
        let bottom = y + h - 1;
        let mut prev_y_f: Option<f32> = None;
        for col in 0..w {
            let xx = x + col;
            if xx < 0 || xx >= self.width as i32 {
                continue;
            }
            let val = value_at(col);
            let norm = (val / peak_f).clamp(0.0, 1.0);
            let y_f = y as f32 + 0.5 + (1.0 - norm) * (h.saturating_sub(1)) as f32;
            let top = y_f.floor() as i32;
            for yy in top.max(y)..=bottom.min(self.height as i32 - 1) {
                if yy < 0 || yy >= self.height as i32 {
                    continue;
                }
                let frac_down = ((yy as f32 + 0.5 - y as f32) / h as f32).clamp(0.0, 1.0);
                let grad = 1.0 - 0.70 * frac_down;
                let a = (f32::from(fill_alpha) * grad).round() as u8;
                if a > 0 {
                    self.blend_rgb(xx, yy, color, a);
                }
            }
            // Anti-aliased stroke, connected across steep vertical jumps.
            let stroke_color = lerp_rgb(color, Rgb::new(255, 255, 255), 0.22);
            let prev = prev_y_f.unwrap_or(y_f);
            let y_low = prev.min(y_f);
            let y_high = prev.max(y_f);
            let y_lo = (y_low - 0.5).floor() as i32;
            let y_hi = (y_high + 0.5).ceil() as i32;
            for yy in y_lo..=y_hi {
                if yy < y || yy > bottom || yy < 0 || yy >= self.height as i32 {
                    continue;
                }
                let center = yy as f32 + 0.5;
                let dist = if center < y_low {
                    y_low - center
                } else if center > y_high {
                    center - y_high
                } else {
                    0.0
                };
                let cov = (1.0 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (cov * 235.0).round() as u8;
                    self.blend_rgb(xx, yy, stroke_color, a);
                }
            }
            prev_y_f = Some(y_f);
        }
    }

    /// Anti-aliased concurrency heatmap row (horizontally interpolated density).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_heatmap_strip(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        counts: &[u32],
        low: Rgb,
        high: Rgb,
    ) {
        if w <= 0 || h <= 0 || counts.is_empty() {
            return;
        }
        let max = counts.iter().copied().max().unwrap_or(0);
        if max == 0 {
            return;
        }
        let n = counts.len();
        let sample_at = |f: f32| -> f32 {
            let f = f.max(0.0).min((n - 1) as f32);
            let i = f.floor() as usize;
            let frac = f - i as f32;
            let a = counts[i] as f32;
            let b = if i + 1 < n { counts[i + 1] as f32 } else { a };
            a + (b - a) * frac
        };
        for col in 0..w {
            let xx = x + col;
            if xx < 0 || xx >= self.width as i32 {
                continue;
            }
            let f = (col as f32 / (w - 1).max(1) as f32) * (n - 1) as f32;
            let v = sample_at(f);
            let intensity = (v / max as f32).clamp(0.0, 1.0);
            if intensity <= 0.01 {
                continue;
            }
            let color = lerp_rgb(low, high, intensity);
            for yy in (y.max(0))..((y + h).min(self.height as i32)) {
                let frac = (yy - y) as f32 / h as f32;
                let edge = (1.0 - (frac - 0.5).abs() * 2.0).clamp(0.0, 1.0);
                let a = ((0.25 + 0.75 * edge) * intensity * 220.0).round() as u8;
                if a > 0 {
                    self.blend_rgb(xx, yy, color, a);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust zlib stored blocks + Adler-32 + Base64 chunking
// ---------------------------------------------------------------------------

pub fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

/// zlib-wrapped DEFLATE using uncompressed (stored) blocks.
pub fn zlib_compress_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
    out.push(0x78);
    out.push(0x01);
    if data.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&u16::MAX.to_le_bytes());
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + 65535).min(data.len());
            let chunk = &data[offset..end];
            let last = end == data.len();
            out.push(if last { 0x01 } else { 0x00 });
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
            offset = end;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        if i + 1 < data.len() {
            out.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < data.len() {
            out.push(B64_ALPHABET[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

pub const KITTY_CHUNK_LIMIT: usize = 4096;

/// Encode bytes to base64 chunks each no larger than `max_chars` characters,
/// preserving multiples of 4 for every non-final chunk.
pub fn base64_encode_chunks_limited(data: &[u8], max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(4);
    let raw_chunk = (max_chars / 4) * 3;
    if data.is_empty() {
        return vec![String::new()];
    }
    data.chunks(raw_chunk)
        .map(base64_encode)
        .collect::<Vec<_>>()
}

pub fn base64_encode_chunks(data: &[u8]) -> Vec<String> {
    base64_encode_chunks_limited(data, KITTY_CHUNK_LIMIT)
}

// ---------------------------------------------------------------------------
// Kitty Graphics Protocol
// ---------------------------------------------------------------------------

pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Official Kitty row/column placeholder diacritics (297 entries).
pub const DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

pub fn placeholder_cell_string(row: usize, col: usize) -> String {
    let mut s = String::with_capacity(8);
    s.push(PLACEHOLDER);
    if let Some(&r) = DIACRITICS.get(row) {
        s.push(r);
    }
    if let Some(&c) = DIACRITICS.get(col) {
        s.push(c);
    }
    s
}

pub fn image_id_to_fg_color(image_id: u32) -> Color {
    Color::Rgb(
        ((image_id >> 16) & 0xFF) as u8,
        ((image_id >> 8) & 0xFF) as u8,
        (image_id & 0xFF) as u8,
    )
}

fn kitty_escape(control: &str, payload: &str, in_tmux: bool) -> String {
    let seq = format!("\x1b_G{};{}\x1b\\", control, payload);
    wrap_tmux_if(&seq, in_tmux)
}

pub fn encode_kitty_transmit(
    image_id: u32,
    cols: u16,
    rows: u16,
    canvas: &RgbaCanvas,
    in_tmux: bool,
) -> String {
    let compressed = zlib_compress_stored(&canvas.pixels);
    let chunks = base64_encode_chunks(&compressed);
    let mut out = String::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let more = if idx + 1 < chunks.len() { 1 } else { 0 };
        let control = if idx == 0 {
            format!(
                "a=T,f=32,o=z,U=1,q=2,i={},s={},v={},c={},r={},m={}",
                image_id, canvas.width, canvas.height, cols, rows, more
            )
        } else {
            format!("m={}", more)
        };
        let seq = format!("\x1b_G{};{}\x1b\\", control, chunk);
        out.push_str(&wrap_tmux_if(&seq, in_tmux));
    }
    out
}

pub fn encode_kitty_delete(image_id: u32, in_tmux: bool) -> String {
    let control = format!("a=d,d=I,q=2,i={}", image_id);
    kitty_escape(&control, "", in_tmux)
}

pub fn encode_kitty_delete_all_ids(ids: &[u32], in_tmux: bool) -> String {
    let mut out = String::new();
    for &id in ids {
        out.push_str(&encode_kitty_delete(id, in_tmux));
    }
    out
}

// ---------------------------------------------------------------------------
// High-level canvas renderers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GfxPhaseKind {
    VerifySource,
    Build,
    Package,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub kind: GfxPhaseKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaterfallSpanSpec {
    pub row: usize,
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub accent: Rgb,
    pub parent: bool,
    pub bottleneck: bool,
    pub running: bool,
    pub is_fetch: bool,
    pub waveform: Vec<(u64, u64)>,
    pub phases: Vec<PhaseSegment>,
}

impl Default for WaterfallSpanSpec {
    fn default() -> Self {
        Self {
            row: 0,
            start_ms: 0,
            end_ms: None,
            accent: Rgb::new(120, 200, 220),
            parent: false,
            bottleneck: false,
            running: false,
            is_fetch: false,
            waveform: Vec::new(),
            phases: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaterfallCanvasSpec {
    pub view_start_ms: u64,
    pub view_end_ms: u64,
    pub now_ms: u64,
    pub heatmap_row: Option<usize>,
    pub concurrency: Vec<u32>,
    pub throughput: Vec<(u64, u64)>,
    pub spans: Vec<WaterfallSpanSpec>,
}

fn effective_cell_size(cell: CellSize) -> CellSize {
    sanitize_cell_size(cell)
}

fn phase_rgb(kind: GfxPhaseKind, accent: Rgb) -> Rgb {
    match kind {
        GfxPhaseKind::VerifySource => Rgb::new(240, 200, 80),
        GfxPhaseKind::Build => Rgb::new(205, 125, 235),
        GfxPhaseKind::Package => Rgb::new(85, 200, 225),
        GfxPhaseKind::Other => accent,
    }
}

pub fn render_telemetry_canvas<P: Borrow<TerminalPalette>>(
    cols: usize,
    rows: usize,
    cell_size: CellSize,
    samples: &[u64],
    peak: u64,
    palette: P,
) -> RgbaCanvas {
    let palette = palette.borrow();
    if cols > MAX_CANVAS_GRID_DIM || rows > MAX_CANVAS_GRID_DIM {
        return RgbaCanvas::new(0, 0);
    }
    let cs = effective_cell_size(cell_size);
    let width = cols.saturating_mul(cs.width_px as usize);
    let height = rows.saturating_mul(cs.height_px as usize);
    let mut canvas = RgbaCanvas::filled(width, height, palette.bg, 255);
    if canvas.width == 0 || canvas.height == 0 {
        return canvas;
    }
    let width = canvas.width;
    let height = canvas.height;
    let grid_alpha = if palette.is_light { 42 } else { 26 };
    for frac in [25usize, 50, 75] {
        let y = (height * frac / 100) as i32;
        canvas.draw_hline(0, width as i32 - 1, y, palette.fg, grid_alpha);
    }
    if samples.is_empty() {
        return canvas;
    }
    let actual_peak = peak.max(samples.iter().copied().max().unwrap_or(0)).max(1);
    let curve_color = if palette.is_light {
        Rgb::new(24, 130, 96)
    } else {
        Rgb::new(84, 224, 162)
    };
    let band_top = 2i32;
    let band_h = (height.saturating_sub(4)).max(2);
    canvas.draw_area_curve(
        0,
        band_top,
        width as i32,
        band_h as i32,
        samples,
        actual_peak,
        curve_color,
        110,
    );
    if let Some((idx, val)) = samples.iter().enumerate().max_by_key(|&(_, &v)| v) {
        let x = if samples.len() <= 1 {
            width as i32 / 2
        } else {
            (idx as i32 * (width as i32 - 1)) / (samples.len() as i32 - 1)
        };
        let norm = (*val as f32 / actual_peak as f32).clamp(0.0, 1.0);
        let y = (band_top + band_h as i32 - 1) - (norm * (band_h as i32 - 1) as f32).round() as i32;
        let dot_color = if palette.is_light {
            Rgb::new(190, 90, 20)
        } else {
            Rgb::new(255, 220, 90)
        };
        canvas.draw_rounded_pill(x - 2, y - 2, 5, 5, 2.5, dot_color, 230);
    }
    canvas
}

fn waveform_values(timeline: &[(u64, u64)], start_ms: u64, end_ms: u64, width: i32) -> Vec<u64> {
    if width <= 0 || timeline.is_empty() {
        return Vec::new();
    }
    let width = width as usize;
    if end_ms <= start_ms {
        let v = timeline.last().map(|&(_, v)| v).unwrap_or(0);
        return vec![v; width];
    }
    let span = end_ms - start_ms;
    let denom = width.saturating_sub(1).max(1) as u128;
    let mut out = Vec::with_capacity(width);
    for col in 0..width {
        let t = start_ms + ((span as u128 * col as u128) / denom) as u64;
        let idx = timeline.iter().rposition(|&(ts, _)| ts <= t).unwrap_or(0);
        out.push(timeline[idx].1);
    }
    out
}

pub fn render_waterfall_canvas<P: Borrow<TerminalPalette>>(
    cols: usize,
    rows: usize,
    cell_size: CellSize,
    spec: &WaterfallCanvasSpec,
    palette: P,
) -> RgbaCanvas {
    let palette = palette.borrow();
    if cols > MAX_CANVAS_GRID_DIM || rows > MAX_CANVAS_GRID_DIM {
        return RgbaCanvas::new(0, 0);
    }
    let cs = effective_cell_size(cell_size);
    let width = cols.saturating_mul(cs.width_px as usize);
    let height = rows.saturating_mul(cs.height_px as usize);
    let mut canvas = RgbaCanvas::filled(width, height, palette.bg, 255);
    if canvas.width == 0 || canvas.height == 0 {
        return canvas;
    }
    let width = canvas.width;
    let height = canvas.height;
    let grid_alpha = if palette.is_light { 55 } else { 38 };
    for frac in [25usize, 50, 75] {
        let x = (width * frac / 100) as i32;
        canvas.draw_dotted_vline(x, 0, height as i32 - 1, palette.fg, grid_alpha);
    }
    if let Some(hr) = spec.heatmap_row {
        if hr < rows && !spec.concurrency.is_empty() {
            let y0 = hr * cs.height_px as usize;
            let pad = if cs.height_px >= 6 { 2 } else { 0 } as usize;
            let strip_h = cs.height_px as usize - 2 * pad;
            let low = if palette.is_light {
                Rgb::new(120, 180, 170)
            } else {
                Rgb::new(40, 120, 120)
            };
            let high = if palette.is_light {
                Rgb::new(200, 90, 40)
            } else {
                Rgb::new(240, 170, 70)
            };
            canvas.draw_heatmap_strip(
                0,
                (y0 + pad) as i32,
                width as i32,
                strip_h as i32,
                &spec.concurrency,
                low,
                high,
            );
        }
    }

    let view_start = spec.view_start_ms;
    let view_end = spec.view_end_ms.max(view_start);
    let span_ms = view_end.saturating_sub(view_start).max(1);
    let time_to_x = |t: u64| -> i32 {
        let clamped = t.clamp(view_start, view_end);
        let rel = (clamped - view_start) as f64 / span_ms as f64;
        (rel * (width.saturating_sub(1)) as f64).round() as i32
    };

    // Pass 1: bottleneck glows behind actual span pills/brackets.
    for span in &spec.spans {
        if !span.bottleneck || span.row >= rows {
            continue;
        }
        let end_t = span.end_ms.unwrap_or(spec.now_ms);
        if end_t < view_start || span.start_ms > view_end {
            continue;
        }
        let sx = time_to_x(span.start_ms);
        let ex = time_to_x(end_t);
        let w = (ex - sx).max(2);
        let y0 = span.row * cs.height_px as usize;
        let pad = if cs.height_px >= 6 { 2i32 } else { 0i32 };
        let y = y0 as i32 + pad;
        let h = (cs.height_px as i32 - 2 * pad).max(1);
        let glow = lerp_rgb(span.accent, Rgb::new(255, 230, 120), 0.45);
        canvas.draw_rounded_pill(sx - 2, y - 1, w + 4, h + 2, h as f32 / 2.0 + 1.0, glow, 70);
    }

    for span in &spec.spans {
        if span.row >= rows {
            continue;
        }
        let sx = time_to_x(span.start_ms);
        let end_t = span.end_ms.unwrap_or(spec.now_ms);
        if end_t < view_start || span.start_ms > view_end {
            continue;
        }
        let ex = time_to_x(end_t);
        let sx_clamped = sx.max(0);
        let ex_clamped = ex.max(sx_clamped + 1).min(width as i32);
        let w = (ex_clamped - sx_clamped).max(1);
        let y0 = span.row * cs.height_px as usize;
        let y0i = y0 as i32;
        let pad = if cs.height_px >= 6 { 2i32 } else { 0i32 };
        let py = y0i + pad;
        let ph = (cs.height_px as i32 - 2 * pad).max(1);

        if span.parent {
            canvas.draw_bracket(
                sx_clamped,
                y0i + 1,
                w,
                (cs.height_px as i32 - 2).max(1),
                span.accent,
                230,
            );
        } else if span.is_fetch {
            canvas.draw_rounded_pill(
                sx_clamped,
                py,
                w,
                ph,
                (ph as f32 / 2.0).min(6.0),
                span.accent,
                68,
            );
            let filtered: Vec<(u64, u64)> = spec
                .throughput
                .iter()
                .copied()
                .filter(|&(t, _)| t >= span.start_ms && t <= end_t)
                .collect();
            let timeline = if !filtered.is_empty() {
                filtered
            } else {
                spec.throughput.clone()
            };
            let vals = waveform_values(&timeline, span.start_ms, end_t, w.max(1));
            let peak = vals.iter().copied().max().unwrap_or(0);
            if !vals.is_empty() && peak > 0 {
                let band_h = (ph - 2).max(1);
                canvas.draw_area_curve(
                    sx_clamped,
                    py + 1,
                    w,
                    band_h,
                    &vals,
                    peak,
                    span.accent,
                    170,
                );
            }
        } else if !span.waveform.is_empty() {
            canvas.draw_rounded_pill(
                sx_clamped,
                py,
                w,
                ph,
                (ph as f32 / 2.0).min(6.0),
                span.accent,
                60,
            );
            let vals = waveform_values(&span.waveform, span.start_ms, end_t, w.max(1));
            let peak = vals.iter().copied().max().unwrap_or(0);
            if !vals.is_empty() && peak > 0 {
                let band_h = (ph - 2).max(1);
                canvas.draw_area_curve(
                    sx_clamped,
                    py + 1,
                    w,
                    band_h,
                    &vals,
                    peak,
                    span.accent,
                    170,
                );
            }
        } else if !span.phases.is_empty() {
            for seg in &span.phases {
                if seg.start_ms > end_t {
                    continue;
                }
                let seg_start = seg.start_ms.max(span.start_ms);
                let seg_end = seg.end_ms.min(end_t);
                if seg_end <= seg_start || seg_end < view_start || seg_start > view_end {
                    continue;
                }
                let px0 = time_to_x(seg_start).max(sx_clamped);
                let px1 = time_to_x(seg_end).max(px0 + 1).min(ex_clamped.max(px0 + 1));
                let color = phase_rgb(seg.kind, span.accent);
                canvas.draw_rounded_pill(
                    px0,
                    py,
                    (px1 - px0).max(1),
                    ph,
                    (ph as f32 / 2.0).min(6.0),
                    color,
                    235,
                );
            }
        } else {
            canvas.draw_rounded_pill(
                sx_clamped,
                py,
                w,
                ph,
                (ph as f32 / 2.0).min(6.0),
                span.accent,
                230,
            );
        }

        if span.running {
            let px = ex.clamp(0, width as i32 - 1);
            let glow = lerp_rgb(span.accent, Rgb::new(255, 255, 255), 0.35);
            canvas.draw_vline(px - 2, y0i, y0i + cs.height_px as i32 - 1, glow, 70);
            canvas.draw_vline(px - 1, y0i, y0i + cs.height_px as i32 - 1, glow, 130);
            canvas.draw_vline(
                px,
                y0i,
                y0i + cs.height_px as i32 - 1,
                Rgb::new(255, 250, 225),
                250,
            );
            canvas.draw_vline(px + 1, y0i, y0i + cs.height_px as i32 - 1, glow, 150);
        }
    }
    canvas
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn non_bg_pixels(c: &RgbaCanvas, bg: Rgb) -> usize {
        let mut n = 0;
        for p in c.pixels.as_chunks::<4>().0 {
            if p[0] != bg.r || p[1] != bg.g || p[2] != bg.b || p[3] != 255 {
                n += 1;
            }
        }
        n
    }

    #[test]
    fn renderer_mode_parse_precedence() {
        assert_eq!(parse_renderer_mode(None, None), RendererMode::Auto);
        assert_eq!(
            parse_renderer_mode(Some("kitty"), Some("braille")),
            RendererMode::Kitty
        );
        assert_eq!(
            parse_renderer_mode(None, Some("braille")),
            RendererMode::Braille
        );
        assert_eq!(
            parse_renderer_mode(Some("auto"), Some("kitty")),
            RendererMode::Auto
        );
        assert_eq!(
            parse_renderer_mode(Some("bogus"), Some("kitty")),
            RendererMode::Kitty
        );
        assert_eq!(RendererMode::Kitty.as_str(), "kitty");
    }

    #[test]
    fn zlib_header_stored_blocks_and_adler32() {
        // RFC 1950 example / known Adler-32 values.
        assert_eq!(adler32(b"Wikipedia"), 0x11E60398);
        assert_eq!(adler32(b""), 1);
        let empty = zlib_compress_stored(b"");
        assert_eq!(&empty[..2], &[0x78, 0x01]);
        assert_eq!(empty.len(), 2 + 1 + 2 + 2 + 4);

        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let compressed = zlib_compress_stored(&payload);
        assert_eq!(&compressed[..2], &[0x78, 0x01]);
        // 200k bytes need 4 stored blocks (65535, 65535, 65535, 3395).
        assert_eq!(compressed.len(), 2 + payload.len() + 4 * 5 + 4);
        let adler = u32::from_be_bytes(compressed[compressed.len() - 4..].try_into().unwrap());
        assert_eq!(adler, adler32(&payload));
        // Verify it inflates with flate2's zlib decoder.
        let mut dec = flate2::read::ZlibDecoder::new(&compressed[..]);
        let mut restored = Vec::new();
        use std::io::Read;
        dec.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, payload);
    }

    #[test]
    fn base64_encoding_and_4096_chunk_limit() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");

        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 256) as u8).collect();
        let chunks = base64_encode_chunks(&data);
        assert!(chunks.len() > 1);
        for (i, ch) in chunks.iter().enumerate() {
            assert!(ch.len() <= 4096, "chunk {} len {}", i, ch.len());
            if i + 1 < chunks.len() {
                assert_eq!(ch.len() % 4, 0);
            }
        }
        let joined: String = chunks.concat();
        assert_eq!(joined, base64_encode(&data));
    }

    #[test]
    fn diacritics_table_and_placeholder_encoding() {
        assert_eq!(DIACRITICS.len(), 297);
        assert_eq!(DIACRITICS[0], '\u{0305}');
        assert_eq!(DIACRITICS[1], '\u{030D}');
        assert_eq!(DIACRITICS[296], '\u{1D244}');
        let cell = placeholder_cell_string(0, 1);
        let chars: Vec<char> = cell.chars().collect();
        assert_eq!(chars.len(), 3);
        assert_eq!(chars[0], PLACEHOLDER);
        assert_eq!(chars[1], '\u{0305}');
        assert_eq!(chars[2], '\u{030D}');
        // Official docs example image ID 42 -> ANSI 42 style; RGB mapping uses 24-bit id.
        assert_eq!(image_id_to_fg_color(42), Color::Rgb(0, 0, 42));
        assert_eq!(image_id_to_fg_color(0x010203), Color::Rgb(1, 2, 3));
    }

    #[test]
    fn kitty_transmit_and_delete_encoding_including_tmux() {
        let canvas = RgbaCanvas::filled(2, 1, Rgb::new(255, 0, 0), 255);
        let seq = encode_kitty_transmit(42, 2, 1, &canvas, false);
        assert!(seq.starts_with("\x1b_Ga=T,f=32,o=z,U=1,q=2,i=42,s=2,v=1,c=2,r=1,m="));
        assert!(seq.contains("\x1b\\"));
        assert!(!seq.contains("Ptmux"));
        // Single chunk ends with m=0.
        assert!(seq.contains(",m=0;"));

        // Large canvas forces multiple chunks; continuations carry only m=...
        let big = RgbaCanvas::filled(64, 64, Rgb::new(1, 2, 3), 255);
        let seq_big = encode_kitty_transmit(7, 8, 8, &big, false);
        assert!(seq_big.matches("\x1b_G").count() > 1);
        assert!(seq_big.contains("\x1b_Gm=1;"));
        assert!(seq_big.trim_end().ends_with("\x1b\\"));
        // Every base64 chunk payload is <=4096 chars.
        for part in seq_big.split("\x1b_G").skip(1) {
            let body = part.split("\x1b\\").next().unwrap_or("");
            let payload = body.split_once(';').map(|(_, p)| p).unwrap_or("");
            assert!(
                payload.len() <= 4096,
                "payload too large: {}",
                payload.len()
            );
        }

        // tmux passthrough doubles ESC.
        let tmux_seq = encode_kitty_transmit(42, 2, 1, &canvas, true);
        assert!(tmux_seq.starts_with("\x1bPtmux;\x1b\x1b_G"));
        assert!(tmux_seq.ends_with("\x1b\\"));
        assert!(tmux_seq.contains("\x1b\x1b\\"));

        let del = encode_kitty_delete(42, false);
        assert_eq!(del, "\x1b_Ga=d,d=I,q=2,i=42;\x1b\\");
        let del_tmux = encode_kitty_delete(42, true);
        assert!(del_tmux.starts_with("\x1bPtmux;"));
        let del_all = encode_kitty_delete_all_ids(&[1, 2], false);
        assert_eq!(del_all.matches("\x1b_G").count(), 2);
        assert!(del_all.contains("i=1;") && del_all.contains("i=2;"));
    }

    #[test]
    fn parsers_kitty_osc_tmux_da1_and_luminance() {
        // Kitty OK / error replies: exact query id 31 + exact OK payload.
        assert!(parse_kitty_ok_reply(b"\x1b_Gi=31;OK\x1b\\"));
        assert!(parse_kitty_reply_ok(b"noise\x1b_Gi=31;OK\x1b\\more"));
        assert!(!parse_kitty_ok_reply(b"\x1b_Gi=31;ENOENT:no\x1b\\"));
        assert!(!parse_kitty_ok_reply(b"\x1b_Gi=31;OKAY\x1b\\"));
        assert!(!parse_kitty_ok_reply(b"\x1b_Gi=99;OK\x1b\\"));
        assert!(!parse_kitty_ok_reply(b"\x1b[?62;c"));
        assert!(parse_kitty_feature_placeholder_reply(
            b"\x1b_Gi=32,e=T,C=1,U=1;OK\x1b\\"
        ));
        assert!(!parse_kitty_feature_placeholder_reply(
            b"\x1b_Gi=32,e=T,C=1;OK\x1b\\"
        ));
        assert!(!parse_kitty_feature_placeholder_reply(
            b"\x1b_Gi=31,e=T,U=1;OK\x1b\\"
        ));
        assert!(kitty_placeholder_confirmed(true, true, false));
        assert!(kitty_placeholder_confirmed(true, false, true));
        assert!(kitty_placeholder_confirmed(false, true, false));
        assert!(!kitty_placeholder_confirmed(true, false, false));
        assert!(!kitty_placeholder_confirmed(false, false, true));
        assert!(env_kitty_markers(true, false, None, None));
        assert!(env_kitty_markers(false, true, None, None));
        assert!(env_kitty_markers(false, false, None, Some("xterm-rex")));
        assert!(!env_kitty_markers(
            false,
            false,
            Some("WezTerm"),
            Some("xterm-256color")
        ));

        // DA1 detection.
        assert!(contains_da1_reply(b"\x1b[?62;22c"));
        assert!(contains_da1_reply(b"junk\x1b[?1;2c\x1b_Gi=1;OK\x1b\\"));
        assert!(!contains_da1_reply(b"\x1b[?2026h"));
        assert!(!contains_da1_reply(b"\x1b_Gi=31;OK\x1b\\"));

        // OSC 10/11 16-bit and 8-bit, plus OSC 4 palette replies (ST and BEL).
        assert_eq!(
            parse_osc10_response("\x1b]10;rgb:FFFF/8000/0000\x1b\\"),
            Some(Rgb::new(255, 128, 0))
        );
        assert_eq!(
            parse_osc11_response("\x1b]11;rgb:10/20/30\x07"),
            Some(Rgb::new(16, 32, 48))
        );
        let pal_buf = b"\x1b]4;0;rgb:0000/0000/0000\x1b\\\x1b]4;1;rgb:ff/00/00\x1b\\";
        let pal = parse_osc4_response(&String::from_utf8_lossy(pal_buf));
        assert_eq!(pal, vec![(0, Rgb::new(0, 0, 0)), (1, Rgb::new(255, 0, 0))]);
        // Chained OSC 4 pairs in one response.
        let chained = parse_osc4_response("\x1b]4;2;rgb:1000/2000/3000;3;rgb:40/50/60\x1b\\");
        assert_eq!(
            chained,
            vec![(2, Rgb::new(16, 32, 48)), (3, Rgb::new(64, 80, 96))]
        );
        // Malformed OSC aborts on stray ESC and resumes parsing at the next OSC.
        let malformed = "\x1b]10;rgb:ff/00/00\x1b]11;rgb:00/ff/00\x1b\\";
        assert_eq!(parse_osc10_response(malformed), None);
        assert_eq!(parse_osc11_response(malformed), Some(Rgb::new(0, 255, 0)));
        assert_eq!(
            parse_osc10_response("\x1b]10;RGB:ff/00/00\x1b\\"),
            Some(Rgb::new(255, 0, 0))
        );
        assert_eq!(
            parse_rgb_spec("rgb:0/FFFF/8000"),
            Some(Rgb::new(0, 255, 128))
        );
        assert_eq!(parse_rgb_spec("#ff8000"), Some(Rgb::new(255, 128, 0)));
        assert_eq!(parse_rgb_spec("RGB:ff/80/00"), Some(Rgb::new(255, 128, 0)));
        assert_eq!(parse_rgb_spec("rgb:+1/00/00"), None);
        assert_eq!(parse_rgb_spec("bad"), None);

        // tmux version / option parsing.
        assert_eq!(parse_tmux_version("tmux 3.4"), Some((3, 4)));
        assert_eq!(parse_tmux_version("tmux next-3.5a"), Some((3, 5)));
        assert_eq!(parse_tmux_version("tmux 3.3a"), Some((3, 3)));
        assert_eq!(parse_tmux_version("no version"), None);
        assert!(tmux_version_at_least("tmux 3.3", 3, 3));
        assert!(!tmux_version_at_least("tmux 3.2a", 3, 3));
        assert!(parse_allow_passthrough("on\n"));
        assert!(parse_allow_passthrough("all"));
        assert!(!parse_allow_passthrough("off"));
        assert!(client_is_kitty_like(Some("ghostty"), None));
        assert!(client_is_kitty_like(None, Some("xterm-kitty")));
        assert!(!client_is_kitty_like(Some("Apple_Terminal"), None));

        // Single-round-trip query contains all probes and one DA1 sentinel.
        let seq = String::from_utf8(in_band_probe_sequence()).unwrap();
        assert!(seq.contains("\x1b_Gi=31,s=1,v=1,a=q,U=1,t=d,f=24;AAAA\x1b\\"));
        assert!(seq.contains("\x1b_Ga=q,i=32,e=T,U=1\x1b\\"));
        assert!(seq.contains("\x1b]10;?\x1b\\"));
        assert!(seq.contains("\x1b]11;?\x1b\\"));
        assert!(seq.contains("\x1b]4;0;?\x1b\\"));
        assert!(seq.contains("\x1b]4;15;?\x1b\\"));
        assert_eq!(seq.matches("\x1b[c").count(), 1);
        assert!(seq.ends_with("\x1b[c"));

        // Relative luminance light/dark.
        assert!(is_light_background(Rgb::new(255, 255, 255)));
        assert!(!is_light_background(Rgb::new(10, 10, 12)));
        assert!(relative_luminance(Rgb::new(255, 255, 255)) > 0.99);
        assert!(relative_luminance(Rgb::new(0, 0, 0)) < 0.001);
    }

    #[test]
    fn sync_output_and_probe_never_block_in_tests() {
        let wrapped = wrap_sync_output("frame");
        assert_eq!(wrapped, "\x1b[?2026hframe\x1b[?2026l");
        assert!(wrapped.starts_with(SYNC_START));
        assert!(wrapped.ends_with(SYNC_END));

        // Explicit non-TTY path: probe never opens /dev/tty or blocks in tests.
        let start = Instant::now();
        let caps = probe_terminal_caps_with_tty(RendererMode::Auto, false);
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(!caps.kitty_placeholders);
        assert!(caps.cell_size.width_px > 0 && caps.cell_size.height_px > 0);

        // Kitty mode forces enabled even when no probing happens.
        let forced = probe_terminal_caps_with_tty(RendererMode::Kitty, false);
        assert!(forced.kitty_placeholders);
        let braille = probe_terminal_caps_with_tty(RendererMode::Braille, false);
        assert!(!braille.kitty_placeholders);
    }

    #[test]
    fn rgba_canvas_blending_rects_lines_bracket_and_pills() {
        let mut c = RgbaCanvas::new(32, 24);
        assert_eq!(c.pixels.len(), 32 * 24 * 4);
        c.blend_pixel(1, 1, 255, 0, 0, 255);
        assert_eq!(&c.pixels[(32 + 1) * 4..(32 + 1) * 4 + 4], &[255, 0, 0, 255]);
        c.blend_pixel(1, 1, 0, 0, 255, 128);
        let idx = (32 + 1) * 4;
        assert!(c.pixels[idx] > 100 && c.pixels[idx + 2] > 100);
        // Out-of-bounds pixels are ignored.
        c.blend_pixel(-1, 0, 1, 2, 3, 255);
        c.blend_pixel(32, 24, 1, 2, 3, 255);

        let mut r = RgbaCanvas::new(20, 20);
        r.fill_rect(2, 3, 6, 4, Rgb::new(10, 20, 30), 255);
        assert_eq!(
            &r.pixels[(3 * 20 + 2) * 4..(3 * 20 + 2) * 4 + 4],
            &[10, 20, 30, 255]
        );
        r.draw_hline(0, 5, 0, Rgb::new(255, 255, 255), 255);
        assert_eq!(r.pixels[3], 255); // x=5 alpha 255
        r.draw_vline(19, 0, 19, Rgb::new(100, 100, 100), 255);
        assert_eq!(r.pixels[(19 * 20 + 19) * 4 + 3], 255);

        let mut d = RgbaCanvas::new(8, 8);
        d.draw_dotted_vline(3, 0, 7, Rgb::new(255, 255, 255), 255);
        let dots: usize = (0..8)
            .filter(|&y| d.pixels[(y * 8 + 3) * 4 + 3] > 0)
            .count();
        assert_eq!(dots, 4);

        let mut b = RgbaCanvas::new(20, 10);
        b.draw_bracket(2, 1, 10, 5, Rgb::new(200, 200, 255), 255);
        // Top bar endpoints + vertical caps.
        assert_eq!(b.pixels[(20 + 2) * 4 + 3], 255);
        assert_eq!(b.pixels[(20 + 11) * 4 + 3], 255);
        assert_eq!(b.pixels[(5 * 20 + 2) * 4 + 3], 255);
        assert_eq!(b.pixels[(5 * 20 + 11) * 4 + 3], 255);
        // Interior is not filled.
        assert_eq!(b.pixels[(3 * 20 + 6) * 4 + 3], 0);

        // Bracket corners must be blended exactly once, including w == 1.
        let mut bc = RgbaCanvas::new(10, 6);
        bc.draw_bracket(1, 1, 5, 4, Rgb::new(255, 255, 255), 128);
        assert_eq!(bc.pixels[(10 + 1) * 4 + 3], 128);
        assert_eq!(bc.pixels[(10 + 5) * 4 + 3], 128);
        assert_eq!(bc.pixels[(2 * 10 + 1) * 4 + 3], 128);
        assert_eq!(bc.pixels[(2 * 10 + 5) * 4 + 3], 128);
        let mut one = RgbaCanvas::new(5, 5);
        one.draw_bracket(2, 1, 1, 3, Rgb::new(255, 255, 255), 128);
        assert_eq!(one.pixels[(5 + 2) * 4 + 3], 128);
        assert_eq!(one.pixels[(2 * 5 + 2) * 4 + 3], 128);

        let mut p = RgbaCanvas::new(30, 12);
        p.draw_rounded_pill(2, 2, 20, 8, 3.0, Rgb::new(80, 220, 160), 255);
        // Center is opaque, rounded corner is transparent, edge is anti-aliased.
        assert_eq!(p.pixels[(6 * 30 + 10) * 4 + 3], 255);
        assert_eq!(p.pixels[(2 * 30 + 2) * 4 + 3], 0);
        let alpha_edges = (0..30)
            .flat_map(|x| (0..12).map(move |y| (x, y)))
            .filter(|&(x, y)| {
                let a = p.pixels[(y * 30 + x) * 4 + 3];
                a > 0 && a < 255
            })
            .count();
        assert!(alpha_edges > 0, "rounded pill has no AA edge pixels");
    }

    #[test]
    fn area_curve_heatmap_and_high_level_canvases_are_non_blank() {
        let palette = TerminalPalette::default();
        let cell = CellSize::default();
        let samples = vec![100u64, 8_192, 20_480, 12_288, 3_072, 19_456];
        let tele = render_telemetry_canvas(20, 4, cell, &samples, 20_480, palette);
        assert_eq!(tele.width, 160);
        assert_eq!(tele.height, 64);
        assert!(non_bg_pixels(&tele, palette.bg) > 50);
        // Light palette changes detection flag, still draws.
        let light = TerminalPalette {
            fg: Rgb::new(20, 20, 20),
            bg: Rgb::new(245, 245, 245),
            is_light: true,
            ..Default::default()
        };
        let tele_light = render_telemetry_canvas(20, 4, cell, &samples, 20_480, light);
        assert!(non_bg_pixels(&tele_light, light.bg) > 50);

        let mut curve = RgbaCanvas::new(60, 20);
        curve.draw_area_curve(0, 0, 60, 20, &samples, 20_480, Rgb::new(80, 220, 160), 120);
        assert!(curve.pixels.iter().any(|&v| v > 0));

        let mut heat = RgbaCanvas::new(40, 8);
        heat.draw_heatmap_strip(
            0,
            0,
            40,
            8,
            &[0, 1, 3, 2, 4, 0],
            Rgb::new(20, 90, 90),
            Rgb::new(240, 170, 70),
        );
        assert!(heat.pixels.iter().any(|&v| v > 0));
        let mut flat_heat = RgbaCanvas::new(5, 8);
        flat_heat.draw_heatmap_strip(
            0,
            0,
            5,
            8,
            &[4],
            Rgb::new(20, 90, 90),
            Rgb::new(240, 170, 70),
        );
        let center_alpha = flat_heat.pixels[(4 * 5 + 2) * 4 + 3];
        let edge_alpha = flat_heat.pixels[2 * 4 + 3];
        assert_eq!(center_alpha, 220, "heatmap center must peak at full alpha");
        assert!(center_alpha > edge_alpha);

        // Steep-jump area curve leaves no blank column gaps.
        let mut steep = RgbaCanvas::new(12, 16);
        steep.draw_area_curve(
            0,
            0,
            12,
            16,
            &[0, 20_000],
            20_000,
            Rgb::new(255, 255, 255),
            0,
        );
        for x in 0..12 {
            assert!(
                (0..16).any(|y| steep.pixels[(y * 12 + x) * 4 + 3] > 0),
                "blank column {}",
                x
            );
        }
        let heat_zero = {
            let mut h = RgbaCanvas::new(10, 4);
            h.draw_heatmap_strip(
                0,
                0,
                10,
                4,
                &[0, 0, 0],
                Rgb::new(20, 90, 90),
                Rgb::new(240, 170, 70),
            );
            h
        };
        assert!(heat_zero.pixels.iter().all(|&v| v == 0));

        let spec = WaterfallCanvasSpec {
            view_start_ms: 0,
            view_end_ms: 10_000,
            now_ms: 9_000,
            heatmap_row: Some(1),
            concurrency: vec![0, 1, 2, 3, 2, 1, 0],
            throughput: vec![
                (0, 1000),
                (2000, 4096),
                (5000, 16384),
                (8000, 8192),
                (10000, 2048),
            ],
            spans: vec![
                WaterfallSpanSpec {
                    row: 0,
                    start_ms: 0,
                    end_ms: Some(600),
                    accent: Rgb::new(90, 200, 220),
                    parent: true,
                    ..Default::default()
                },
                WaterfallSpanSpec {
                    row: 2,
                    start_ms: 500,
                    end_ms: Some(3_500),
                    accent: Rgb::new(80, 220, 140),
                    is_fetch: true,
                    running: false,
                    ..Default::default()
                },
                WaterfallSpanSpec {
                    row: 3,
                    start_ms: 1000,
                    end_ms: Some(9000),
                    accent: Rgb::new(120, 200, 220),
                    bottleneck: true,
                    running: true,
                    phases: vec![
                        PhaseSegment {
                            start_ms: 1000,
                            end_ms: 3000,
                            kind: GfxPhaseKind::VerifySource,
                        },
                        PhaseSegment {
                            start_ms: 3000,
                            end_ms: 6000,
                            kind: GfxPhaseKind::Build,
                        },
                        PhaseSegment {
                            start_ms: 6000,
                            end_ms: 9000,
                            kind: GfxPhaseKind::Package,
                        },
                    ],
                    ..Default::default()
                },
            ],
        };
        let wf = render_waterfall_canvas(40, 6, cell, &spec, palette);
        assert_eq!(wf.width, 320);
        assert_eq!(wf.height, 96);
        assert!(non_bg_pixels(&wf, palette.bg) > 200);
        // Degenerate spec/canvas sizes do not panic.
        let empty = render_waterfall_canvas(0, 0, cell, &WaterfallCanvasSpec::default(), palette);
        assert_eq!((empty.width, empty.height), (0, 0));
        let zero_cell = CellSize {
            width_px: 0,
            height_px: 0,
        };
        let wf2 = render_waterfall_canvas(2, 2, zero_cell, &spec, palette);
        assert!(wf2.width > 0 && wf2.height > 0);
    }

    #[test]
    fn canvas_budget_grid_limits_and_cell_size_clamps() {
        let empty = RgbaCanvas::new(usize::MAX, usize::MAX);
        assert_eq!((empty.width, empty.height), (0, 0));
        assert!(empty.pixels.is_empty());
        let too_many = RgbaCanvas::new(2049, 2048);
        assert_eq!((too_many.width, too_many.height), (0, 0));
        let exact = RgbaCanvas::new(2048, 2048);
        assert_eq!(exact.pixels.len(), MAX_CANVAS_PIXELS * 4);

        assert_eq!(
            sanitize_cell_size(CellSize {
                width_px: 0,
                height_px: 0
            }),
            CellSize {
                width_px: 8,
                height_px: 16
            }
        );
        assert_eq!(
            sanitize_cell_size(CellSize {
                width_px: 1,
                height_px: 2
            }),
            CellSize {
                width_px: 4,
                height_px: 8
            }
        );
        assert_eq!(
            sanitize_cell_size(CellSize {
                width_px: u16::MAX,
                height_px: u16::MAX
            }),
            CellSize {
                width_px: 64,
                height_px: 128
            }
        );

        let palette = TerminalPalette::default();
        let cell = CellSize::default();
        let extreme = render_telemetry_canvas(
            1,
            1,
            CellSize {
                width_px: u16::MAX,
                height_px: u16::MAX,
            },
            &[1],
            10,
            palette,
        );
        assert_eq!((extreme.width, extreme.height), (64, 128));
        let huge = render_telemetry_canvas(1000, 1000, cell, &[1], 10, palette);
        assert_eq!((huge.width, huge.height), (0, 0));
        let over_cols = render_telemetry_canvas(298, 1, cell, &[1], 10, palette);
        assert_eq!((over_cols.width, over_cols.height), (0, 0));
        let over_rows = render_telemetry_canvas(1, 298, cell, &[1], 10, palette);
        assert_eq!((over_rows.width, over_rows.height), (0, 0));
        let wf_over =
            render_waterfall_canvas(298, 1, cell, &WaterfallCanvasSpec::default(), palette);
        assert_eq!((wf_over.width, wf_over.height), (0, 0));
        assert_eq!(placeholder_cell_string(297, 0).chars().count(), 2);
        assert_eq!(placeholder_cell_string(0, 297).chars().count(), 2);
    }

    #[test]
    fn off_viewport_bottleneck_glow_draws_zero_extra_pixels() {
        let palette = TerminalPalette::default();
        let cell = CellSize {
            width_px: 8,
            height_px: 16,
        };
        let base = WaterfallCanvasSpec {
            view_start_ms: 1000,
            view_end_ms: 2000,
            now_ms: 1500,
            heatmap_row: None,
            concurrency: Vec::new(),
            throughput: Vec::new(),
            spans: Vec::new(),
        };
        let baseline = render_waterfall_canvas(8, 2, cell, &base, palette);
        let mut left_off = base.clone();
        left_off.spans.push(WaterfallSpanSpec {
            row: 0,
            start_ms: 0,
            end_ms: Some(500),
            bottleneck: true,
            accent: Rgb::new(255, 0, 0),
            ..Default::default()
        });
        let off_left = render_waterfall_canvas(8, 2, cell, &left_off, palette);
        assert_eq!(off_left.pixels, baseline.pixels);

        let mut right_off = base.clone();
        right_off.spans.push(WaterfallSpanSpec {
            row: 0,
            start_ms: 2500,
            end_ms: Some(3000),
            bottleneck: true,
            accent: Rgb::new(255, 0, 0),
            ..Default::default()
        });
        let off_right = render_waterfall_canvas(8, 2, cell, &right_off, palette);
        assert_eq!(off_right.pixels, baseline.pixels);
    }
}
