# Building a Custom pacbolt External UI Skin

`pacbolt update --ui <skin>` and `pacbolt aur --ui <skin>` can drive any executable
that speaks the versioned NDJSON UI protocol over `PACBOLT_UI_SOCK`. No Rust
changes are required: write the skin in Python, shell, Go, C, or anything else.

The reference implementation is `examples/uis/mission-control/run` (Python stdlib
only). Copy its shape or just implement the small loop below.

## Quick Start Loop

```bash
# 1. Run the built-in demo trace against your executable (replays ~5.9s of events)
pacbolt ui demo --ui ./my-ui/run --speed 1.0

# 2. Record the demo trace, then iterate offline without touching pacman/AUR
pacbolt ui record --out /tmp/demo.jsonl
pacbolt ui replay /tmp/demo.jsonl --ui ./my-ui/run --speed 2.0

# 3. Check a recorded trace in NDJSON mode (one JSON event per stdout line)
pacbolt ui replay /tmp/demo.jsonl --ui ndjson --speed 0

# 4. Install as a named skin (optional)
mkdir -p ~/.config/pacbolt/uis/my-ui
cp my-ui/run ~/.config/pacbolt/uis/my-ui/run && chmod 0755 ~/.config/pacbolt/uis/my-ui/run
pacbolt ui list
pacbolt update --ui my-ui --dry-run
```

To skip the finish hold screen during iteration or in scripts, pass `--no-hold`.

## Skin Directory Layout

A named skin is a directory under one of:

1. `$XDG_CONFIG_HOME/pacbolt/uis/<name>/` (or `~/.config/pacbolt/uis/<name>/`)
2. `$XDG_DATA_HOME/pacbolt/uis/<name>/` (or `~/.local/share/pacbolt/uis/<name>/`)
3. `/usr/share/pacbolt/uis/<name>/`
4. `./examples/uis/<name>/` (non-root only)

The directory contains an executable `run` (mode `+x`) and optionally `ui.toml`:

```toml
name = "my-ui"
version = "0.1.0"
description = "My custom pacbolt UI"
command = "run"   # relative path inside the skin directory
```

`pacbolt ui list` discovers these directories. A direct path such as
`--ui ./my-ui/run` or `--ui /opt/my-ui/run` bypasses name lookup.

## Runtime Environment

When the engine spawns your skin it sets:

- `PACBOLT_UI_SOCK` — path to an AF_UNIX stream socket inside a private `0700`
  directory; the socket itself is `0600`.
- `PACBOLT_UI_PROTO` — protocol version (`1`).

Your `stdin`/`stdout`/`stderr` are inherited so you can own `/dev/tty` directly.
The skin runs in its own process group; when pacbolt is attached to a controlling
TTY it transfers foreground TTY control to the skin while active rendering owns
the terminal, reclaims it around `suspend`/`resume` for interactive subprocesses,
and restores the original foreground process group on shutdown. pacbolt kills
the skin's process group on shutdown if it does not exit cleanly.

Connect immediately after exec. The engine waits up to 3 seconds for a
connection; if the skin exits without connecting, pacbolt fails fast with a clear
error and cleans up the socket directory.

## Wire Format

One UTF-8 JSON object per `\n` line in both directions. Line length is capped at
64 KiB; oversized or malformed lines are discarded by the engine without
crashing the run.

### Engine -> Skin Events (`UiEvent`)

All events carry `"type"` and `"ts_ms"` (milliseconds since UI start).

| `type` | Key fields |
| --- | --- |
| `hello` | `proto`, `app`, `version`, `title` |
| `node_add` | `id`, `parent_id` (nullable), `tag`, `label`, `accent`, `status`, `detail`, `after_id` (nullable; insert after anchor sibling) |
| `node_start` | `id`, `detail` |
| `node_update` | `id`, `detail` (nullable), `accent` (nullable), `speed_bps` (nullable) |
| `node_finish` | `id`, `status`, `detail` |
| `node_collapse` | `id`, `collapsed` |
| `telemetry` | `total_pkgs`, `done_pkgs`, `cached_pkgs`, `bytes_done`, `bytes_total`, `speed_bps`, `active_conns` (HTTP download connections; `0` when `fetch_active` is false), `mirrors` (`host`, `status`, `speed_bps`, `active`, `failures`, `done`; cleared when fetch is inactive), plus optional `fetch_active`, `aur_outdated` (outdated AUR packages), `active_workers`, `aur_done` (built packages), `aur_total` (total AUR packages), `aur_layer_cur`, `aur_layer_total` (AUR dependency layer progress), `aur_failed`, `aur_skipped` (cached), `ledger_note` |
| `log` | `id`, `line` |
| `suspend` | `banner` |
| `resume` | (no extra fields) |
| `finish` | `kind` (`complete`, `up_to_date`, `failed`), `headline`, `lines` (summary strings), `exit_code`, `elapsed_ms`, `peak_speed_mbs`, `peak_rss_kib` |

Node `status` values: `queued`, `running`, `done`, `warn`, `failed`.
Accent values: `cyan`, `green`, `orange`, `amber`, `magenta`, `red`.

### Skin -> Engine Commands (`UiCommand`)

Send one JSON line per command:

```json
{"type":"cancel"}
{"type":"suspended"}
{"type":"exit_hold"}
```

- `cancel` — request run cancellation (equivalent to pressing `q`/Ctrl-C in the
  built-in TUI). The engine sets its cancel flag and the run unwinds cleanly.
- `suspended` — acknowledgement that the skin has left its full-screen UI and
  restored the cooked TTY; the engine stops waiting in `suspend` once received.
- `exit_hold` — release the `finish` hold screen; the engine exits and tears the
  session down.

## Suspend / Resume Contract

Before `sudo`, `pacman -Syu`, or interactive AUR review, the engine sends
`suspend` with a banner and waits up to 2 seconds for `suspended`:

1. Leave the alternate screen, show the cursor, disable raw mode, and restore
   the terminal's original termios so the subprocess owns the TTY.
2. Print the banner (plain text) if desired.
3. Send `{"type":"suspended"}`.
4. Stay alive and continue reading the socket; do not read stdin while suspended.

After the subprocess completes the engine sends `resume`; re-enter raw mode and
the alternate screen, redraw, and continue. If the UI crashes or disconnects,
the engine stops waiting so `suspend`/`finish` never hang.

On `finish`, draw the summary screen. In a TTY, wait for Enter / `q` / Esc /
Ctrl-C and then send `{"type":"exit_hold"}` before exiting `0`. In a non-TTY
context, print a concise plain summary, send `exit_hold`, and exit `0` right
away; never emit raw escape sequences when stdout is not a terminal.

## Security Notes

- **Root safety:** when `pacbolt` runs as root (`euid == 0`), it refuses to
  spawn a skin unless the resolved executable **and every ancestor directory up
  to `/`** are owned by `root` (`uid == 0`) and have no group/world write bits
  (`mode & 0o022 == 0`). A failure returns a clear error recommending running
  `pacbolt` unprivileged or installing a root-owned skin under
  `/usr/share/pacbolt/uis/`. This prevents a user-writable executable or
  directory from being executed with root privileges.
- `ui.toml` `command` must stay inside the skin directory: absolute paths,
  `..` components, and symlinks escaping the directory are rejected.
- The session socket lives in a freshly created unique `0700` directory and is
  chmodded `0600`; the directory and socket are removed on shutdown.
- Validate untrusted skin input: treat event strings as data, sanitize before
  printing if you echo them with terminal control characters.
- `--plain` and an explicit non-builtin `--ui` are mutually exclusive; flag
  validation runs before sync, network, or sudo work.
- `--ui-record` / `pacbolt ui record` traces contain only UI protocol events
  (package names, logs, summary lines) — avoid sharing traces from sensitive
  systems without review.
