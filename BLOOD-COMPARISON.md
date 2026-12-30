# pacbolt: Go v0.3.0 vs Blood rewrite

The original Go project (`main.go` + `internal/*`, 6,470 lines incl. tests) was rewritten in full in **Blood 0.0.27** under `blood/` (one package, 19 `.blood` files, 7,537 lines incl. tests; binary `pacbolt-blood`). A five-worker independent swarm review and follow-up fixes are recorded in [SWARM-REVIEW.md](SWARM-REVIEW.md).

## Verification

- `go vet ./...` / `go test ./...`: Go suite unchanged (7 tests, passing).
- `blood check`: ok
- `blood lint`: **0 findings**; `blood lint --dead`: **0 dead definitions** (1 test-only helper)
- `blood test`: **21/21 passed** (stub-driven network tests, local-git test, parser/patcher tests, new regression tests)
- `blood build -o ../pacbolt-blood`: succeeded; CLI version matches Go (`pacbolt 0.3.0`)
- Live read-only runs of both binaries on the same machine/session:

| Command | Go v0.3.0 | Blood rewrite | Output parity |
|---|---|---|---|
| `version` | 0.00 s | 0.00 s | **identical** |
| `diagnose` | 1.44 s, ~60.6 MB RSS | 1.03 s, ~60.3 MB RSS | **byte-identical** |
| `tune` / `tune --countries India,Singapore,Japan` | <0.01 s, 13.5 MB | <0.01 s, 11.7 MB | **identical** |
| `aur --bin-alts` | 1.03 s, 60.5 MB | 1.00 s, 60.6 MB | **identical** (yay→yay-bin, paru→paru-bin, spicetify-marketplace-bin) |
| `update --no-sync --dry-run` | 1.04 s, 60.5 MB | 1.24 s, 60.7 MB | **identical** (51 foreign, 1 outdated: claude-desktop) |
| `update --no-sync --pacman-only --dry-run` | — | — | **identical** |
| `mirrors --current-only --top 5 --timeout 3` | 5.16 s, 19.6 MB | 6.38 s, 20.2 MB | 5/5 reachable, same mirrors/order |
| `mirrors --top 10 --timeout 3` (120→20; earlier run) | 13.82 s, 29.7 MB | 11.46 s, 34.0 MB | same #1/#2/#3 mirrors; speeds vary per run |
| invalid flag values (`--parallel 99`, huge `--timeout`) | exit 1 | exit 1 | same error class; Blood avoids overflow traps |
| unknown command | exit 1, stderr `unknown command: …` | exit 1, stderr `unknown command: …` | identical |

## Binary / code / build metrics

| Metric | Go v0.3.0 | Blood rewrite | Delta |
|---|---|---|---|
| Binary size | 11,087,216 B (10.57 MiB) | 2,791,896 B (2.66 MiB) | **4.0× smaller** (−75%) |
| Source LOC | 5,891 | 6,869 | +16.6% |
| Test LOC | 579 | 668 | +15% |
| Total LOC | 6,470 | 7,537 | +16.5% |
| Test cases | 7 | 21 | 3× more |
| Build (warm cache) | 0.52 s | ~0.3 s | Blood ~1.6× faster |
| First observed build (deps pre-fetched) | — | ~12.8 s | — |
| Build peak RSS (compiler) | ~175 MB | ~164 MB | similar |

## What carried over

- **All commands and flags**: `diagnose`, `mirrors` (`--country`, `--protocol`, `--max-age`, `--candidates`, `-j`, `--timeout`, `--top`, `--current-only`, `--output`, `--apply`), `update` (`--no-sync`, `--dry-run`, `--no-install`, `--pacman-only`, `--aur-only`, `--aur-helper`, `--noconfirm-aur`, `--sig`, `-j`, `--aur-jobs`, `--mirrors`, `--cache`, `--stall-timeout`), `aur` (`--dry-run`, `--no-install`, `--noconfirm-aur`, `--bin-alts`, `-j`), `tune` (`--parallel`, `--countries`, `--with-tmpfs`, `--keep-debug`, `--disable-lto`, `--apply`), `version`, `help`.
- **Safety design**:
  - isolated `checkupdates`-style temp DB (`fakeroot pacman -Sy --dbpath <tmp>` with `local` symlink + seeded `.db` copies, 0700 dirs; temp base honors `TMPDIR`) — live `/var/lib/pacman/sync` never mutated before atomic `pacman -Syu`;
  - PKGBUILD diff/review gate before **any** `makepkg` invocation, `sudo -k` ticket drop, root refusal for AUR builds; 0700 AUR cache/PKGDEST;
  - strict package-name grammar + git protocol/hook locks + path checks;
  - mirror URL validation (ASCII controls, malformed ports/IPv6, percent escapes, fragments), HTTPS→HTTP redirect refusal;
  - `O_NOFOLLOW`/fstat/UID checks on `.pacbolt.part`, `206 Content-Range` prefix check, corrupt partial cleanup, size verification (cap valid for Range-ignoring `200` responses too), resume against partials;
  - tune: `pacman-conf`/`bash -n` validation of staged temp before rename, `O_EXCL` backups, exact mode preservation via `fchmod`, symlink refusal, temp cleanup on every failure branch, fsync + dir sync;
  - downloader: host-level EWMA + in-flight load balancing (`base/(1+inflight)`), 2-failure circuit breaker with cooldown, `.sig` prefetch, size checks.
- **Parallelism & overlap**: bounded work-stealing via `std.tasks.for_n_bounded` + `Shared<Mutex<MirrorPool>>`, `Shared<Atomic>`; overlapped AUR RPC + shallow clone (`fork`) during pacman planning/download (cancelled if pacman phase fails); per-layer parallel builds and batched install.
- **Algorithms**: `alpm_pkg_vercmp` port, LCS unified diff with CRLF preservation, layered AUR topo grouping, 2-stage benchmark, log phase/hook timing parser.

## Swarm review follow-up (fixed)

Five independent slices found concrete issues; the confirmed ones were fixed and covered by tests:

- Downloads/sig requests use **per-read idle timeout (`idle_ms`/`headers_ms`/`connect_ms`) with no total deadline** — large packages no longer fail at the 8 s stall timeout.
- Resume cap for Range-ignoring `200` responses fixed (`max_bytes = expected_size + 1`), so partials can be discarded/re-downloaded.
- Timestamp parser: strict format/range checks and overflow-safe epoch conversion (year 2263/9999 returns `.None` instead of trapping); URL parser rejects controls/ESC, bad ports, unbalanced IPv6 brackets, malformed `%` escapes, empty-host fragments; percent-decodes basenames.
- RFC 3986 relative redirect resolution (`?q`, `#frag`, `../`, trailing-slash bases); redirect hop limit aligned (4 followed → error on 5th attempt); empty `Location` returns response.
- Exact file modes preserved on `atomic_write_durable` (explicit `fchmod` after `AtomicFile.create`); `write_exclusive_durable` surfaces errno messages and checks `close`; permission hint matches real permission errors instead of path substrings.
- Config: literal `Include` existence check (`filepath.Glob` behavior); errors from includes/drop-ins ignored like Go; CRLF preserved by tune patchers; empty-reflector and empty-body diff parity fixed; missing temp cleanup / close errors fixed in `write_temp_staged`; validation error details preserved.
- PATH lookup (`which_in_path`) follows symlinks and checks executable bits (fixes `ccache`, `fakeroot`, `paru`/`yay` detection), and `cmd_exists --version` was replaced by the same lookup.
- AUR: cache/PKGDEST chmod 0700; single-worker `makepkg` inherits live stdout/stderr; `[OK]` lines restored; PKGBUILD read/stat errors tolerated; raw AUR version preserved; user cache rejects relative `XDG_CACHE_HOME`/empty `HOME`; `TMPDIR` honored; `O_EXCL` writability probe renamed; sub-second elapsed strings round to 100 ms like Go.
- CLI: version matches (`0.3.0`); numeric flags reject values outside Go `int` range and guard timeout/stall *1000 overflow; subcommand `-h/--help` exits 0; unknown command goes to stderr.
- Tests strengthened: exact mirror filter order + duplicates, portal/503 error attribution, downloader circuit-failure bounds, exact network byte total, traversal URL routed to a valid response so only filename validation can fail, split-package filename assertions, CRLF/empty-diff/validation-temp cleanup tests, strict URL/timestamp/redirect regression tests.

## Remaining differences / limitations

1. **Buffered HTTP client (not streaming):** `http.Tls`/`HttpStream` is not `Shareable`, so parallel workers use `http.Client` (`ClientFetch`, `allow_http/allow_private_ips: true` with manual redirects). Whole bodies are buffered in RAM (expected size or 8 GiB cap) instead of Go's 128 KiB streamed-to-disk buffer; no keep-alive pooling (fresh connection per request), so `mirrors --current-only` is slower (6.4 s vs 5.2 s). Benchmark TTFB for finalists comes from Stage 1; Stage 1 always runs; Stage 2 keeps a 2× timeout budget; probes treat `BodyTooLarge` on Range-ignoring mirrors as alive (Stage 1) or retry with a 64 MiB cap (Stage 2). A redirect response with a body larger than `max_response_bytes` still errors before the redirect is followed.
2. **No live progress UI** (`Throughput tested k/N` / `\r [x/y pkgs]` summaries) and **no SIGINT/SIGTERM cancellation**; a leftover `.pacbolt.part` is resumable, but an interrupted isolated temp DB dir may remain in `$TMPDIR`.
3. **TLS/crypto**: HTTPS uses Blood's pre-alpha, **unaudited** `tls` package (upstream warning: not for production).
4. **Ownership**: no `fchown`; root-run `tune --apply`/mirrorlist edits do not restore original UID/GID of temp/backup files (normal root-owned `/etc` files are unchanged).
5. **Diagnose**: `/tmp` availability/type currently comes from `df -B1 --output=avail,fstype /tmp` instead of `statfs` (falls back silently if `df` is missing), and system/AUR reads run sequentially without Go's 6 s AUR context timeout. Error wording differs on missing tools.
6. **CLI minor differences**: positional arguments are rejected instead of ignored; `--` terminator is not special; subcommand help prints a compact usage instead of Go's exact flag listing; numeric flags accept decimal only (no hex/underscores/negative); errors print single-line `error: ...`; `fmt_fixed` rounds half-up vs Go ties-to-even; table padding counts bytes vs runes; `url_host` lowercases authority; ASCII-only country case folding; URL percent handling is limited to basename decoding.
7. **Other**: `.sig` fetches run after package downloads rather than pipelined; `detect_arch` shells to `uname -m` (x86_64 fallback); `glob_expand` supports trailing `*`/`?` only (no `[...]`, directory wildcards); non-UTF-8 config/log files fail instead of being parsed byte-wise; `pad_*`/`fmt_fixed` edge cases noted above.

`blood-lint.json` allows six rules: `needless_clone` (advice), `clone_in_loop` (warning), `silent_catch` (warning), `empty_catch_swallow` (warning), `bool_param_flag` (advice), `swappable_str_params` (advice). After `--fix` and dead-code cleanup, 14 catch-swallow/correctness-category warnings remain suppressed at intentional parse/stdio fallback sites (reviewed by the swarm); all other warnings/advice are zero.

## How to reproduce

```sh
# Go
go vet ./... && go test ./... && go build -o pacbolt .
./pacbolt diagnose
./pacbolt tune

# Blood
export PATH="$HOME/.blood/bin:$PATH"
cd blood
blood check && blood lint && blood lint --dead && blood test
BLOOD_JOBS=5 blood build -o ../pacbolt-blood
cd ..
./pacbolt-blood diagnose
./pacbolt-blood tune
./pacbolt-blood mirrors --current-only --timeout 3
./pacbolt-blood update --no-sync --dry-run
./pacbolt-blood aur --bin-alts
```

Live `mirrors` timings vary with network conditions; measured back-to-back in the same session.
