use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::util::{
    create_dir_all_mode, create_temp_file, euid, exit_status_message, fchmod, fchown,
    format_local_backup_ts, fsync_dir, io_err_string, open_exclusive_nofollow, path_dir,
    strip_one_trailing_nl, which,
};

pub const DEFAULT_MAKEPKG_DROPIN: &str = "/etc/makepkg.conf.d/99-pacbolt.conf";
pub const MIN_PARALLEL_DOWNLOADS: i64 = 1;
pub const MAX_PARALLEL_DOWNLOADS: i64 = 32;

#[derive(Clone, Debug)]
pub struct Options {
    pub parallel_downloads: i64,
    pub cpus: usize,
    pub countries: String,
    pub countries_set: bool,
    pub with_tmpfs: bool,
    pub keep_debug: bool,
    pub disable_lto: bool,
    pub apply: bool,
    pub pacman_conf_path: String,
    pub makepkg_dropin_path: String,
    pub reflector_conf_path: String,
}

pub fn default_options(cpus: usize) -> Options {
    let cpus = if cpus == 0 { 4 } else { cpus };
    Options {
        parallel_downloads: 10,
        cpus,
        countries: String::new(),
        countries_set: false,
        with_tmpfs: false,
        keep_debug: false,
        disable_lto: false,
        apply: false,
        pacman_conf_path: "/etc/pacman.conf".to_string(),
        makepkg_dropin_path: DEFAULT_MAKEPKG_DROPIN.to_string(),
        reflector_conf_path: "/etc/xdg/reflector/reflector.conf".to_string(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct Change {
    pub path: String,
    pub summary: Vec<String>,
    pub old_body: String,
    pub new_body: String,
    pub diff: String,
    pub changed: bool,
    pub validator: String,
}

pub fn build_plan(opts: &Options) -> Result<Vec<Change>, String> {
    if opts.parallel_downloads < MIN_PARALLEL_DOWNLOADS
        || opts.parallel_downloads > MAX_PARALLEL_DOWNLOADS
    {
        return Err(format!(
            "--parallel must be between {} and {} (got {})",
            MIN_PARALLEL_DOWNLOADS, MAX_PARALLEL_DOWNLOADS, opts.parallel_downloads
        ));
    }
    validate_countries(&opts.countries, opts.countries_set)?;

    let mut changes = Vec::new();

    let body = fs::read_to_string(&opts.pacman_conf_path)
        .map_err(|e| format!("read {}: {}", opts.pacman_conf_path, io_err_string(&e)))?;
    let (next, summary) = patch_pacman_conf(&body, opts.parallel_downloads)
        .map_err(|e| format!("patch {}: {}", opts.pacman_conf_path, e))?;
    let mut ch = make_change(&opts.pacman_conf_path, &body, &next, summary);
    ch.validator = "pacman-conf".to_string();
    changes.push(ch);

    let drop_in_path = if opts.makepkg_dropin_path.is_empty() {
        DEFAULT_MAKEPKG_DROPIN.to_string()
    } else {
        opts.makepkg_dropin_path.clone()
    };
    let old_drop_in = match fs::read_to_string(&drop_in_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read {}: {}", drop_in_path, io_err_string(&e))),
    };
    let ccache = which("ccache").is_some();
    let (next_drop_in, m_summary) = render_makepkg_drop_in(
        opts.cpus,
        opts.with_tmpfs,
        !opts.keep_debug,
        opts.disable_lto,
        ccache,
    );
    let mut ch = make_change(&drop_in_path, &old_drop_in, &next_drop_in, m_summary);
    ch.validator = "bash-n".to_string();
    changes.push(ch);

    match fs::read_to_string(&opts.reflector_conf_path) {
        Ok(body) => {
            let (next, summary) = patch_reflector_conf(&body, &opts.countries);
            changes.push(make_change(
                &opts.reflector_conf_path,
                &body,
                &next,
                summary,
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "read {}: {}",
                opts.reflector_conf_path,
                io_err_string(&e)
            ))
        }
    }

    Ok(changes)
}

fn validate_countries(countries: &str, countries_set: bool) -> Result<(), String> {
    if countries
        .chars()
        .any(|c| c == '\r' || c == '\n' || c == '\0' || c.is_control())
    {
        return Err("--countries cannot contain newlines or control characters".to_string());
    }
    if countries.trim().is_empty() {
        if countries_set || !countries.is_empty() {
            return Err("--countries must not be empty".to_string());
        }
        return Ok(());
    }
    for raw in countries.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            return Err("--countries contains an empty country entry".to_string());
        }
        if token.starts_with('-') {
            return Err(format!(
                "invalid --countries token {:?}: must not start with '-'",
                token
            ));
        }
        if token.split_whitespace().any(|word| word.starts_with('-')) {
            return Err(format!(
                "invalid --countries token {:?}: must not contain a flag-like word starting with '-'",
                token
            ));
        }
        if token.contains("--") {
            return Err(format!(
                "invalid --countries token {:?}: flag injection not allowed",
                token
            ));
        }
        for c in token.chars() {
            if !(c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '\'')) {
                return Err(format!(
                    "invalid --countries token {:?}: contains disallowed character {:?}",
                    token, c
                ));
            }
        }
    }
    Ok(())
}

fn make_change(path: &str, old_body: &str, new_body: &str, summary: Vec<String>) -> Change {
    let changed = old_body != new_body;
    let diff = if changed {
        unified_diff(old_body, new_body, 2)
    } else {
        String::new()
    };
    Change {
        path: path.to_string(),
        summary,
        old_body: old_body.to_string(),
        new_body: new_body.to_string(),
        diff,
        changed,
        validator: String::new(),
    }
}

struct TempGuard {
    path: Option<PathBuf>,
}

impl TempGuard {
    fn new(p: PathBuf) -> Self {
        TempGuard { path: Some(p) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap()
    }

    fn disarm(&mut self) -> PathBuf {
        self.path.take().unwrap()
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn write_all_file(file: &mut File, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(data)?;
    file.flush()
}

fn close_checked(file: File) -> std::io::Result<()> {
    use std::os::unix::io::IntoRawFd;
    let fd = file.into_raw_fd();
    let rc = unsafe { libc::close(fd) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

struct StagedChange {
    path: String,
    dir: String,
    guard: TempGuard,
    mode: u32,
    orig_uid: Option<u32>,
    orig_gid: u32,
    existed: bool,
    old_body: String,
}

fn verify_target_unchanged(st: &StagedChange) -> Result<(), String> {
    match fs::symlink_metadata(&st.path) {
        Ok(info) => {
            if info.file_type().is_symlink() {
                return Err(format!("refusing to overwrite symlink {}", st.path));
            }
            if !st.existed {
                return Err(format!(
                    "refusing to overwrite {}: file appeared since plan",
                    st.path
                ));
            }
            let current = fs::read(&st.path)
                .map_err(|e| format!("read {}: {}", st.path, io_err_string(&e)))?;
            if current != st.old_body.as_bytes() {
                return Err(format!(
                    "refusing to overwrite {}: content changed since plan",
                    st.path
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if st.existed {
                return Err(format!(
                    "refusing to overwrite {}: file disappeared since plan",
                    st.path
                ));
            }
            Ok(())
        }
        Err(e) => Err(io_err_string(&e)),
    }
}

pub fn apply(changes: &[Change]) -> Result<Vec<String>, String> {
    let ts = format_local_backup_ts();
    let mut staged: Vec<StagedChange> = Vec::new();

    // Phase 1: stage and validate every change before touching any live file.
    for ch in changes {
        if !ch.changed {
            continue;
        }
        let dir = path_dir(&ch.path);
        create_dir_all_mode(Path::new(&dir), 0o755)
            .map_err(|e| format!("create dir {}: {}", dir, io_err_string(&e)))?;

        let mut mode: u32 = 0o644;
        let mut orig_uid: Option<u32> = None;
        let mut orig_gid: u32 = 0;
        let mut existed = false;
        match fs::symlink_metadata(&ch.path) {
            Ok(info) => {
                if info.file_type().is_symlink() {
                    return Err(format!("refusing to overwrite symlink {}", ch.path));
                }
                existed = true;
                mode = info.mode() & 0o777;
                orig_uid = Some(info.uid());
                orig_gid = info.gid();
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err_string(&e)),
        }
        if existed {
            let current = fs::read(&ch.path)
                .map_err(|e| format!("read {}: {}", ch.path, io_err_string(&e)))?;
            if current != ch.old_body.as_bytes() {
                return Err(format!(
                    "refusing to overwrite {}: content changed since plan",
                    ch.path
                ));
            }
        }

        let (mut tmp, tmp_path) = create_temp_file(Path::new(&dir), ".pacbolt-tune-", mode)
            .map_err(|e| format!("temp file for {}: {}", ch.path, io_err_string(&e)))?;
        let guard = TempGuard::new(tmp_path);

        if let Err(e) = write_all_file(&mut tmp, ch.new_body.as_bytes()) {
            drop(tmp);
            return Err(io_err_string(&e));
        }
        if let Err(e) = fchmod(&tmp, mode) {
            drop(tmp);
            return Err(io_err_string(&e));
        }
        if let (Some(uid), true) = (orig_uid, euid() == 0) {
            let _ = fchown(&tmp, uid, orig_gid);
        }
        if let Err(e) = tmp.sync_all() {
            drop(tmp);
            return Err(io_err_string(&e));
        }
        if let Err(e) = close_checked(tmp) {
            return Err(io_err_string(&e));
        }
        if let Err(v_err) = validate_temp_config(&ch.validator, &guard.path().to_string_lossy()) {
            return Err(format!("validation failed for {}: {}", ch.path, v_err));
        }
        staged.push(StagedChange {
            path: ch.path.clone(),
            dir,
            guard,
            mode,
            orig_uid,
            orig_gid,
            existed,
            old_body: ch.old_body.clone(),
        });
    }

    // Phase 2: fail before any write if any target changed since the plan was read.
    for st in &staged {
        verify_target_unchanged(st)?;
    }

    // Phase 3: create all backups before renaming any staged file.
    let mut backups: Vec<String> = Vec::new();
    for st in &staged {
        if !st.existed {
            continue;
        }
        let backup_path = format!("{}.pacbolt-{}.bak", st.path, ts);
        let backup_file_path = Path::new(&backup_path);
        let outcome: Result<(), String> = (|| {
            let mut bf = open_exclusive_nofollow(backup_file_path, 0o600)
                .map_err(|e| format!("backup {}: {}", st.path, io_err_string(&e)))?;
            let _ = fchmod(&bf, st.mode);
            write_all_file(&mut bf, st.old_body.as_bytes())
                .map_err(|e| format!("write backup {}: {}", backup_path, io_err_string(&e)))?;
            if let Some(uid) = st.orig_uid {
                if euid() == 0 {
                    let _ = fchown(&bf, uid, st.orig_gid);
                }
            }
            bf.sync_all()
                .map_err(|e| format!("backup sync {}: {}", backup_path, io_err_string(&e)))?;
            close_checked(bf)
                .map_err(|e| format!("backup close {}: {}", backup_path, io_err_string(&e)))
        })();
        if let Err(e) = outcome {
            for b in &backups {
                let _ = fs::remove_file(b);
            }
            return Err(e);
        }
        backups.push(backup_path);
    }

    // Phase 4: re-check, then atomically rename each staged temp into place.
    for mut st in staged {
        verify_target_unchanged(&st)?;
        let tmp_name = st.guard.disarm();
        if let Err(e) = fs::rename(&tmp_name, &st.path) {
            let _ = fs::remove_file(&tmp_name);
            return Err(io_err_string(&e));
        }
        fsync_dir(Path::new(&st.dir));
    }
    Ok(backups)
}

fn validate_temp_config(validator: &str, tmp_path: &str) -> Result<(), String> {
    match validator {
        "pacman-conf" => {
            if which("pacman-conf").is_none() {
                return Ok(());
            }
            let out = Command::new("pacman-conf")
                .args(["--config", tmp_path, "ParallelDownloads"])
                .output()
                .map_err(|e| format!("pacman-conf check: {}", e))?;
            if !out.status.success() {
                let combined = combined_output(&out);
                return Err(format!(
                    "pacman-conf check: {} ({})",
                    exit_status_message(out.status),
                    combined.trim()
                ));
            }
        }
        "bash-n" => {
            if which("bash").is_none() {
                return Ok(());
            }
            let out = Command::new("bash")
                .args(["-n", tmp_path])
                .output()
                .map_err(|e| format!("bash -n syntax check: {}", e))?;
            if !out.status.success() {
                let combined = combined_output(&out);
                return Err(format!(
                    "bash -n syntax check: {} ({})",
                    exit_status_message(out.status),
                    combined.trim()
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

fn combined_output(out: &std::process::Output) -> String {
    let mut v = out.stdout.clone();
    v.extend_from_slice(&out.stderr);
    String::from_utf8_lossy(&v).into_owned()
}

pub fn render_makepkg_drop_in(
    cpus: usize,
    with_tmpfs: bool,
    disable_debug: bool,
    disable_lto: bool,
    enable_ccache: bool,
) -> (String, Vec<String>) {
    let cpus = if cpus == 0 { 4 } else { cpus };
    let mut b = String::new();
    let mut summary = Vec::new();
    b.push_str("# Managed by pacbolt (safe drop-in override; remove this file to revert)\n");
    b.push_str(&format!("MAKEFLAGS=\"-j{}\"\n", cpus));
    summary.push(format!("Enable parallel builds (MAKEFLAGS=\"-j{}\")", cpus));
    b.push_str("PKGEXT='.pkg.tar'\n");
    summary.push("Skip archive compression for local AUR installs (PKGEXT='.pkg.tar')".to_string());
    if with_tmpfs {
        b.push_str("BUILDDIR=\"${XDG_RUNTIME_DIR:-/tmp/makepkg-${USER}}/makepkg\"\n");
        summary.push("Build AUR packages in per-user RAM tmpfs (BUILDDIR)".to_string());
    }
    if disable_debug {
        b.push_str("OPTIONS+=(!debug)\n");
        summary.push("Disable -debug symbol package generation (OPTIONS+=(!debug))".to_string());
    }
    if disable_lto {
        b.push_str("OPTIONS+=(!lto)\n");
        summary.push("Disable LTO for faster AUR linking (OPTIONS+=(!lto))".to_string());
    }
    if enable_ccache {
        b.push_str("BUILDENV+=(ccache)\n");
        summary.push("Enable ccache compiler caching (BUILDENV+=(ccache))".to_string());
    }
    (b, summary)
}

fn normalize_crlf_if_needed(original: &str, next: String) -> String {
    if !original.contains("\r\n") {
        return next;
    }
    let mut out = String::with_capacity(next.len() + 16);
    let mut prev = '\0';
    for ch in next.chars() {
        if ch == '\n' && prev != '\r' {
            out.push('\r');
        }
        out.push(ch);
        prev = ch;
    }
    out
}

fn join_preserve_nl(lines: &[String], trailing_nl: bool) -> String {
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    out
}

pub fn patch_pacman_conf(content: &str, parallel: i64) -> Result<(String, Vec<String>), String> {
    if !(MIN_PARALLEL_DOWNLOADS..=MAX_PARALLEL_DOWNLOADS).contains(&parallel) {
        return Err(format!(
            "parallel must be in [{}, {}]",
            MIN_PARALLEL_DOWNLOADS, MAX_PARALLEL_DOWNLOADS
        ));
    }
    let target = format!("ParallelDownloads = {}", parallel);
    let has_trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = strip_one_trailing_nl(content)
        .split('\n')
        .map(|s| s.to_string())
        .collect();

    let mut opt_start: Option<usize> = None;
    let mut opt_end: usize = lines.len();
    let mut in_options = false;
    for (i, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed == "[options]" {
                opt_start = Some(i);
                in_options = true;
            } else if in_options {
                opt_end = i;
                break;
            }
        }
    }
    let opt_start = match opt_start {
        Some(i) => i,
        None => return Err("missing [options] section in pacman.conf".to_string()),
    };

    let mut summary = Vec::new();

    // Pass 1: last active ParallelDownloads inside [options].
    let mut active_idx: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().take(opt_end).skip(opt_start + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(eq) = trimmed.find('=') {
            if trimmed[..eq].trim() == "ParallelDownloads" {
                active_idx = Some(i);
            }
        }
    }
    if let Some(idx) = active_idx {
        if lines[idx].trim() != target {
            lines[idx] = target.clone();
            summary.push(format!("Set {}", target));
        }
        let next = normalize_crlf_if_needed(content, join_preserve_nl(&lines, has_trailing_nl));
        return Ok((next, summary));
    }

    // Pass 2: uncomment `#ParallelDownloads = ...`.
    for i in (opt_start + 1)..opt_end {
        let trimmed = lines[i].trim();
        if !trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.trim_start_matches('#').trim();
        if let Some(eq) = body.find('=') {
            if body[..eq].trim() == "ParallelDownloads" {
                lines[i] = target.clone();
                summary.push(format!("Enable {}", target));
                let next =
                    normalize_crlf_if_needed(content, join_preserve_nl(&lines, has_trailing_nl));
                return Ok((next, summary));
            }
        }
    }

    // Pass 3: insert before end of [options], trimming trailing blank lines.
    let mut insert_at = opt_end;
    while insert_at > opt_start + 1 && lines[insert_at - 1].trim().is_empty() {
        insert_at -= 1;
    }
    lines.insert(insert_at, target.clone());
    summary.push(format!("Add {}", target));
    let next = normalize_crlf_if_needed(content, join_preserve_nl(&lines, has_trailing_nl));
    Ok((next, summary))
}

struct DesiredFlag {
    flag: &'static str,
    short: &'static str,
    val: String,
    quote: bool,
    note: String,
}

struct ShellToken {
    start: usize,
    end: usize,
    text: String,
}

fn split_comment_span(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if c == b'#'
            && !in_single
            && !in_double
            && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t')
        {
            return (&line[..i], &line[i..]);
        }
        i += 1;
    }
    (line, "")
}

fn shell_tokens_with_spans(code: &str) -> Vec<ShellToken> {
    let bytes = code.as_bytes();
    let mut tokens = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut start: Option<usize> = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if in_single {
            if c == b'\'' {
                in_single = false;
                i += 1;
                continue;
            }
            cur.push(c);
            i += 1;
            continue;
        }
        if in_double {
            if c == b'\\' && i + 1 < bytes.len() {
                let next = bytes[i + 1];
                if matches!(next, b'\\' | b'"' | b'$' | b'`') {
                    cur.push(next);
                    i += 2;
                    continue;
                }
            }
            if c == b'"' {
                in_double = false;
                i += 1;
                continue;
            }
            cur.push(c);
            i += 1;
            continue;
        }
        match c {
            b'\\' if i + 1 < bytes.len() => {
                if start.is_none() {
                    start = Some(i);
                }
                cur.push(bytes[i + 1]);
                i += 2;
            }
            b'\'' => {
                if start.is_none() {
                    start = Some(i);
                }
                in_single = true;
                i += 1;
            }
            b'"' => {
                if start.is_none() {
                    start = Some(i);
                }
                in_double = true;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                if let Some(s) = start.take() {
                    tokens.push(ShellToken {
                        start: s,
                        end: i,
                        text: String::from_utf8_lossy(&cur).into_owned(),
                    });
                    cur.clear();
                }
                i += 1;
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
                cur.push(c);
                i += 1;
            }
        }
    }
    if let Some(s) = start {
        tokens.push(ShellToken {
            start: s,
            end: bytes.len(),
            text: String::from_utf8_lossy(&cur).into_owned(),
        });
    }
    tokens
}

fn reflector_desired_match<'a>(
    desired: &'a [DesiredFlag],
    text: &str,
) -> Option<(&'a DesiredFlag, bool)> {
    for d in desired {
        if text == d.flag || (!d.short.is_empty() && text == d.short) {
            return Some((d, false));
        }
        let long_eq = format!("{}=", d.flag);
        if text.starts_with(&long_eq) {
            return Some((d, true));
        }
        if !d.short.is_empty() {
            let short_eq = format!("{}=", d.short);
            if text.starts_with(&short_eq) {
                return Some((d, true));
            }
        }
    }
    None
}

pub fn patch_reflector_conf(content: &str, countries: &str) -> (String, Vec<String>) {
    let has_trailing_nl = content.ends_with('\n') || content.is_empty();
    let mut raw_lines: Vec<String> = strip_one_trailing_nl(content)
        .split('\n')
        .map(|s| s.to_string())
        .collect();

    let mut desired: Vec<DesiredFlag> = vec![
        DesiredFlag {
            flag: "--save",
            short: "",
            val: "/etc/pacman.d/mirrorlist".to_string(),
            quote: false,
            note: "Set --save /etc/pacman.d/mirrorlist".to_string(),
        },
        DesiredFlag {
            flag: "--protocol",
            short: "-p",
            val: "https".to_string(),
            quote: false,
            note: "Set --protocol https".to_string(),
        },
        DesiredFlag {
            flag: "--latest",
            short: "-l",
            val: "30".to_string(),
            quote: false,
            note: "Set --latest 30".to_string(),
        },
        DesiredFlag {
            flag: "--number",
            short: "-n",
            val: "15".to_string(),
            quote: false,
            note: "Set --number 15".to_string(),
        },
        DesiredFlag {
            flag: "--sort",
            short: "",
            val: "rate".to_string(),
            quote: false,
            note: "Set --sort rate".to_string(),
        },
    ];
    let countries = countries.trim();
    if !countries.is_empty() {
        desired.push(DesiredFlag {
            flag: "--country",
            short: "-c",
            val: countries.to_string(),
            quote: true,
            note: format!("Set --country {}", countries),
        });
    }

    let mut summary = Vec::new();
    let mut found: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    let mut noted: std::collections::HashSet<&'static str> = std::collections::HashSet::new();

    for raw in raw_lines.iter_mut() {
        let next_line = {
            let (code, comment) = split_comment_span(raw);
            let tokens = shell_tokens_with_spans(code);
            if tokens.is_empty() {
                None
            } else {
                let mut replacements: Vec<(usize, usize, String)> = Vec::new();
                let mut i = 0usize;
                while i < tokens.len() {
                    let tok = &tokens[i];
                    if let Some((d, inline_val)) = reflector_desired_match(&desired, &tok.text) {
                        found.insert(d.flag);
                        let formatted = format_reflector_line(d.flag, &d.val, d.quote);
                        if inline_val {
                            if tok.text != formatted {
                                replacements.push((tok.start, tok.end, formatted));
                                if noted.insert(d.flag) {
                                    summary.push(d.note.clone());
                                }
                            }
                            i += 1;
                            continue;
                        }
                        let has_val = i + 1 < tokens.len() && !tokens[i + 1].text.starts_with('-');
                        let end = if has_val { tokens[i + 1].end } else { tok.end };
                        if code[tok.start..end].trim() != formatted {
                            replacements.push((tok.start, end, formatted));
                            if noted.insert(d.flag) {
                                summary.push(d.note.clone());
                            }
                        }
                        i += if has_val { 2 } else { 1 };
                    } else {
                        i += 1;
                    }
                }
                if replacements.is_empty() {
                    None
                } else {
                    let mut rebuilt = code.to_string();
                    for (start, end, formatted) in replacements.into_iter().rev() {
                        rebuilt.replace_range(start..end, &formatted);
                    }
                    Some(format!("{}{}", rebuilt, comment))
                }
            }
        };
        if let Some(line) = next_line {
            *raw = line;
        }
    }

    for d in &desired {
        if !found.contains(d.flag) {
            raw_lines.push(format_reflector_line(d.flag, &d.val, d.quote));
            summary.push(d.note.clone());
        }
    }

    let next = normalize_crlf_if_needed(content, join_preserve_nl(&raw_lines, has_trailing_nl));
    if next == content {
        return (content.to_string(), Vec::new());
    }
    (next, summary)
}

fn format_reflector_line(flag: &str, val: &str, quote_if_space: bool) -> String {
    if quote_if_space && val.contains([' ', '\t', '\'']) {
        let escaped = val.replace('\'', "'\\''");
        format!("{} '{}'", flag, escaped)
    } else {
        format!("{} {}", flag, val)
    }
}

fn split_lines_for_diff(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    strip_one_trailing_nl(s)
        .split('\n')
        .map(|x| x.to_string())
        .collect()
}

pub fn unified_diff(old_body: &str, new_body: &str, ctx_lines: usize) -> String {
    if old_body == new_body {
        return String::new();
    }
    let old_lines = split_lines_for_diff(old_body);
    let new_lines = split_lines_for_diff(new_body);
    let n = old_lines.len();
    let m = new_lines.len();

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            if old_lines[i] == new_lines[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                dp[i][j] = dp[i + 1][j];
            } else {
                dp[i][j] = dp[i][j + 1];
            }
        }
    }

    struct Op {
        kind: char,
        text: String,
        old_l: usize,
        new_l: usize,
    }
    let mut ops: Vec<Op> = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n || j < m {
        if i < n && j < m && old_lines[i] == new_lines[j] {
            ops.push(Op {
                kind: ' ',
                text: old_lines[i].clone(),
                old_l: i + 1,
                new_l: j + 1,
            });
            i += 1;
            j += 1;
        } else if i < n && (j == m || dp[i + 1][j] >= dp[i][j + 1]) {
            ops.push(Op {
                kind: '-',
                text: old_lines[i].clone(),
                old_l: i + 1,
                new_l: j + 1,
            });
            i += 1;
        } else {
            ops.push(Op {
                kind: '+',
                text: new_lines[j].clone(),
                old_l: i + 1,
                new_l: j + 1,
            });
            j += 1;
        }
    }

    let mut keep = vec![false; ops.len()];
    for (idx, o) in ops.iter().enumerate() {
        if o.kind != ' ' {
            let lo = idx.saturating_sub(ctx_lines);
            let hi = (idx + ctx_lines).min(ops.len() - 1);
            for flag in &mut keep[lo..=hi] {
                *flag = true;
            }
        }
    }

    let mut out = String::new();
    let mut idx = 0usize;
    while idx < ops.len() {
        if !keep[idx] {
            idx += 1;
            continue;
        }
        let start = idx;
        let old_start = ops[start].old_l;
        let new_start = ops[start].new_l;
        let mut old_cnt = 0usize;
        let mut new_cnt = 0usize;
        while idx < ops.len() && keep[idx] {
            match ops[idx].kind {
                ' ' => {
                    old_cnt += 1;
                    new_cnt += 1;
                }
                '-' => old_cnt += 1,
                '+' => new_cnt += 1,
                _ => {}
            }
            idx += 1;
        }
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_start, old_cnt, new_start, new_cnt
        ));
        for op in &ops[start..idx] {
            out.push(op.kind);
            out.push_str(&op.text);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "pacbolt-tune-test-{}-{}-{}",
            tag,
            std::process::id(),
            crate::util::now_unix_duration().as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn pacman_patcher_safety_and_diff() {
        let raw = [
            "[options]",
            "# ParallelDownloads controls how many streams pacman opens",
            "#ParallelDownloads = 3",
            "ParallelDownloads = 5",
            "",
            "[core]",
            "Include = /etc/pacman.d/mirrorlist",
        ]
        .join("\n")
            + "\n";
        let (patched, summary) = patch_pacman_conf(&raw, 12).unwrap();
        assert_eq!(summary.len(), 1);
        assert!(patched.contains("# ParallelDownloads controls"));
        assert!(patched.contains("\nParallelDownloads = 12\n"));
        assert_eq!(patched.matches("\nParallelDownloads =").count(), 1);
        assert!(patch_pacman_conf("[core]\nServer = https://x\n", 10).is_err());
    }

    #[test]
    fn pacman_patcher_uncomment_insert_and_crlf() {
        let raw = "[options]\r\n#ParallelDownloads = 3\r\n[core]\r\n";
        let (patched, summary) = patch_pacman_conf(raw, 10).unwrap();
        assert_eq!(summary, vec!["Enable ParallelDownloads = 10"]);
        assert_eq!(patched, "[options]\r\nParallelDownloads = 10\r\n[core]\r\n");

        let raw = "[options]\nCheckSpace\n\n[core]\n";
        let (patched, summary) = patch_pacman_conf(raw, 8).unwrap();
        assert_eq!(summary, vec!["Add ParallelDownloads = 8"]);
        assert_eq!(
            patched,
            "[options]\nCheckSpace\nParallelDownloads = 8\n\n[core]\n"
        );
    }

    #[test]
    fn reflector_patcher_preserves_comments_and_quotes() {
        let rf_raw = "# Custom header\n--ipv4\n--age 12\n--latest 5\n--sort age\n";
        let (rf_next, _) = patch_reflector_conf(rf_raw, "United States,Germany");
        for want in [
            "# Custom header",
            "--ipv4",
            "--age 12",
            "--sort rate",
            "--country 'United States,Germany'",
        ] {
            assert!(rf_next.contains(want), "missing {} in {}", want, rf_next);
        }
        // CRLF preservation
        let crlf = "--sort age\r\n# note\r\n";
        let (fixed, _) = patch_reflector_conf(crlf, "");
        assert!(fixed.contains("--sort rate\r\n"));
        assert!(fixed.ends_with("\r\n"));
    }

    #[test]
    fn drop_in_render_and_diff_reorder() {
        let (drop_in, m_sum) = render_makepkg_drop_in(16, true, true, true, true);
        for want in [
            "MAKEFLAGS=\"-j16\"",
            "PKGEXT='.pkg.tar'",
            "OPTIONS+=(!debug)",
            "OPTIONS+=(!lto)",
            "BUILDENV+=(ccache)",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(drop_in.contains(want), "missing {} in {}", want, drop_in);
        }
        assert_eq!(m_sum.len(), 6);
        let diff = unified_diff("a\nb\n", "b\na\n", 1);
        assert!(!diff.is_empty() && diff.contains("@@"));
        assert_eq!(unified_diff("", "x\n", 2), "@@ -1,0 +1,1 @@\n+x\n");
    }

    #[test]
    fn apply_preserves_mode_backup_and_refuses_symlink() {
        let dir = temp_dir("apply");
        let target = dir.join("reflector.conf");
        fs::write(&target, "--sort age\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let ch = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: "--sort age\n".to_string(),
            new_body: "--sort rate\n".to_string(),
            changed: true,
            ..Default::default()
        };
        let backups = apply(&[ch]).unwrap();
        assert_eq!(backups.len(), 1);
        let meta = fs::metadata(&target).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o640);
        assert_eq!(fs::read_to_string(&target).unwrap(), "--sort rate\n");
        assert!(fs::read_to_string(&backups[0]).unwrap() == "--sort age\n");

        let link = dir.join("symlink.conf");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let ch = Change {
            path: link.to_string_lossy().into_owned(),
            old_body: "a".to_string(),
            new_body: "b".to_string(),
            changed: true,
            ..Default::default()
        };
        assert!(apply(&[ch]).is_err());
    }

    #[test]
    fn apply_validation_failure_cleans_temp() {
        let dir = temp_dir("validate");
        let target = dir.join("bad.conf");
        fs::write(&target, "old\n").unwrap();
        let ch = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: "old\n".to_string(),
            new_body: "if then fi (\n".to_string(),
            changed: true,
            validator: "bash-n".to_string(),
            ..Default::default()
        };
        let res = apply(&[ch]);
        if which("bash").is_some() {
            assert!(res.is_err());
            // Original file untouched, no temp leftovers
            assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
            let leftovers: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".pacbolt-tune-"))
                .collect();
            assert!(leftovers.is_empty());
        }
        let _ = writeln!(std::io::sink());
    }

    #[test]
    fn empty_reflector_and_already_tuned_cases() {
        let (next, summary) = patch_reflector_conf("", "");
        assert_eq!(summary.len(), 5);
        assert!(next.starts_with("\n--save /etc/pacman.d/mirrorlist\n"));
        assert!(next.ends_with('\n'));

        let tuned = "--save /etc/pacman.d/mirrorlist\n--protocol https\n--latest 30\n--number 15\n--sort rate\n";
        let (same, summary) = patch_reflector_conf(tuned, "");
        assert_eq!(same, tuned);
        assert!(summary.is_empty());

        let (next, summary) = patch_pacman_conf("[options]\n", 4).unwrap();
        assert_eq!(summary, vec!["Add ParallelDownloads = 4"]);
        assert_eq!(next, "[options]\nParallelDownloads = 4\n");

        let (next, summary) = patch_pacman_conf("[options]\n#ParallelDownloads = 8\n", 8).unwrap();
        assert_eq!(summary, vec!["Enable ParallelDownloads = 8"]);
        assert_eq!(next, "[options]\nParallelDownloads = 8\n");
    }

    #[test]
    fn countries_validation_rejects_injection_and_accepts_real_names() {
        for ok in [
            "US",
            "United States",
            "India,Singapore,Japan",
            "Côte d'Ivoire",
            "O'Brien",
        ] {
            assert_eq!(validate_countries(ok, true), Ok(()), "should accept {}", ok);
        }
        assert_eq!(validate_countries("", false), Ok(()));
        for bad in [
            "",
            ",",
            "-US",
            "US;id",
            "US --protocol http",
            "US -p http",
            "US`id",
        ] {
            assert!(
                validate_countries(bad, true).is_err(),
                "should reject {:?}",
                bad
            );
        }
        assert!(
            validate_countries("US;id", false).is_err(),
            "programmatic non-empty countries must still be validated"
        );
        assert_eq!(
            validate_countries("India\nGermany", true),
            Err("--countries cannot contain newlines or control characters".to_string())
        );
    }

    #[test]
    fn build_plan_validates_countries_without_explicit_flag_set() {
        let mut opts = default_options(4);
        opts.countries = "US;id".to_string();
        opts.countries_set = false;
        let err = build_plan(&opts).unwrap_err();
        assert!(err.contains("--countries"), "err={}", err);
    }

    #[test]
    fn reflector_apostrophe_escaping_and_short_flag_canonicalization() {
        let raw = "-c 'Old,Land' -l 5 -p http --save /old --sort age\n";
        let (patched, summary) = patch_reflector_conf(raw, "O'Brien Land,US");
        assert_eq!(
            patched,
            "--country 'O'\\''Brien Land,US' --latest 30 --protocol https --save /etc/pacman.d/mirrorlist --sort rate\n--number 15\n"
        );
        assert!(summary.iter().any(|s| s.contains("O'Brien Land,US")));
        assert_eq!(
            format_reflector_line("--country", "O'Brien", true),
            "--country 'O'\\''Brien'"
        );
        let (patched, _) = patch_reflector_conf("--sort age\n", "O'Brien");
        assert!(
            patched.contains("--country 'O'\\''Brien'"),
            "patched={}",
            patched
        );
    }

    #[test]
    fn reflector_patch_preserves_sibling_flag_and_inline_comment() {
        let input = "--sort age --ipv4 # keep-me\n";
        let (out, _) = patch_reflector_conf(input, "");
        assert_eq!(out.lines().next().unwrap(), "--sort rate --ipv4 # keep-me");
        assert!(out.contains("--ipv4"));
        assert!(out.contains("keep-me"));

        let mixed = "--sort age --ipv4 --age 12 # keep-me\n";
        let (out, _) = patch_reflector_conf(mixed, "");
        assert_eq!(
            out.lines().next().unwrap(),
            "--sort rate --ipv4 --age 12 # keep-me"
        );
        let (out, _) = patch_reflector_conf("--sort=age --ipv4 # keep-me\n", "");
        assert_eq!(out.lines().next().unwrap(), "--sort rate --ipv4 # keep-me");
    }

    #[test]
    fn unified_diff_multiple_hunks_and_edge_bodies() {
        // Adjacent context ranges merge into a single hunk.
        let d = unified_diff("a\nb\nc\nd\ne\n", "a\nB\nc\nd\nE\n", 1);
        assert_eq!(d.matches("@@ -").count(), 1, "{}", d);
        assert!(d.contains("-b\n+B\n"));
        assert!(d.contains("-e\n+E\n"));
        // A kept-line gap splits into two hunks.
        let d2 = unified_diff("a\nb\nc\nd\ne\nf\ng\n", "a\nB\nc\nd\ne\nF\ng\n", 1);
        assert_eq!(d2.matches("@@ -").count(), 2, "{}", d2);
        assert!(d2.contains("-b\n+B\n"));
        assert!(d2.contains("-f\n+F\n"));
        assert_eq!(unified_diff("x\n", "x\n", 2), "");
        // Same split lines but trailing-newline-only difference produces no ops.
        assert_eq!(unified_diff("a", "a\n", 2), "");
        let d3 = unified_diff("a", "a\nb", 2);
        assert!(d3.contains("@@"));
        assert!(d3.contains("+b"));
    }

    #[test]
    fn apply_pacman_conf_validation_rejects_invalid_and_accepts_valid() {
        if which("pacman-conf").is_none() {
            return;
        }
        let dir = temp_dir("validate-pc");
        let target = dir.join("pacman.conf");
        let old = "[options]\nParallelDownloads = 5\n";
        fs::write(&target, old).unwrap();
        let bad = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: old.to_string(),
            new_body: "[options]\nParallelDownloads = nope\n".to_string(),
            changed: true,
            validator: "pacman-conf".to_string(),
            ..Default::default()
        };
        let err = apply(&[bad]).unwrap_err();
        assert!(err.contains("validation failed"), "err={}", err);
        assert_eq!(fs::read_to_string(&target).unwrap(), old);
        assert!(!fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".pacbolt-tune-")
        }));

        let good = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: old.to_string(),
            new_body: "[options]\nParallelDownloads = 10\n".to_string(),
            changed: true,
            validator: "pacman-conf".to_string(),
            ..Default::default()
        };
        let backups = apply(&[good]).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "[options]\nParallelDownloads = 10\n"
        );
    }

    #[test]
    fn apply_backup_preserves_original_mode() {
        let dir = temp_dir("apply-mode");
        let target = dir.join("conf");
        fs::write(&target, "old\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let ch = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: "old\n".to_string(),
            new_body: "new\n".to_string(),
            changed: true,
            ..Default::default()
        };
        let backups = apply(&[ch]).unwrap();
        let meta = fs::metadata(&backups[0]).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o640);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o640);
    }

    #[test]
    fn apply_two_phase_leaves_first_file_untouched_on_second_validation_failure() {
        if which("bash").is_none() {
            return;
        }
        let dir = temp_dir("two-phase");
        let good_path = dir.join("good.conf");
        let bad_path = dir.join("bad.conf");
        fs::write(&good_path, "old-good\n").unwrap();
        fs::write(&bad_path, "old-bad\n").unwrap();
        let changes = vec![
            Change {
                path: good_path.to_string_lossy().into_owned(),
                old_body: "old-good\n".to_string(),
                new_body: "new-good\n".to_string(),
                changed: true,
                ..Default::default()
            },
            Change {
                path: bad_path.to_string_lossy().into_owned(),
                old_body: "old-bad\n".to_string(),
                new_body: "if then fi (\n".to_string(),
                changed: true,
                validator: "bash-n".to_string(),
                ..Default::default()
            },
        ];
        let err = apply(&changes).unwrap_err();
        assert!(err.contains("validation failed"), "err={}", err);
        // First file must NOT have been modified; no backups or temps left.
        assert_eq!(fs::read_to_string(&good_path).unwrap(), "old-good\n");
        assert_eq!(fs::read_to_string(&bad_path).unwrap(), "old-bad\n");
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with(".pacbolt-tune-")),
            "{:?}",
            names
        );
        assert!(!names.iter().any(|n| n.contains(".bak")), "{:?}", names);
    }

    #[test]
    fn apply_refuses_concurrent_edit_without_backup() {
        let dir = temp_dir("concurrent");
        let target = dir.join("conf");
        fs::write(&target, "edited-by-someone-else\n").unwrap();
        let ch = Change {
            path: target.to_string_lossy().into_owned(),
            old_body: "original-planned\n".to_string(),
            new_body: "new\n".to_string(),
            changed: true,
            ..Default::default()
        };
        let err = apply(&[ch]).unwrap_err();
        assert!(err.contains("content changed since plan"), "err={}", err);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "edited-by-someone-else\n"
        );
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.contains(".bak")), "{:?}", names);
    }
}
