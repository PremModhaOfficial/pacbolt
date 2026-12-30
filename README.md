# pacbolt

Fast Arch Linux **unified pacman + AUR** updater, mirror benchmarker, diagnostic tool, and tuner — built in pure Go (zero external dependencies).

`pacbolt` keeps **100% of pacman's dependency resolution, PGP verification, conflict checks, hooks, and atomic installation** intact, while speeding up both official repos **and** AUR:

1. **Diagnoses pacman + AUR bottlenecks (`pacbolt diagnose`)**
   - Parses `/var/log/pacman.log` into DB sync, download/wait, install, and ALPM hook timings.
   - Audits `/etc/pacman.conf`, `/etc/pacman.d/mirrorlist`, `/etc/xdg/reflector/reflector.conf`, `reflector.timer`, `/etc/makepkg.conf` (`MAKEFLAGS`, `BUILDDIR`, `PKGEXT`, `OPTIONS=(debug lto)`, `ccache`), and kernel presets/hooks.
   - Checks foreign packages via AUR RPC v5 for prebuilt `-bin` alternatives (`paru` → `paru-bin`, `yay` → `yay-bin`, etc.).
2. **Benchmarks real mirror throughput (`pacbolt mirrors`)**
   - Queries official Arch mirror status, filters synced mirrors, and concurrently probes real download speed (MiB/s) and TTFB latency.
   - Supports atomic writes with timestamped backups (`--apply`).
3. **Unified concurrent pacman + AUR updates (`pacbolt update`)**
   - Downloads official pacman packages across multiple mirrors in parallel (work-stealing pool, live EWMA mirror scoring, circuit-breaking, stall timeout, `Range` resume, byte-size check, `.sig` prefetching).
   - **Concurrently** checks AUR RPC v5 and shallow-clones outdated AUR PKGBUILDs while pacman downloads run.
   - Prefetches AUR sources in parallel, respects topological AUR dependency layers, builds with `PKGEXT='.pkg.tar'`, and installs all built AUR packages in a **single batched `pacman -U` transaction** (avoiding repeated snap-pac/icon/desktop hooks).
4. **Standalone AUR tool (`pacbolt aur`)**
   - Fast batched update checker, parallel PKGBUILD/source prefetch, batched installer, and `--bin-alts` scanner to swap slow source builds for prebuilt `-bin` packages.
5. **Tunes pacman + makepkg + reflector safely (`pacbolt tune`)**
   - Previews minimal diffs by default; writes timestamped `.bak` backups before applying with `--apply`.
   - Sets `ParallelDownloads = 10`, `MAKEFLAGS="-j$(nproc)"`, `PKGEXT='.pkg.tar'`, `OPTIONS=(... !debug ...)`, optional `BUILDDIR=/tmp/makepkg` (`--with-tmpfs`), optional `!lto` (`--disable-lto`), enables `ccache` when installed, and switches `reflector.conf` to `--sort rate` with regional countries.

## Build & Install

```bash
go build -o pacbolt .
sudo install -m 0755 pacbolt /usr/local/bin/pacbolt
```

## Quickstart

```bash
# 1. Inspect both pacman & AUR bottlenecks (read-only)
pacbolt diagnose

# 2. Benchmark and apply fast regional mirrors
pacbolt mirrors --country IN,SG,JP --top 15
sudo pacbolt mirrors --country IN,SG,JP --top 15 --apply

# 3. Preview & apply pacman + makepkg (AUR) + reflector optimizations
pacbolt tune
sudo pacbolt tune --apply

# 4. Run a unified pacman + AUR update
pacbolt update
pacbolt update --dry-run      # preview both pacman + AUR
pacbolt update --pacman-only  # official repos only
pacbolt update --aur-only     # AUR only
pacbolt update --aur-helper   # delegate AUR step to paru/yay

# 5. Find slow source AUR packages with prebuilt -bin replacements
pacbolt aur --bin-alts
```

## Tests

```bash
go test -v ./...
```
