use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagKind {
    Bool,
    Str,
    Int,
    Float,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueHint {
    None,
    FilePath,
    DirPath,
    Choices(&'static [&'static str]),
}

pub struct FlagSpec {
    pub name: &'static str,
    pub kind: FlagKind,
    pub value_hint: ValueHint,
    pub usage: &'static str,
    pub default_display: &'static str,
}

pub struct PositionalSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub value_hint: ValueHint,
}

pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub flags: &'static [FlagSpec],
    pub positional: Option<PositionalSpec>,
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Nushell,
    Elvish,
    PowerShell,
}

pub const SHELL_CHOICES: &[(&str, &str)] = &[
    ("bash", "Bourne Again SHell"),
    ("zsh", "Z shell"),
    ("fish", "Friendly Interactive SHell"),
    ("nushell", "Nushell"),
    ("elvish", "Elvish shell"),
    ("powershell", "PowerShell"),
];

pub const SHELL_NAMES: &[&str] = &["bash", "zsh", "fish", "nushell", "elvish", "powershell"];

pub const UI_SUBCOMMAND_CHOICES: &[(&str, &str)] = &[
    ("list", "List installed UI skins and built-in modes"),
    ("record", "Record demo UI trace to NDJSON"),
    ("replay", "Replay a recorded UI trace"),
    ("demo", "Play the built-in demo trace"),
];

impl Shell {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "nushell" | "nu" => Ok(Self::Nushell),
            "elvish" | "elv" => Ok(Self::Elvish),
            "powershell" | "pwsh" | "ps" => Ok(Self::PowerShell),
            _ => Err(format!(
                "unsupported shell {:?}; expected one of: bash, zsh, fish, nushell, elvish, powershell",
                raw
            )),
        }
    }
}

pub const DIAGNOSE_FLAGS: &[FlagSpec] = &[];

pub const MIRRORS_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "country",
        kind: FlagKind::Str,
        value_hint: ValueHint::None,
        usage: "Comma-separated country codes/names (e.g. IN,SG,JP)",
        default_display: "",
    },
    FlagSpec {
        name: "protocol",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["https", "http", "any"]),
        usage: "Protocol filter: https, http, or any",
        default_display: "\"https\"",
    },
    FlagSpec {
        name: "max-age",
        kind: FlagKind::Float,
        value_hint: ValueHint::None,
        usage: "Max mirror sync age in hours",
        default_display: "12",
    },
    FlagSpec {
        name: "candidates",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Max geographically diverse candidates for Stage-1 TTFB screen",
        default_display: "120",
    },
    FlagSpec {
        name: "j",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage:
            "Stage-1 TTFB probe concurrency (Stage-2 throughput uses 3 workers to avoid contention)",
        default_display: "30",
    },
    FlagSpec {
        name: "timeout",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Per-mirror probe timeout in seconds",
        default_display: "4",
    },
    FlagSpec {
        name: "top",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Number of fastest mirrors to keep",
        default_display: "15",
    },
    FlagSpec {
        name: "current-only",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Benchmark only mirrors currently in /etc/pacman.d/mirrorlist",
        default_display: "",
    },
    FlagSpec {
        name: "output",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Write generated mirrorlist to this path",
        default_display: "",
    },
    FlagSpec {
        name: "apply",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Atomically write to /etc/pacman.d/mirrorlist with backup",
        default_display: "",
    },
];

pub const UPDATE_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "no-sync",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Skip isolated DB sync before planning",
        default_display: "",
    },
    FlagSpec {
        name: "dry-run",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Show pacman + AUR upgrade plan without downloading or installing",
        default_display: "",
    },
    FlagSpec {
        name: "no-install",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Prefetch/build packages only; never mutate live sync DB or install",
        default_display: "",
    },
    FlagSpec {
        name: "pacman-only",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Update official pacman repos only (skip AUR)",
        default_display: "",
    },
    FlagSpec {
        name: "aur-only",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Update AUR packages only (skip pacman repos)",
        default_display: "",
    },
    FlagSpec {
        name: "aur-helper",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Delegate AUR updates to paru/yay instead of pacbolt's native builder",
        default_display: "",
    },
    FlagSpec {
        name: "noconfirm-aur",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Skip interactive PKGBUILD/diff review before building AUR packages",
        default_display: "",
    },
    FlagSpec {
        name: "devel",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage:
            "Check installed VCS (-git) AUR packages for upstream commit updates via git ls-remote",
        default_display: "",
    },
    FlagSpec {
        name: "sig",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Prefetch .sig signature files alongside pacman packages",
        default_display: "true",
    },
    FlagSpec {
        name: "j",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Parallel pacman package downloads",
        default_display: "12",
    },
    FlagSpec {
        name: "aur-jobs",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Parallel AUR clone/build concurrency",
        default_display: "4",
    },
    FlagSpec {
        name: "mirrors",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Top N mirrors from mirrorlist to rotate across",
        default_display: "10",
    },
    FlagSpec {
        name: "cache",
        kind: FlagKind::Str,
        value_hint: ValueHint::DirPath,
        usage: "Override pacman package cache/staging directory",
        default_display: "",
    },
    FlagSpec {
        name: "stall-timeout",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Per-read/connect stall timeout in seconds before failing over",
        default_display: "8",
    },
    FlagSpec {
        name: "plain",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Disable interactive Split-Pane Gantt+NOM TUI and use plain text output",
        default_display: "",
    },
    FlagSpec {
        name: "renderer",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["auto", "kitty", "braille"]),
        usage: "TUI graphics renderer: auto detects Kitty pixel placeholders, kitty forces them, braille uses 2x4 cells",
        default_display: "auto",
    },
    FlagSpec {
        name: "metrics-json",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Write structured observability JSON snapshot for this run to path",
        default_display: "",
    },
    FlagSpec {
        name: "ui",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["builtin", "ndjson"]),
        usage: "UI mode: builtin, ndjson, an installed skin name, or path to a UI executable",
        default_display: "\"builtin\"",
    },
    FlagSpec {
        name: "ui-record",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Record protocol UI events as NDJSON to path",
        default_display: "",
    },
];

pub const AUR_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "dry-run",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Check outdated AUR packages without cloning or building",
        default_display: "",
    },
    FlagSpec {
        name: "no-install",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Build packages into cache without installing",
        default_display: "",
    },
    FlagSpec {
        name: "noconfirm-aur",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Skip interactive PKGBUILD/diff review before building",
        default_display: "",
    },
    FlagSpec {
        name: "devel",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage:
            "Check installed VCS (-git) AUR packages for upstream commit updates via git ls-remote",
        default_display: "",
    },
    FlagSpec {
        name: "bin-alts",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "List source-built foreign packages that have prebuilt -bin AUR replacements",
        default_display: "",
    },
    FlagSpec {
        name: "j",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Parallel PKGBUILD clone, source prefetch, and build concurrency",
        default_display: "4",
    },
    FlagSpec {
        name: "plain",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Disable interactive Split-Pane Gantt+NOM TUI and use plain text output",
        default_display: "",
    },
    FlagSpec {
        name: "renderer",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["auto", "kitty", "braille"]),
        usage: "TUI graphics renderer: auto detects Kitty pixel placeholders, kitty forces them, braille uses 2x4 cells",
        default_display: "auto",
    },
    FlagSpec {
        name: "metrics-json",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Write structured observability JSON snapshot for this run to path",
        default_display: "",
    },
    FlagSpec {
        name: "ui",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["builtin", "ndjson"]),
        usage: "UI mode: builtin, ndjson, an installed skin name, or path to a UI executable",
        default_display: "\"builtin\"",
    },
    FlagSpec {
        name: "ui-record",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Record protocol UI events as NDJSON to path",
        default_display: "",
    },
];

pub const UI_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "ui",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["builtin", "ndjson"]),
        usage: "UI mode: builtin, ndjson, an installed skin name, or path to a UI executable",
        default_display: "\"builtin\"",
    },
    FlagSpec {
        name: "ui-record",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Record protocol UI events as NDJSON to path",
        default_display: "",
    },
    FlagSpec {
        name: "renderer",
        kind: FlagKind::Str,
        value_hint: ValueHint::Choices(&["auto", "kitty", "braille"]),
        usage: "TUI graphics renderer: auto detects Kitty pixel placeholders, kitty forces them, braille uses 2x4 cells",
        default_display: "auto",
    },
    FlagSpec {
        name: "speed",
        kind: FlagKind::Float,
        value_hint: ValueHint::None,
        usage: "Replay speed multiplier (0 = instant)",
        default_display: "1",
    },
    FlagSpec {
        name: "no-hold",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Exit immediately after finish instead of holding for keypress",
        default_display: "",
    },
    FlagSpec {
        name: "out",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Output trace path for `pacbolt ui record`",
        default_display: "",
    },
];

pub const TUNE_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "parallel",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "ParallelDownloads value for /etc/pacman.conf (1-32)",
        default_display: "10",
    },
    FlagSpec {
        name: "countries",
        kind: FlagKind::Str,
        value_hint: ValueHint::None,
        usage: "Countries for /etc/xdg/reflector/reflector.conf (e.g. India,Singapore,Japan)",
        default_display: "",
    },
    FlagSpec {
        name: "with-tmpfs",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Also set per-user RAM tmpfs BUILDDIR in makepkg drop-in",
        default_display: "",
    },
    FlagSpec {
        name: "keep-debug",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Keep OPTIONS=(debug) instead of disabling -debug package generation",
        default_display: "",
    },
    FlagSpec {
        name: "disable-lto",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Also add OPTIONS+=(!lto) for faster AUR linking",
        default_display: "",
    },
    FlagSpec {
        name: "apply",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Validate, back up, and apply changes (requires root for /etc)",
        default_display: "",
    },
];

pub const METRICS_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        name: "json",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Emit machine-readable JSON aggregate summary and recent runs",
        default_display: "",
    },
    FlagSpec {
        name: "last",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Number of recent runs to display",
        default_display: "10",
    },
    FlagSpec {
        name: "export-chrome-trace",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Export the most recent run's trace spans to a Chrome/Perfetto JSON file",
        default_display: "",
    },
    FlagSpec {
        name: "export-otlp",
        kind: FlagKind::Str,
        value_hint: ValueHint::FilePath,
        usage: "Export the most recent run as OpenTelemetry OTLP/JSON to a file path or http(s):// endpoint",
        default_display: "",
    },
    FlagSpec {
        name: "prune",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Compact ledger, remove malformed lines, and keep only the latest --keep runs",
        default_display: "",
    },
    FlagSpec {
        name: "keep",
        kind: FlagKind::Int,
        value_hint: ValueHint::None,
        usage: "Maximum runs to retain when running with --prune",
        default_display: "500",
    },
    FlagSpec {
        name: "check-bin-alts",
        kind: FlagKind::Bool,
        value_hint: ValueHint::None,
        usage: "Query AUR RPC v5 to verify -bin alternatives for slow source packages",
        default_display: "",
    },
];

pub const COMPLETIONS_FLAGS: &[FlagSpec] = &[];
pub const VERSION_FLAGS: &[FlagSpec] = &[];
pub const HELP_FLAGS: &[FlagSpec] = &[];

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "diagnose",
        aliases: &["diag"],
        summary: "Analyze pacman.log, mirrors, AUR, makepkg.conf & hooks",
        flags: DIAGNOSE_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "mirrors",
        aliases: &["mirror"],
        summary: "2-stage TTFB + throughput mirror benchmarker",
        flags: MIRRORS_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "update",
        aliases: &["up"],
        summary: "Safe isolated-DB multi-mirror pacman + parallel AUR upgrade",
        flags: UPDATE_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "aur",
        aliases: &[],
        summary: "Standalone fast AUR updater & -bin alternative finder",
        flags: AUR_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "tune",
        aliases: &[],
        summary: "Preview or apply safe speed optimizations (pacman/makepkg.conf.d/reflector)",
        flags: TUNE_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "metrics",
        aliases: &["stats"],
        summary: "Inspect observability telemetry, latency percentiles & Perfetto traces",
        flags: METRICS_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "ui",
        aliases: &[],
        summary: "Pluggable headless UI protocol: list skins, record/replay/demo traces",
        flags: UI_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "completions",
        aliases: &["completion"],
        summary: "Generate shell completion scripts",
        flags: COMPLETIONS_FLAGS,
        positional: Some(PositionalSpec {
            name: "shell",
            usage: "Target shell",
            value_hint: ValueHint::Choices(SHELL_NAMES),
        }),
    },
    CommandSpec {
        name: "version",
        aliases: &[],
        summary: "Show version",
        flags: VERSION_FLAGS,
        positional: None,
    },
    CommandSpec {
        name: "help",
        aliases: &[],
        summary: "Show help",
        flags: HELP_FLAGS,
        positional: None,
    },
];

pub fn print_completions_usage() {
    eprintln!("Usage of completions:");
    eprintln!("  pacbolt completions <shell>");
    eprintln!();
    eprintln!("Supported shells:");
    eprintln!("  bash        Bourne Again SHell");
    eprintln!("  zsh         Z shell");
    eprintln!("  fish        Friendly Interactive SHell");
    eprintln!("  nushell     Nushell (alias: nu)");
    eprintln!("  elvish      Elvish shell (alias: elv)");
    eprintln!("  powershell  PowerShell (aliases: pwsh, ps)");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  pacbolt completions bash > ~/.local/share/bash-completion/completions/pacbolt");
    eprintln!("  pacbolt completions zsh > ~/.zfunc/_pacbolt");
    eprintln!("  pacbolt completions fish > ~/.config/fish/completions/pacbolt.fish");
    eprintln!("  pacbolt completions nushell | save -f ~/.config/nushell/pacbolt.nu");
    eprintln!("  pacbolt completions elvish > ~/.config/elvish/lib/pacbolt.elv");
    eprintln!("  pacbolt completions powershell | Out-String | Invoke-Expression");
}

fn flag_cli_token(name: &str) -> String {
    if name.len() == 1 {
        format!("-{}", name)
    } else {
        format!("--{}", name)
    }
}

fn escape_zsh_single(s: &str) -> String {
    s.replace('\'', "'\\''")
}

fn escape_zsh_desc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            ':' => out.push_str("\\:"),
            '\'' => out.push_str("'\\''"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_fish_single(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn escape_single_doubled(s: &str) -> String {
    s.replace('\'', "''")
}

fn cmd_pattern(cmd: &CommandSpec, sep: &str) -> String {
    let mut parts = Vec::with_capacity(1 + cmd.aliases.len());
    parts.push(cmd.name);
    parts.extend_from_slice(cmd.aliases);
    parts.join(sep)
}

fn nu_completer_name(cmd: &str, flag_or_pos: &str) -> String {
    format!("nu-complete pacbolt {} {}", cmd, flag_or_pos)
}

pub fn generate(shell: Shell) -> String {
    match shell {
        Shell::Bash => generate_bash(),
        Shell::Zsh => generate_zsh(),
        Shell::Fish => generate_fish(),
        Shell::Nushell => generate_nushell(),
        Shell::Elvish => generate_elvish(),
        Shell::PowerShell => generate_powershell(),
    }
}

fn generate_bash() -> String {
    let mut out = String::new();
    out.push_str("# shellcheck shell=bash\n");
    out.push_str("# Generated by pacbolt completions bash\n\n");
    out.push_str("_pacbolt() {\n");
    out.push_str("    local cur prev subcmd opt val prefix m i pos_count\n");
    out.push_str("    COMPREPLY=()\n");
    out.push_str("    cur=\"${COMP_WORDS[COMP_CWORD]}\"\n");
    out.push_str("    prev=\"\"\n");
    out.push_str("    if (( COMP_CWORD > 0 )); then\n");
    out.push_str("        prev=\"${COMP_WORDS[COMP_CWORD-1]}\"\n");
    out.push_str("    fi\n");
    out.push_str("    subcmd=\"\"\n");
    out.push_str("    pos_count=0\n");
    out.push_str("    for (( i = 1; i < COMP_CWORD; i++ )); do\n");
    out.push_str("        case \"${COMP_WORDS[i]}\" in\n");
    out.push_str("            -*) ;;\n");
    out.push_str("            *)\n");
    out.push_str("                if [[ -z \"$subcmd\" ]]; then\n");
    out.push_str("                    subcmd=\"${COMP_WORDS[i]}\"\n");
    out.push_str("                fi\n");
    out.push_str("                pos_count=$(( pos_count + 1 ))\n");
    out.push_str("                ;;\n");
    out.push_str("        esac\n");
    out.push_str("    done\n\n");

    let top_cmds: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
    out.push_str("    if [[ -z \"$subcmd\" ]]; then\n");
    out.push_str("        local top_opts=\"-h --help -v --version\"\n");
    let _ = writeln!(out, "        local top_cmds=\"{}\"", top_cmds.join(" "));
    out.push_str("        if [[ \"$cur\" == -* ]]; then\n");
    out.push_str("            while IFS= read -r m; do\n");
    out.push_str("                COMPREPLY+=(\"$m\")\n");
    out.push_str("            done < <(compgen -W \"$top_opts\" -- \"$cur\")\n");
    out.push_str("        else\n");
    out.push_str("            while IFS= read -r m; do\n");
    out.push_str("                COMPREPLY+=(\"$m\")\n");
    out.push_str("            done < <(compgen -W \"$top_cmds\" -- \"$cur\")\n");
    out.push_str("        fi\n");
    out.push_str("        return 0\n");
    out.push_str("    fi\n\n");

    out.push_str("    opt=\"\"\n");
    out.push_str("    val=\"$cur\"\n");
    out.push_str("    prefix=\"\"\n");
    out.push_str("    if [[ \"$cur\" == -*=* ]]; then\n");
    out.push_str("        opt=\"${cur%%=*}\"\n");
    out.push_str("        val=\"${cur#*=}\"\n");
    out.push_str("        prefix=\"${opt}=\"\n");
    out.push_str("    elif [[ \"$prev\" == \"=\" && $COMP_CWORD -ge 2 ]]; then\n");
    out.push_str("        opt=\"${COMP_WORDS[COMP_CWORD-2]}\"\n");
    out.push_str("    else\n");
    out.push_str("        opt=\"$prev\"\n");
    out.push_str("    fi\n\n");

    out.push_str("    local opts=\"-h --help\"\n");
    out.push_str("    case \"$subcmd\" in\n");
    for cmd in COMMANDS {
        let pat = cmd_pattern(cmd, "|");
        let _ = writeln!(out, "        {})", pat);
        if cmd.name == "completions" {
            out.push_str("            if [[ \"$cur\" == -* ]]; then\n");
            out.push_str("                while IFS= read -r m; do\n");
            out.push_str("                    COMPREPLY+=(\"$m\")\n");
            out.push_str("                done < <(compgen -W \"-h --help\" -- \"$cur\")\n");
            out.push_str("            elif (( pos_count == 1 )); then\n");
            let _ = writeln!(out, "                while IFS= read -r m; do");
            let _ = writeln!(out, "                    COMPREPLY+=(\"$m\")");
            let _ = writeln!(
                out,
                "                done < <(compgen -W \"{}\" -- \"$cur\")",
                SHELL_NAMES.join(" ")
            );
            out.push_str("            fi\n");
            out.push_str("            return 0\n");
            out.push_str("            ;;\n");
            continue;
        }
        if cmd.name == "ui" {
            let ui_names: Vec<&str> = UI_SUBCOMMAND_CHOICES.iter().map(|(n, _)| *n).collect();
            out.push_str("            if [[ \"$cur\" != -* ]] && (( pos_count == 1 )); then\n");
            out.push_str("                while IFS= read -r m; do\n");
            out.push_str("                    COMPREPLY+=(\"$m\")\n");
            let _ = writeln!(
                out,
                "                done < <(compgen -W \"{}\" -- \"$cur\")",
                ui_names.join(" ")
            );
            out.push_str("                return 0\n");
            out.push_str("            fi\n");
        }

        let value_flags: Vec<&FlagSpec> = cmd
            .flags
            .iter()
            .filter(|f| f.kind != FlagKind::Bool)
            .collect();
        if !value_flags.is_empty() {
            out.push_str("            case \"$opt\" in\n");
            for f in value_flags {
                let flag_pat = if f.name.len() == 1 {
                    format!("-{}", f.name)
                } else {
                    format!("--{}|-{}", f.name, f.name)
                };
                let _ = writeln!(out, "                {})", flag_pat);
                match f.value_hint {
                    ValueHint::Choices(choices) => {
                        out.push_str("                    while IFS= read -r m; do\n");
                        out.push_str("                        COMPREPLY+=(\"${prefix}${m}\")\n");
                        let _ = writeln!(
                            out,
                            "                    done < <(compgen -W \"{}\" -- \"$val\")",
                            choices.join(" ")
                        );
                    }
                    ValueHint::FilePath => {
                        out.push_str(
                            "                    compopt -o filenames 2>/dev/null || true\n",
                        );
                        out.push_str("                    while IFS= read -r m; do\n");
                        out.push_str("                        COMPREPLY+=(\"${prefix}${m}\")\n");
                        out.push_str("                    done < <(compgen -f -- \"$val\")\n");
                    }
                    ValueHint::DirPath => {
                        out.push_str(
                            "                    compopt -o filenames 2>/dev/null || true\n",
                        );
                        out.push_str("                    while IFS= read -r m; do\n");
                        out.push_str("                        COMPREPLY+=(\"${prefix}${m}\")\n");
                        out.push_str("                    done < <(compgen -d -- \"$val\")\n");
                    }
                    ValueHint::None => {}
                }
                out.push_str("                    return 0\n");
                out.push_str("                    ;;\n");
            }
            out.push_str("            esac\n");
        }

        let mut flag_tokens = Vec::with_capacity(cmd.flags.len() + 2);
        for f in cmd.flags {
            flag_tokens.push(flag_cli_token(f.name));
        }
        flag_tokens.push("-h".to_string());
        flag_tokens.push("--help".to_string());
        let _ = writeln!(out, "            opts=\"{}\"", flag_tokens.join(" "));
        out.push_str("            ;;\n");
    }
    out.push_str("        *)\n");
    out.push_str("            return 0\n");
    out.push_str("            ;;\n");
    out.push_str("    esac\n\n");
    out.push_str("    if [[ \"$cur\" == -* ]]; then\n");
    out.push_str("        while IFS= read -r m; do\n");
    out.push_str("            COMPREPLY+=(\"$m\")\n");
    out.push_str("        done < <(compgen -W \"$opts\" -- \"$cur\")\n");
    out.push_str("    fi\n");
    out.push_str("    return 0\n");
    out.push_str("}\n\n");
    out.push_str("complete -F _pacbolt pacbolt\n");
    out
}

fn generate_zsh() -> String {
    let mut out = String::new();
    out.push_str("#compdef pacbolt\n");
    out.push_str("# Generated by pacbolt completions zsh\n\n");

    out.push_str("_pacbolt_commands() {\n");
    out.push_str("    local -a commands\n");
    out.push_str("    commands=(\n");
    for cmd in COMMANDS {
        let _ = writeln!(
            out,
            "        '{}:{}'",
            cmd.name,
            escape_zsh_single(cmd.summary)
        );
    }
    out.push_str("    )\n");
    out.push_str("    _describe -t commands 'pacbolt command' commands\n");
    out.push_str("}\n\n");

    out.push_str("_pacbolt_shells() {\n");
    out.push_str("    local -a shells\n");
    out.push_str("    shells=(\n");
    for (name, desc) in SHELL_CHOICES {
        let _ = writeln!(out, "        '{}:{}'", name, escape_zsh_single(desc));
    }
    out.push_str("    )\n");
    out.push_str("    _describe -t shells 'shell' shells\n");
    out.push_str("}\n\n");

    out.push_str("_pacbolt_ui_subcommands() {\n");
    out.push_str("    local -a ui_subcommands\n");
    out.push_str("    ui_subcommands=(\n");
    for (name, desc) in UI_SUBCOMMAND_CHOICES {
        let _ = writeln!(out, "        '{}:{}'", name, escape_zsh_single(desc));
    }
    out.push_str("    )\n");
    out.push_str("    _describe -t subcommands 'ui subcommand' ui_subcommands\n");
    out.push_str("}\n\n");

    out.push_str("_pacbolt() {\n");
    out.push_str("    local context state state_descr line\n");
    out.push_str("    typeset -A opt_args\n\n");
    out.push_str("    _arguments -C \\\n");
    out.push_str("        '(-h --help)'{-h,--help}'[Show help]' \\\n");
    out.push_str("        '(-v --version)'{-v,--version}'[Show version]' \\\n");
    out.push_str("        '1:command:_pacbolt_commands' \\\n");
    out.push_str("        '*::arg:->args'\n\n");
    out.push_str("    case \"$state\" in\n");
    out.push_str("        args)\n");
    out.push_str("            case \"$line[1]\" in\n");

    for cmd in COMMANDS {
        let pat = cmd_pattern(cmd, "|");
        let _ = writeln!(out, "                {})", pat);
        if cmd.name == "completions" {
            out.push_str("                    _arguments \\\n");
            out.push_str("                        '(-h --help)'{-h,--help}'[Show help]' \\\n");
            out.push_str("                        '1:shell:_pacbolt_shells'\n");
            out.push_str("                    ;;\n");
            continue;
        }
        if cmd.flags.is_empty() {
            out.push_str("                    _arguments \\\n");
            out.push_str("                        '(-h --help)'{-h,--help}'[Show help]'\n");
            out.push_str("                    ;;\n");
            continue;
        }
        out.push_str("                    _arguments \\\n");
        for f in cmd.flags {
            let desc = escape_zsh_desc(f.usage);
            let spec = if f.name.len() == 1 {
                match f.kind {
                    FlagKind::Bool => format!("'-{}[{}]'", f.name, desc),
                    FlagKind::Int => format!("'-{}+[{}]:INT:'", f.name, desc),
                    FlagKind::Float => format!("'-{}+[{}]:FLOAT:'", f.name, desc),
                    FlagKind::Str => format!("'-{}+[{}]:STRING:'", f.name, desc),
                }
            } else {
                match f.kind {
                    FlagKind::Bool => format!("'--{}[{}]'", f.name, desc),
                    FlagKind::Int => format!("'--{}=[{}]:INT:'", f.name, desc),
                    FlagKind::Float => format!("'--{}=[{}]:FLOAT:'", f.name, desc),
                    FlagKind::Str => match f.value_hint {
                        ValueHint::Choices(choices) => {
                            format!("'--{}=[{}]:VALUE:({})'", f.name, desc, choices.join(" "))
                        }
                        ValueHint::FilePath => {
                            format!("'--{}=[{}]:FILE:_files'", f.name, desc)
                        }
                        ValueHint::DirPath => {
                            format!("'--{}=[{}]:DIR:_path_files -/'", f.name, desc)
                        }
                        ValueHint::None => {
                            format!("'--{}=[{}]:STRING:'", f.name, desc)
                        }
                    },
                }
            };
            let _ = writeln!(out, "                        {} \\", spec);
        }
        if cmd.name == "ui" {
            out.push_str("                        '1:subcommand:_pacbolt_ui_subcommands' \\\n");
        }
        out.push_str("                        '(-h --help)'{-h,--help}'[Show help]'\n");
        out.push_str("                    ;;\n");
    }

    out.push_str("            esac\n");
    out.push_str("            ;;\n");
    out.push_str("    esac\n");
    out.push_str("}\n\n");
    out.push_str("if [[ \"${funcstack[1]:-}\" = \"_pacbolt\" ]]; then\n");
    out.push_str("    _pacbolt \"$@\"\n");
    out.push_str("elif (( $+functions[compdef] )); then\n");
    out.push_str("    compdef _pacbolt pacbolt\n");
    out.push_str("fi\n");
    out
}

fn generate_fish() -> String {
    let mut out = String::new();
    out.push_str("# Generated by pacbolt completions fish\n\n");
    out.push_str("function __pacbolt_subcommand\n");
    out.push_str("    set -l tokens (commandline -opc)\n");
    out.push_str("    for tok in $tokens[2..-1]\n");
    out.push_str("        if not string match -q -- '-*' $tok\n");
    out.push_str("            echo -- $tok\n");
    out.push_str("            return 0\n");
    out.push_str("        end\n");
    out.push_str("    end\n");
    out.push_str("    return 1\n");
    out.push_str("end\n\n");

    out.push_str("function __pacbolt_needs_command\n");
    out.push_str("    not __pacbolt_subcommand >/dev/null\n");
    out.push_str("end\n\n");

    out.push_str("function __pacbolt_using_subcommand\n");
    out.push_str("    set -l cmd (__pacbolt_subcommand)\n");
    out.push_str("    or return 1\n");
    out.push_str("    contains -- $cmd $argv\n");
    out.push_str("end\n\n");

    out.push_str("function __pacbolt_positional_count\n");
    out.push_str("    set -l tokens (commandline -opc)\n");
    out.push_str("    set -l count 0\n");
    out.push_str("    for tok in $tokens[2..-1]\n");
    out.push_str("        if not string match -q -- '-*' $tok\n");
    out.push_str("            set count (math $count + 1)\n");
    out.push_str("        end\n");
    out.push_str("    end\n");
    out.push_str("    echo $count\n");
    out.push_str("end\n\n");

    out.push_str("complete -c pacbolt -f\n\n");
    out.push_str("# Top-level flags\n");
    out.push_str("complete -c pacbolt -n '__pacbolt_needs_command' -s h -l help -d 'Show help'\n");
    out.push_str(
        "complete -c pacbolt -n '__pacbolt_needs_command' -s v -l version -d 'Show version'\n\n",
    );

    out.push_str("# Subcommands\n");
    for cmd in COMMANDS {
        let _ = writeln!(
            out,
            "complete -c pacbolt -n '__pacbolt_needs_command' -a '{}' -d '{}'",
            cmd.name,
            escape_fish_single(cmd.summary)
        );
    }

    for cmd in COMMANDS {
        let cond = format!("__pacbolt_using_subcommand {}", cmd_pattern(cmd, " "));
        let _ = writeln!(out, "\n# {}", cmd.name);
        let _ = writeln!(
            out,
            "complete -c pacbolt -n '{}' -s h -l help -d 'Show help'",
            cond
        );
        for f in cmd.flags {
            let flag_arg = if f.name.len() == 1 {
                format!("-s {}", f.name)
            } else {
                format!("-l {}", f.name)
            };
            let value_arg = match (f.kind, f.value_hint) {
                (FlagKind::Bool, _) => String::new(),
                (_, ValueHint::FilePath) => " -r -F".to_string(),
                (_, ValueHint::DirPath) => " -x -a '(__fish_complete_directories)'".to_string(),
                (_, ValueHint::Choices(choices)) => {
                    format!(" -x -a '{}'", choices.join(" "))
                }
                (_, ValueHint::None) => " -x".to_string(),
            };
            let _ = writeln!(
                out,
                "complete -c pacbolt -n '{}' {}{} -d '{}'",
                cond,
                flag_arg,
                value_arg,
                escape_fish_single(f.usage)
            );
        }
        if cmd.name == "completions" {
            let shell_cond = format!("{}; and test (__pacbolt_positional_count) -eq 1", cond);
            for (name, desc) in SHELL_CHOICES {
                let _ = writeln!(
                    out,
                    "complete -c pacbolt -n '{}' -a '{}' -d '{}'",
                    shell_cond,
                    name,
                    escape_fish_single(desc)
                );
            }
        }
        if cmd.name == "ui" {
            let ui_cond = format!("{}; and test (__pacbolt_positional_count) -eq 1", cond);
            for (name, desc) in UI_SUBCOMMAND_CHOICES {
                let _ = writeln!(
                    out,
                    "complete -c pacbolt -n '{}' -a '{}' -d '{}'",
                    ui_cond,
                    name,
                    escape_fish_single(desc)
                );
            }
        }
    }

    out
}

fn generate_nushell() -> String {
    let mut out = String::new();
    out.push_str("# Generated by pacbolt completions nushell\n\n");
    out.push_str("module completions {\n\n");

    for cmd in COMMANDS {
        for f in cmd.flags {
            if let ValueHint::Choices(choices) = f.value_hint {
                let fn_name = nu_completer_name(cmd.name, f.name);
                let vals: Vec<String> = choices.iter().map(|c| format!("\"{}\"", c)).collect();
                let _ = writeln!(out, "  def \"{}\" [] {{", fn_name);
                let _ = writeln!(out, "    [ {} ]", vals.join(" "));
                out.push_str("  }\n\n");
            }
        }
        if cmd.name == "ui" {
            out.push_str("  def \"nu-complete pacbolt ui subcommand\" [] {\n");
            out.push_str("    [\n");
            for (name, desc) in UI_SUBCOMMAND_CHOICES {
                let _ = writeln!(
                    out,
                    "      {{ value: \"{}\", description: \"{}\" }}",
                    name, desc
                );
            }
            out.push_str("    ]\n");
            out.push_str("  }\n\n");
        }
        if let Some(pos) = &cmd.positional {
            if matches!(pos.value_hint, ValueHint::Choices(_)) {
                let fn_name = nu_completer_name(cmd.name, pos.name);
                let _ = writeln!(out, "  def \"{}\" [] {{", fn_name);
                out.push_str("    [\n");
                for (name, desc) in SHELL_CHOICES {
                    let _ = writeln!(
                        out,
                        "      {{ value: \"{}\", description: \"{}\" }}",
                        name, desc
                    );
                }
                out.push_str("    ]\n");
                out.push_str("  }\n\n");
            }
        }
    }

    out.push_str("  # Fast Arch Linux unified pacman + AUR updater, mirror benchmarker & tuner\n");
    out.push_str("  export extern pacbolt [\n");
    out.push_str("    --help(-h)    # Show help\n");
    out.push_str("    --version(-v) # Show version\n");
    out.push_str("  ]\n");

    for cmd in COMMANDS {
        let _ = writeln!(out, "\n  # {}", cmd.summary);
        let _ = writeln!(out, "  export extern \"pacbolt {}\" [", cmd.name);
        for f in cmd.flags {
            let name_tok = if f.name.len() == 1 {
                format!("--{}(-{})", f.name, f.name)
            } else {
                format!("--{}", f.name)
            };
            let ty = match (f.kind, f.value_hint) {
                (FlagKind::Bool, _) => String::new(),
                (_, ValueHint::FilePath) => ": path".to_string(),
                (_, ValueHint::DirPath) => ": directory".to_string(),
                (_, ValueHint::Choices(_)) => {
                    format!(": string@\"{}\"", nu_completer_name(cmd.name, f.name))
                }
                (FlagKind::Int, ValueHint::None) => ": int".to_string(),
                (FlagKind::Float, ValueHint::None) => ": number".to_string(),
                (FlagKind::Str, ValueHint::None) => ": string".to_string(),
            };
            let _ = writeln!(out, "    {}{} # {}", name_tok, ty, f.usage);
        }
        if cmd.name == "ui" {
            out.push_str(
                "    subcommand?: string@\"nu-complete pacbolt ui subcommand\" # UI subcommand\n",
            );
        }
        if let Some(pos) = &cmd.positional {
            let ty = match pos.value_hint {
                ValueHint::Choices(_) => {
                    format!("string@\"{}\"", nu_completer_name(cmd.name, pos.name))
                }
                ValueHint::FilePath => "path".to_string(),
                ValueHint::DirPath => "directory".to_string(),
                ValueHint::None => "string".to_string(),
            };
            let _ = writeln!(out, "    {}?: {} # {}", pos.name, ty, pos.usage);
        }
        out.push_str("    --help(-h) # Show help\n");
        out.push_str("  ]\n");
    }

    out.push_str("}\n\n");
    out.push_str("export use completions *\n");
    out
}

fn generate_elvish() -> String {
    let mut out = String::new();
    out.push_str("# Generated by pacbolt completions elvish\n\n");
    out.push_str("use builtin\n");
    out.push_str("use str\n\n");
    out.push_str("set edit:completion:arg-completer[pacbolt] = {|@words|\n");
    out.push_str("    fn spaces {|n|\n");
    out.push_str("        builtin:repeat $n ' ' | str:join ''\n");
    out.push_str("    }\n");
    out.push_str("    fn cand {|text desc|\n");
    out.push_str("        var pad = (- 22 (wcswidth $text))\n");
    out.push_str("        if (< $pad 1) {\n");
    out.push_str("            set pad = 1\n");
    out.push_str("        }\n");
    out.push_str("        edit:complex-candidate $text &display=$text(spaces $pad)$desc\n");
    out.push_str("    }\n");
    out.push_str("    var command = 'pacbolt'\n");
    out.push_str("    var pos_count = 0\n");
    out.push_str("    for word $words[1..-1] {\n");
    out.push_str("        if (not (str:has-prefix $word '-')) {\n");
    out.push_str("            if (==s $command 'pacbolt') {\n");
    out.push_str("                set command = $command';'$word\n");
    out.push_str("            }\n");
    out.push_str("            set pos_count = (+ $pos_count 1)\n");
    out.push_str("        }\n");
    out.push_str("    }\n");
    out.push_str("    var prev = ''\n");
    out.push_str("    if (> (count $words) 2) {\n");
    out.push_str("        set prev = $words[-2]\n");
    out.push_str("    }\n");
    out.push_str("    var cur = $words[-1]\n");

    out.push_str(
        "    if (or (==s $command 'pacbolt;mirrors') (==s $command 'pacbolt;mirror')) {\n",
    );
    out.push_str("        if (or (==s $prev '--protocol') (==s $prev '-protocol')) {\n");
    out.push_str("            cand https 'HTTPS mirrors'\n");
    out.push_str("            cand http 'HTTP mirrors'\n");
    out.push_str("            cand any 'Any protocol'\n");
    out.push_str("            return\n");
    out.push_str("        }\n");
    out.push_str("    }\n");

    out.push_str("    if (and (> (count $words) 2) (str:has-prefix $prev '-')) {\n");
    for cmd in COMMANDS {
        let conds: Vec<String> = std::iter::once(cmd.name)
            .chain(cmd.aliases.iter().copied())
            .map(|n| format!("(==s $command 'pacbolt;{}')", n))
            .collect();
        let value_flags: Vec<&FlagSpec> = cmd
            .flags
            .iter()
            .filter(|f| f.kind != FlagKind::Bool)
            .collect();
        if value_flags.is_empty() {
            continue;
        }
        let _ = writeln!(out, "        if (or {}) {{", conds.join(" "));
        for f in value_flags {
            let match_expr = if f.name.len() == 1 {
                format!("(==s $prev '-{}')", f.name)
            } else {
                format!("(or (==s $prev '--{}') (==s $prev '-{}'))", f.name, f.name)
            };
            let _ = writeln!(out, "            if {} {{", match_expr);
            match f.value_hint {
                ValueHint::FilePath | ValueHint::DirPath => {
                    out.push_str("                edit:complete-filename $cur\n");
                    out.push_str("                return\n");
                }
                ValueHint::Choices(choices) => {
                    for choice in choices {
                        let _ = writeln!(
                            out,
                            "                cand {} '{}'",
                            choice,
                            escape_single_doubled(choice)
                        );
                    }
                    out.push_str("                return\n");
                }
                ValueHint::None => {
                    out.push_str("                return\n");
                }
            }
            out.push_str("            }\n");
        }
        out.push_str("        }\n");
    }
    out.push_str("    }\n\n");

    out.push_str("    if (and (or (==s $command 'pacbolt;completions') (==s $command 'pacbolt;completion')) (not (str:has-prefix $cur '-'))) {\n");
    out.push_str("        if (== $pos_count 1) {\n");
    for (name, desc) in SHELL_CHOICES {
        let _ = writeln!(
            out,
            "            cand {} '{}'",
            name,
            escape_single_doubled(desc)
        );
    }
    out.push_str("        }\n");
    out.push_str("        return\n");
    out.push_str("    }\n\n");

    out.push_str("    if (and (==s $command 'pacbolt;ui') (not (str:has-prefix $cur '-')))\n");
    out.push_str("        {\n        if (== $pos_count 1) {\n");
    for (name, desc) in UI_SUBCOMMAND_CHOICES {
        let _ = writeln!(
            out,
            "            cand {} '{}'",
            name,
            escape_single_doubled(desc)
        );
    }
    out.push_str("        }\n        return\n    }\n\n");

    out.push_str("    var completions = [\n");
    out.push_str("        &'pacbolt'={\n");
    for cmd in COMMANDS {
        let _ = writeln!(
            out,
            "            cand {} '{}'",
            cmd.name,
            escape_single_doubled(cmd.summary)
        );
    }
    out.push_str("            cand -h 'Show help'\n");
    out.push_str("            cand --help 'Show help'\n");
    out.push_str("            cand -v 'Show version'\n");
    out.push_str("            cand --version 'Show version'\n");
    out.push_str("        }\n");

    for cmd in COMMANDS {
        for name in std::iter::once(cmd.name).chain(cmd.aliases.iter().copied()) {
            let _ = writeln!(out, "        &'pacbolt;{}'={{", name);
            for f in cmd.flags {
                let _ = writeln!(
                    out,
                    "            cand {} '{}'",
                    flag_cli_token(f.name),
                    escape_single_doubled(f.usage)
                );
            }
            out.push_str("            cand -h 'Show help'\n");
            out.push_str("            cand --help 'Show help'\n");
            out.push_str("        }\n");
        }
    }
    out.push_str("    ]\n");
    out.push_str("    if (has-key $completions $command) {\n");
    out.push_str("        $completions[$command]\n");
    out.push_str("    }\n");
    out.push_str("}\n");
    out
}

fn generate_powershell() -> String {
    let mut out = String::new();
    out.push_str("# Generated by pacbolt completions powershell\n\n");
    out.push_str("using namespace System.Management.Automation\n");
    out.push_str("using namespace System.Management.Automation.Language\n\n");
    out.push_str("Register-ArgumentCompleter -Native -CommandName 'pacbolt' -ScriptBlock {\n");
    out.push_str("    param($wordToComplete, $commandAst, $cursorPosition)\n\n");
    out.push_str("    $elements = $commandAst.CommandElements\n");
    out.push_str("    $command = 'pacbolt'\n");
    out.push_str("    $posCount = 0\n");
    out.push_str("    $lastIndex = $elements.Count - 1\n");
    out.push_str("    if ([string]::IsNullOrEmpty($wordToComplete)) {\n");
    out.push_str("        $lastIndex = $elements.Count\n");
    out.push_str("    }\n");
    out.push_str("    for ($i = 1; $i -lt $lastIndex; $i++) {\n");
    out.push_str("        $tok = $elements[$i].Extent.Text\n");
    out.push_str("        if (-not $tok.StartsWith('-')) {\n");
    out.push_str("            if ($command -eq 'pacbolt') {\n");
    out.push_str("                $command = \"$command;$tok\"\n");
    out.push_str("            }\n");
    out.push_str("            $posCount++\n");
    out.push_str("        }\n");
    out.push_str("    }\n");
    out.push_str("    $prev = ''\n");
    out.push_str("    if ($lastIndex -gt 1) {\n");
    out.push_str("        $prev = $elements[$lastIndex - 1].Extent.Text\n");
    out.push_str("    }\n\n");

    for cmd in COMMANDS {
        for f in cmd.flags {
            let ValueHint::Choices(choices) = f.value_hint else {
                continue;
            };
            let cmd_list: Vec<String> = std::iter::once(cmd.name)
                .chain(cmd.aliases.iter().copied())
                .map(|n| format!("'pacbolt;{}'", n))
                .collect();
            let flag_list: Vec<String> = if f.name.len() == 1 {
                vec![format!("'-{}'", f.name)]
            } else {
                vec![format!("'--{}'", f.name), format!("'-{}'", f.name)]
            };
            let _ = writeln!(
                out,
                "    if ($command -in @({}) -and $prev -in @({})) {{",
                cmd_list.join(", "),
                flag_list.join(", ")
            );
            out.push_str("        $choices = @(\n");
            for choice in choices {
                let _ = writeln!(
                    out,
                    "            [CompletionResult]::new('{}', '{}', [CompletionResultType]::ParameterValue, '{}')",
                    choice,
                    choice,
                    escape_single_doubled(f.usage)
                );
            }
            out.push_str("        )\n");
            out.push_str(
                "        return $choices | Where-Object { $_.CompletionText -like \"$wordToComplete*\" }\n",
            );
            out.push_str("    }\n");
        }
    }
    out.push('\n');

    out.push_str("    if ($prev.StartsWith('-')) {\n");
    for cmd in COMMANDS {
        let value_flags: Vec<&FlagSpec> = cmd
            .flags
            .iter()
            .filter(|f| f.kind != FlagKind::Bool && !matches!(f.value_hint, ValueHint::Choices(_)))
            .collect();
        if value_flags.is_empty() {
            continue;
        }
        let cmd_list: Vec<String> = std::iter::once(cmd.name)
            .chain(cmd.aliases.iter().copied())
            .map(|n| format!("'pacbolt;{}'", n))
            .collect();
        let mut flag_list = Vec::new();
        for f in value_flags {
            if f.name.len() == 1 {
                flag_list.push(format!("'-{}'", f.name));
            } else {
                flag_list.push(format!("'--{}'", f.name));
                flag_list.push(format!("'-{}'", f.name));
            }
        }
        let _ = writeln!(
            out,
            "        if ($command -in @({}) -and $prev -in @({})) {{ return }}",
            cmd_list.join(", "),
            flag_list.join(", ")
        );
    }
    out.push_str("    }\n\n");

    out.push_str("    if ($command -in @('pacbolt;completions', 'pacbolt;completion') -and -not $wordToComplete.StartsWith('-')) {\n");
    out.push_str("        if ($posCount -eq 1) {\n");
    out.push_str("            $shells = @(\n");
    for (name, desc) in SHELL_CHOICES {
        let _ = writeln!(
            out,
            "                [CompletionResult]::new('{}', '{}', [CompletionResultType]::ParameterValue, '{}')",
            name,
            name,
            escape_single_doubled(desc)
        );
    }
    out.push_str("            )\n");
    out.push_str("            return $shells | Where-Object { $_.CompletionText -like \"$wordToComplete*\" }\n");
    out.push_str("        }\n");
    out.push_str("        return\n");
    out.push_str("    }\n\n");

    out.push_str(
        "    if ($command -eq 'pacbolt;ui' -and -not $wordToComplete.StartsWith('-')) {\n",
    );
    out.push_str("        if ($posCount -eq 1) {\n            $subs = @(\n");
    for (name, desc) in UI_SUBCOMMAND_CHOICES {
        let _ = writeln!(
            out,
            "                [CompletionResult]::new('{}', '{}', [CompletionResultType]::ParameterValue, '{}')",
            name,
            name,
            escape_single_doubled(desc)
        );
    }
    out.push_str("            )\n");
    out.push_str("            return $subs | Where-Object { $_.CompletionText -like \"$wordToComplete*\" }\n");
    out.push_str("        }\n        return\n    }\n\n");

    out.push_str("    $completions = switch ($command) {\n");
    out.push_str("        'pacbolt' {\n");
    for cmd in COMMANDS {
        let _ = writeln!(
            out,
            "            [CompletionResult]::new('{}', '{}', [CompletionResultType]::ParameterValue, '{}')",
            cmd.name,
            cmd.name,
            escape_single_doubled(cmd.summary)
        );
    }
    out.push_str("            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Show help')\n");
    out.push_str("            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Show help')\n");
    out.push_str("            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Show version')\n");
    out.push_str("            [CompletionResult]::new('--version', '--version', [CompletionResultType]::ParameterName, 'Show version')\n");
    out.push_str("            break\n");
    out.push_str("        }\n");

    for cmd in COMMANDS {
        for name in std::iter::once(cmd.name).chain(cmd.aliases.iter().copied()) {
            let _ = writeln!(out, "        'pacbolt;{}' {{", name);
            for f in cmd.flags {
                let tok = flag_cli_token(f.name);
                let _ = writeln!(
                    out,
                    "            [CompletionResult]::new('{}', '{}', [CompletionResultType]::ParameterName, '{}')",
                    tok,
                    tok,
                    escape_single_doubled(f.usage)
                );
            }
            out.push_str("            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Show help')\n");
            out.push_str("            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Show help')\n");
            out.push_str("            break\n");
            out.push_str("        }\n");
        }
    }
    out.push_str("    }\n\n");
    out.push_str(
        "    $completions | Where-Object { $_.CompletionText -like \"$wordToComplete*\" }\n",
    );
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_shell_names_and_aliases() {
        assert_eq!(Shell::parse("bash").unwrap(), Shell::Bash);
        assert_eq!(Shell::parse("BASH").unwrap(), Shell::Bash);
        assert_eq!(Shell::parse(" zsh ").unwrap(), Shell::Zsh);
        assert_eq!(Shell::parse("fish").unwrap(), Shell::Fish);
        assert_eq!(Shell::parse("nushell").unwrap(), Shell::Nushell);
        assert_eq!(Shell::parse("nu").unwrap(), Shell::Nushell);
        assert_eq!(Shell::parse("elvish").unwrap(), Shell::Elvish);
        assert_eq!(Shell::parse("elv").unwrap(), Shell::Elvish);
        assert_eq!(Shell::parse("powershell").unwrap(), Shell::PowerShell);
        assert_eq!(Shell::parse("pwsh").unwrap(), Shell::PowerShell);
        assert_eq!(Shell::parse("ps").unwrap(), Shell::PowerShell);
        assert!(Shell::parse("tcsh").is_err());
        assert!(Shell::parse("").is_err());
    }

    #[test]
    fn all_shells_include_commands_flags_and_choices() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::Nushell,
            Shell::Elvish,
            Shell::PowerShell,
        ] {
            let script = generate(shell);
            assert!(!script.is_empty(), "{:?} produced empty output", shell);
            for cmd in COMMANDS {
                assert!(
                    script.contains(cmd.name),
                    "{:?} missing subcommand {}",
                    shell,
                    cmd.name
                );
                for f in cmd.flags {
                    let needle = if shell == Shell::Fish || shell == Shell::Nushell {
                        f.name.to_string()
                    } else {
                        flag_cli_token(f.name)
                    };
                    assert!(
                        script.contains(&needle),
                        "{:?} missing flag {} for {}",
                        shell,
                        needle,
                        cmd.name
                    );
                }
            }
            for choice in ["https", "http", "any"] {
                assert!(
                    script.contains(choice),
                    "{:?} missing protocol choice {}",
                    shell,
                    choice
                );
            }
            for choice in ["builtin", "ndjson"] {
                assert!(
                    script.contains(choice),
                    "{:?} missing --ui choice {}",
                    shell,
                    choice
                );
            }
            for (name, _) in UI_SUBCOMMAND_CHOICES {
                assert!(
                    script.contains(name),
                    "{:?} missing ui subcommand {}",
                    shell,
                    name
                );
            }

            for name in SHELL_NAMES {
                assert!(
                    script.contains(name),
                    "{:?} missing shell choice {}",
                    shell,
                    name
                );
            }
        }
    }

    #[test]
    fn escape_helpers_handle_special_chars() {
        assert_eq!(escape_zsh_single("it's"), "it'\\''s");
        assert_eq!(escape_zsh_desc("a:b[c]d'e\\f"), "a\\:b\\[c\\]d'\\''e\\\\f");
        assert_eq!(escape_fish_single("a\\b'c"), "a\\\\b\\'c");
        assert_eq!(escape_single_doubled("paru's"), "paru''s");
    }
}
