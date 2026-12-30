# pacbolt Design & Architecture Specification (Elephant Spec)

Version: `0.4.0`
Status: Post-Goldfish hardened specification (all 3 DeepSeek Goldfish audits applied).

---

## 1. Problem Statement & Goals

Arch Linux updates are slow for four compounding reasons across **both** official repositories (`pacman`) and the **AUR**:

1. **Unbenchmarked / distant mirrors**: `reflector` sorted by global score or sync age (or overwritten by `reflector.timer`) routes downloads through slow or unreachable overseas mirrors.
2. **Single-mirror sequential fallback in `pacman`**: Even with `ParallelDownloads`, `pacman` hits mirror #1 per file and waits on stalls before failing over, without adaptive per-mirror speed tracking or load balancing.
3. **Serial, unoptimized AUR workflows**: Default `/etc/makepkg.conf` runs single-threaded (`MAKEFLAGS` unset), generates unused `-debug` packages (`OPTIONS=(... debug ...)`), recompresses large `-bin` apps with `zstd` (`PKGEXT='.pkg.tar.zst'`), and AUR helpers typically fetch, build, and invoke `pacman -U` (and all ALPM hooks such as `snap-pac`, `gtk-update-icon-cache`, `mkinitcpio`) serially.
4. **Lack of phase visibility**: Users cannot tell whether time is spent in DB sync, package downloads, extraction, ALPM hooks (`dkms`, `mkinitcpio`, `snap-pac`), or AUR compilation.

### Goals
- Single compiled Go binary (zero external Go module dependencies) that accelerates **both `pacman` and AUR** updates.
- Preserve **100% of `pacman`/`libalpm`'s security and transaction semantics**: dependency resolution, PGP signature verification, file conflict checks, ALPM hooks, and atomic installation.
- Zero destructive changes by default: `diagnose`, `mirrors`, `tune`, `aur --bin-alts`, and `--dry-run` are read-only; system mutations require explicit `--apply` or interactive approval.

### Non-Goals
- Replacing `libalpm` or installing packages without `pacman`.
- Overwriting `/var/lib/pacman/sync/*.db` directly outside `pacman`.
- Unattended installation of unreviewed AUR `PKGBUILD`s by default.

---

## 2. Module Architecture & Contracts

| Package | Path | Responsibility |
| --- | --- | --- |
| `main` | `main.go` | CLI dispatch (`diagnose`, `mirrors`, `update`, `aur`, `tune`, `version`), signal handling (`SIGINT`/`SIGTERM`), exit codes (`flag.ErrHelp` → 0; errors/AUR failures → 1). |
| `config` | `internal/config/config.go` | Parsers for `/etc/pacman.conf` (with `Include` globs, duplicate repo merging, multiple `CacheDir`s), `/etc/pacman.d/mirrorlist`, `/etc/makepkg.conf` + `/etc/makepkg.conf.d/*.conf` (multiline arrays, `+=`, inline `#` comments), `/etc/xdg/reflector/reflector.conf` (shell-token quoting, short flags, `--k=v`), `/etc/mkinitcpio.conf` + presets. |
| `diagnose` | `internal/diagnose/diagnose.go` | Concurrent system audit (`sync.WaitGroup`): fast `/var/log/pacman.log` phase & hook duration parser (including `[ALPM-SCRIPTLET]` trailing hooks, no-op `-Syu` filtering), `syscall.Statfs("/tmp")`, AUR `-bin`/`-vcs`/`-debug` inventory + `-bin` alternatives, actionable severity-ranked report. |
| `mirrors` | `internal/mirrors/mirrors.go` | Arch mirror status JSON fetcher, strict URL/protocol/age filtering, geographically diverse 2-stage benchmarker (Stage 1 TTFB screen → Stage 2 low-concurrency throughput test), directive-injection-safe mirrorlist renderer & atomic `fsync` writer. |
| `downloader` | `internal/downloader/downloader.go` | Host-keyed `mirrorPool` with EWMA speed + `1/(1+inflight)` load balancing + circuit breaker, HTTP/1.1 multi-TCP transport, pre-`Do` stall watchdog + slow-drip failover, `O_NOFOLLOW` resume with `Content-Range` checks, `ExtraCacheDirs` cache reuse, pipelined `.sig` workers, synchronized progress reporting. |
| `update` | `internal/update/update.go` | Unified pacman + AUR orchestrator: `checkupdates`-style isolated temp DB sync, `pacman -Sup` plan parser (including `file://` cached packages), concurrent background AUR check + PKGBUILD sync, atomic `sudo pacman -Syu --needed --cachedir ...` handoff, zero-duplication handoff to `aur.Run`. |
| `aur` | `internal/aur/aur.go` | Batched AUR RPC v5 client, pure-Go `alpm_pkg_vercmp`, `-bin` alternative finder, locked-protocol shallow `git fetch` + `reset --hard` sync, interactive PKGBUILD/diff review gate, `sudo -k` ticket drop, topological layering (`Depends` + `MakeDepends` + `CheckDeps`), batched official-repo dep install (`pacman -T` → `pacman -S --asdeps`), parallel per-layer builds with scaled `MAKEFLAGS`, split-package-accurate `--packagelist` filtering, per-layer batched `sudo pacman -U --needed --`. |
| `tune` | `internal/tune/tune.go` | Safe diff preview (LCS unified diff) & validated atomic writer for `/etc/pacman.conf` (`pacman-conf` check), `/etc/makepkg.conf.d/99-pacbolt.conf` drop-in (`bash -n` check), and `/etc/xdg/reflector/reflector.conf` (in-place flag patching preserving comments & custom options). |

---

## 3. Safety & Threat Model (Invariants)

### Invariant 1 — No Arch Linux Partial Upgrades
- `pacbolt update` MUST NEVER mutate `/var/lib/pacman/sync/*.db` before the final atomic upgrade.
- Planning & prefetching (`--dry-run`, `--no-install`, or pre-install download) create a `0700` temp DB (`pacbolt-db-*`), symlink `/var/lib/pacman/local`, copy `/var/lib/pacman/sync/*.db` **and** `*.db.sig` **preserving exact source mtimes (`os.Chtimes`)** so HTTP `If-Modified-Since` works accurately, run `fakeroot -- pacman -Sy --dbpath <tmpdb> --logfile /dev/null`, and fail closed if stderr reports `error:`.
- Installation always runs atomic `sudo pacman -Syu --needed` (with all configured `CacheDir`s plus the staging cache); if isolated sync fails during an install run, `update.Run` falls straight through to atomic `sudo pacman -Syu` rather than planning against a stale DB.
- If `pacman -Sup` returns `file://` URLs (all packages already cached), `update.Run` still executes `pacman -Syu --needed`; any malformed/unsafe line (`plan.Dropped > 0`) fails closed instead of reducing the plan to empty.

### Invariant 2 — No Silent Arbitrary Code Execution from AUR
- Because `makepkg` sources `PKGBUILD` as bash even during `--verifysource` and `--packagelist`, **no `makepkg` subprocess may execute on an unreviewed `PKGBUILD`**.
- `aur.Run` displays the **full, non-truncated** ANSI-sanitized `git diff --no-ext-diff <prev>..HEAD -- .` (or all tracked files including `PKGBUILD` and `*.install` on fresh clones/missing diffs) and requires per-base interactive confirmation unless `--noconfirm-aur` is explicitly supplied.
- Official-repo dependencies are installed **once** across all approved packages before builds; `pacbolt` then runs `sudo -k` (failing closed on error) **immediately before** `startBackgroundPrefetch` (`makepkg --verifysource`) and before every subsequent layer's untrusted builds.
- Each package base builds into a fresh private `0700` per-run `PKGDEST` with per-base `SRCDEST` (preventing cross-build symlink hijacking and `SRCDEST` `.part` races), using a bounded 64 KiB tail ring buffer and `Setpgid` process-group termination.
- `pacbolt aur` (except `--dry-run` / read-only `--bin-alts`) and unified `pacbolt update` refuse to run when `EUID == 0` (except `--dry-run` or `--pacman-only`). `--aur-helper` rejects `--dry-run`/`--no-install` and drops `sudo` tickets first.

### Invariant 3 — Strict Input, Path, URL, and Command Confinement
- AUR `Name` and `PackageBase` must satisfy `ValidatePkgName`: `^[a-z0-9@._+-]+$`, length `1..128`, no leading `.` or `-`, no `..`.
- Every AUR clone path is verified via `filepath.Rel(cleanCache, dir)` to remain a direct child of `cleanCache` before any `os.RemoveAll` or `git` command.
- `git` runs with `-c protocol.allow=never -c core.hooksPath=/dev/null` (plus only the expected scheme `https`/`http`/`file`) and `--` before URLs/paths; updates fetch from the explicit `repoURL` rather than trusting local `.git/config` `origin`.
- Package filenames (`Task.FileName`) are extracted from `path.Base(u.Path)` and validated against `/`, `\`, `\x00`, `.`, `..`.
- All `pacman -S`, `pacman -T`, and `pacman -U` invocations pass `--` before package names/paths.
- `makepkg --packagelist` outputs are accepted only if `filepath.Dir(clean) == cleanPkgDest`, regular file, parsed pkgname does not end in `-debug`, and pkgname is in the `wanted` set for that `PackageBase`.

### Invariant 4 — Transport, Mirrorlist, & Cache Integrity
- Mirror URLs must parse cleanly with scheme matching `--protocol`, non-empty `Host`, and no whitespace/control characters (`\r`, `\n`, `\t`, `\x00`, space).
- Mirrorlist comment tokens (`CountryCode`) reject any non-`[A-Za-z0-9_-]` characters to prevent injecting directives (`SigLevel = Never`) into `/etc/pacman.conf`.
- HTTP clients reject `https://` → `http://` redirects (`CheckRedirect`), reject `text/html` captive portals during mirror probes, and cap response reads with `io.LimitReader`.
- Partial files (`.pacbolt.part`) are opened with `syscall.O_NOFOLLOW`, verified to be regular files owned by `os.Geteuid()`, require matching `Content-Range: bytes <existing>-` on HTTP `206`, are deleted on clean-EOF size mismatch (preventing cross-mirror corruption), and are cleaned up on terminal failure/cancellation.
- User cache directories use mode `0700`; when running as root (`--pacman-only`), world-writable or non-root-owned `--cache` dirs are rejected.

### Invariant 5 — Atomic, Validated, Reversible System File Writes
- System configs (`pacman.conf`, `reflector.conf`, `mirrorlist`, `99-pacbolt.conf`) refuse to overwrite symlinks (`os.Lstat`), preserve original file mode & ownership, stage to a same-directory temp file, validate syntax (`pacman-conf` / `bash -n`) before touching the live file, create `O_EXCL|O_NOFOLLOW` timestamped backups, `fsync` temp file + rename + `fsync` parent dir.
- Makepkg optimizations live in `/etc/makepkg.conf.d/99-pacbolt.conf` (deleting the file cleanly reverts all changes with zero `.pacnew` drift). Optional tmpfs builds use per-user `BUILDDIR="${XDG_RUNTIME_DIR:-/tmp/makepkg-${USER}}/makepkg"`.

---

## 4. Performance & Concurrency Model

1. **2-Stage Mirror Benchmarker (`internal/mirrors`)**:
   - When `--country` is unset, `Filter` round-robins up to 4 mirrors per country (up to 120 total) so Arch's Europe-biased `Score` does not discard fast Asian/Americas/Oceania mirrors.
   - **Stage 1**: High concurrency (`30`) lightweight `Range: bytes=0-0` TTFB screen eliminates slow/dead mirrors with minimal bandwidth (<100 KiB).
   - **Stage 2**: Low concurrency (`3`) `1 MiB` throughput test on only the top ~20 lowest-TTFB finalists, reusing keep-alive TCP/TLS connections and eliminating downlink self-contention.
2. **Adaptive Multi-Mirror Downloader (`internal/downloader`)**:
   - Largest-first scheduling minimizes tail latency.
   - `mirrorPool` keys by `scheme://host`, tracks `inflight` connections, and scores by `baseScore / float64(1 + inflight)`.
   - Consecutive failures (`>= 2`) trip a cooldown circuit breaker across all pending tasks.
   - Explicit `net.Dialer{Timeout: StallTimeout}`, pre-`Do` stall watchdog, throttled timer resets (`StallTimeout/4`), slow-drip failover (`< 32 KiB/s`), reusable 128 KiB worker buffers, HTTP/1.1 multi-TCP (`TLSNextProto: make(...)`), `ExtraCacheDirs` reuse of `/var/cache/pacman/pkg`, and dedicated `.sig` pipeline workers.
3. **Unified Pacman + AUR Pipeline (`internal/update` + `internal/aur`)**:
   - Background goroutine runs `pacman -Qm` + batched AUR RPC v5 + pure-Go `alpm_pkg_vercmp` + shallow `git fetch`/`clone` while pacman runs isolated DB sync and multi-mirror downloads; results pass directly into `aur.Run` with zero repeated work.
   - Per topological layer: batched `pacman -T` → single `pacman -S --asdeps --needed`, parallel `makepkg --verifysource`, parallel `makepkg` builds with scaled `MAKEFLAGS="-j<CPUs/workers>"` + `PKGEXT='.pkg.tar'`, and single batched `sudo pacman -U --needed --` per layer.

---

## 5. Testing Strategy (Unit/Race → Container E2E → Host)

### Layer 1: Fast Unit & Race Tests (`go test -race ./...`)
- Synthetic `httptest.Server` mirrors (fast, slow, 503 circuit-breaker, corrupt HTML EOF, captive portal, 206 resume), local bare `git` repos (dirty `PKGBUILD` + force push), config/diff edge cases, pure-Go `vercmp` matrix, and stateful progress callbacks under `-race`.

### Layer 2: Disposable Arch Linux Container E2E Tests (Kiri / Docker)
You do **not** need a second physical machine to end-to-end test a real Arch updater safely. Using **`kiri`** (`docker --context kiri`) or Docker with an `archlinux:base-devel` container gives a **real Arch Linux userspace** (`pacman`, `libalpm`, `fakeroot`, `makepkg`, `bash`, `pacman-conf`, `sudo`, `git`, `gpg`, `repo-add`) in milliseconds with zero risk to the host OS:
1. Build a local mock Arch repo (`repo-add`) with real signed `.pkg.tar.zst` + `.sig` packages served over two local mock HTTP mirrors (one fast, one 503/slow) inside the container.
2. Serve a local mock AUR RPC v5 HTTP server + local bare git PKGBUILD repos (including a split package and a 2-layer AUR dependency `libdemo` → `appdemo`), pointing the compiled binary via `PACBOLT_AUR_RPC_URL` and `PACBOLT_AUR_GIT_BASE`.
3. Run the real compiled `pacbolt` binary as a non-root container user with `NOPASSWD` `sudo` (and PTY/`yes` piping for interactive `pacman` prompts):
   - `sudo pacbolt tune --apply` → verify `/etc/pacman.conf` passes `pacman-conf`, `/etc/makepkg.conf.d/99-pacbolt.conf` passes `bash -n`, backups exist, symlinks rejected transactionally.
   - `pacbolt update --no-install` → verify `/var/lib/pacman/sync` mtime/hash is **unchanged** (Invariant 1) while staging cache has all packages + `.sig`.
   - `pacbolt update --noconfirm-aur` → verify real `pacman -Syu` installs official packages with GPG verification (and rejects tampered `.sig`), and real `makepkg` + `pacman -U` builds & installs both AUR layers in order while `sudo -n true` inside a test `PKGBUILD` fails (Invariant 2).
   - `pacbolt diagnose` → verify severity-ranked findings & zero false warnings after tuning.

### Layer 3: What Containers Cannot Cover (Real Machine / VM / ARM64)
- **Kernel/boot hooks**: Real `mkinitcpio`, `dkms`, `sbctl`, and `snap-pac` snapper hooks require a real Arch host or VM (QEMU/KVM).
- **Systemd timers**: Testing `reflector.timer` live requires a booted systemd VM or host (or `systemd-nspawn --boot`).
- **Real WAN routing**: Actual mirror latency/throughput can only be benchmarked on the target network.
- **ARM64 (`aarch64`)**: Only needed if targeting Arch Linux ARM (`aarch64` mirrors/repos); cross-compilation is `GOARCH=arm64 go build`, and container E2E can run under `qemu-user-static` (`--platform linux/arm64`) if desired.

---

## 6. Known Limitations / Watch Items for Review
- `aur.Run` currently checks `buildOne` cache reuse via `makepkg --packagelist` before building; if `PKGBUILD` runs dynamic `pkgver()`, `--packagelist` reflects the pre-`pkgver()` version until built.
- `aur.Run` uses `makepkg --noconfirm` without `--syncdeps` after `installMissingRepoDeps`; if a dependency is a virtual `provides` or fails batched install, `makepkg` will report missing deps instead of falling back to `--syncdeps` automatically.
- `update.Run` copies only `*.db` (not `*.db.sig` or `*.files`) into the isolated temp DB; if `SigLevel = DatabaseRequired` is enabled on a repo, `fakeroot pacman -Sy --dbpath <tmpdb>` re-downloads `.db.sig` (harmless, slightly slower first sync) and needs a readable `/etc/pacman.d/gnupg`.
- `update.Run` passes `opts.Sync` to `runPacmanInstall` (`-Syu`), which re-syncs the live DB right after the isolated DB sync; if an upstream package bumped between the isolated sync and live `-Syu`, `pacman` fetches just that updated package directly.
- `tune.Apply` checks `os.Geteuid() == 0` for `Chown`; `mirrors.WriteMirrorlistAtomically` preserves file `mode` but does not preserve `Uid`/`Gid` via `Chown`.
- `diagnose.Run` calls `aur.FindBinAlternatives` unconditionally (with 6s timeout); offline users wait up to the DNS/connect failure duration unless an `--offline` flag is added.
