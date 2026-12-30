# pacbolt (Blood rewrite)

A full rewrite of the Go `pacbolt` (v0.3.0) in **Blood 0.0.27**. It implements the same CLI surface and behavior:

```
pacbolt diagnose
pacbolt mirrors  [flags]
pacbolt update   [flags]
pacbolt aur      [flags]
pacbolt tune     [flags]
pacbolt version | help
```

## Build, test, run

Requires Blood 0.0.27 and Clang 16+ (this machine: Blood 0.0.27, Clang 23).

```sh
cd blood
blood check                 # type, ownership, effect and service checking
blood lint                  # 0 findings (blood-lint.json allow list is empty)
blood lint --dead           # 0 dead definitions (1 test-only helper)
blood test                  # regression suite
BLOOD_JOBS=3 blood build -o ../pacbolt-blood
../pacbolt-blood diagnose
```

Dependencies are pinned in `package.lock` to the compiler release tag (`http`, `tls`). The compiler downloads the matching package releases on first `blood pkg fetch`.

## Layout

| File | Contents |
|---|---|
| `package.blood` | manifest (`http` + `tls` deps, `ffi: Ffi { symbols: ["fchown", "statfs", "uname"] }`) |
| `util.blood` | shared helpers: errors, string/number/byte formatting, timestamps, URL validation, path/glob helpers, redirect resolution, FFI (statfs/uname/fchown), durable atomic/exclusive writes with mode + owner preservation |
| `net_util.blood` | composite host layer (`BaseHost`), streaming redirect helper + buffered `http_get` over `Client.open`/`read_body` |
| `config.blood` | parsers for `pacman.conf`, mirrorlist, `makepkg.conf` + drop-ins, `reflector.conf`, `mkinitcpio.conf` |
| `mirrors.blood` | mirror status JSON, filtering/validation, Go-parity 2-stage benchmark (Stage 1 only for >Top+5/20 candidates, fresh Stage 2 TTFB, progress lines), mirrorlist render + atomic owner-preserving write/backup |
| `downloader.blood` | multi-mirror downloader: host-level EWMA/load balancing, circuit breaker, streaming `Client.open`/`read_body` to `.pacbolt.part` with Range resume, slow-drip/stall checks, size verification, inline `.sig` overlap/failover, live progress reporter |
| `aur.blood` | foreign list, batched AUR RPC v5 (timed), pure-`alpm` `vercmp`, `-bin` alternative scan, topological layers, safe shallow git sync, PKGBUILD review, parallel prefetch/build, batched `pacman -U` |
| `update.blood` | `checkupdates`-style isolated sync DB, `pacman -Sup` plan parsing, overlapped AUR prefetch, downloader handoff, direct libc `uname` arch detection, atomic `pacman -Syu` handoff |
| `tune.blood` | pacman/reflector patchers, makepkg drop-in renderer, LCS unified diff, validated atomic apply with `O_EXCL` backups and root owner preservation |
| `diagnose.blood` | `pacman.log` timing/hook parser, concurrent system audit (direct `statfs`, log/AUR/systemctl), findings analysis, report formatter |
| `main.blood` | CLI parsing with Go-exact help/error/numeric semantics, command handlers, SIGINT/SIGTERM watcher cancelling the command scope |
| `*_tests.blood` | regression tests across 9 test files (`config`, `tune`, `mirrors`, `downloader`, `aur`, `update`, `diagnose`, `util`, `cli`) |

Everything is one Blood package with a single `pacbolt` namespace (no imports). HTTPS/HTTP uses `http.Client.Reactor` (streaming bodies, keep-alive pooling, per-phase timeouts); parallel work uses `std.tasks.for_n_bounded` with `Shared<Mutex<...>>` / `Atomic` state, `http.Client` stubs for network unit tests, and `std.sys.Process`/`Fs` services throughout.

## Known differences vs the Go build

See [CONTEST-BLOOD.md](../CONTEST-BLOOD.md) for measured evidence and [BLOOD-COMPARISON.md](../BLOOD-COMPARISON.md) / [SWARM-REVIEW.md](../SWARM-REVIEW.md) for the historical baseline. In short: AUR RPC fetch is ~0.13–0.18 s slower in 5-run interleaved measurements (Blood's pre-alpha TLS/HTTP stack; JSON decode is 0.12 ms); signal cancellation cancels HTTP work promptly but an in-flight `pacman` child runs to completion; HTTPS uses Blood's unaudited pre-alpha `tls` package; non-UTF-8 config/log input is rejected; glob expansion supports `*`/`?` only; no proxy-from-environment support; binary is +9.2% vs the pre-contest Blood baseline (due to the streaming reactor provider) but 3.63× smaller than Go.
