use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NS_PER_US: i64 = 1_000;
pub const NS_PER_MS: i64 = 1_000_000;
pub const NS_PER_SEC: i64 = 1_000_000_000;
pub const NS_PER_MIN: i64 = 60 * NS_PER_SEC;
pub const NS_PER_HOUR: i64 = 60 * NS_PER_MIN;

static SIGNALED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(sig: libc::c_int) {
    if SIGNALED.swap(true, AtomicOrdering::SeqCst) {
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

pub fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as usize);
        libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
    }
}

pub fn signal_cancelled() -> bool {
    SIGNALED.load(AtomicOrdering::SeqCst)
}

#[derive(Clone)]
pub struct Cancel {
    own: Arc<AtomicBool>,
    linked: Option<Arc<AtomicBool>>,
    deadline: Option<Instant>,
}

impl Cancel {
    pub fn new() -> Self {
        Cancel {
            own: Arc::new(AtomicBool::new(false)),
            linked: None,
            deadline: None,
        }
    }

    pub fn with_deadline(d: Duration) -> Self {
        Cancel {
            own: Arc::new(AtomicBool::new(false)),
            linked: None,
            deadline: Some(Instant::now() + d),
        }
    }

    pub fn child(&self) -> Self {
        Cancel {
            own: Arc::new(AtomicBool::new(false)),
            linked: Some(self.own.clone()),
            deadline: self.deadline,
        }
    }

    pub fn cancel(&self) {
        self.own.store(true, AtomicOrdering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.own.load(AtomicOrdering::SeqCst)
            || self
                .linked
                .as_ref()
                .map(|l| l.load(AtomicOrdering::SeqCst))
                .unwrap_or(false)
            || signal_cancelled()
            || self.deadline.map(|d| Instant::now() >= d).unwrap_or(false)
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    Canceled,
    Io(String),
}

impl CommandError {
    pub fn into_message(self) -> String {
        match self {
            CommandError::Canceled => "context canceled".to_string(),
            CommandError::Io(msg) => msg,
        }
    }
}

pub fn configure_process_group(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn kill_process_group(pid: libc::pid_t, sig: libc::c_int) {
    if pid > 0 {
        unsafe {
            libc::kill(-pid, sig);
            libc::kill(pid, sig);
        }
    }
}

fn process_group_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(-pid, 0) == 0 } {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn wait_process_group_gone(pid: libc::pid_t, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while process_group_alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

struct PipeDrains {
    out_thread: Option<thread::JoinHandle<Vec<u8>>>,
    err_thread: Option<thread::JoinHandle<Vec<u8>>>,
    out_done: Arc<AtomicBool>,
    err_done: Arc<AtomicBool>,
}

impl PipeDrains {
    fn both_done(&self) -> bool {
        self.out_done.load(AtomicOrdering::SeqCst) && self.err_done.load(AtomicOrdering::SeqCst)
    }

    fn join_finished(&mut self) -> (Vec<u8>, Vec<u8>) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        if self.out_done.load(AtomicOrdering::SeqCst) {
            if let Some(h) = self.out_thread.take() {
                stdout = h.join().unwrap_or_default();
            }
        }
        if self.err_done.load(AtomicOrdering::SeqCst) {
            if let Some(h) = self.err_thread.take() {
                stderr = h.join().unwrap_or_default();
            }
        }
        (stdout, stderr)
    }

    // Kill surviving group members (minus `-pid` only: the leader is already reaped),
    // then join completed drains and detach any still blocked on an escaped fd holder.
    fn cancel_and_drain(&mut self, pid: libc::pid_t, pgid_isolated: bool) {
        if pgid_isolated && pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        while !self.both_done() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        if !self.both_done() {
            if pgid_isolated && pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            let deadline = Instant::now() + Duration::from_millis(250);
            while !self.both_done() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.join_finished();
    }

    fn wait_after_leader(
        &mut self,
        cancel: &Cancel,
        pid: libc::pid_t,
        pgid_isolated: bool,
    ) -> Result<(Vec<u8>, Vec<u8>), CommandError> {
        loop {
            if cancel.is_cancelled() {
                self.cancel_and_drain(pid, pgid_isolated);
                return Err(CommandError::Canceled);
            }
            if self.both_done() {
                return Ok(self.join_finished());
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
}

pub fn terminate_child_process_group(
    child: &mut Child,
    pid: libc::pid_t,
    pgid_isolated: bool,
    grace: Duration,
) {
    let send = |sig: libc::c_int| {
        if pid <= 0 {
            return;
        }
        if pgid_isolated {
            kill_process_group(pid, sig);
        } else {
            unsafe {
                libc::kill(pid, sig);
            }
        }
    };
    send(libc::SIGTERM);
    let deadline = Instant::now() + grace;
    let mut exited = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
    if !exited {
        send(libc::SIGKILL);
        let _ = child.wait();
        if pgid_isolated && pid > 0 {
            wait_process_group_gone(pid, Duration::from_millis(100));
        }
    } else if pgid_isolated && pid > 0 && process_group_alive(pid) {
        let deadline = Instant::now() + Duration::from_millis(50);
        while process_group_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if process_group_alive(pid) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            wait_process_group_gone(pid, Duration::from_millis(100));
        }
    }
}

pub fn wait_child_cancelable(
    cancel: &Cancel,
    child: &mut Child,
    pgid_isolated: bool,
) -> Result<ExitStatus, CommandError> {
    let pid = child.id() as libc::pid_t;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) => {
                if cancel.is_cancelled() {
                    terminate_child_process_group(
                        child,
                        pid,
                        pgid_isolated,
                        Duration::from_millis(250),
                    );
                    return Err(CommandError::Canceled);
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                terminate_child_process_group(
                    child,
                    pid,
                    pgid_isolated,
                    Duration::from_millis(250),
                );
                return Err(CommandError::Io(e.to_string()));
            }
        }
    }
}

pub fn run_command_output_cancelable(
    cancel: &Cancel,
    mut cmd: Command,
) -> Result<Output, CommandError> {
    if cancel.is_cancelled() {
        return Err(CommandError::Canceled);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| CommandError::Io(e.to_string()))?;
    let pid = child.id() as libc::pid_t;
    let out_done = Arc::new(AtomicBool::new(false));
    let err_done = Arc::new(AtomicBool::new(false));
    let out_done_thread = out_done.clone();
    let err_done_thread = err_done.clone();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        out_done_thread.store(true, AtomicOrdering::SeqCst);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        err_done_thread.store(true, AtomicOrdering::SeqCst);
        buf
    });
    let mut drains = PipeDrains {
        out_thread: Some(out_thread),
        err_thread: Some(err_thread),
        out_done,
        err_done,
    };
    let wait_res = wait_child_cancelable(cancel, &mut child, true);
    match wait_res {
        Ok(status) => {
            let (stdout, stderr) = drains.wait_after_leader(cancel, pid, true)?;
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(e) => {
            drains.cancel_and_drain(pid, true);
            Err(e)
        }
    }
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn num_cpus() -> usize {
    let mut set = [0u64; 16];
    let size = std::mem::size_of_val(&set);
    let n = unsafe { libc::sched_getaffinity(0, size, set.as_mut_ptr() as *mut libc::cpu_set_t) };
    if n >= 0 {
        let bytes = size.min(n as usize);
        let mut count = 0usize;
        for (i, word) in set.iter().enumerate() {
            if i * 8 >= bytes {
                break;
            }
            count += word.count_ones() as usize;
        }
        if count > 0 {
            return count;
        }
    }
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if online > 0 {
        online as usize
    } else {
        1
    }
}

pub fn which(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        return check_executable(Path::new(cmd));
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(p) = check_executable(&dir.join(cmd)) {
            return Some(p);
        }
    }
    None
}

fn check_executable(path: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    if meta.mode() & 0o111 == 0 {
        return None;
    }
    Some(path.to_path_buf())
}

pub fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(last) = parts.last() {
                if *last != ".." {
                    parts.pop();
                    continue;
                }
            }
            if !rooted {
                parts.push("..");
            }
        } else {
            parts.push(part);
        }
    }
    let joined = parts.join("/");
    if rooted {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

pub fn join_paths(parts: &[&str]) -> String {
    let filtered: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    if filtered.is_empty() {
        return String::new();
    }
    clean_path(&filtered.join("/"))
}

pub fn path_dir(path: &str) -> String {
    let cleaned = clean_path(path);
    if cleaned == "/" {
        return "/".to_string();
    }
    match cleaned.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(i) => cleaned[..i].to_string(),
    }
}

pub fn path_base(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        if path.is_empty() {
            ".".to_string()
        } else {
            "/".to_string()
        }
    } else {
        match trimmed.rfind('/') {
            Some(i) => trimmed[i + 1..].to_string(),
            None => trimmed.to_string(),
        }
    }
}

pub fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, &c) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if c == b'#' && !in_single && !in_double {
            return line[..i].trim_end_matches([' ', '\t']);
        }
    }
    line
}

pub fn split_shell_tokens(line: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for &c in line.as_bytes() {
        if escaped {
            cur.push(c);
            escaped = false;
            has_token = true;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            has_token = true;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            has_token = true;
            continue;
        }
        if c == b'#' && !in_single && !in_double {
            break;
        }
        if (c == b' ' || c == b'\t') && !in_single && !in_double {
            if has_token {
                tokens.push(String::from_utf8_lossy(&cur).into_owned());
                cur.clear();
                has_token = false;
            }
            continue;
        }
        cur.push(c);
        has_token = true;
    }
    if has_token {
        tokens.push(String::from_utf8_lossy(&cur).into_owned());
    }
    tokens
}

pub fn unquote(s: &str) -> String {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

pub fn create_dir_all_mode(path: &Path, mode: u32) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing symlink path {}", path.display()),
            ));
        }
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not a directory", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir_all_mode(parent, mode)?;
        }
    }
    let mut b = fs::DirBuilder::new();
    b.mode(mode);
    match b.create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not a regular directory", path.display()),
            )),
        },
        Err(e) => Err(e),
    }
}

/// Ensure a user-owned private (0700) directory: refuse symlinks/non-directories or
/// directories owned by another uid; chmod user-owned dirs to 0700 if needed.
pub fn ensure_private_dir(dir: &str, label: &str) -> Result<(), String> {
    let path = Path::new(dir);
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "refusing {} {}: not a regular directory",
                    label, dir
                ));
            }
            if meta.uid() != euid() {
                return Err(format!(
                    "refusing {} {}: owned by uid {}, expected {}",
                    label,
                    dir,
                    meta.uid(),
                    euid()
                ));
            }
            if meta.mode() & 0o077 != 0 {
                chmod_path(path, 0o700)
                    .map_err(|e| format!("chmod {} {}: {}", label, dir, io_err_string(&e)))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            create_dir_all_mode(path, 0o700)
                .map_err(|e| format!("create {} {}: {}", label, dir, io_err_string(&e)))?;
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("stat {} {}: {}", label, dir, io_err_string(&e)))?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid() {
                return Err(format!(
                    "refusing {} {}: not an owned regular directory after create",
                    label, dir
                ));
            }
            chmod_path(path, 0o700)
                .map_err(|e| format!("chmod {} {}: {}", label, dir, io_err_string(&e)))?;
            Ok(())
        }
        Err(e) => Err(format!("stat {} {}: {}", label, dir, io_err_string(&e))),
    }
}

pub fn create_temp_file(dir: &Path, prefix: &str, mode: u32) -> io::Result<(File, PathBuf)> {
    for attempt in 0..128u32 {
        let mut rnd = [0u8; 8];
        let ok = unsafe {
            libc::getrandom(rnd.as_mut_ptr() as *mut libc::c_void, rnd.len(), 0)
                == rnd.len() as isize
        };
        if !ok {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mixed = (nanos as u64) ^ ((std::process::id() as u64) << 32) ^ (attempt as u64);
            rnd.copy_from_slice(&mixed.to_le_bytes());
        }
        let mut suffix = String::with_capacity(16);
        for b in &rnd {
            suffix.push_str(&format!("{:02x}", b));
        }
        let path = dir.join(format!("{}{}", prefix, suffix));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => {
                if mode != 0o600 {
                    fchmod(&f, mode)?;
                }
                return Ok((f, path));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create temporary file",
    ))
}

pub fn open_exclusive_nofollow(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(path)
}

pub fn fchmod(file: &File, mode: u32) -> io::Result<()> {
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn fchown(file: &File, uid: u32, gid: u32) -> io::Result<()> {
    let rc = unsafe { libc::fchown(file.as_raw_fd(), uid as libc::uid_t, gid as libc::gid_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn fsync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

pub fn is_permission_error_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("permission denied") || lower.contains("operation not permitted")
}

pub fn exit_status_message(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        format!("exit status {}", code)
    } else if let Some(sig) = status.signal() {
        format!("signal: {}", sig)
    } else {
        "process failed".to_string()
    }
}

pub fn glob_expand(pattern: &str) -> Vec<String> {
    if !pattern.contains(['*', '?', '[']) {
        if fs::symlink_metadata(pattern).is_ok() {
            return vec![pattern.to_string()];
        }
        return Vec::new();
    }
    match glob::glob(pattern) {
        Ok(paths) => {
            let mut out: Vec<String> = paths
                .filter_map(|p| p.ok())
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            out.sort();
            out
        }
        Err(_) => Vec::new(),
    }
}

pub fn user_cache_dir() -> Result<String, String> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        let s = xdg.to_string_lossy().into_owned();
        if !s.is_empty() {
            if !s.starts_with('/') {
                return Err("path in $XDG_CACHE_HOME is relative".to_string());
            }
            return Ok(s);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let h = home.to_string_lossy().into_owned();
        if !h.is_empty() {
            return Ok(join_paths(&[&h, ".cache"]));
        }
    }
    Err("neither $XDG_CACHE_HOME nor $HOME are defined".to_string())
}

pub fn detect_arch() -> String {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::uname(&mut uts) };
    if rc == 0 {
        let machine = unsafe { std::ffi::CStr::from_ptr(uts.machine.as_ptr()) };
        if let Ok(s) = machine.to_str() {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    if cfg!(target_arch = "aarch64") {
        "aarch64".to_string()
    } else {
        "x86_64".to_string()
    }
}

// ---- Timestamps and durations ----

#[derive(Clone, Copy, Debug, Default)]
pub struct Ts {
    pub epoch_ns: i128,
    pub offset_secs: i32,
}

impl Ts {
    pub fn before(&self, other: &Ts) -> bool {
        self.epoch_ns < other.epoch_ns
    }

    pub fn after(&self, other: &Ts) -> bool {
        self.epoch_ns > other.epoch_ns
    }

    pub fn sub_ns(&self, other: &Ts) -> i64 {
        let diff = self.epoch_ns - other.epoch_ns;
        if diff > i64::MAX as i128 {
            i64::MAX
        } else if diff < i64::MIN as i128 {
            i64::MIN
        } else {
            diff as i64
        }
    }
}

pub fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn parse_digits(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let mut v: i64 = 0;
    for &c in s.as_bytes() {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as i64)?;
    }
    Some(v)
}

#[allow(clippy::too_many_arguments)]
fn make_ts(
    y: i64,
    mo: i64,
    d: i64,
    h: i64,
    mi: i64,
    s: i64,
    nanos: u32,
    offset: i32,
) -> Option<Ts> {
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) {
        return None;
    }
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&s) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    let secs = days
        .checked_mul(86400)?
        .checked_add(h * 3600 + mi * 60 + s)?
        .checked_sub(offset as i64)?;
    Some(Ts {
        epoch_ns: secs as i128 * NS_PER_SEC as i128 + nanos as i128,
        offset_secs: offset,
    })
}

pub fn parse_timestamp(raw: &str) -> Option<Ts> {
    let b = raw.as_bytes();
    if b.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && (b[19] == b'+' || b[19] == b'-')
    {
        let y = parse_digits(&raw[0..4])?;
        let mo = parse_digits(&raw[5..7])?;
        let d = parse_digits(&raw[8..10])?;
        let h = parse_digits(&raw[11..13])?;
        let mi = parse_digits(&raw[14..16])?;
        let s = parse_digits(&raw[17..19])?;
        let zh = parse_digits(&raw[20..22])?;
        let zm = parse_digits(&raw[22..24])?;
        if zh > 23 || zm > 59 {
            return None;
        }
        let mut off = ((zh * 60 + zm) * 60) as i32;
        if b[19] == b'-' {
            off = -off;
        }
        if let Some(ts) = make_ts(y, mo, d, h, mi, s, 0, off) {
            return Some(ts);
        }
    }
    // Layout: 2006-01-02 15:04
    if b.len() == 16 && b[10] == b' ' && b[13] == b':' && b[4] == b'-' && b[7] == b'-' {
        let y = parse_digits(&raw[0..4])?;
        let mo = parse_digits(&raw[5..7])?;
        let d = parse_digits(&raw[8..10])?;
        let h = parse_digits(&raw[11..13])?;
        let mi = parse_digits(&raw[14..16])?;
        return make_ts(y, mo, d, h, mi, 0, 0, 0);
    }
    // RFC3339 / basic offset layout with optional fractional seconds.
    if b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b't' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
    {
        let y = parse_digits(&raw[0..4])?;
        let mo = parse_digits(&raw[5..7])?;
        let d = parse_digits(&raw[8..10])?;
        let h = parse_digits(&raw[11..13])?;
        let mi = parse_digits(&raw[14..16])?;
        let s = parse_digits(&raw[17..19])?;
        let mut idx = 19;
        let mut nanos: u32 = 0;
        if idx < b.len() && b[idx] == b'.' {
            idx += 1;
            let start = idx;
            while idx < b.len() && b[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == start {
                return None;
            }
            let frac = &raw[start..idx];
            let mut digits = String::new();
            for c in frac.chars().take(9) {
                digits.push(c);
            }
            while digits.len() < 9 {
                digits.push('0');
            }
            nanos = digits.parse::<u32>().ok()?;
        }
        let rest = &raw[idx..];

        let offset: i32 = if rest == "Z" || rest == "z" {
            0
        } else if rest.len() == 6
            && (rest.as_bytes()[0] == b'+' || rest.as_bytes()[0] == b'-')
            && rest.as_bytes()[3] == b':'
        {
            let zh = parse_digits(&rest[1..3])?;
            let zm = parse_digits(&rest[4..6])?;
            if zh > 23 || zm > 59 {
                return None;
            }
            let mut off = ((zh * 60 + zm) * 60) as i32;
            if rest.as_bytes()[0] == b'-' {
                off = -off;
            }
            off
        } else if rest.len() == 5 && (rest.as_bytes()[0] == b'+' || rest.as_bytes()[0] == b'-') {
            let zh = parse_digits(&rest[1..3])?;
            let zm = parse_digits(&rest[3..5])?;
            if zh > 23 || zm > 59 {
                return None;
            }
            let mut off = ((zh * 60 + zm) * 60) as i32;
            if rest.as_bytes()[0] == b'-' {
                off = -off;
            }
            off
        } else {
            return None;
        };
        return make_ts(y, mo, d, h, mi, s, nanos, offset);
    }
    None
}

pub fn format_ts_ymd_hm(ts: &Ts) -> String {
    let total_secs = ts.epoch_ns.div_euclid(NS_PER_SEC as i128) as i64 + ts.offset_secs as i64;
    let (y, mo, d, h, mi) = decompose_secs(total_secs);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, mo, d, h, mi)
}

fn decompose_secs(secs: i64) -> (i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    (y, mo, d, h, mi)
}

pub fn format_utc_when(when: SystemTime) -> String {
    let secs = when
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        y,
        mo,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn format_local_backup_ts() -> String {
    let t: libc::time_t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::localtime_r(&t, &mut tm) };
    if ok.is_null() {
        let secs = t as i64;
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let (y, mo, d) = civil_from_days(days);
        return format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            y,
            mo,
            d,
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        );
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn duration_to_go_string(d_ns: i64) -> String {
    if d_ns == 0 {
        return "0s".to_string();
    }
    let neg = d_ns < 0;
    let mut u: u64 = if neg {
        (d_ns as i128).unsigned_abs() as u64
    } else {
        d_ns as u64
    };
    let mut out = String::new();
    if u < NS_PER_SEC as u64 {
        if u < NS_PER_US as u64 {
            out = format!("{}ns", u);
        } else if u < NS_PER_MS as u64 {
            let (whole, frac) = frac_parts(u, 1000);
            out = format!(
                "{}{}µs",
                whole,
                frac.map(|f| format!(".{}", f)).unwrap_or_default()
            );
        } else {
            let (whole, frac) = frac_parts(u, 1_000_000);
            out = format!(
                "{}{}ms",
                whole,
                frac.map(|f| format!(".{}", f)).unwrap_or_default()
            );
        }
        if neg {
            out.insert(0, '-');
        }
        return out;
    }
    let frac_ns = u % NS_PER_SEC as u64;
    u /= NS_PER_SEC as u64;
    let sec = u % 60;
    u /= 60;
    let min = u % 60;
    u /= 60;
    let hour = u;
    if hour > 0 {
        out.push_str(&format!("{}h", hour));
    }
    if hour > 0 || min > 0 {
        out.push_str(&format!("{}m", min));
    }
    out.push_str(&format!("{}", sec));
    if frac_ns > 0 {
        let frac = format!("{:09}", frac_ns);
        let frac = frac.trim_end_matches('0');
        out.push('.');
        out.push_str(frac);
    }
    out.push('s');
    if neg {
        out.insert(0, '-');
    }
    out
}

fn frac_parts(u: u64, unit: u64) -> (u64, Option<String>) {
    let whole = u / unit;
    let rem = u % unit;
    if rem == 0 {
        return (whole, None);
    }
    let width = match unit {
        1_000 => 3,
        1_000_000 => 6,
        _ => 9,
    };
    let frac = format!("{:0width$}", rem, width = width);
    let frac = frac.trim_end_matches('0').to_string();
    (whole, Some(frac))
}

pub fn round_duration_100ms_ns(d_ns: i64) -> i64 {
    if d_ns < 0 {
        return 0;
    }
    ((d_ns + 50_000_000) / 100_000_000) * 100_000_000
}

pub fn round_100ms_string(d_ns: i64) -> String {
    duration_to_go_string(round_duration_100ms_ns(d_ns))
}

pub fn round_duration_str(d_ns: i64) -> String {
    if d_ns <= 0 {
        return "-".to_string();
    }
    if d_ns < NS_PER_MS {
        return "<1ms".to_string();
    }
    if d_ns < NS_PER_SEC {
        return format!("{}ms", d_ns / NS_PER_MS);
    }
    let rounded = ((d_ns + 50_000_000) / 100_000_000) * 100_000_000;
    duration_to_go_string(rounded)
}

pub fn format_bytes(b: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if b >= GB {
        format!("{:.1} GiB", b as f64 / GB as f64)
    } else if b >= MB {
        format!("{:.1} MiB", b as f64 / MB as f64)
    } else if b >= KB {
        format!("{:.1} KiB", b as f64 / KB as f64)
    } else {
        format!("{} B", b)
    }
}

pub fn go_query_escape(s: &str) -> String {
    let mut out = String::new();
    for &c in s.as_bytes() {
        match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(c as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", c)),
        }
    }
    out
}

#[cfg(test)]
pub fn now_unix_secs() -> i64 {
    now_unix_duration().as_secs() as i64
}

pub fn now_unix_duration() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
}

pub fn parse_go_int(s: &str) -> Result<i64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("parse error".to_string());
    }
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    let clean: String = rest.chars().filter(|&c| c != '_').collect();
    if clean.is_empty() {
        return Err("parse error".to_string());
    }
    let (radix, digits) = if let Some(d) = clean.strip_prefix("0x").or(clean.strip_prefix("0X")) {
        (16, d)
    } else if let Some(d) = clean.strip_prefix("0b").or(clean.strip_prefix("0B")) {
        (2, d)
    } else if let Some(d) = clean.strip_prefix("0o").or(clean.strip_prefix("0O")) {
        (8, d)
    } else if clean.len() > 1 && clean.starts_with('0') {
        (8, &clean[1..])
    } else {
        (10, clean.as_str())
    };
    if digits.is_empty() {
        return Err("parse error".to_string());
    }
    let mag = u64::from_str_radix(digits, radix).map_err(|_| "parse error".to_string())?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Ok(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Ok(-(mag as i64))
        } else {
            Err("value out of range".to_string())
        }
    } else if mag <= i64::MAX as u64 {
        Ok(mag as i64)
    } else {
        Err("value out of range".to_string())
    }
}

pub fn io_err_string(e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::NotFound {
        "no such file or directory".to_string()
    } else if e.kind() == io::ErrorKind::PermissionDenied {
        "permission denied".to_string()
    } else {
        e.to_string()
    }
}

pub fn strip_one_trailing_nl(s: &str) -> &str {
    s.strip_suffix('\n').unwrap_or(s)
}

pub fn mkdir_temp(prefix: &str) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..128u32 {
        let mut rnd = [0u8; 8];
        let ok = unsafe {
            libc::getrandom(rnd.as_mut_ptr() as *mut libc::c_void, rnd.len(), 0)
                == rnd.len() as isize
        };
        if !ok {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mixed = (nanos as u64) ^ ((std::process::id() as u64) << 32) ^ (attempt as u64);
            rnd.copy_from_slice(&mixed.to_le_bytes());
        }
        let mut suffix = String::new();
        for b in &rnd {
            suffix.push_str(&format!("{:02x}", b));
        }
        let path = base.join(format!("{}{}", prefix, suffix));
        let mut b = fs::DirBuilder::new();
        b.mode(0o700);
        match b.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create temporary directory",
    ))
}

pub fn chmod_path(path: &Path, mode: u32) -> io::Result<()> {
    let c = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let rc = unsafe { libc::chmod(c.as_ptr(), mode as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn fix_duration_round_secs(stall: Duration) -> String {
    let ns = stall.as_nanos().min(i64::MAX as u128) as i64;
    duration_to_go_string(ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_formatting_matches_go() {
        assert_eq!(duration_to_go_string(NS_PER_SEC), "1s");
        assert_eq!(duration_to_go_string(60 * NS_PER_SEC), "1m0s");
        assert_eq!(duration_to_go_string(3661 * NS_PER_SEC), "1h1m1s");
        assert_eq!(
            duration_to_go_string(3600 * NS_PER_SEC + 5 * NS_PER_SEC),
            "1h0m5s"
        );
        assert_eq!(
            duration_to_go_string(12 * NS_PER_SEC + 800_000_000),
            "12.8s"
        );
        assert_eq!(round_duration_str(0), "-");
        assert_eq!(round_duration_str(500_000), "<1ms");
        assert_eq!(round_duration_str(128_000_000), "128ms");
        assert_eq!(round_duration_str(4_649_000_000), "4.6s");
        assert_eq!(round_duration_str(4_650_000_000), "4.7s");
    }

    #[test]
    fn timestamp_parsing_and_formatting() {
        let ts = parse_timestamp("2026-12-22T10:08:43+0530").unwrap();
        assert_eq!(format_ts_ymd_hm(&ts), "2026-12-22 10:08");
        let ts2 = parse_timestamp("2026-12-22T04:38:43Z").unwrap();
        assert_eq!(ts.sub_ns(&ts2), 0);
        let ts3 = parse_timestamp("2026-12-22T10:08:43.500+05:30").unwrap();
        assert_eq!(ts3.sub_ns(&ts), 500_000_000);
        assert!(parse_timestamp("garbage").is_none());
        assert_eq!(parse_timestamp("2026-01-02 03:04").unwrap().offset_secs, 0);
    }

    #[test]
    fn path_helpers_match_go_filepath() {
        assert_eq!(clean_path("/a//b/../c/"), "/a/c");
        assert_eq!(clean_path(""), ".");
        assert_eq!(clean_path("../a"), "../a");
        assert_eq!(path_base("/a/b/"), "b");
        assert_eq!(path_base("/"), "/");
        assert_eq!(path_base(""), ".");
        assert_eq!(path_dir("/a/b"), "/a");
        assert_eq!(path_dir("a"), ".");
        assert_eq!(join_paths(&["/tmp", "x", ""]), "/tmp/x");
    }

    #[test]
    fn shell_tokens_and_comments() {
        let toks = split_shell_tokens("-c 'United States,Germany' # comment");
        assert_eq!(toks, vec!["-c", "United States,Germany"]);
        assert_eq!(split_shell_tokens("--sort=rate"), vec!["--sort=rate"]);
        assert_eq!(strip_inline_comment("foo = bar # baz"), "foo = bar");
        assert_eq!(
            strip_inline_comment("foo = \"a # b\" # c"),
            "foo = \"a # b\""
        );
        assert_eq!(unquote("'-j16'"), "-j16");
    }

    #[test]
    fn bytes_and_query_formatting() {
        assert_eq!(format_bytes(15 * 1024 * 1024 * 1024), "15.0 GiB");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(go_query_escape("a b+c[d]"), "a+b%2Bc%5Bd%5D");
    }

    #[test]
    fn go_int_parsing_radices_and_limits() {
        assert_eq!(parse_go_int("0755").unwrap(), 493);
        assert_eq!(parse_go_int("0b101").unwrap(), 5);
        assert_eq!(parse_go_int("0o17").unwrap(), 15);
        assert_eq!(parse_go_int("+42").unwrap(), 42);
        assert_eq!(parse_go_int("-0x10").unwrap(), -16);
        assert_eq!(parse_go_int("1_000").unwrap(), 1000);
        assert_eq!(parse_go_int("9223372036854775807").unwrap(), i64::MAX);
        assert_eq!(parse_go_int("-9223372036854775808").unwrap(), i64::MIN);
        assert!(parse_go_int("9223372036854775808").is_err());
        assert!(parse_go_int("").is_err());
        assert!(parse_go_int("0x").is_err());
        assert!(parse_go_int("0b2").is_err());
        assert!(parse_go_int("12x").is_err());
    }

    #[test]
    fn glob_expand_literal_and_pattern() {
        let dir = crate::testutil::temp_dir("glob");
        fs::write(dir.join("b.conf"), "").unwrap();
        fs::write(dir.join("a.conf"), "").unwrap();
        fs::write(dir.join("c.txt"), "").unwrap();
        let pat = dir.join("*.conf").to_string_lossy().into_owned();
        let got = glob_expand(&pat);
        assert_eq!(got.len(), 2);
        assert!(got[0].ends_with("a.conf"));
        assert!(got[1].ends_with("b.conf"));
        let literal = dir.join("c.txt").to_string_lossy().into_owned();
        assert_eq!(glob_expand(&literal), vec![literal.clone()]);
        let missing = dir.join("nope.conf").to_string_lossy().into_owned();
        assert!(glob_expand(&missing).is_empty());
        assert_eq!(
            glob_expand(&dir.join("[bad").to_string_lossy()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn timestamp_fallbacks_leap_and_utc_format() {
        let ts = parse_timestamp("2026-01-02 03:04").unwrap();
        assert_eq!(format_ts_ymd_hm(&ts), "2026-01-02 03:04");
        assert_eq!(ts.offset_secs, 0);
        assert!(parse_timestamp("2024-02-29T00:00:00Z").is_some());
        assert!(parse_timestamp("2026-02-29T00:00:00Z").is_none());
        let frac = parse_timestamp("2026-01-01T00:00:00.123456789Z").unwrap();
        let base = parse_timestamp("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(frac.sub_ns(&base), 123_456_789);
        let t0 = UNIX_EPOCH;
        assert_eq!(format_utc_when(t0), "1970-01-01 00:00:00 UTC");
        let later = UNIX_EPOCH + std::time::Duration::from_secs(3661);
        assert_eq!(format_utc_when(later), "1970-01-01 01:01:01 UTC");
    }

    #[test]
    fn duration_rounding_and_byte_formatting_edges() {
        assert_eq!(duration_to_go_string(0), "0s");
        assert_eq!(duration_to_go_string(-NS_PER_SEC), "-1s");
        assert_eq!(duration_to_go_string(1_500_000), "1.5ms");
        assert_eq!(duration_to_go_string(2_500), "2.5µs");
        assert_eq!(duration_to_go_string(500), "500ns");
        assert_eq!(round_100ms_string(0), "0s");
        assert_eq!(round_100ms_string(149_000_000), "100ms");
        assert_eq!(round_duration_str(999 * NS_PER_MS), "999ms");
        assert_eq!(round_duration_str(NS_PER_SEC), "1s");
        assert_eq!(round_duration_str(1_040_000_000), "1s");
        assert_eq!(round_duration_str(1_050_000_000), "1.1s");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
    }

    #[test]
    fn path_and_cache_dir_edge_cases() {
        assert_eq!(clean_path("a/../../b"), "../b");
        assert_eq!(clean_path("/../../b"), "/b");
        assert_eq!(path_dir("a/b/"), "a");
        assert_eq!(path_base("a/b"), "b");
        assert_eq!(path_base("///"), "/");
        assert_eq!(join_paths(&[]), "");
        assert_eq!(join_paths(&["", "/tmp", "", "x"]), "/tmp/x");
        assert_eq!(unquote("\"abc\""), "abc");
        assert_eq!(unquote("'"), "'");
        assert_eq!(strip_inline_comment("a='#' # c"), "a='#'");
        assert_eq!(days_in_month(2028, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
    }

    fn poll_pidfile_nonempty(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if fs::read_to_string(path)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn assert_group_gone(pid: libc::pid_t) {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let rc = unsafe { libc::kill(-pid, 0) };
            if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "process group {} still alive (rc={})",
                pid,
                rc
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cancelable_command_cancels_sleep() {
        let cancel = Cancel::new();
        let c2 = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            c2.cancel();
        });
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let res = run_command_output_cancelable(&cancel, cmd);
        let elapsed = start.elapsed();
        let _ = canceller.join();
        assert_eq!(res.unwrap_err(), CommandError::Canceled);
        assert!(
            elapsed < Duration::from_millis(1500),
            "elapsed={:?}",
            elapsed
        );
    }

    #[test]
    fn cancelable_command_kills_term_ignoring_process_group() {
        let dir = mkdir_temp("cancel-group").unwrap();
        let pidfile = dir.join("pid");
        let cancel = Cancel::new();
        let c2 = cancel.clone();
        let pidfile_c = pidfile.clone();
        let canceller = thread::spawn(move || {
            let _ = poll_pidfile_nonempty(&pidfile_c, Duration::from_secs(2));
            c2.cancel();
        });
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "trap '' TERM; sleep 30 & echo $$ > \"$1\"; wait",
            "sh",
        ])
        .arg(&pidfile);
        let res = run_command_output_cancelable(&cancel, cmd);
        let elapsed = start.elapsed();
        let _ = canceller.join();
        assert_eq!(res.unwrap_err(), CommandError::Canceled);
        assert!(
            elapsed < Duration::from_millis(1500),
            "elapsed={:?}",
            elapsed
        );
        let pid: libc::pid_t = fs::read_to_string(&pidfile)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        assert!(pid > 0, "missing leader pid");
        assert_group_gone(pid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminate_cleans_group_after_leader_exits_early() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "trap '' TERM; sleep 30 & exit 0"]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            assert!(Instant::now() < deadline, "leader did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        terminate_child_process_group(&mut child, pid, true, Duration::from_millis(250));
        assert_group_gone(pid);
    }

    #[test]
    fn cancelable_command_joins_pipes_when_leader_exits_leaving_grandchild() {
        let dir = mkdir_temp("cancel-early-leader").unwrap();
        let pidfile = dir.join("pid");
        let cancel = Cancel::new();
        let c2 = cancel.clone();
        let pidfile_c = pidfile.clone();
        let canceller = thread::spawn(move || {
            let _ = poll_pidfile_nonempty(&pidfile_c, Duration::from_secs(2));
            c2.cancel();
        });
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "(trap '' TERM; exec sleep 30) & echo $$ > \"$1\"; exit 0",
            "sh",
        ])
        .arg(&pidfile);
        let res = run_command_output_cancelable(&cancel, cmd);
        let elapsed = start.elapsed();
        let _ = canceller.join();
        assert_eq!(res.unwrap_err(), CommandError::Canceled);
        assert!(
            elapsed < Duration::from_millis(1500),
            "elapsed={:?}",
            elapsed
        );
        let pid: libc::pid_t = fs::read_to_string(&pidfile)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        assert!(pid > 0, "missing leader pid");
        assert_group_gone(pid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelable_command_captures_stdout_stderr_and_status() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf out; printf err >&2; exit 3"]);
        let out = run_command_output_cancelable(&Cancel::new(), cmd).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");
    }

    #[test]
    fn precancelled_command_fast_fails_without_executing() {
        let dir = mkdir_temp("cancel-pre").unwrap();
        let marker = dir.join("ran");
        let cancel = Cancel::new();
        cancel.cancel();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo ran > \"$1\"", "sh"]).arg(&marker);
        let start = Instant::now();
        let res = run_command_output_cancelable(&cancel, cmd);
        assert_eq!(res.unwrap_err(), CommandError::Canceled);
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(!marker.exists(), "command executed despite precancel");
        let _ = fs::remove_dir_all(&dir);
    }
}
