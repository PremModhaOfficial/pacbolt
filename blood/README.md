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
blood lint                  # 0 findings (six style/perf/catch rules allowed in blood-lint.json)
blood lint --dead           # 0 dead definitions (1 test-only helper)
blood test                  # 21 tests
BLOOD_JOBS=5 blood build -o ../pacbolt-blood
../pacbolt-blood diagnose
```

Dependencies are pinned in `package.lock` to the compiler release tag (`http`, `tls`). The compiler downloads the matching package releases on first `blood pkg fetch`.

## Layout

| File | Contents |
|---|---|
| `package.blood` | manifest (`http` + `tls` deps, `ffi: Ffi {}` for `std.os.Libc`) |
| `util.blood` | shared helpers: errors, string/number/byte formatting, timestamps, URL validation, path/glob helpers, redirect resolution, durable atomic/exclusive writes |
| `net_util.blood` | composite host layer (`BaseHost`), redirect-following `http_get`/`http_get_timed_ua` |
| `config.blood` | parsers for `pacman.conf`, mirrorlist, `makepkg.conf` + drop-ins, `reflector.conf`, `mkinitcpio.conf` |
| `mirrors.blood` | mirror status JSON, filtering/validation, 2-stage TTFB+throughput benchmark, mirrorlist render + atomic write/backup |
| `downloader.blood` | multi-mirror downloader: host-level EWMA/load balancing, circuit breaker, cooldown, HTTP Range resume, size verification, `.sig` prefetch |
| `aur.blood` | foreign list, batched AUR RPC v5, pure-`alpm` `vercmp`, `-bin` alternative scan, topological layers, safe shallow git sync, PKGBUILD review, parallel prefetch/build, batched `pacman -U` |
| `update.blood` | `checkupdates`-style isolated sync DB, `pacman -Sup` plan parsing, overlapped AUR prefetch, downloader handoff, atomic `pacman -Syu -Su` handoff |
| `tune.blood` | pacman/reflector patchers, makepkg drop-in renderer, LCS unified diff, validated atomic apply with `O_EXCL` backups |
| `diagnose.blood` | `pacman.log` timing/hook parser, system audit, findings analysis, report formatter |
| `main.blood` | CLI parsing, command handlers, exit codes |
| `*_tests.blood` | 21 tests across 8 test files (`config`, `tune`, `mirrors`, `downloader`, `aur`, `update`, `diagnose`, `util`) |

Everything is one Blood package with a single `pacbolt` namespace (no imports). Parallel work uses `std.tasks.for_n_bounded` with `Shared<Mutex<...>>` / `Atomic` state, `http.Client` stubs for network unit tests, and `std.sys.Process`/`Fs` services throughout.

## Known differences vs the Go build

See [BLOOD-COMPARISON.md](../BLOOD-COMPARISON.md) and [SWARM-REVIEW.md](../SWARM-REVIEW.md). In short: buffered authenticated HTTP client instead of streaming, no live progress bar, no signal-driven cancellation, `/tmp` inspected via `df`, and unaudited pre-alpha TLS from Blood's `tls` package.
