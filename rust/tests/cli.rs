use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pacbolt")
}

fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin()).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn version_and_help_exit_zero() {
    let (rc, out, err) = run(&["version"]);
    assert_eq!(rc, 0);
    assert_eq!(out, "pacbolt 0.3.0\n");
    assert!(err.is_empty());
    let (rc, out, _) = run(&["--version"]);
    assert_eq!(rc, 0);
    assert_eq!(out, "pacbolt 0.3.0\n");

    let (rc, out, err) = run(&["help"]);
    assert_eq!(rc, 0);
    assert!(err.is_empty());
    assert!(out.starts_with("pacbolt - Fast Arch Linux unified pacman + AUR updater"));
    assert!(out.contains("pacbolt diagnose             Analyze"));
    assert!(out.contains("pacbolt tune    [flags]"));
    assert!(out.contains("pacbolt completions <shell>"));
    let (rc, out2, _) = run(&["--help"]);
    assert_eq!(rc, 0);
    assert_eq!(out, out2);
}

#[test]
fn no_args_and_unknown_command() {
    let (rc, out, err) = run(&[]);
    assert_eq!(rc, 1);
    assert!(err.is_empty());
    assert!(out.starts_with("pacbolt - Fast Arch Linux"));

    let (rc, out, err) = run(&["frobnicate"]);
    assert_eq!(rc, 1);
    assert_eq!(err, "unknown command: frobnicate\n\n");
    assert!(out.starts_with("pacbolt - Fast Arch Linux"));
}

#[test]
fn flag_errors_and_validation() {
    let (rc, out, err) = run(&["tune", "--parallel", "99"]);
    assert_eq!(rc, 1);
    assert!(out.is_empty());
    assert_eq!(err, "error: --parallel must be between 1 and 32 (got 99)\n");

    let (rc, _, err) = run(&["tune", "--countries", "India\nGermany"]);
    assert_eq!(rc, 1);
    assert_eq!(
        err,
        "error: --countries cannot contain newlines or control characters\n"
    );

    let (rc, _, err) = run(&["tune", "--countries", ""]);
    assert_eq!(rc, 1);
    assert_eq!(err, "error: --countries must not be empty\n");

    for bad in ["US;id", "US --protocol http", "US -p http", "-US", ","] {
        let (rc, _, err) = run(&["tune", "--countries", bad]);
        assert_eq!(rc, 1, "bad={:?} stderr={}", bad, err);
        assert!(err.contains("--countries"), "bad={:?} stderr={}", bad, err);
    }

    for good in ["Côte d'Ivoire", "O'Brien"] {
        let (_, _, err) = run(&["tune", "--countries", good]);
        assert!(
            !err.contains("--countries") && !err.contains("invalid --countries"),
            "valid country {:?} must not be rejected: {}",
            good,
            err
        );
    }

    for (args, want) in [
        (&["update", "--j", "0"][..], "--j must be >= 1"),
        (
            &["update", "--aur-jobs", "0"][..],
            "--aur-jobs must be >= 1",
        ),
        (&["update", "--mirrors", "0"][..], "--mirrors must be >= 1"),
        (
            &["update", "--pacman-only", "--aur-only"][..],
            "--pacman-only and --aur-only are mutually exclusive",
        ),
        (
            &["mirrors", "--protocol", "ftp"][..],
            "invalid --protocol \"ftp\": expected https, http, or any",
        ),
        (&["mirrors", "--top", "0"][..], "--top must be >= 1"),
    ] {
        let (rc, out, err) = run(args);
        assert_eq!(rc, 1, "args={:?} out={} err={}", args, out, err);
        assert_eq!(err, format!("error: {}\n", want), "args={:?}", args);
    }

    let (rc, _, err) = run(&["mirrors", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("flag provided but not defined: -bogus\nUsage of mirrors:\n"));
    assert!(err.ends_with("error: flag provided but not defined: -bogus\n"));

    let (rc, _, err) = run(&["mirrors", "-h"]);
    assert_eq!(rc, 0);
    assert!(err.starts_with("Usage of mirrors:\n"));
    assert!(err.contains("  -timeout int\n    \tPer-mirror probe timeout in seconds (default 4)\n"));

    let (rc, _, err) = run(&["mirrors", "--j", "abc"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("invalid value \"abc\" for flag -j: parse error\n"));

    let (rc, _, err) = run(&["mirrors", "--top"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("flag needs an argument: -top\n"));

    let (rc, _, err) = run(&["mirrors", "--timeout", "999999999999"]);
    assert_eq!(rc, 1);
    assert!(err.contains("out of range"));
}

#[test]
fn apply_validation_fails_before_auto_sudo() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-sudo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_sudo = dir.join("sudo");
    std::fs::write(&fake_sudo, "#!/bin/sh\n: > \"$0.called\"\nexit 99\n").unwrap();
    std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let called = dir.join("sudo.called");

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["tune", "--apply", "--countries", "India\nGermany"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --countries cannot contain newlines or control characters\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on validation error"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["tune", "--apply", "--countries", ""])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --countries must not be empty\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on empty --countries"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--timeout", "999999999999"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("out of range"));
    assert!(
        !called.exists(),
        "sudo must not be invoked on timeout range error"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--protocol", "ftp"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: invalid --protocol \"ftp\": expected https, http, or any\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on invalid --protocol"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--top", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --top must be >= 1\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on invalid --top"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auto_sudo_positive_propagates_exit_code_and_argv() {
    if effective_uid() == 0 {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-sudo-pos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_sudo = dir.join("sudo");
    std::fs::write(
        &fake_sudo,
        "#!/bin/sh\n{\n  for a in \"$@\"; do printf '%s\\n' \"$a\"; done\n} > \"$0.record\"\nexit 42\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--country", "US"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Elevating via sudo"), "{}", stdout);

    let canonical_bin = std::fs::canonicalize(bin()).unwrap();
    let mut record_os = fake_sudo.clone().into_os_string();
    record_os.push(".record");
    let recorded = std::fs::read_to_string(std::path::PathBuf::from(record_os)).unwrap();
    assert_eq!(
        recorded,
        format!(
            "--\n{}\nmirrors\n--apply\n--country\nUS\n",
            canonical_bin.display()
        )
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn metrics_json_otlp_export_and_prune() {
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ledger = dir.join("metrics.jsonl");
    let otlp = dir.join("trace.otlp.json");

    let mk = |ts: u64, dur: u64| {
        format!(
            r#"{{"timestamp_unix":{ts},"version":"0.3.0","command":"update","mode":"full","success":true,"duration_ms":{dur},"official_downloaded":2,"official_cached":1,"official_failed":0,"bytes_downloaded":4096,"avg_speed_mbs":10.0,"peak_speed_mbs":12.0,"mirror_failovers":1,"aur_foreign":1,"aur_outdated":0,"aur_built":0,"aur_cached":0,"aur_failed":0,"aur_layers":0,"peak_rss_kib":5600,"cpu_cores":4,"mirrors":[{{"host":"m1.example","downloads":2,"failures":1,"bytes":4096,"ewma_mbs":10.0,"cooldown":false,"error_counts":{{"http_5xx":1}}}}],"aur_packages":[],"spans":[{{"id":"syu","tag":"[syu]","label":"sudo pacman -Syu","status":"done","start_ms":0,"end_ms":{dur},"duration_ms":{dur},"detail":"2 pkg(s)"}}]}}"#
        )
    };
    std::fs::write(
        &ledger,
        format!(
            "{}\nnot-valid-json\n{}\n{}\n",
            mk(1_767_100_000, 1000),
            mk(1_767_100_100, 2000),
            mk(1_767_100_200, 3000)
        ),
    )
    .unwrap();

    let run_with_ledger = |args: &[&str]| {
        let out = Command::new(bin())
            .env("PACBOLT_METRICS_PATH", &ledger)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (rc, out, err) = run_with_ledger(&["metrics", "--json"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("\"mirror_error_totals\""));
    assert!(out.contains("\"http_5xx\": 3"));

    let (rc, out, err) = run_with_ledger(&["metrics", "--export-otlp", otlp.to_str().unwrap()]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("Exported OTLP/JSON trace"));
    let otlp_text = std::fs::read_to_string(&otlp).unwrap();
    assert!(otlp_text.contains("\"resourceSpans\""));
    assert!(otlp_text.contains("\"pacbolt.mirror.errors.http_5xx\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&otlp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "exported OTLP trace should be 0o600");
    }

    let (rc, _, err) =
        run_with_ledger(&["metrics", "--export-otlp", "htps://bad.example/v1/traces"]);
    assert_eq!(rc, 1);
    assert!(
        err.contains("unsupported OTLP endpoint scheme"),
        "stderr={}",
        err
    );
    assert!(!std::path::Path::new("htps:").exists());

    let (rc, out, err) = run_with_ledger(&["metrics", "--prune", "--keep", "2", "--json"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("\"kept\": 2"));
    assert!(out.contains("\"dropped_old\": 1"));
    assert!(out.contains("\"dropped_malformed\": 1"));

    let (rc, _, err) = run_with_ledger(&["metrics", "--prune", "--keep", "0"]);
    assert_eq!(rc, 1);
    assert!(err.contains("--keep must be >= 1"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn completions_subcommand_and_errors() {
    let cases = [
        (&["completions", "bash"][..], "complete -F _pacbolt pacbolt"),
        (&["completions", "zsh"][..], "#compdef pacbolt"),
        (&["completions", "fish"][..], "complete -c pacbolt"),
        (&["completions", "nushell"][..], "export extern pacbolt"),
        (&["completions", "nu"][..], "export extern pacbolt"),
        (
            &["completions", "elvish"][..],
            "edit:completion:arg-completer[pacbolt]",
        ),
        (
            &["completions", "powershell"][..],
            "Register-ArgumentCompleter",
        ),
        (&["completions", "pwsh"][..], "Register-ArgumentCompleter"),
        (&["completion", "fish"][..], "complete -c pacbolt"),
    ];
    for (args, needle) in cases {
        let (rc, out, err) = run(args);
        assert_eq!(rc, 0, "args={:?} stderr={}", args, err);
        assert!(err.is_empty(), "args={:?} unexpected stderr={}", args, err);
        assert!(out.contains(needle), "args={:?} missing {:?}", args, needle);
    }

    for help_flag in ["-h", "--help"] {
        let (rc, out, err) = run(&["completions", help_flag]);
        assert_eq!(rc, 0);
        assert!(out.is_empty());
        assert!(err.contains("Usage of completions:"));
        for sh in ["bash", "zsh", "fish", "nushell", "elvish", "powershell"] {
            assert!(err.contains(sh), "help missing shell {}", sh);
        }
    }

    let (rc, _, err) = run(&["completions"]);
    assert_eq!(rc, 1);
    assert!(err.contains("missing shell name"));

    let (rc, _, err) = run(&["completions", "tcsh"]);
    assert_eq!(rc, 1);
    assert!(err.contains("unsupported shell"));

    let (rc, _, err) = run(&["completions", "bash", "zsh"]);
    assert_eq!(rc, 1);
    assert!(err.contains("unexpected extra argument: zsh"));

    let (rc, _, err) = run(&["completions", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.contains("flag provided but not defined: -bogus"));

    let (rc, _, err) = run(&["diagnose", "-h"]);
    assert_eq!(rc, 0);
    assert!(err.starts_with("Usage of diagnose:\n"));

    let (rc, _, err) = run(&["diagnose", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.contains("flag provided but not defined: -bogus"));
}

#[test]
fn ui_list_mentions_builtin_and_ndjson() {
    let (rc, out, err) = run(&["ui", "list"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(err.is_empty(), "stderr={}", err);
    assert!(out.contains("builtin"), "{}", out);
    assert!(out.contains("ndjson"), "{}", out);

    let (rc, _, err) = run(&["ui"]);
    assert_eq!(rc, 1);
    assert!(err.contains("missing ui subcommand"), "{}", err);

    let (rc, _, err) = run(&["ui", "bogus"]);
    assert_eq!(rc, 1);
    assert!(err.contains("unknown ui subcommand"), "{}", err);

    let (rc, out, err) = run(&["ui", "--help"]);
    assert_eq!(rc, 0);
    assert!(out.is_empty());
    assert!(err.contains("Usage of ui:"), "{}", err);
}

#[test]
fn ui_demo_ndjson_record_and_replay() {
    let (rc, out, err) = run(&["ui", "demo", "--ui", "ndjson", "--speed", "0"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(err.is_empty(), "stderr={}", err);
    let mut types = std::collections::HashSet::new();
    for line in out.lines() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("bad NDJSON line {:?}: {}", line, e));
        assert!(v.get("type").is_some(), "line={}", line);
        types.insert(v["type"].as_str().unwrap().to_string());
    }
    for want in ["hello", "node_add", "telemetry", "finish"] {
        assert!(types.contains(want), "missing {} in {:?}", want, types);
    }

    let dir = std::env::temp_dir().join(format!("pacbolt-cli-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("demo.jsonl");
    let path_arg = trace.to_string_lossy().into_owned();

    let (rc, out, err) = run(&["ui", "record", "--out", &path_arg]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(err.is_empty(), "stderr={}", err);
    assert!(out.contains("Recorded"), "{}", out);
    let content = std::fs::read_to_string(&trace).unwrap();
    let mut record_types = std::collections::HashSet::new();
    for line in content.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        record_types.insert(v["type"].as_str().unwrap().to_string());
    }
    assert!(record_types.contains("hello"));
    assert!(record_types.contains("finish"));

    let (rc, out, err) = run(&["ui", "replay", &path_arg, "--ui", "ndjson", "--speed", "0"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(err.is_empty(), "stderr={}", err);
    let mut replay_types = std::collections::HashSet::new();
    for line in out.lines() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("bad replay line {:?}: {}", line, e));
        assert!(v.get("type").is_some());
        replay_types.insert(v["type"].as_str().unwrap().to_string());
    }
    assert!(replay_types.contains("finish"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_and_aur_ui_flag_validation_and_plain_conflict() {
    let (rc, out, err) = run(&["update", "--ui", "bogus", "--dry-run"]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(
        err.contains("unknown UI mode or skin") && err.contains("bogus"),
        "{}",
        err
    );

    let (rc, out, err) = run(&["update", "--plain", "--ui", "ndjson", "--dry-run"]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(
        err.contains("--plain cannot be combined with --ui"),
        "{}",
        err
    );

    let (rc, out, err) = run(&["update", "--ui-record", "", "--dry-run"]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(
        err.contains("--ui-record path must not be empty"),
        "{}",
        err
    );

    let (rc, _, err) = run(&["aur", "--ui", "bogus", "--dry-run"]);
    assert_eq!(rc, 1, "err={}", err);
    assert!(err.contains("unknown UI mode or skin"), "{}", err);

    let (rc, _, err) = run(&["aur", "--plain", "--ui", "ndjson", "--dry-run"]);
    assert_eq!(rc, 1, "err={}", err);
    assert!(
        err.contains("--plain cannot be combined with --ui"),
        "{}",
        err
    );
}

#[test]
fn update_ui_ndjson_dry_run_emits_pure_ndjson() {
    let (rc, out, err) = run(&["update", "--ui", "ndjson", "--dry-run"]);
    if std::path::Path::new("/etc/pacman.conf").exists()
        && std::path::Path::new("/usr/bin/pacman").exists()
    {
        assert_eq!(rc, 0, "stderr={}", err);
    } else {
        assert_eq!(rc, 1, "expected missing pacman.conf error, stderr={}", err);
        assert!(err.contains("/etc/pacman.conf"), "stderr={}", err);
    }
    assert!(out.lines().count() > 0);
    let mut types = std::collections::HashSet::new();
    for line in out.lines() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("non-JSON stdout line {:?}: {}", line, e));
        assert!(v.get("type").is_some(), "missing type: {}", line);
        types.insert(v["type"].as_str().unwrap().to_string());
    }
    assert!(types.contains("hello"), "types={:?}", types);
    assert!(types.contains("finish"), "types={:?}", types);
}

#[test]
fn aur_bin_alts_rejects_non_builtin_ui_and_record() {
    let (rc, out, err) = run(&["aur", "--bin-alts", "--ui", "ndjson"]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(
        err.contains("--bin-alts cannot be combined with --ui"),
        "{}",
        err
    );
    let record = std::env::temp_dir().join("pacbolt-cli-bin-alts-record.jsonl");
    let record_arg = record.to_string_lossy().into_owned();
    let (rc, out, err) = run(&["aur", "--bin-alts", "--ui-record", &record_arg]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(
        err.contains("--bin-alts cannot be combined with --ui-record"),
        "{}",
        err
    );
    assert!(!record.exists());
}

#[test]
fn ui_record_rejects_empty_out_path() {
    let (rc, out, err) = run(&["ui", "record", "--out", ""]);
    assert_eq!(rc, 1, "out={} err={}", out, err);
    assert!(out.is_empty());
    assert!(err.contains("must not be empty"), "{}", err);
}

fn spawn_pty_child(
    mut cmd: std::process::Command,
) -> (libc::c_int, std::process::Child, libc::termios) {
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(master, &mut orig) }, 0);
    let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
    cmd.stdin(slave_file.try_clone().unwrap())
        .stdout(slave_file.try_clone().unwrap())
        .stderr(slave_file.try_clone().unwrap());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn pty child");
    drop(slave_file);
    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    (master, child, orig)
}

fn pty_drain(fd: libc::c_int, output: &mut Vec<u8>) {
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            output.extend_from_slice(&buf[..n as usize]);
        } else {
            break;
        }
    }
}

fn pty_wait_for<F: Fn(&str) -> bool>(
    fd: libc::c_int,
    output: &mut Vec<u8>,
    pred: F,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        pty_drain(fd, output);
        let text = String::from_utf8_lossy(output);
        if pred(&text) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn pty_wait_child(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait().unwrap() {
            Some(status) => return Some(status),
            None => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

#[test]
fn mission_control_pty_job_control_handoff_suspend_cancel_and_termios() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-pty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("trace.jsonl");
    let events = [
        serde_json::json!({
            "type":"hello","proto":1,"app":"pacbolt","version":"0.3.0",
            "title":"Pty\u{1b}]0;pwned\u{7} Title","ts_ms":0
        }),
        serde_json::json!({
            "type":"node_add","id":"sync","parent_id":null,"tag":"[sync]",
            "label":"Sync\u{1b}]0;osc\u{7}Task","accent":"cyan","status":"running",
            "detail":"L\u{1b}[31mD\u{7}","after_id":null,"ts_ms":100
        }),
        serde_json::json!({
            "type":"log","id":"sync","line":"log\u{1b}]0;badlog\u{7}line","ts_ms":200
        }),
        serde_json::json!({
            "type":"suspend","banner":"SUSPEND BANNER TEST","ts_ms":500
        }),
        serde_json::json!({"type":"resume","ts_ms":1500}),
        serde_json::json!({
            "type":"finish","kind":"complete","headline":"PTY COMPLETE",
            "lines":["pty line\u{1b}]0;osp\u{7}"],"exit_code":0,"elapsed_ms":2600,
            "peak_speed_mbs":1.0,"peak_rss_kib":100,"ts_ms":4000
        }),
    ];
    let trace_body: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    std::fs::write(&trace, trace_body.join("\n") + "\n").unwrap();
    let script = std::fs::canonicalize(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/uis/mission-control/run"),
    )
    .unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_pacbolt"));
    cmd.env("TERM", "xterm-256color")
        .args(["ui", "replay"])
        .arg(&trace)
        .args(["--ui"])
        .arg(&script)
        .args(["--speed", "1.0", "--no-hold"]);
    let (master, mut child, orig_termios) = spawn_pty_child(cmd);
    let pacbolt_pid = child.id() as libc::pid_t;
    let mut output = Vec::new();
    let saw_frame = pty_wait_for(
        master,
        &mut output,
        |text| {
            text.contains("PACBOLT MISSION CONTROL")
                && text.contains("SyncTask")
                && text.contains("logline")
        },
        std::time::Duration::from_secs(5),
    );
    assert!(
        saw_frame,
        "mission-control frame not rendered: {}",
        String::from_utf8_lossy(&output)
    );
    let text_now = String::from_utf8_lossy(&output).into_owned();
    assert!(
        text_now.contains("logline"),
        "sanitized log missing: {}",
        text_now
    );
    for bad in ["pwned", "osc", "badlog", "\u{1b}]0;"] {
        assert!(
            !text_now.contains(bad),
            "leaked {:?} in {:?}",
            bad,
            text_now
        );
    }
    let fg_running = unsafe { libc::tcgetpgrp(master) };
    assert!(
        fg_running > 1 && fg_running != pacbolt_pid,
        "foreground pgrp was not handed to skin: fg={} pacbolt={}",
        fg_running,
        pacbolt_pid
    );

    let saw_banner = pty_wait_for(
        master,
        &mut output,
        |text| text.contains("SUSPEND BANNER TEST"),
        std::time::Duration::from_secs(3),
    );
    assert!(
        saw_banner,
        "suspend banner missing: {}",
        String::from_utf8_lossy(&output)
    );
    let restored = pty_wait_for(
        master,
        &mut output,
        |_| unsafe { libc::tcgetpgrp(master) } == pacbolt_pid,
        std::time::Duration::from_secs(1),
    );
    assert!(
        restored,
        "foreground pgrp was not restored on suspend (fg={}, pacbolt={})",
        unsafe { libc::tcgetpgrp(master) },
        pacbolt_pid
    );

    let resumed = pty_wait_for(
        master,
        &mut output,
        |_| unsafe { libc::tcgetpgrp(master) } != pacbolt_pid,
        std::time::Duration::from_secs(3),
    );
    assert!(
        resumed,
        "foreground pgrp was not handed back on resume (fg={})",
        unsafe { libc::tcgetpgrp(master) }
    );
    unsafe {
        let q = b"q";
        libc::write(master, q.as_ptr() as *const libc::c_void, 1);
    }
    let status = pty_wait_child(&mut child, std::time::Duration::from_secs(4));
    pty_drain(master, &mut output);
    match status {
        Some(st) => assert!(
            st.success(),
            "pacbolt exited with {:?}; output={}",
            st,
            String::from_utf8_lossy(&output)
        ),
        None => {
            let _ = child.kill();
            panic!(
                "pacbolt did not exit after q/cancel; output={}",
                String::from_utf8_lossy(&output)
            );
        }
    }
    let mut after: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(master, &mut after) }, 0);
    assert_ne!(
        after.c_lflag & libc::ICANON,
        0,
        "termios not restored to cooked"
    );
    assert_eq!(
        after.c_lflag & libc::ICANON,
        orig_termios.c_lflag & libc::ICANON
    );
    unsafe {
        libc::close(master);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_replay_honors_pacbolt_no_hold_on_tty() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-pty-hold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("trace.jsonl");
    let events = [
        serde_json::json!({
            "type":"hello","proto":1,"app":"pacbolt","version":"0.3.0",
            "title":"hold test","ts_ms":0
        }),
        serde_json::json!({
            "type":"finish","kind":"complete","headline":"HOLD SKIP TEST",
            "lines":["done"],"exit_code":0,"elapsed_ms":1,
            "peak_speed_mbs":1.0,"peak_rss_kib":100,"ts_ms":1
        }),
    ];
    let body: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    std::fs::write(&trace, body.join("\n") + "\n").unwrap();
    let script = std::fs::canonicalize(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/uis/mission-control/run"),
    )
    .unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_pacbolt"));
    cmd.env("TERM", "xterm-256color")
        .env("PACBOLT_NO_HOLD", "1")
        .args(["ui", "replay"])
        .arg(&trace)
        .args(["--ui"])
        .arg(&script)
        .args(["--speed", "0"]);
    let (master, mut child, _) = spawn_pty_child(cmd);
    let status = pty_wait_child(&mut child, std::time::Duration::from_secs(4));
    let mut output = Vec::new();
    pty_drain(master, &mut output);
    match status {
        Some(st) => assert!(
            st.success(),
            "PACBOLT_NO_HOLD replay failed with {:?}: {}",
            st,
            String::from_utf8_lossy(&output)
        ),
        None => {
            let _ = child.kill();
            panic!(
                "PACBOLT_NO_HOLD did not release hold on tty; output={}",
                String::from_utf8_lossy(&output)
            );
        }
    }
    unsafe {
        libc::close(master);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mission_control_pty_suspend_finish_without_resume_handoff() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "pacbolt-cli-pty-suspend-finish-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("trace.jsonl");
    let events = [
        serde_json::json!({
            "type":"hello","proto":1,"app":"pacbolt","version":"0.3.0",
            "title":"suspend-finish test","ts_ms":0
        }),
        serde_json::json!({
            "type":"node_add","id":"sync","parent_id":null,"tag":"[sync]",
            "label":"sync","accent":"cyan","status":"running",
            "detail":"","after_id":null,"ts_ms":50
        }),
        serde_json::json!({
            "type":"suspend","banner":"SUSPEND FINISH BANNER","ts_ms":100
        }),
        serde_json::json!({
            "type":"finish","kind":"complete",
            "headline":"SUSPEND FINISH HEADLINE",
            "lines":["finished without resume"],"exit_code":0,
            "elapsed_ms":1000,"peak_speed_mbs":1.0,"peak_rss_kib":100,"ts_ms":1000
        }),
    ];
    let body: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    std::fs::write(&trace, body.join("\n") + "\n").unwrap();
    let script = std::fs::canonicalize(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/uis/mission-control/run"),
    )
    .unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_pacbolt"));
    cmd.env("TERM", "xterm-256color")
        .args(["ui", "replay"])
        .arg(&trace)
        .args(["--ui"])
        .arg(&script)
        .args(["--speed", "1.0"]);
    let (master, mut child, orig_termios) = spawn_pty_child(cmd);
    let pacbolt_pid = child.id() as libc::pid_t;
    let mut output = Vec::new();
    let saw_banner = pty_wait_for(
        master,
        &mut output,
        |text| text.contains("SUSPEND FINISH BANNER"),
        std::time::Duration::from_secs(4),
    );
    assert!(
        saw_banner,
        "suspend banner missing: {}",
        String::from_utf8_lossy(&output)
    );
    let restored = pty_wait_for(
        master,
        &mut output,
        |_| unsafe { libc::tcgetpgrp(master) } == pacbolt_pid,
        std::time::Duration::from_secs(1),
    );
    assert!(
        restored,
        "foreground pgrp was not restored on suspend (fg={}, pacbolt={})",
        unsafe { libc::tcgetpgrp(master) },
        pacbolt_pid
    );

    let saw_finish = pty_wait_for(
        master,
        &mut output,
        |text| text.contains("SUSPEND FINISH HEADLINE") && text.contains("RELEASE HOLD"),
        std::time::Duration::from_secs(4),
    );
    assert!(
        saw_finish,
        "finish screen was not rendered after suspend without resume: {}",
        String::from_utf8_lossy(&output)
    );
    let fg_finish = unsafe { libc::tcgetpgrp(master) };
    assert!(
        fg_finish > 1 && fg_finish != pacbolt_pid,
        "foreground pgrp was not handed to skin on finish: fg={} pacbolt={}",
        fg_finish,
        pacbolt_pid
    );
    unsafe {
        let enter = b"\r";
        libc::write(master, enter.as_ptr() as *const libc::c_void, 1);
    }
    let status = pty_wait_child(&mut child, std::time::Duration::from_secs(4));
    pty_drain(master, &mut output);
    match status {
        Some(st) => assert!(
            st.success(),
            "pacbolt exited with {:?} on finish keypress; output={}",
            st,
            String::from_utf8_lossy(&output)
        ),
        None => {
            let _ = child.kill();
            panic!(
                "suspend->finish did not exit on keypress; output={}",
                String::from_utf8_lossy(&output)
            );
        }
    }
    let mut after: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(master, &mut after) }, 0);
    assert_ne!(
        after.c_lflag & libc::ICANON,
        0,
        "termios not restored to cooked"
    );
    assert_eq!(
        after.c_lflag & libc::ICANON,
        orig_termios.c_lflag & libc::ICANON
    );
    unsafe {
        libc::close(master);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
