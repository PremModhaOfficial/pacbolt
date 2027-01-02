<p align="center">
  <img src="docs/assets/hero-banner.jpg" alt="pacbolt — Fast, Safe Arch Linux Updates" width="100%" />
</p>

<p align="center">
  <a href="https://premmodhaofficial.github.io/pacbolt/"><strong>Read the Engineering Launch Post &amp; Interactive Demo →</strong></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Arch_Linux-pacman_%2B_AUR-38bdf8?style=flat-square&logo=archlinux&logoColor=white" alt="Arch Linux" />
  <img src="https://img.shields.io/badge/Rust_Winner-2.63_MiB_%7C_5.5_MiB_RSS-fb923c?style=flat-square&logo=rust&logoColor=white" alt="Rust Winner" />
  <img src="https://img.shields.io/badge/Real_Arch_E2E-9%2F9_%C3%973_PASS-34d399?style=flat-square" alt="9/9 x3 E2E" />
  <img src="https://img.shields.io/badge/Partial_Upgrades-Zero_(Invariant_1)-059669?style=flat-square" alt="Zero Partial Upgrades" />
</p>

---

**`pacbolt`** is a single native CLI that makes Arch Linux **`pacman` + AUR** updates dramatically faster — while keeping **100% of `pacman`'s dependency resolution, PGP signature verification, conflict checks, ALPM hooks, and atomic transactions** intact.

### 20-Second Launch Film

<p align="center">
  <a href="https://premmodhaofficial.github.io/pacbolt/#launch-video">
    <img src="docs/assets/brag.jpg" alt="Watch the 20s pacbolt launch film" width="85%" />
  </a>
  <br />
  <em>Click the poster to watch inline on the <a href="https://premmodhaofficial.github.io/pacbolt/#launch-video">launch page</a> (WebM VP9 + H.264 MP4, 1920×1080 @ 30fps), or download <a href="https://github.com/PremModhaOfficial/pacbolt/raw/main/docs/assets/brag.mp4"><code>brag.mp4</code></a> / <a href="https://github.com/PremModhaOfficial/pacbolt/raw/main/docs/assets/brag.webm"><code>brag.webm</code></a>.</em>
</p>

---

## Core Capabilities

| Command | What it does |
| --- | --- |
| **`pacbolt diagnose`** | Concurrently audits `pacman.conf`, `makepkg.conf.d`, `reflector.conf`, `/tmp` tmpfs headroom, `-debug` bloat, `-bin` AUR swap opportunities, and `/var/log/pacman.log` sync/hook timings — sorted `CRITICAL → OK`. |
| **`pacbolt mirrors`** | 2-stage geo-diverse benchmarker (fast TTFB screen → low-concurrency throughput race). Rejects HTTP `503`, HTML captive portals, and HTTPS downgrades; writes `/etc/pacman.d/mirrorlist` atomically with `fsync` + timestamped backup (`--apply`). |
| **`pacbolt update`** | Syncs into an isolated `0700` temp DB (preserving exact `mtime`), prefetches official packages in parallel across your fastest mirrors (EWMA + `1/(1+inflight)` scheduler, HTTP `206` resume, stall watchdog, circuit breakers, pipelined `.sig`), overlaps AUR RPC v5 checks, and hands off to atomic `sudo pacman -Syu --needed`. |
| **`pacbolt aur`** | Batched AUR RPC v5 queries, pure ALPM `vercmp`, virtual `Provides` DAG layering, parallel layer builds with remainder-distributed `MAKEFLAGS`, split-package precision (never installs unwanted sub-packages), `--bin-alts` scanner, and `--devel` VCS tracking. |
| **`pacbolt tune`** | Dry-run unified diffs by default. With `--apply`, runs transactional 2-phase preflight/stage/validate/rollback across `pacman.conf` (`pacman-conf`), `/etc/makepkg.conf.d/99-pacbolt.conf` (`bash -n`), and token-preserving `reflector.conf` patching. |
| **`pacbolt metrics`** | Inspects local observability telemetry, phase shares, anomaly detection, latency percentiles, ledger pruning, and Chrome/Perfetto or OTLP/JSON trace exports. |
| **`pacbolt completions`** | Generates shell completion scripts for `bash`, `zsh`, `fish`, `nushell` (`nu`), `elvish` (`elv`), and `powershell` (`pwsh`/`ps`) from the CLI's single source of truth. |
| **`pacbolt ui`** | Pluggable headless UI protocol: `list` installed skins, `record`/`replay` NDJSON event traces, and `demo` the live trace (`--ui` / `PACBOLT_UI`, `--ui-record`). Ships the zero-dependency `examples/uis/mission-control/` reference skin. |

---

## Safety by Construction

1. **Zero Partial Upgrades:** Prefetch syncs only into an isolated temp DB. `/var/lib/pacman/sync` remains byte-identical until real `sudo pacman -Syu` commits atomically.
2. **Untrusted Code Review by Default:** Displays the full ANSI-sanitized `PKGBUILD`, `*.install`, and tracked files and aborts cleanly on EOF unless explicitly approved (opt-in `--noconfirm-aur` skips review).
3. **Live `sudo -k` Ticket Invalidation:** Invalidates cached `sudo` credentials before every `makepkg` invocation so untrusted `prepare()`/`build()` hooks cannot hijack a warm root ticket.
4. **Hardened Cache & Atomic Writes:** Enforces `O_NOFOLLOW`, regular-file & UID ownership checks on cached packages, strict HTTP `206 Content-Range` validation, and symlink-safe atomic backups.

---

## Language Race: Go vs. Blood vs. Rust (Real Arch Linux E2E)

We implemented the same `pacbolt` spec (`DESIGN.md`) in **Rust** (`rust/`), **Blood** (`blood/`), and **Go** (repo root), and benchmarked all three against our Go `v0.4.0` baseline inside real `archlinux:base-devel` containers using our neutral Kiri/Docker harness ([`e2e/run.sh`](e2e/run.sh)) across **3 rotated rounds (12 isolated containers, 4 CPUs each)** covering 9 real E2E tests (`T1`–`T9`, including GPG-signed repos, 503/captive-portal failover, live `sudo -k` canary, 2-layer AUR dep ordering, and split-package precision):

| Implementation | Real Arch E2E (3r) | Binary Size | Diagnose Peak RSS | Prefetch `T4` | Atomic Install `T6` | 2-Layer AUR `T8` |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| **Rust (`rust/`)** 🏆 | **9/9 ×3** | **2.09 MiB** | **5,664 KiB** | 296 ms | **664 ms** | 13,230 ms |
| **Blood (`blood/`)** | **9/9 ×3** | 3.01 MiB | 14,980 KiB | 294 ms | 804 ms | **12,145 ms** |
| **Go (tuned)** | **9/9 ×3** | 10.82 MiB | 14,432 KiB | 294 ms | 720 ms | 15,097 ms |
| **Go baseline (`v0.4.0`)** | **9/9 ×3** | 10.66 MiB | 14,808 KiB | **288 ms** | 696 ms | 15,252 ms |

*Contest table reflects pre-TUI core commit `8efcf2e` (2.09 MiB); current `HEAD` with the Ratatui split-pane Gantt TUI and local telemetry builds to **2.63 MiB** stripped.*

*On a real Arch Linux host with broken default `reflector` mirrors (`0.61 MiB/s`, `1079ms` TTFB), `pacbolt mirrors` found `5.46 MiB/s` at `56ms` TTFB (**9× throughput, 19× lower latency**).*

---

## Quickstart

### Install the Winning Rust Binary (`rust/`, 2.63 MiB)

```bash
git clone https://github.com/PremModhaOfficial/pacbolt.git
cd pacbolt/rust
cargo build --release
install -m 0755 target/release/pacbolt ~/.local/bin/pacbolt
# Optional system-wide install (Rust binary auto-elevates via sudo from ~/.local/bin too):
sudo install -m 0755 target/release/pacbolt /usr/local/bin/pacbolt
```

*(Pure-Go zero-dependency alternative from repo root: `go build -o pacbolt .`)*

### First-Run Workflow

```bash
# 1. Inspect both pacman & AUR bottlenecks (read-only)
pacbolt diagnose

# 2. Benchmark & atomically update /etc/pacman.d/mirrorlist (keeps backup; auto-elevates via sudo)
pacbolt mirrors --top 10 --apply

# 3. Preview, then apply safe pacman + makepkg.conf.d + reflector tuning
pacbolt tune
pacbolt tune --apply

# 4. Run full accelerated official + AUR update
pacbolt update

# 5. Find slow source AUR packages with prebuilt -bin replacements
pacbolt aur --bin-alts
```

---

### Shell Completions

The AUR packages automatically install completions for `bash`, `zsh`, `fish`, and `nushell`. For manual installs or other shells:

```bash
# Bash
mkdir -p ~/.local/share/bash-completion/completions
pacbolt completions bash > ~/.local/share/bash-completion/completions/pacbolt

# Zsh (ensure ~/.zfunc is on $fpath before compinit, or source directly)
mkdir -p ~/.zfunc
pacbolt completions zsh > ~/.zfunc/_pacbolt

# Fish
mkdir -p ~/.config/fish/completions
pacbolt completions fish > ~/.config/fish/completions/pacbolt.fish

# Nushell (then `source ~/.config/nushell/pacbolt.nu` in config.nu)
pacbolt completions nushell | save -f ~/.config/nushell/pacbolt.nu

# Elvish
mkdir -p ~/.config/elvish/lib
pacbolt completions elvish > ~/.config/elvish/lib/pacbolt.elv

# PowerShell
pacbolt completions powershell | Out-String | Invoke-Expression
```

---

## Pluggable Headless UI Protocol (`--ui`, `PACBOLT_UI`, `pacbolt ui`)

`pacbolt update` and `pacbolt aur` can render through a pluggable headless UI protocol instead of the built-in Ratatui TUI.

```bash
# Select a UI mode: builtin (default), ndjson, an installed skin name, or path to an executable
pacbolt update --ui ndjson
PACBOLT_UI=ndjson pacbolt update
pacbolt update --ui ./examples/uis/mission-control/run

# Record protocol events as NDJSON alongside any UI mode
pacbolt update --ui ndjson --ui-record /tmp/pacbolt-trace.jsonl

# Manage skins and traces
pacbolt ui list
pacbolt ui demo --ui ndjson --speed 0
pacbolt ui demo --ui ./examples/uis/mission-control/run
pacbolt ui record --out /tmp/pacbolt-demo.jsonl
pacbolt ui replay /tmp/pacbolt-demo.jsonl --ui ndjson --speed 0
```

- **Precedence:** `--ui` > `PACBOLT_UI` > `builtin`. Literals are case-insensitive: `builtin`/`default` and `ndjson`/`json`/`headless`; names are looked up under `$XDG_CONFIG_HOME/pacbolt/uis`, `$XDG_DATA_HOME/pacbolt/uis`, `/usr/share/pacbolt/uis`, and (non-root only) `./examples/uis`. A path containing `/`, starting with `.`, or starting with `~` is resolved directly.
- **Protocol:** the engine spawns the skin with `PACBOLT_UI_SOCK` (an AF_UNIX stream socket inside a private `0700` dir with a `0600` socket) and `PACBOLT_UI_PROTO=1`. Engine events are one JSON object per line (`hello`, `node_add`, `node_start`, `node_update`, `node_finish`, `node_collapse`, `telemetry`, `log`, `suspend`, `resume`, `finish`); the skin replies with `{"type":"cancel"}`, `{"type":"suspended"}`, or `{"type":"exit_hold"}`. `ndjson` mode writes the same events to stdout.
- **Suspend/resume contract:** on `suspend` the skin must leave the alternate screen and restore cooked TTY before sending `suspended`; on `resume` it re-enters its UI and redraws. Interactive tools (`sudo`, `pacman -Syu`, AUR review) then own the TTY safely.
- **`--plain` conflict:** explicit `--plain` cannot be combined with an explicit non-builtin `--ui`; validation fails before any sync, network, or sudo work.
- **Root safety:** when running as root, the external UI executable and every ancestor directory up to `/` must be owned by `root` and not group/world-writable. Otherwise `pacbolt` refuses to run it and recommends running unprivileged or installing a root-owned skin under `/usr/share/pacbolt/uis/`.
- **Reference skin:** `examples/uis/mission-control/` is a zero-dependency (Python stdlib only) NASA/Starship Mission Control skin with live MET clock, stage strip, task table, telemetry gauges, mirror matrix, COMMS log, DEC 2026 synchronized output, live resize, and a finish hold screen. See `examples/uis/mission-control/RECIPE.md` to build your own skin in any language.

---

## Arch Packages (AUR + GitHub Releases)

Auto-elevation applies to the Rust binary only: the Go and Blood implementations do not auto-elevate. In the Rust binary, `pacbolt mirrors --apply` and `pacbolt tune --apply` work directly from any install location: when run as a non-root user, pacbolt re-runs itself under `sudo` using its resolved absolute binary path, so installing to `~/.local/bin` or `~/.cargo/bin` (outside sudo's `secure_path`) is fine. Set `PACBOLT_NO_AUTO_SUDO=1` to disable auto-elevation and run `sudo "$(command -v pacbolt)" ...` (or the exact binary path) manually.

### AUR packages (recommended)

Packaging templates live in [`packaging/aur/`](packaging/aur):

- [`packaging/aur/pacbolt/PKGBUILD`](packaging/aur/pacbolt/PKGBUILD) — builds the Rust winner from the tagged source tarball.
- [`packaging/aur/pacbolt-bin/PKGBUILD`](packaging/aur/pacbolt-bin/PKGBUILD) — installs the prebuilt, stripped release binary.
- [`packaging/aur/pacbolt-git/PKGBUILD`](packaging/aur/pacbolt-git/PKGBUILD) — tracks the upstream git repository (VCS `-git` package).

Install with your AUR helper (once published to AUR), or build + install locally from the template with `makepkg`:

```bash
# Once published to AUR:
yay -S pacbolt        # or: paru -S pacbolt

# Or build locally from a clone of this repo:
git clone https://github.com/PremModhaOfficial/pacbolt.git
cd pacbolt/packaging/aur/pacbolt-git   # or packaging/aur/pacbolt for a tagged release
makepkg -si
```

### GitHub release tarball

Each tagged release publishes `pacbolt-<version>-x86_64-unknown-linux-gnu.tar.gz` (binary + `LICENSE` + `README.md` + `completions/`) plus `SHA256SUMS`. Download it from the [releases page](https://github.com/PremModhaOfficial/pacbolt/releases), then extract and install the binary:

```bash
curl -LO https://github.com/PremModhaOfficial/pacbolt/releases/download/v0.3.0/pacbolt-0.3.0-x86_64-unknown-linux-gnu.tar.gz
curl -LO https://github.com/PremModhaOfficial/pacbolt/releases/download/v0.3.0/SHA256SUMS
sha256sum -c SHA256SUMS
tar xzf pacbolt-0.3.0-x86_64-unknown-linux-gnu.tar.gz
sudo install -Dm755 pacbolt /usr/bin/pacbolt
```

### Manual build (from source)

```bash
git clone https://github.com/PremModhaOfficial/pacbolt.git
cd pacbolt/rust
cargo build --release --locked
sudo install -m 0755 target/release/pacbolt /usr/bin/pacbolt
```

---

## Reproducing the Real Arch Linux E2E Suite

Requires Docker or [Kiri](https://github.com/libracoder/kiri):

```bash
./e2e/run.sh --rebuild ./rust/target/release/pacbolt rust
# Head-to-head rotated 3-round comparison:
./e2e/run.sh --rounds 3 --compare rust=./rust/target/release/pacbolt go=./pacbolt
```

---

## Credits

See [docs/assets/CREDITS.md](docs/assets/CREDITS.md) for launch video music (CC BY 4.0) and SFX (CC0) attributions.
