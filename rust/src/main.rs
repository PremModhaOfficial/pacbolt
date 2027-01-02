mod aur;
mod aur_meta;
mod completions;
mod config;
mod diagnose;
mod downloader;
mod gfx;
mod metrics;
mod mirrors;
mod net;
#[cfg(test)]
mod testutil;
mod tui;
mod tune;
mod ui_proto;
mod update;
mod util;

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use completions::{
    FlagKind, FlagSpec, AUR_FLAGS, DIAGNOSE_FLAGS, METRICS_FLAGS, MIRRORS_FLAGS, TUNE_FLAGS,
    UI_FLAGS, UPDATE_FLAGS,
};
use util::{
    create_temp_file, fsync_dir, install_signal_handlers, is_permission_error_message, num_cpus,
    parse_go_int, path_dir, Cancel, NS_PER_MS, NS_PER_SEC,
};

pub const VERSION: &str = "0.3.0";

fn print_usage() {
    println!(
        "pacbolt - Fast Arch Linux unified pacman + AUR updater, mirror benchmarker & tuner

Usage:
  pacbolt diagnose             Analyze pacman.log, mirrors, AUR, makepkg.conf & hooks
  pacbolt mirrors [flags]      2-stage TTFB + throughput mirror benchmarker
  pacbolt update  [flags]      Safe isolated-DB multi-mirror pacman + parallel AUR upgrade
  pacbolt aur     [flags]      Standalone fast AUR updater & -bin alternative finder
  pacbolt tune    [flags]      Preview or apply safe speed optimizations (pacman/makepkg.conf.d/reflector)
  pacbolt metrics [flags]      Inspect observability telemetry, latency percentiles & Perfetto traces
  pacbolt ui      <subcmd>     Pluggable headless UI: list skins, record/replay/demo traces
  pacbolt completions <shell>  Generate shell completion scripts (bash, zsh, fish, nushell, ...)
  pacbolt version              Show version"
    );
}

#[derive(Debug)]
enum FlagError {
    Help,
    Message(String),
}

fn parse_bool_value(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn print_flag_usage(cmd: &str, specs: &[FlagSpec]) {
    eprintln!("Usage of {}:", cmd);
    let mut sorted: Vec<&FlagSpec> = specs.iter().collect();
    sorted.sort_by_key(|s| s.name);
    for s in sorted {
        let ty = match s.kind {
            FlagKind::Bool => "",
            FlagKind::Str => " string",
            FlagKind::Int => " int",
            FlagKind::Float => " float",
        };
        let def = if s.default_display.is_empty() {
            String::new()
        } else {
            format!(" (default {})", s.default_display)
        };
        eprintln!("  -{}{}", s.name, ty);
        eprintln!("    \t{}{}", s.usage, def);
    }
}

fn parse_flags(
    cmd: &str,
    args: &[String],
    specs: &[FlagSpec],
) -> Result<HashMap<String, String>, FlagError> {
    let mut values: HashMap<String, String> = HashMap::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let body = if let Some(rest) = arg.strip_prefix("--") {
            rest
        } else {
            &arg[1..]
        };
        if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
            let msg = format!("bad flag syntax: {}", arg);
            eprintln!("{}", msg);
            print_flag_usage(cmd, specs);
            return Err(FlagError::Message(msg));
        }
        let (name, inline_val) = match body.find('=') {
            Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            print_flag_usage(cmd, specs);
            return Err(FlagError::Help);
        }
        let spec = match specs.iter().find(|s| s.name == name) {
            Some(s) => s,
            None => {
                let msg = format!("flag provided but not defined: -{}", name);
                eprintln!("{}", msg);
                print_flag_usage(cmd, specs);
                return Err(FlagError::Message(msg));
            }
        };
        match spec.kind {
            FlagKind::Bool => {
                if let Some(v) = inline_val {
                    match parse_bool_value(v) {
                        Some(b) => {
                            values.insert(name.to_string(), b.to_string());
                        }
                        None => {
                            let msg =
                                format!("invalid boolean value {:?} for -{}: parse error", v, name);
                            eprintln!("{}", msg);
                            print_flag_usage(cmd, specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                } else {
                    values.insert(name.to_string(), "true".to_string());
                }
            }
            FlagKind::Str | FlagKind::Int | FlagKind::Float => {
                let val = if let Some(v) = inline_val {
                    v.to_string()
                } else {
                    if i + 1 >= args.len() {
                        let msg = format!("flag needs an argument: -{}", name);
                        eprintln!("{}", msg);
                        print_flag_usage(cmd, specs);
                        return Err(FlagError::Message(msg));
                    }
                    i += 1;
                    args[i].clone()
                };
                match spec.kind {
                    FlagKind::Int => {
                        if parse_go_int(&val).is_err() {
                            let msg =
                                format!("invalid value {:?} for flag -{}: parse error", val, name);
                            eprintln!("{}", msg);
                            print_flag_usage(cmd, specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                    FlagKind::Float if (val.trim().is_empty() || val.parse::<f64>().is_err()) => {
                        let msg =
                            format!("invalid value {:?} for flag -{}: parse error", val, name);
                        eprintln!("{}", msg);
                        print_flag_usage(cmd, specs);
                        return Err(FlagError::Message(msg));
                    }
                    _ => {}
                }
                values.insert(name.to_string(), val);
            }
        }
        i += 1;
    }
    Ok(values)
}

fn parse_ui_args(
    args: &[String],
    specs: &[FlagSpec],
) -> Result<(HashMap<String, String>, Vec<String>), FlagError> {
    let mut values: HashMap<String, String> = HashMap::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut after_sep = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if after_sep {
            positionals.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_sep = true;
            i += 1;
            continue;
        }
        if !arg.starts_with('-') || arg == "-" {
            positionals.push(arg.clone());
            i += 1;
            continue;
        }
        let body = if let Some(rest) = arg.strip_prefix("--") {
            rest
        } else {
            &arg[1..]
        };
        if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
            let msg = format!("bad flag syntax: {}", arg);
            eprintln!("{}", msg);
            print_flag_usage("ui", specs);
            return Err(FlagError::Message(msg));
        }
        let (name, inline_val) = match body.find('=') {
            Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            print_flag_usage("ui", specs);
            return Err(FlagError::Help);
        }
        let spec = match specs.iter().find(|s| s.name == name) {
            Some(s) => s,
            None => {
                let msg = format!("flag provided but not defined: -{}", name);
                eprintln!("{}", msg);
                print_flag_usage("ui", specs);
                return Err(FlagError::Message(msg));
            }
        };
        match spec.kind {
            FlagKind::Bool => {
                if let Some(v) = inline_val {
                    match parse_bool_value(v) {
                        Some(b) => {
                            values.insert(name.to_string(), b.to_string());
                        }
                        None => {
                            let msg =
                                format!("invalid boolean value {:?} for -{}: parse error", v, name);
                            eprintln!("{}", msg);
                            print_flag_usage("ui", specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                } else {
                    values.insert(name.to_string(), "true".to_string());
                }
            }
            FlagKind::Str | FlagKind::Int | FlagKind::Float => {
                let val = if let Some(v) = inline_val {
                    v.to_string()
                } else {
                    if i + 1 >= args.len() {
                        let msg = format!("flag needs an argument: -{}", name);
                        eprintln!("{}", msg);
                        print_flag_usage("ui", specs);
                        return Err(FlagError::Message(msg));
                    }
                    i += 1;
                    args[i].clone()
                };
                match spec.kind {
                    FlagKind::Int => {
                        if parse_go_int(&val).is_err() {
                            let msg =
                                format!("invalid value {:?} for flag -{}: parse error", val, name);
                            eprintln!("{}", msg);
                            print_flag_usage("ui", specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                    FlagKind::Float if (val.trim().is_empty() || val.parse::<f64>().is_err()) => {
                        let msg =
                            format!("invalid value {:?} for flag -{}: parse error", val, name);
                        eprintln!("{}", msg);
                        print_flag_usage("ui", specs);
                        return Err(FlagError::Message(msg));
                    }
                    _ => {}
                }
                values.insert(name.to_string(), val);
            }
        }
        i += 1;
    }
    Ok((values, positionals))
}

fn flag_str(values: &HashMap<String, String>, name: &str, default: &str) -> String {
    values
        .get(name)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn flag_bool(values: &HashMap<String, String>, name: &str, default: bool) -> bool {
    values.get(name).map(|v| v == "true").unwrap_or(default)
}

fn flag_int(values: &HashMap<String, String>, name: &str, default: i64) -> i64 {
    values
        .get(name)
        .and_then(|v| parse_go_int(v).ok())
        .unwrap_or(default)
}

fn flag_float(values: &HashMap<String, String>, name: &str, default: f64) -> f64 {
    values
        .get(name)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(default)
}

fn checked_secs_to_ns(name: &str, secs: i64) -> Result<i64, String> {
    secs.checked_mul(NS_PER_SEC)
        .ok_or_else(|| format!("flag -{} value out of range", name))
}

fn validate_executable_path(exe: &Path) -> Result<PathBuf, String> {
    if !exe.is_absolute() {
        return Err(format!(
            "executable path is not absolute: {}",
            exe.display()
        ));
    }
    let resolved =
        std::fs::canonicalize(exe).map_err(|e| format!("canonicalize {}: {}", exe.display(), e))?;
    if !resolved.is_absolute() {
        return Err(format!(
            "executable path is not absolute: {}",
            resolved.display()
        ));
    }
    let meta =
        std::fs::metadata(&resolved).map_err(|e| format!("stat {}: {}", resolved.display(), e))?;
    if !meta.is_file() {
        return Err(format!(
            "executable path is not a regular file: {}",
            resolved.display()
        ));
    }
    if meta.mode() & 0o111 == 0 {
        return Err(format!(
            "executable path is not executable: {}",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn resolve_current_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("resolve current executable: {}", e))?;
    validate_executable_path(&exe)
}

fn shell_quote_arg(arg: &str) -> String {
    if arg.chars().any(char::is_control) {
        let mut out = String::from("$'");
        for c in arg.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => {
                    let cp = c as u32;
                    if cp <= 0x7f {
                        out.push_str(&format!("\\x{:02x}", cp));
                    } else {
                        out.push_str(&format!("\\u{:04x}", cp));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }
    let safe = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b',' | b'-'
                )
        });
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn format_sudo_rerun_cmd(exe: Option<&Path>, subcmd: &str, args: &[String]) -> String {
    let mut parts = vec!["sudo".to_string()];
    match exe {
        Some(path) => parts.push(shell_quote_arg(&path.to_string_lossy())),
        None => parts.push("\"$(command -v pacbolt)\"".to_string()),
    }
    parts.push(shell_quote_arg(subcmd));
    parts.extend(args.iter().map(|a| shell_quote_arg(a)));
    parts.join(" ")
}

fn should_auto_elevate_from_env(
    euid_val: u32,
    elevated: Option<&str>,
    no_auto_sudo: Option<&str>,
) -> bool {
    euid_val != 0
        && elevated.map(str::trim) != Some("1")
        && !matches!(
            no_auto_sudo.map(str::trim),
            Some(v) if v == "1" || v.eq_ignore_ascii_case("true")
        )
}

fn should_auto_elevate() -> bool {
    should_auto_elevate_from_env(
        util::euid(),
        std::env::var("PACBOLT_ELEVATED").ok().as_deref(),
        std::env::var("PACBOLT_NO_AUTO_SUDO").ok().as_deref(),
    )
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    if let Some(sig) = status.signal() {
        return 128 + sig;
    }
    1
}

fn elevate_exe_with_sudo(
    sudo_bin: &Path,
    exe: &Path,
    subcmd: &str,
    args: &[String],
) -> Result<(), String> {
    println!(
        "==> [{}] Elevating via sudo ({})...",
        shell_quote_arg(subcmd),
        shell_quote_arg(&exe.to_string_lossy())
    );
    let status = Command::new(sudo_bin)
        .arg("--")
        .arg(exe)
        .arg(subcmd)
        .args(args)
        // Best-effort only: stock sudo env_reset strips this; recursion is prevented by euid == 0.
        .env("PACBOLT_ELEVATED", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("__exit__:{}", exit_status_code(s))),
        Err(e) => Err(format!("failed to invoke sudo: {}", e)),
    }
}

fn elevate_with_sudo(subcmd: &str, args: &[String]) -> Result<(), String> {
    let exe = resolve_current_exe()?;
    let sudo_bin = match util::which("sudo") {
        Some(p) => p,
        None => {
            let mut parts = vec![
                shell_quote_arg(&exe.to_string_lossy()),
                shell_quote_arg(subcmd),
            ];
            parts.extend(args.iter().map(|a| shell_quote_arg(a)));
            return Err(format!(
                "root privileges required and `sudo` not found; run as root: {}",
                parts.join(" ")
            ));
        }
    };
    elevate_exe_with_sudo(&sudo_bin, &exe, subcmd, args)
}

fn cmd_diagnose(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    match parse_flags("diagnose", args, DIAGNOSE_FLAGS) {
        Ok(_) => {}
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    }
    let rep = diagnose::run(cancel)?;
    print!("{}", diagnose::format_report(&rep));
    Ok(())
}

fn cmd_mirrors(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let values = match parse_flags("mirrors", args, MIRRORS_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };

    let mut opts = mirrors::default_options();
    let countries = flag_str(&values, "country", "");
    if !countries.is_empty() {
        opts.countries = countries.split(',').map(|s| s.to_string()).collect();
    }
    opts.protocol = flag_str(&values, "protocol", "https");
    opts.max_age_hours = flag_float(&values, "max-age", 12.0);
    opts.max_candidates = flag_int(&values, "candidates", 120);
    opts.concurrency = flag_int(&values, "j", 30);
    opts.probe_timeout_ns = checked_secs_to_ns("timeout", flag_int(&values, "timeout", 4))?;
    opts.top = flag_int(&values, "top", 15);
    mirrors::validate_options(&mut opts)?;
    let current_only = flag_bool(&values, "current-only", false);
    let output = flag_str(&values, "output", "");
    let apply = flag_bool(&values, "apply", false);

    if apply && should_auto_elevate() {
        return elevate_with_sudo("mirrors", args);
    }

    let candidates = if current_only {
        let ml = config::parse_mirrorlist("/etc/pacman.d/mirrorlist")?;
        let cands = mirrors::candidates_from_server_urls(&ml.servers);
        println!(
            "==> Benchmarking {} mirrors from /etc/pacman.d/mirrorlist...",
            cands.len()
        );
        cands
    } else {
        println!("==> Fetching official Arch Linux mirror status...");
        let all = mirrors::fetch_candidates(cancel, &opts.status_endpoint)?;
        let cands = mirrors::filter(&all, &opts);
        println!(
            "==> 2-stage benchmark across {} synced mirrors (protocol={})...",
            cands.len(),
            opts.protocol
        );
        cands
    };
    if candidates.is_empty() {
        return Err("no matching mirrors found (try loosening --country or --max-age)".to_string());
    }

    let progress = |done: usize, total: usize, _r: &mirrors::BenchResult| {
        print!("\r    Throughput tested {}/{} finalists...", done, total);
        let _ = std::io::stdout().flush();
    };
    let results = mirrors::benchmark(cancel, &candidates, &opts, Some(&progress));
    println!();

    println!("\nRank  Speed       TTFB     CC   URL");
    println!("----  ----------  -------  ---  ------------------------------------------------");
    let mut ok_count: i64 = 0;
    for r in &results {
        if r.err.is_some() {
            continue;
        }
        ok_count += 1;
        let cc = if r.candidate.country_code.is_empty() {
            "--"
        } else {
            r.candidate.country_code.as_str()
        };
        let ttfb_ms = r.ttfb_ns / NS_PER_MS;
        println!(
            "{:<4}  {:>6.2} MiB/s {:>5}ms  {:<3}  {}",
            ok_count, r.speed_mbs, ttfb_ms, cc, r.server_template
        );
        if ok_count >= opts.top {
            break;
        }
    }

    let fail_count = results.iter().filter(|r| r.err.is_some()).count();
    println!(
        "\nSummary: {} reachable finalists, {} filtered/failed",
        results.len() - fail_count,
        fail_count
    );
    if ok_count == 0 {
        return Err("all benchmarked mirrors failed".to_string());
    }

    let rendered = mirrors::render_mirrorlist(&results, opts.top);
    let target = if apply {
        "/etc/pacman.d/mirrorlist".to_string()
    } else {
        output
    };
    if !target.is_empty() {
        match mirrors::write_mirrorlist_atomically(&target, &rendered, apply) {
            Ok(backup) => {
                if !backup.is_empty() {
                    println!("Backup saved: {}", backup);
                }
                println!("Mirrorlist written: {}", target);
            }
            Err(e) => {
                if is_permission_error_message(&e) {
                    let exe = resolve_current_exe().ok();
                    return Err(format!(
                        "{} (re-run with: {})",
                        e,
                        format_sudo_rerun_cmd(exe.as_deref(), "mirrors", args)
                    ));
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

fn resolve_renderer(cli: Option<&str>) -> Result<gfx::RendererMode, String> {
    if let Some(raw) = cli {
        return gfx::RendererMode::parse(raw).ok_or_else(|| {
            format!(
                "invalid --renderer value: {} (expected auto|kitty|braille)",
                raw
            )
        });
    }
    let env = std::env::var("PACBOLT_RENDERER").ok();
    Ok(gfx::parse_renderer_mode(None, env.as_deref()))
}

fn optional_record_path(values: &HashMap<String, String>) -> Result<Option<PathBuf>, String> {
    match values.get("ui-record") {
        Some(raw) if raw.is_empty() => Err("--ui-record path must not be empty".to_string()),
        Some(raw) => {
            let path = PathBuf::from(raw);
            ui_proto::validate_record_path(&path)?;
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

fn cmd_update(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let values = match parse_flags("update", args, UPDATE_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let stall_sec = flag_int(&values, "stall-timeout", 8);
    let _ = checked_secs_to_ns("stall-timeout", stall_sec)?;
    let renderer = resolve_renderer(values.get("renderer").map(String::as_str))?;
    let plain = flag_bool(&values, "plain", false);
    let env_ui = std::env::var("PACBOLT_UI").ok();
    let ui_mode = tui::resolve_update_ui_mode(
        plain,
        values.get("ui").map(String::as_str),
        env_ui.as_deref(),
    )?;
    let ui_record = optional_record_path(&values)?;
    let opts = update::Options {
        sync: !flag_bool(&values, "no-sync", false),
        dry_run: flag_bool(&values, "dry-run", false),
        no_install: flag_bool(&values, "no-install", false),
        pacman_only: flag_bool(&values, "pacman-only", false),
        aur_only: flag_bool(&values, "aur-only", false),
        aur_helper: flag_bool(&values, "aur-helper", false),
        no_confirm_aur: flag_bool(&values, "noconfirm-aur", false),
        devel: flag_bool(&values, "devel", false),
        download_sig: flag_bool(&values, "sig", true),
        concurrency: flag_int(&values, "j", 12),
        aur_jobs: flag_int(&values, "aur-jobs", 4),
        max_mirrors: flag_int(&values, "mirrors", 10),
        cache_dir: flag_str(&values, "cache", ""),
        stall_sec,
        plain,
        renderer,
        metrics_json: flag_str(&values, "metrics-json", ""),
        ui_mode,
        ui_record,
    };
    if opts.concurrency < 1 {
        return Err("--j must be >= 1".to_string());
    }
    if opts.aur_jobs < 1 {
        return Err("--aur-jobs must be >= 1".to_string());
    }
    if opts.max_mirrors < 1 {
        return Err("--mirrors must be >= 1".to_string());
    }
    if opts.pacman_only && opts.aur_only {
        return Err("--pacman-only and --aur-only are mutually exclusive".to_string());
    }
    update::run(cancel, opts)
}

fn cmd_aur(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let values = match parse_flags("aur", args, AUR_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let renderer = resolve_renderer(values.get("renderer").map(String::as_str))?;
    let plain = flag_bool(&values, "plain", false);
    let env_ui = std::env::var("PACBOLT_UI").ok();
    let ui_mode = tui::resolve_update_ui_mode(
        plain,
        values.get("ui").map(String::as_str),
        env_ui.as_deref(),
    )?;
    let ui_record = optional_record_path(&values)?;

    if flag_bool(&values, "bin-alts", false) {
        if ui_mode != crate::ui_proto::UiMode::Builtin {
            let label = values
                .get("ui")
                .map(String::as_str)
                .unwrap_or("from PACBOLT_UI");
            return Err(format!(
                "--bin-alts cannot be combined with --ui {} (only builtin UI mode is supported for --bin-alts)",
                label
            ));
        }
        if ui_record.is_some() {
            return Err("--bin-alts cannot be combined with --ui-record".to_string());
        }
        let foreign = aur::list_foreign(cancel)?;
        println!(
            "==> Scanning {} foreign packages for prebuilt -bin alternatives...",
            foreign.len()
        );
        let alts = aur::find_bin_alternatives(cancel, &foreign, &aur::default_rpc_url())?;
        if alts.is_empty() {
            println!("No popular -bin alternatives found for your installed source packages.");
            return Ok(());
        }
        println!("\nInstalled                    ->  Prebuilt -bin               Version             Votes");
        println!("---------------------------      --------------------------  ------------------  -----");
        for a in &alts {
            println!(
                "{:<27}  ->  {:<26}  {:<18}  {}",
                a.installed_name, a.bin_name, a.bin_version, a.bin_votes
            );
        }
        return Ok(());
    }

    let dry_run = flag_bool(&values, "dry-run", false);
    let no_install = flag_bool(&values, "no-install", false);
    let metrics_json = flag_str(&values, "metrics-json", "");
    let interactive_tui = tui::should_enable_tui(plain, dry_run);
    let ui = tui::UpdateUi::start_with_config(
        cancel,
        interactive_tui,
        "pacbolt aur",
        tui::UiConfig {
            renderer,
            ui_mode: ui_mode.clone(),
            record_path: ui_record.clone(),
        },
    )?;

    let log_file = config::parse_pacman_conf("/etc/pacman.conf")
        .map(|c| c.log_file)
        .unwrap_or_default();
    let run_res = aur::run(
        cancel,
        aur::BuildOptions {
            concurrency: flag_int(&values, "j", 4),
            dry_run,
            no_install,
            no_confirm_aur: flag_bool(&values, "noconfirm-aur", false),
            devel: flag_bool(&values, "devel", false),
            log_file,
            ui: Some(ui.clone()),
            ..Default::default()
        },
    );

    let final_res: Result<(), String> = match &run_res {
        Ok(res) if !res.failed.is_empty() => {
            ui.info(
                "aur-check",
                &format!("==> [AUR] {} failure(s):", res.failed.len()),
            );
            for f in &res.failed {
                ui.info("aur-check", &format!("    - {}: {}", f.name, f.err));
            }
            Err(format!("{} AUR package(s) failed", res.failed.len()))
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e.clone()),
    };

    if !dry_run {
        let mut rec = metrics::RunRecord {
            timestamp_unix: metrics::now_unix_secs(),
            version: VERSION.to_string(),
            command: "aur".to_string(),
            mode: if no_install {
                "no-install".to_string()
            } else {
                "aur-only".to_string()
            },
            success: final_res.is_ok(),
            error: final_res.as_ref().err().cloned().unwrap_or_default(),
            duration_ms: ui.elapsed_ms(),
            peak_rss_kib: ui.peak_rss_kib(),
            cpu_cores: num_cpus(),
            spans: ui.snapshot_spans(),
            ..Default::default()
        };
        if let Ok(res) = &run_res {
            rec.aur_foreign = res.foreign_count;
            rec.aur_outdated = res.outdated.len();
            rec.aur_built = res
                .pkg_metrics
                .iter()
                .filter(|m| m.status == "built")
                .count();
            rec.aur_cached = res.cached_count;
            rec.aur_failed = res.failed.len();
            rec.aur_layers = res.layers_count;
            rec.aur_packages = res.pkg_metrics.clone();
            rec.pacman_pkg_ops = res.pacman_pkg_ops;
            rec.pacman_txn_ms = res.pacman_txn_ms;
            rec.hooks = res.hooks.clone();
        }
        if let Some(ledger) = metrics::record_run(&rec, &metrics_json) {
            ui.set_ledger_note(&format!(
                "telemetry recorded ({}) · inspect with `pacbolt metrics`",
                ledger
            ));
        }
    }

    let (
        aur_foreign,
        aur_outdated,
        aur_built,
        aur_cached,
        aur_failed,
        pacman_pkg_ops,
        pacman_txn_ms,
    ) = if let Ok(res) = &run_res {
        ui.set_aur_pkg_metrics(res.pkg_metrics.clone());
        (
            res.foreign_count,
            res.outdated.len(),
            res.pkg_metrics
                .iter()
                .filter(|m| m.status == "built")
                .count(),
            res.cached_count,
            res.failed.len(),
            res.pacman_pkg_ops,
            res.pacman_txn_ms,
        )
    } else {
        (0, 0, 0, 0, 0, 0, 0)
    };
    let up_to_date = final_res.is_ok()
        && aur_outdated == 0
        && aur_built == 0
        && aur_cached == 0
        && aur_failed == 0
        && pacman_pkg_ops == 0;
    ui.finish_with_outcome(tui::FinishOutcome {
        success: final_res.is_ok(),
        up_to_date,
        error: final_res.as_ref().err().cloned().unwrap_or_default(),
        pacman_pkg_ops,
        pacman_txn_ms,
        aur_foreign,
        aur_outdated,
        aur_built,
        aur_cached,
        aur_failed,
        no_install,
        ..Default::default()
    });
    final_res
}

fn write_export_file_atomic(target: &str, payload: &str) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if !meta.is_file() {
            return Err(format!("refusing non-regular export target {}", target));
        }
    }
    let parent = path_dir(target);
    let parent_path = if parent.is_empty() {
        std::path::Path::new(".")
    } else {
        std::path::Path::new(&parent)
    };
    if !parent.is_empty() && parent != "." {
        std::fs::create_dir_all(parent_path)
            .map_err(|e| format!("create dir {}: {}", parent, e))?;
    }
    let (mut tmp, tmp_path) = create_temp_file(parent_path, ".pacbolt-export-", 0o600)
        .map_err(|e| format!("create temp export {}: {}", target, e))?;
    if let Err(e) = tmp
        .write_all(payload.as_bytes())
        .and_then(|_| tmp.write_all(b"\n"))
        .and_then(|_| tmp.sync_all())
    {
        drop(tmp);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {}", target, e));
    }
    drop(tmp);
    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "rename {} -> {}: {}",
            tmp_path.display(),
            target,
            e
        ));
    }
    fsync_dir(parent_path);
    Ok(())
}

fn cmd_metrics(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let values = match parse_flags("metrics", args, METRICS_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let as_json = flag_bool(&values, "json", false);
    let last_n = flag_int(&values, "last", 10).max(1) as usize;
    let trace_out = flag_str(&values, "export-chrome-trace", "");
    let otlp_out = flag_str(&values, "export-otlp", "");
    let do_prune = flag_bool(&values, "prune", false);
    let keep = flag_int(&values, "keep", metrics::max_ledger_runs() as i64);
    let check_bin_alts = flag_bool(&values, "check-bin-alts", false);

    let path = metrics::default_metrics_path()?;

    if do_prune {
        if keep < 1 {
            return Err(format!("--keep must be >= 1 (got {})", keep));
        }
        let stats = metrics::prune_ledger(&path, keep as usize)?;
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&stats).unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            println!(
                "Pruned {} -> kept {} run(s), dropped {} old and {} malformed ({} -> {} bytes)",
                stats.path,
                stats.kept,
                stats.dropped_old,
                stats.dropped_malformed,
                stats.bytes_before,
                stats.bytes_after
            );
        }
        return Ok(());
    }

    let runs = metrics::load_runs(&path)?;

    if !trace_out.is_empty() {
        let Some(latest) = runs.last() else {
            return Err("no recorded runs yet to export trace from".to_string());
        };
        let trace_json = metrics::export_chrome_trace(latest);
        write_export_file_atomic(&trace_out, &trace_json)?;
        println!(
            "Exported Chrome/Perfetto trace ({} spans) to {} (open in https://ui.perfetto.dev)",
            latest.spans.len(),
            trace_out
        );
        return Ok(());
    }

    if !otlp_out.is_empty() {
        let Some(latest) = runs.last() else {
            return Err("no recorded runs yet to export OTLP trace from".to_string());
        };
        let otlp_json = metrics::export_otlp_json(latest);
        let span_count = 1 + latest.spans.len();
        if otlp_out.contains("://") {
            let parsed = net::parse_url(&otlp_out)?;
            if parsed.scheme != "http" && parsed.scheme != "https" {
                return Err(format!(
                    "unsupported OTLP endpoint scheme \"{}\" (expected http or https)",
                    parsed.scheme
                ));
            }
            let client = net::HttpClient::new();
            let resp = client.post_json(
                &otlp_out,
                otlp_json.as_bytes(),
                std::time::Duration::from_secs(10),
            )?;
            let code = net::status_u16(&resp);
            if !(200..300).contains(&code) {
                return Err(format!(
                    "OTLP endpoint {} returned HTTP {}",
                    otlp_out,
                    net::status_line(code)
                ));
            }
            println!(
                "Exported OTLP/JSON trace ({} spans) to {} (HTTP {})",
                span_count, otlp_out, code
            );
        } else {
            write_export_file_atomic(&otlp_out, &otlp_json)?;
            println!(
                "Exported OTLP/JSON trace ({} spans) to {}",
                span_count, otlp_out
            );
        }
        return Ok(());
    }

    let mut summary = metrics::summarize_runs(&runs, &path);
    if check_bin_alts {
        let mut seen = std::collections::HashSet::new();
        let slow_pkgs: Vec<aur::ForeignPkg> = summary
            .anomalies
            .iter()
            .filter(|a| a.kind == "aur_slow_src" && seen.insert(a.subject.clone()))
            .map(|a| aur::ForeignPkg {
                name: a.subject.clone(),
                version: String::new(),
            })
            .collect();
        if !slow_pkgs.is_empty() {
            let alts = aur::find_bin_alternatives(cancel, &slow_pkgs, &aur::default_rpc_url())?;
            metrics::enrich_anomalies_with_bin_alts(&mut summary, &alts);
        }
    }

    if as_json {
        let start = runs.len().saturating_sub(last_n);
        let payload = serde_json::json!({
            "summary": summary,
            "recent_runs": &runs[start..],
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(());
    }

    print!(
        "{}",
        metrics::format_report_with_summary(&runs, &summary, last_n)
    );
    Ok(())
}

fn print_ui_usage() {
    eprintln!("Usage of ui:");
    eprintln!("  pacbolt ui list");
    eprintln!("  pacbolt ui record [--out <path> | --ui-record <path>] [<path>] [--speed <f64>]");
    eprintln!(
        "  pacbolt ui replay <trace.jsonl> [--ui <mode>] [--renderer <mode>] [--ui-record <path>] [--speed <f64>] [--no-hold]"
    );
    eprintln!(
        "  pacbolt ui demo [--ui <mode>] [--renderer <mode>] [--ui-record <path>] [--speed <f64>] [--no-hold]"
    );
    eprintln!();
    eprintln!("UI modes: builtin (default), ndjson (headless protocol on stdout), a skin name, or a path to an executable.");
}

fn cmd_ui(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let Some(first) = args.first() else {
        print_ui_usage();
        return Err("missing ui subcommand (expected list, record, replay, or demo)".to_string());
    };
    if first == "-h" || first == "--help" || first == "help" {
        print_ui_usage();
        return Err("__help__".to_string());
    }
    let sub = first.as_str();
    let (values, positionals) = match parse_ui_args(&args[1..], UI_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    match sub {
        "list" => {
            if let Some(extra) = positionals.first() {
                return Err(format!("unexpected argument for ui list: {}", extra));
            }
            println!("UI modes:");
            println!("  builtin  built-in Split-Pane Gantt+NOM TUI (default)");
            println!("  ndjson   headless NDJSON protocol events on stdout");
            let entries = ui_proto::discover_uis();
            if entries.is_empty() {
                println!("No external UI skins installed.");
            } else {
                println!("External UI skins:");
                for e in entries {
                    let ver = if e.version.is_empty() {
                        "unknown"
                    } else {
                        e.version.as_str()
                    };
                    println!(
                        "  {:<16} {:<10} {}  {}",
                        e.name,
                        ver,
                        e.path.display(),
                        e.description
                    );
                }
            }
            let search_paths = if unsafe { libc::geteuid() } == 0 {
                "/usr/share/pacbolt/uis".to_string()
            } else {
                "$XDG_CONFIG_HOME/pacbolt/uis, $XDG_DATA_HOME/pacbolt/uis, /usr/share/pacbolt/uis, ./examples/uis".to_string()
            };
            println!("Search paths: {}", search_paths);
            Ok(())
        }
        "demo" => {
            if let Some(extra) = positionals.first() {
                return Err(format!("unexpected argument for ui demo: {}", extra));
            }
            let env_ui = std::env::var("PACBOLT_UI").ok();
            let mode =
                ui_proto::resolve_ui_mode(values.get("ui").map(String::as_str), env_ui.as_deref())?;
            let renderer = resolve_renderer(values.get("renderer").map(String::as_str))?;
            let record = optional_record_path(&values)?;
            let speed = flag_float(&values, "speed", 1.0);
            let no_hold = flag_bool(&values, "no-hold", false);
            let events = ui_proto::demo_events();
            ui_proto::replay_events(
                &events,
                cancel,
                mode,
                renderer,
                record.as_deref(),
                speed,
                no_hold,
            )
        }
        "record" => {
            if positionals.len() > 1 {
                return Err(format!(
                    "unexpected extra argument for ui record: {}",
                    positionals[1]
                ));
            }
            let out_raw = match values.get("out") {
                Some(raw) if raw.is_empty() => {
                    return Err("ui record output path must not be empty".to_string());
                }
                Some(raw) => Some(raw.clone()),
                None => values
                    .get("ui-record")
                    .cloned()
                    .or_else(|| positionals.first().cloned()),
            };
            let Some(raw) = out_raw else {
                return Err("ui record requires an output path (--out <path>, --ui-record <path>, or positional <path>)".to_string());
            };
            if raw.is_empty() {
                return Err("ui record output path must not be empty".to_string());
            }
            let speed = flag_float(&values, "speed", 1.0);
            if !speed.is_finite() || speed < 0.0 {
                return Err(format!(
                    "invalid replay speed {:?}: expected a finite value >= 0",
                    speed
                ));
            }
            let path = PathBuf::from(&raw);
            let recorder = ui_proto::TraceRecorder::create(&path)?;
            let events = ui_proto::demo_events();
            for ev in &events {
                recorder.record(ev);
            }
            recorder.flush();
            println!("Recorded {} UI events to {}", events.len(), path.display());
            Ok(())
        }
        "replay" => {
            if positionals.is_empty() {
                return Err("ui replay requires a trace path".to_string());
            }
            if positionals.len() > 1 {
                return Err(format!(
                    "unexpected extra argument for ui replay: {}",
                    positionals[1]
                ));
            }
            let trace_path = PathBuf::from(&positionals[0]);
            let env_ui = std::env::var("PACBOLT_UI").ok();
            let mode =
                ui_proto::resolve_ui_mode(values.get("ui").map(String::as_str), env_ui.as_deref())?;
            let renderer = resolve_renderer(values.get("renderer").map(String::as_str))?;
            let record = optional_record_path(&values)?;
            let speed = flag_float(&values, "speed", 1.0);
            let no_hold = flag_bool(&values, "no-hold", false);
            let events = ui_proto::load_trace(&trace_path)?;
            ui_proto::replay_events(
                &events,
                cancel,
                mode,
                renderer,
                record.as_deref(),
                speed,
                no_hold,
            )
        }
        other => Err(format!(
            "unknown ui subcommand: {} (expected list, record, replay, or demo)",
            other
        )),
    }
}

fn cmd_completions(args: &[String]) -> Result<(), String> {
    let mut positionals: Vec<&str> = Vec::new();
    let mut after_sep = false;
    for arg in args {
        if after_sep {
            positionals.push(arg.as_str());
            continue;
        }
        if arg == "--" {
            after_sep = true;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            let body = arg.strip_prefix("--").unwrap_or(&arg[1..]);
            if body == "h" || body == "help" {
                completions::print_completions_usage();
                return Err("__help__".to_string());
            }
            let msg = format!("flag provided but not defined: -{}", body);
            eprintln!("{}", msg);
            completions::print_completions_usage();
            return Err(msg);
        }
        positionals.push(arg.as_str());
    }
    if positionals.is_empty() {
        completions::print_completions_usage();
        return Err(
            "missing shell name (expected one of: bash, zsh, fish, nushell, elvish, powershell)"
                .to_string(),
        );
    }
    if positionals.len() > 1 {
        completions::print_completions_usage();
        return Err(format!("unexpected extra argument: {}", positionals[1]));
    }
    let shell = completions::Shell::parse(positionals[0])?;
    print!("{}", completions::generate(shell));
    Ok(())
}

fn cmd_tune(args: &[String]) -> Result<(), String> {
    let values = match parse_flags("tune", args, TUNE_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let mut opts = tune::default_options(num_cpus());
    opts.parallel_downloads = flag_int(&values, "parallel", 10);
    if let Some(countries) = values.get("countries") {
        opts.countries = countries.clone();
        opts.countries_set = true;
    }
    opts.with_tmpfs = flag_bool(&values, "with-tmpfs", false);
    opts.keep_debug = flag_bool(&values, "keep-debug", false);
    opts.disable_lto = flag_bool(&values, "disable-lto", false);
    opts.apply = flag_bool(&values, "apply", false);

    if opts.apply && should_auto_elevate() {
        match tune::build_plan(&opts) {
            Ok(changes) => {
                if !changes.iter().any(|c| c.changed) {
                    for ch in &changes {
                        if !ch.changed {
                            println!("[OK]   {} (already optimal)", ch.path);
                        }
                    }
                    println!("\nAll checked configs are already tuned.");
                    return Ok(());
                }
                return elevate_with_sudo("tune", args);
            }
            Err(e) if is_permission_error_message(&e) => {
                return elevate_with_sudo("tune", args);
            }
            Err(e) => return Err(e),
        }
    }

    let changes = tune::build_plan(&opts)?;
    let mut any_change = false;
    for ch in &changes {
        if !ch.changed {
            println!("[OK]   {} (already optimal)", ch.path);
            continue;
        }
        any_change = true;
        println!("\n[EDIT] {}", ch.path);
        for s in &ch.summary {
            println!("  - {}", s);
        }
        print!("{}", ch.diff);
    }
    if !any_change {
        println!("\nAll checked configs are already tuned.");
        return Ok(());
    }
    if !opts.apply {
        println!("\nPreview only (no files modified). Apply with: pacbolt tune --apply");
        return Ok(());
    }
    match tune::apply(&changes) {
        Ok(backups) => {
            println!("\nApplied changes successfully.");
            if !backups.is_empty() {
                println!("Backups created:");
                for b in &backups {
                    println!("  {}", b);
                }
            }
        }
        Err(e) => {
            if is_permission_error_message(&e) {
                let exe = resolve_current_exe().ok();
                return Err(format!(
                    "{} (re-run with: {})",
                    e,
                    format_sudo_rerun_cmd(exe.as_deref(), "tune", args)
                ));
            }
            return Err(e);
        }
    }
    Ok(())
}

fn main() {
    install_signal_handlers();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }
    let cancel = Cancel::new();
    let result: Result<(), String> = match args[1].as_str() {
        "diagnose" | "diag" => cmd_diagnose(&cancel, &args[2..]),
        "mirrors" | "mirror" => cmd_mirrors(&cancel, &args[2..]),
        "update" | "up" => cmd_update(&cancel, &args[2..]),
        "aur" => cmd_aur(&cancel, &args[2..]),
        "tune" => cmd_tune(&args[2..]),
        "metrics" | "stats" => cmd_metrics(&cancel, &args[2..]),
        "ui" => cmd_ui(&cancel, &args[2..]),
        "completions" | "completion" => cmd_completions(&args[2..]),
        "version" | "-v" | "--version" => {
            println!("pacbolt {}", VERSION);
            Ok(())
        }
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        other => {
            eprintln!("unknown command: {}\n", other);
            print_usage();
            std::process::exit(1);
        }
    };
    match result {
        Ok(()) => {}
        Err(e) if e == "__help__" => std::process::exit(0),
        Err(e) => {
            if let Some(code_s) = e.strip_prefix("__exit__:") {
                std::process::exit(code_s.parse::<i32>().unwrap_or(1));
            }
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs() -> Vec<FlagSpec> {
        vec![
            FlagSpec {
                name: "j",
                kind: FlagKind::Int,
                value_hint: completions::ValueHint::None,
                usage: "jobs",
                default_display: "12",
            },
            FlagSpec {
                name: "dry-run",
                kind: FlagKind::Bool,
                value_hint: completions::ValueHint::None,
                usage: "dry",
                default_display: "",
            },
            FlagSpec {
                name: "sig",
                kind: FlagKind::Bool,
                value_hint: completions::ValueHint::None,
                usage: "sig",
                default_display: "true",
            },
            FlagSpec {
                name: "country",
                kind: FlagKind::Str,
                value_hint: completions::ValueHint::None,
                usage: "country",
                default_display: "",
            },
        ]
    }

    #[test]
    fn go_style_flag_parsing() {
        let args: Vec<String> = [
            "-dry-run",
            "--j=0x10",
            "--country",
            "IN,SG",
            "-sig=false",
            "positional",
            "-j=99",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_flags("t", &args, &specs()).unwrap();
        assert_eq!(parsed.get("dry-run").map(String::as_str), Some("true"));
        assert_eq!(parsed.get("j").map(String::as_str), Some("0x10"));
        assert_eq!(parsed.get("country").map(String::as_str), Some("IN,SG"));
        assert_eq!(parsed.get("sig").map(String::as_str), Some("false"));
        assert!(parse_flags("t", &["--".to_string()], &specs())
            .unwrap()
            .is_empty());
        assert!(matches!(
            parse_flags("t", &["-nope".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-sig=maybe".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-j".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-h".to_string()], &specs()),
            Err(FlagError::Help)
        ));
        assert_eq!(parse_go_int("0x10").unwrap(), 16);
        assert_eq!(parse_go_int("-7").unwrap(), -7);
        assert!(parse_go_int("12x").is_err());
        assert!(checked_secs_to_ns("x", i64::MAX).is_err());
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pacbolt-main-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn shell_quoting_and_hint_formatting() {
        assert_eq!(shell_quote_arg("--apply"), "--apply");
        assert_eq!(shell_quote_arg("India"), "India");
        assert_eq!(shell_quote_arg(""), "''");
        assert_eq!(shell_quote_arg("a b"), "'a b'");
        assert_eq!(shell_quote_arg("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote_arg("x$y;z"), "'x$y;z'");
        assert_eq!(shell_quote_arg("\n"), "$'\\n'");
        assert_eq!(shell_quote_arg("\r"), "$'\\r'");
        assert_eq!(shell_quote_arg("\t"), "$'\\t'");
        assert_eq!(shell_quote_arg("\x1b]0;PWN\x07"), "$'\\x1b]0;PWN\\x07'");
        assert_eq!(shell_quote_arg("\x7f"), "$'\\x7f'");
        assert_eq!(shell_quote_arg("\u{0085}"), "$'\\u0085'");

        let args = vec!["--apply".to_string()];
        assert_eq!(
            format_sudo_rerun_cmd(Some(Path::new("/usr/bin/pacbolt")), "mirrors", &args),
            "sudo /usr/bin/pacbolt mirrors --apply"
        );
        assert_eq!(
            format_sudo_rerun_cmd(None, "tune", &args),
            "sudo \"$(command -v pacbolt)\" tune --apply"
        );
        assert_eq!(
            format_sudo_rerun_cmd(
                Some(Path::new("/home/prm/.local/bin/pacbolt")),
                "mirrors",
                &args
            ),
            "sudo /home/prm/.local/bin/pacbolt mirrors --apply"
        );
        assert_eq!(
            format_sudo_rerun_cmd(
                Some(Path::new("/home/prm/My Tools/pacbolt")),
                "tune",
                &["--countries".to_string(), "United States".to_string()]
            ),
            "sudo '/home/prm/My Tools/pacbolt' tune --countries 'United States'"
        );
        assert_eq!(
            format_sudo_rerun_cmd(Some(Path::new("/tmp/it's/pacbolt")), "tune", &[]),
            "sudo '/tmp/it'\\''s/pacbolt' tune"
        );
        assert_eq!(
            format_sudo_rerun_cmd(
                None,
                "tune",
                &["--countries".to_string(), "a\nb".to_string()]
            ),
            "sudo \"$(command -v pacbolt)\" tune --countries $'a\\nb'"
        );
    }

    #[test]
    fn auto_elevation_env_gating() {
        assert!(should_auto_elevate_from_env(1000, None, None));
        assert!(!should_auto_elevate_from_env(0, None, None));
        assert!(!should_auto_elevate_from_env(1000, Some("1"), None));
        assert!(!should_auto_elevate_from_env(1000, Some(" 1 "), None));
        assert!(should_auto_elevate_from_env(1000, Some("0"), None));
        assert!(!should_auto_elevate_from_env(1000, None, Some("1")));
        assert!(!should_auto_elevate_from_env(1000, None, Some("true")));
        assert!(!should_auto_elevate_from_env(1000, None, Some("TRUE")));
        assert!(!should_auto_elevate_from_env(1000, None, Some(" True ")));
        assert!(should_auto_elevate_from_env(1000, None, Some("0")));
        assert!(should_auto_elevate_from_env(1000, None, Some("false")));
    }

    #[test]
    fn elevate_exe_with_sudo_invokes_exact_argv_and_preserves_exit_code() {
        let dir = temp_test_dir("elevate");
        let sudo_ok = dir.join("sudo-ok");
        write_exec_script(
            &sudo_ok,
            "{\n  printf 'elevated=%s\\n' \"$PACBOLT_ELEVATED\"\n  for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done\n} > \"$0.record\"\nexit 0",
        );
        let mut rec_os = sudo_ok.clone().into_os_string();
        rec_os.push(".record");
        let rec_path = PathBuf::from(rec_os);

        let args = vec!["--apply".to_string(), "a b".to_string()];
        assert_eq!(
            elevate_exe_with_sudo(
                &sudo_ok,
                Path::new("/home/prm/.local/bin/pacbolt"),
                "tune",
                &args
            ),
            Ok(())
        );
        let recorded = std::fs::read_to_string(&rec_path).unwrap();
        assert_eq!(
            recorded,
            "elevated=1\narg=--\narg=/home/prm/.local/bin/pacbolt\narg=tune\narg=--apply\narg=a b\n"
        );

        let sudo_fail = dir.join("sudo-fail");
        write_exec_script(&sudo_fail, "exit 42");
        assert_eq!(
            elevate_exe_with_sudo(
                &sudo_fail,
                Path::new("/usr/bin/pacbolt"),
                "mirrors",
                &["--apply".to_string()]
            ),
            Err("__exit__:42".to_string())
        );

        let missing = dir.join("missing-sudo");
        let err = elevate_exe_with_sudo(
            &missing,
            Path::new("/usr/bin/pacbolt"),
            "mirrors",
            &["--apply".to_string()],
        )
        .unwrap_err();
        assert!(err.starts_with("failed to invoke sudo: "), "{}", err);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executable_path_validation_rejects_relative_missing_and_non_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_test_dir("exe-validate");
        let file = dir.join("pacbolt");
        write_exec_script(&file, "exit 0");
        assert_eq!(
            validate_executable_path(&file).unwrap(),
            std::fs::canonicalize(&file).unwrap()
        );

        let plain = dir.join("plain");
        std::fs::write(&plain, "data").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = validate_executable_path(&plain).unwrap_err();
        assert!(err.contains("not executable"), "{}", err);

        let relative = validate_executable_path(Path::new("relative/pacbolt")).unwrap_err();
        assert!(relative.contains("not absolute"), "{}", relative);

        let missing = dir.join("missing");
        let err = validate_executable_path(&missing).unwrap_err();
        assert!(err.contains("canonicalize"), "{}", err);

        let err = validate_executable_path(&dir).unwrap_err();
        assert!(err.contains("not a regular file"), "{}", err);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_status_code_maps_exit_codes_and_signals() {
        use std::os::unix::process::ExitStatusExt;
        let status = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .status()
            .unwrap();
        assert_eq!(exit_status_code(status), 7);

        let status = Command::new("/bin/sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert!(status.code().is_none());
        let signal = status.signal().expect("child terminated by signal");
        assert_eq!(signal, 15);
        assert_eq!(exit_status_code(status), 128 + signal);
    }
}
