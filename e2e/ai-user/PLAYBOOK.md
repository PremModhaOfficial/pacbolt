# Pacbolt AI-User Black-Box QA Playbook

You are an AI User testing the `pacbolt` binary inside a real Arch Linux
container (`pacbolt-e2e:arch`) with real PTY terminals. Do not read
`rust/src/` or any implementation source. Treat `pacbolt` as a black box: use
only `--help`/`version`/CLI output, `README.md`, and the runner below.

## Quick harness commands

```bash
# Automated S1/S2/S3 baseline (fresh --rm container each run)
./e2e/ai-user/run.sh --out-json /tmp/ai-user.json /path/to/pacbolt
./e2e/ai-user/run.sh --only s2 /path/to/pacbolt
./e2e/ai-user/run.sh --rebuild --only s1,s2,s3 /path/to/pacbolt

# Interactive black-box probe in the same container
./e2e/ai-user/run.sh --exec 'pacbolt --help' /path/to/pacbolt
./e2e/ai-user/run.sh --exec \
  'python3 /opt/ai-user/pty_driver.py run --cols 80 --rows 24 --timeout 20 --send "3.0:<ctrl-c>" -- pacbolt update --no-install' \
  /path/to/pacbolt
# --send / --resize delays are absolute seconds from child start (sorted by delay)
./e2e/ai-user/run.sh --exec \
  'python3 /opt/ai-user/pty_driver.py run --cols 110 --rows 32 --timeout 30 --resize "1.5:60x24" --resize "2.5:120x34" -- pacbolt update --pacman-only --no-install' \
  /path/to/pacbolt
```

Inside the container the binary exists **only** at
`/home/tester/.local/bin/pacbolt`; `/usr/bin/pacbolt` must not exist. `PATH` is
`/home/tester/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/bin`.
Mock mirrors/AUR are at `/opt/pacbolt-e2e/mock_servers.py`; fixtures are under
`/opt/pacbolt-e2e/fixtures/`.

## Testing rules

1. **Execute hints verbatim.** When a command fails with `re-run with: <cmd>` or
   previews with `Apply with: <cmd>`, copy `<cmd>` exactly and run it in a PTY.
   It must resolve `/home/tester/.local/bin/pacbolt`, never bare
   `sudo pacbolt` (which fails `command not found` under `sudo`'s PATH). Feed
   `testpass<enter>` only when sudo actually prompts (`[sudo] password`).
2. **Be an impatient user.** For network/TUI work, cancel with `<ctrl-c>` and
   separately with `q` as soon as raw mode and the alt screen are active
   (`ICANON == False`, `ECHO == False`, `ISIG == False` and
   `\x1b[?1049h`/`\x1b[?47h` seen). Assert exit within `< 2.5s`.
3. **Always verify terminal teardown.** After every TUI/cancel run assert:
   `\x1b[?1049l`/`\x1b[?1047l` leave-alt was emitted, cursor shown
   (`\x1b[?25h`), cooked termios restored (`icanon == True`, `echo == True`,
   `isig == True`), and the scrollback receipt appears after leaving
   alt-screen.
4. **Test narrow AND wide PTYs.** Repeat screens at `60x24`/`80x24` and
   `110x32`/`120x34`, including live resizes via `TIOCSWINSZ` + `SIGWINCH`
   (`--resize DELAY:COLSxROWS`, DELAY measured absolutely from child start,
   e.g. `--resize "1.5:60x24" --resize "2.5:120x34"`; scenario asserts right
   borders `╮`/`│`/`╯` land at `cols - 1` after redraw). Borders (`╭╮╰╯│─`) must
   stay intact and no `\ufffd`/crash may appear.
5. **Check for orphan processes.** After cancel/exit scan `/proc` as the current
   user for surviving `fakeroot`, `pacman`, and `makepkg` processes; there must
   be zero. `pty_driver.py` exposes `find_orphans()` and the CLI reports JSON
   with flags, termios, screen, and raw tail.
6. **Verify applied state black-box.** Check backups (`/etc/pacman.conf.pacbolt-*.bak`),
   `pacman-conf ParallelDownloads`, `bash -n` on makepkg config, and tune
   idempotence (`All checked configs are already tuned.` with no password
   prompt).
7. **Use mock servers for update/mirror flows.** Start
   `/opt/pacbolt-e2e/mock_servers.py` (ports 18081-18084, AUR RPC 18090) or use
   the provided scenarios; never assume public mirror/network access.
8. **Prefer `pty_driver.py`** for raw escape `\x1b[?1049h/l`, `\x1b[?25l/h`,
   termios, and Braille/UTF-8 screen assertions. It works with optional `pyte`
   and its built-in fallback identically.

## Concise repro template

When filing a bug, include:

```
Build: <path> sha256=<12 hex or full>
Command: <exact argv and env, e.g. PACBOLT_...=1 pacbolt tune --apply>
PTY: cols=<C> rows=<R>, keys sent=<ctrl-c|q|...> at <t>s
Expected: <observable behavior>
Actual: exit=<code> timed_out=<bool> elapsed=<s>
Flags: enter_alt=<bool> leave_alt=<bool> hide_cursor=<bool> show_cursor=<bool>
Termios final: <icanon/echo/isig dict>
Screen excerpt (last 12 lines):
  <paste screen text>
Raw excerpt (tail):
  <paste ANSI-stripped raw tail>
Orphans: <fakeroot/pacman/makepkg pids or none>
Repro with: ./e2e/ai-user/run.sh --exec '<command>' <build-path>
```
