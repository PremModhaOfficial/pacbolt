# Blood 0.0.27 Toolchain Map

- **CLI**: `blood` and `blood-dev` are symlinked on `PATH` at `~/.local/bin/blood` (source: `~/.blood/bin/`).
- **CPU cap**: Pass `BLOOD_JOBS=4` for builds and checks.
- **Core commands** (run inside `blood/`):
  - `BLOOD_JOBS=4 blood check` — type/lint check
  - `BLOOD_JOBS=4 blood test` — run test suite
  - `BLOOD_JOBS=4 blood build -o ../pacbolt-blood` — default build
- **Inspecting stdlib & packages**:
  - `blood map --sig '<module>'` — list module signatures (e.g. `std.fs`, `http.Client`)
  - `blood show <symbol>` — inspect a symbol signature/definition
  - Stdlib store: `~/.blood/toolchains/v0.0.27/std-store/k2-std`
  - Package cache: `~/.cache/blood/v1/pkgs/`
- **Gotchas**:
  - Run `BLOOD_JOBS=4 blood lint` / `check` with an empty allowlist before committing.
  - Check `git status` so built binaries (`pacbolt-blood`) stay untracked per `.gitignore`.
  - Avoid polling loops in Blood signal watchers; use blocking waits / self-wake signals where supported.
