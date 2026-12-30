# Swarm review — pacbolt (Go v0.3.0 vs Blood rewrite)

**Done condition:** every slice returns PASS/ISSUES/BLOCKED with evidence; any miss is respawned once; findings merged by root cause; verified fixes recorded.
**Shape:** partitioned, read-only slices (no race): W1 CLI + util/net, W2 config + tune, W3 mirrors + downloader, W4 AUR + update, W5 diagnose + runtime verification/claims. W1–W4 were static-only (no Blood/Go commands, no repo writes); W5 alone ran Blood gates/binaries into `/tmp/swarm/w5` and verified the repo was unchanged by checksums. All workers finished without a respawn.

## Slice verdicts (before fixes)

| Slice | Worker evidence highlights | Verdict |
|---|---|---|
| W1 CLI + `util.blood` + `net_util.blood` vs `main.go`/helpers | 137 tool uses; exact line citations for `http_get`, redirect resolver, timestamp parsing, URL validation, flag parsing, `fmt_fixed`, `glob_expand`, `write_*_durable`, `user_cache_base`; read toolchain `std`/`pkg/http` sources for `ClientTimeout.total_ms`, `max_response_bytes`, resolver tests | **ISSUES** |
| W2 `config.blood` + `tune.blood` + tests vs `internal/config` + `internal/tune` | Read all 8 files; proved CRLF rewrite, missing-`Include` failure, swallowed include errors, `write_temp_staged` leaks, `cmd_exists` spawning, `fs_lstat_opt` ENOENT-only gap, empty-reflector diff, validator error loss; verified test parity vs Go's two tests | **ISSUES** |
| W3 `mirrors.blood` + `downloader.blood` + tests vs `internal/mirrors` + `internal/downloader` | Read all files + Go/Blood package docs; proved stall-timeout-as-total-deadline, resume-of-`200` cap bug, Range-ignoring probe rejection, network-byte accounting mismatch, dead `user_agent`, lstat error suppression, timestamp freshness looseness, cache symlink lookup, close-error ignore, `.sig` tail, test weaknesses | **ISSUES** |
| W4 `aur.blood` + `update.blood` + tests vs `internal/aur` + `internal/update` | Read all files; proved cache dir mode not 0700, `stream_output` buffering, pacman-error waiting on AUR prefetch, PKGBUILD read errors aborting review, missing `[OK]`, trimmed AUR version, relative `XDG_CACHE_HOME`, hardcoded `/tmp`, uname arch fallback, glob/percent/url/get it, non-exclusive write probe, sub-second duration format | **ISSUES** |
| W5 `diagnose.blood` + gates + claims | Ran `blood check`/`test`/`lint`/`lint --dead`/build in copy (`32c8b1a2…` bit-identical binary), both binaries diffed byte-for-byte on read-only commands, computed LOC/size/test claims, induced PATH experiments for `ccache`/`df`/empty PATH, audited every test vs `pacbolt_test.go` | **ISSUES** |

## Findings merged by root cause and resolution

### A. Correctness / runtime bugs (fixed)

1. **Download stall timeout acted as total deadline** (`net_util.blood` set `total_ms = timeout_ms` for all phases): any package taking >8 s failed. Fixed via `http_get_timed_ua`; `downloader.blood` downloads and `.sig` fetches now use `connect_ms = headers_ms = idle_ms = stall`, `total_ms = 0` (idle watchdog only). Regression: stub failover/resume/sig test still passes; live `update --dry-run` unaffected.
2. **Resume against Range-ignoring `200` responses** failed with `BodyTooLarge` because cap was `expected − existing + 1` before status known. Fixed: cap is `expected_size + 1` whenever expected size is known; `200` branch discards partial and re-downloads. Covered by existing resume test + reasoning; new byte-total/mirror assertions.
3. **Timestamp overflow trap** on RFC3339 years ≥2263 (`i64` multiply) and loose validation (missing colon, trailing junk, missing timezone, bad ranges). Rewrote `parse_timestamp_ns` with strict Go-language layouts (16-char space minute precision, T + seconds + Z/+HHMM/+HH:MM, optional fraction), range checks, `safe_epoch_ns` guard. Regression tests in `util_tests.blood`.
4. **URL validation accepted invalid/control data** (ESC/CTL, non-numeric/out-of-range port, unbracketed IPv6, bad `%` escapes, `#` in authority). Tightened `has_forbidden_url_chars`/`parse_url`/`validate_mirror_url`; added percent-decoding for `url_basename`. Regression tests in `util_tests.blood`.
5. **RFC 3986 relative redirect resolution + hop limit**: query/fragment-only refs, trailing-slash base, `../` dot normalization, case-insensitive absolute scheme; hop count aligned to Go (`hops >= 4` before following 5th; empty `Location` returns response). Regression tests in `util_tests.blood`.
6. **`AtomicFile` umask lost modes**: added explicit `fchmod` to requested mode in `atomic_write_durable` (needs `Libc`). `write_exclusive_durable` now returns errno detail and checks `close`; permission hint matches `permission denied`/`operation not permitted` only.
7. **CRLF / empty content / diff edge cases**: added `split_lines_raw`/`split_lines_for_diff`; patchers and diff preserve `\r`, Go's `strings.Split("", "\n") == [""]` for patchers, and `splitLinesForDiff("") == nil`. Tests cover CRLF unchanged cases, empty reflector, empty-old diff.
8. **`glob_expand` missing literal Include**: no-meta patterns now `lstat` and return `[]` if absent (Go `filepath.Glob` behavior); include/drop-in read errors ignored like Go.
9. **Probe behavior for Range-ignoring mirrors**: Stage-1 accepts `BodyTooLarge` as alive (TTFB measured); Stage-2 retries once with a 64 MiB cap. Mirrors current-only now ranks all 5 reachable.
10. **AUR/update**: single-worker `makepkg` now inherits live stdout/stderr (`spawn_io`), `[OK]` lines restored, raw AUR version used, `PKGBUILD` stat/read failures tolerated, pacman-phase error cancels AUR prefetch task, AUR cache + PKGDEST chmod 0700 on creation, `TMPDIR` honored, `is_dir_writable` uses `O_EXCL` probe, sub-second durations round to 100 ms like Go, user cache rejects relative `XDG_CACHE_HOME`/empty `HOME`.
11. **CLI**: version now `0.3.0` (matches Go); numeric flags reject >i64 max and guard `seconds*1000` overflow (no trap 101); subcommand `-h/--help` exits 0; unknown command on stderr.
12. **`which_in_path`**: follows symlinks (`stat`) and requires an executable bit — fixes `ccache`, `fakeroot`, `paru`, `yay` detection and replaces `cmd_exists --version` spawning in `tune`.
13. **`tune` temp safety**: `write_temp_staged` unlinks temp on write/chmod/sync/close errors and checks close; validation error detail preserved; `fs_lstat_checked` maps only `NotFound` to absent for `tune_apply`/`write_mirrorlist_atomically`.

### B. Lint / dead code / docs claims (fixed)

- `blood lint --fix` removed 500+ redundant clones; remaining style/perf/catch rules are explicitly listed in `blood-lint.json` (not “style-only” — the doc now states it includes intentional catch-swallow warnings reviewed at 14 fallback sites).
- Removed dead definitions (`TMPFS_MAGIC`, `MIRROR_MIN_TRANSFER_BYTES`, `push_u64_dec`, `parse_digits_at`, `fs_lstat`, unused diagnose AUR duplicate). `blood lint --dead` now: 0 dead, 1 test-only helper (`fs_read_bytes`).
- Corrected metrics/claims: 19 `.blood` files (11 source incl. manifest + 8 test files), 21 tests, source 6,869 LOC / tests 668 / total 7,537, binary 2,791,896 B (4.0× smaller than Go), measured timings and outputs updated; version/package metadata aligned.

### C. Tests strengthened (fixed)

- Mirrors: exact filter order + duplicate candidate; portal error must contain `text/html`, slow must be `HTTP 503`, fast ranked #1, rendered top=2 emits exactly 1 `Server =`.
- Downloader: asserts 3 mirror hosts, bad-host failures ≥1 and ≤2, good-host downloads = 7, exact network bytes = 27,672 (6×4096 + 3096 resumed tail), and traversal route is registered as a successful response so only filename validation can reject it.
- AUR: split-package kept files asserted exactly `foo` + `foo-debug-tools`.
- Added `util_tests.blood` (strict URL/timestamp validation, redirect resolution) and tune validation-failure temp-cleanup assertion + empty-old diff assertion.
- Final suite: **21/21 passing** (`blood test`), also clean with `BLOOD_NO_VERDICT_CACHE=1`.

## Remaining documented gaps (not fixed; tracked in [BLOOD-COMPARISON.md](BLOOD-COMPARISON.md))

- Buffered HTTP vs streaming: whole-body RAM buffering up to expectation/8 GiB, no keep-alive pooling, Stage-2 TTFB reused from Stage-1, Stage-1 always runs, Stage-2 2× timeout budget, redirect responses with oversized bodies still fail before redirect processing.
- No live progress output and no SIGINT/SIGTERM cancellation; TLS via Blood's unaudited `tls` package.
- No `fchown` ownership preservation for root edits; diagnose `/tmp` uses `df` (falls back silently if missing) and runs sequentially without the 6 s AUR timeout.
- CLI parser differences: rejects positional args and `--` terminator, compact help text vs Go's flag listing, decimal-only numeric syntax, single-line error prefix, half-up float formatting, byte-width padding, URL host lowercasing, ASCII-only country case folding, limited percent decoding.
- `.sig` prefetch runs after package downloads rather than pipelined; `detect_arch` shells out to `uname` with x86_64 fallback; glob lacks `[...]`/directory wildcards; non-UTF-8 config/log files are rejected instead of byte-parsed.
- Coverage holes remaining: full `aur_run`/`update_run` orchestration, isolated DB creation/cleanup, PKGBUILD review stdin, 416/content-range failure paths, Stage-1 truncation (>20 candidates) and filter diversity round-robin are exercised only by code review/live dry-run, not unit tests.

## Gaps in the swarm itself

- W1–W4 did not execute code (read-only constraint) and relied on source inspection plus toolchain package docs for `http.ClientFetch`/`std` semantics; W5 did not run Go tests or the full 120-mirror benchmark, and did not reproduce RSS/first-build figures. Those were re-checked after fixes by the parent (`go vet`/`go test`, full Blood gates, live byte-diff runs on diagnose/tune/update/aur, mirrors current-only, rebuilt binary).
- Worker evidence is preserved in the session logs; this report records what workers proved, with fixes verified independently afterward.
