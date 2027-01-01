#!/usr/bin/env python3
"""Zero-dependency real-PTY driver for pacbolt E2E / AI-user black-box QA.

Uses only the Python 3 standard library. Optional `pyte` is used when installed,
with a built-in VT100/ANSI screen emulator fallback that produces the same
normalized screen text (including alternate-screen restore and UTF-8/Braille).

CLI:
  python3 e2e/ai-user/pty_driver.py --self-test
  python3 e2e/ai-user/pty_driver.py run --cols 100 --rows 30 --timeout 10 \
      [--send DELAY:KEYS]... -- <cmd...>
"""

import codecs
import errno
import fcntl
import json
import os
import pty
import re
import select
import signal
import struct
import sys
import termios
import time
import unicodedata

try:
    import pyte  # type: ignore
except Exception:
    pyte = None


# ---------------------------------------------------------------------------
# Optional pyte backend + built-in fallback screen emulator
# ---------------------------------------------------------------------------


class FallbackScreen:
    """Minimal VT100/ANSI screen grid (cursor positioning, erase, UTF-8/Braille)."""

    def __init__(self, cols, rows):
        self.cols = int(cols)
        self.rows = int(rows)
        self.grid = [[" "] * self.cols for _ in range(self.rows)]
        self.x = 0
        self.y = 0
        self.wrap_pending = False
        self.saved = (0, 0)
        self.scroll_top = 0
        self.scroll_bottom = self.rows - 1

    def resize(self, cols, rows):
        cols = int(cols)
        rows = int(rows)
        new_grid = [[" "] * cols for _ in range(rows)]
        for y in range(min(self.rows, rows)):
            for x in range(min(self.cols, cols)):
                new_grid[y][x] = self.grid[y][x]
        self.cols = cols
        self.rows = rows
        self.grid = new_grid
        self.x = min(self.x, max(0, cols - 1))
        self.y = min(self.y, max(0, rows - 1))
        self.scroll_top = 0
        self.scroll_bottom = rows - 1
        self.wrap_pending = False

    def feed_esc(self, seq):
        if seq == "\x1b7":
            self.saved = (self.x, self.y)
        elif seq == "\x1b8":
            self.x = min(self.saved[0], max(0, self.cols - 1))
            self.y = min(self.saved[1], max(0, self.rows - 1))
            self.wrap_pending = False
        # Other 2-char ESC sequences (keypad modes etc.) are ignored.

    def _scroll_up(self, n=1):
        top = max(0, min(self.scroll_top, self.rows - 1))
        bottom = max(top, min(self.scroll_bottom, self.rows - 1))
        for _ in range(n):
            del self.grid[top]
            self.grid.insert(bottom, [" "] * self.cols)

    def _scroll_down(self, n=1):
        top = max(0, min(self.scroll_top, self.rows - 1))
        bottom = max(top, min(self.scroll_bottom, self.rows - 1))
        for _ in range(n):
            del self.grid[bottom]
            self.grid.insert(top, [" "] * self.cols)

    def _linefeed(self):
        if self.y == self.scroll_bottom:
            self._scroll_up(1)
        elif self.y < self.rows - 1:
            self.y += 1

    def feed_char(self, ch):
        if ch == "\r":
            self.x = 0
            self.wrap_pending = False
        elif ch == "\n":
            self._linefeed()
            self.wrap_pending = False
        elif ch == "\b":
            self.x = max(0, self.x - 1)
            self.wrap_pending = False
        elif ch == "\t":
            self.x = min(self.cols - 1, ((self.x // 8) + 1) * 8)
            self.wrap_pending = False
        elif ch == "\x07" or ch == "\x0e" or ch == "\x0f":
            return
        else:
            if unicodedata.combining(ch):
                return
            width = 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
            if self.wrap_pending:
                self.x = 0
                self._linefeed()
                self.wrap_pending = False
            if width == 2 and self.x >= self.cols - 1:
                self.x = 0
                self._linefeed()
            if 0 <= self.y < self.rows and 0 <= self.x < self.cols:
                self.grid[self.y][self.x] = ch
                if width == 2 and self.x + 1 < self.cols:
                    self.grid[self.y][self.x + 1] = ""
            self.x += width
            if self.x >= self.cols:
                self.x = self.cols
                self.wrap_pending = True

    def feed_csi(self, seq):
        body = seq[2:-1]
        final = seq[-1]
        if final in ("\x1b",):
            return
        private = body.startswith("?")
        if private:
            body = body[1:]
        params = []
        if body:
            for part in body.split(";"):
                part = part.split(":")[0]
                params.append(int(part) if part.isdigit() else 0)

        def p(idx, default):
            if idx < len(params) and params[idx] > 0:
                return params[idx]
            return default

        if final in ("H", "f"):
            row = p(0, 1)
            col = p(1, 1)
            self.y = max(0, min(self.rows - 1, row - 1))
            self.x = max(0, min(self.cols - 1, col - 1))
            self.wrap_pending = False
        elif final == "J":
            mode = params[0] if params else 0
            if mode == 0:
                if 0 <= self.y < self.rows:
                    for x in range(min(self.x, self.cols), self.cols):
                        if isinstance(self.grid[self.y][x], str):
                            self.grid[self.y][x] = " "
                for y in range(self.y + 1, self.rows):
                    self.grid[y] = [" "] * self.cols
            elif mode == 1:
                for y in range(0, min(self.y, self.rows)):
                    self.grid[y] = [" "] * self.cols
                if 0 <= self.y < self.rows:
                    for x in range(0, min(self.x + 1, self.cols)):
                        self.grid[self.y][x] = " "
            else:
                self.grid = [[" "] * self.cols for _ in range(self.rows)]
        elif final == "K":
            mode = params[0] if params else 0
            if 0 <= self.y < self.rows:
                if mode == 0:
                    for x in range(min(self.x, self.cols), self.cols):
                        self.grid[self.y][x] = " "
                elif mode == 1:
                    for x in range(0, min(self.x + 1, self.cols)):
                        self.grid[self.y][x] = " "
                else:
                    self.grid[self.y] = [" "] * self.cols
        elif final == "A":
            self.y = max(self.scroll_top, self.y - p(0, 1))
            self.wrap_pending = False
        elif final == "B":
            self.y = min(self.scroll_bottom, self.y + p(0, 1))
            self.wrap_pending = False
        elif final == "C":
            self.x = min(self.cols - 1, self.x + p(0, 1))
            self.wrap_pending = False
        elif final == "D":
            self.x = max(0, self.x - p(0, 1))
            self.wrap_pending = False
        elif final == "E":
            self.y = min(self.rows - 1, self.y + p(0, 1))
            self.x = 0
            self.wrap_pending = False
        elif final == "F":
            self.y = max(0, self.y - p(0, 1))
            self.x = 0
            self.wrap_pending = False
        elif final == "G":
            self.x = max(0, min(self.cols - 1, p(0, 1) - 1))
            self.wrap_pending = False
        elif final == "d":
            self.y = max(0, min(self.rows - 1, p(0, 1) - 1))
            self.wrap_pending = False
        elif final == "r":
            top = p(0, 1) - 1
            bottom = p(1, self.rows) - 1
            if 0 <= top < bottom < self.rows:
                self.scroll_top = top
                self.scroll_bottom = bottom
            else:
                self.scroll_top = 0
                self.scroll_bottom = self.rows - 1
            self.x = 0
            self.y = 0
            self.wrap_pending = False
        elif final == "s":
            self.saved = (self.x, self.y)
        elif final == "u":
            self.x = min(self.saved[0], max(0, self.cols - 1))
            self.y = min(self.saved[1], max(0, self.rows - 1))
            self.wrap_pending = False
        elif final == "L" and not private:
            if self.scroll_top <= self.y <= self.scroll_bottom:
                for _ in range(p(0, 1)):
                    del self.grid[self.scroll_bottom]
                    self.grid.insert(self.y, [" "] * self.cols)
        elif final == "M" and not private:
            if self.scroll_top <= self.y <= self.scroll_bottom:
                for _ in range(p(0, 1)):
                    del self.grid[self.y]
                    self.grid.insert(self.scroll_bottom, [" "] * self.cols)
        elif final == "S":
            self._scroll_up(p(0, 1))
        elif final == "T":
            self._scroll_down(p(0, 1))
        elif final == "P":
            n = p(0, 1)
            if 0 <= self.y < self.rows:
                row = self.grid[self.y]
                del row[self.x:self.x + n]
                row.extend([" "] * (self.cols - len(row)))
        elif final == "@":
            n = p(0, 1)
            if 0 <= self.y < self.rows:
                row = self.grid[self.y]
                for _ in range(n):
                    row.insert(self.x, " ")
                del row[self.cols:]
        elif final == "X":
            n = p(0, 1)
            if 0 <= self.y < self.rows:
                for x in range(self.x, min(self.cols, self.x + n)):
                    self.grid[self.y][x] = " "
        # SGR m, private modes, and queries are ignored by the visible grid.

    def lines(self):
        return ["".join(row).rstrip() for row in self.grid]


class PyteBackend:
    """Optional pyte-backed screen (same interface as FallbackScreen)."""

    def __init__(self, cols, rows):
        self.cols = int(cols)
        self.rows = int(rows)
        self.screen = pyte.Screen(self.cols, self.rows)
        self.stream = pyte.Stream(self.screen)

    def resize(self, cols, rows):
        self.cols = int(cols)
        self.rows = int(rows)
        self.screen.resize(self.rows, self.cols)

    def feed_char(self, ch):
        self.stream.feed(ch)

    def feed_csi(self, seq):
        self.stream.feed(seq)

    def feed_esc(self, seq):
        self.stream.feed(seq)

    def lines(self):
        display = self.screen.display
        return [line.rstrip() for line in display]


class ScreenEmulator:
    """Streaming parser that handles alternate-screen switching and delegates cells."""

    def __init__(self, cols, rows, use_pyte=None):
        self.cols = int(cols)
        self.rows = int(rows)
        if use_pyte is None:
            env = os.environ.get("PACBOLT_NO_PYTE", "").strip().lower()
            use_pyte = pyte is not None and env not in ("1", "true", "yes")
        self.use_pyte = bool(use_pyte and pyte is not None)
        self.main = self._new_backend()
        self.alt = None
        self.in_alt = False
        self.pending = ""

    def _new_backend(self):
        if self.use_pyte:
            return PyteBackend(self.cols, self.rows)
        return FallbackScreen(self.cols, self.rows)

    @property
    def active(self):
        return self.alt if self.in_alt and self.alt is not None else self.main

    def enter_alt(self):
        self.alt = self._new_backend()
        self.in_alt = True

    def leave_alt(self):
        self.in_alt = False
        self.alt = None

    def resize(self, cols, rows):
        self.cols = int(cols)
        self.rows = int(rows)
        self.main.resize(self.cols, self.rows)
        if self.alt is not None:
            self.alt.resize(self.cols, self.rows)

    def feed(self, text):
        if not text:
            return
        self.pending += text
        i = 0
        n = len(self.pending)
        while i < n:
            ch = self.pending[i]
            if ch == "\x1b":
                if i + 1 >= n:
                    break
                nxt = self.pending[i + 1]
                if nxt == "[":
                    j = i + 2
                    while j < n and not ("@" <= self.pending[j] <= "~"):
                        j += 1
                    if j >= n:
                        break
                    seq = self.pending[i:j + 1]
                    self._handle_csi(seq)
                    i = j + 1
                elif nxt == "]":
                    j = i + 2
                    end = None
                    while j < n:
                        if self.pending[j] == "\x07":
                            end = j + 1
                            break
                        if (self.pending[j] == "\x1b" and j + 1 < n
                                and self.pending[j + 1] == "\\"):
                            end = j + 2
                            break
                        j += 1
                    if end is None:
                        break
                    i = end
                elif nxt in "()*+#%":
                    if i + 2 >= n:
                        break
                    seq = self.pending[i:i + 3]
                    self.active.feed_esc(seq)
                    i += 3
                else:
                    seq = self.pending[i:i + 2]
                    self.active.feed_esc(seq)
                    i += 2
            else:
                self.active.feed_char(ch)
                i += 1
        self.pending = self.pending[i:]

    def _handle_csi(self, seq):
        if seq in ("\x1b[?1049h", "\x1b[?1047h", "\x1b[?47h"):
            self.enter_alt()
        elif seq in ("\x1b[?1049l", "\x1b[?1047l", "\x1b[?47l"):
            self.leave_alt()
        else:
            self.active.feed_csi(seq)

    def lines(self):
        return self.active.lines()

    def text(self):
        return "\n".join(self.lines())


# ---------------------------------------------------------------------------
# PTY session
# ---------------------------------------------------------------------------


_KEY_TOKEN_RE = re.compile(r"<([^<>]+)>")


def _expand_keys(text):
    def repl(m):
        tok = m.group(1).strip().lower()
        simple = {
            "enter": "\r",
            "return": "\r",
            "cr": "\r",
            "esc": "\x1b",
            "escape": "\x1b",
            "tab": "\t",
            "space": " ",
            "backspace": "\x7f",
            "up": "\x1b[A",
            "down": "\x1b[B",
            "right": "\x1b[C",
            "left": "\x1b[D",
            "home": "\x1b[H",
            "end": "\x1b[F",
        }
        if tok in simple:
            return simple[tok]
        if tok.startswith("ctrl-") and len(tok) == 6:
            letter = tok[-1]
            if "a" <= letter <= "z":
                return chr(ord(letter) - 96)
        return m.group(0)

    return _KEY_TOKEN_RE.sub(repl, text)


def _exitcode_from_status(status):
    try:
        return os.waitstatus_to_exitcode(status)
    except AttributeError:  # pragma: no cover - Python < 3.9
        if os.WIFEXITED(status):
            return os.WEXITSTATUS(status)
        if os.WIFSIGNALED(status):
            return -os.WTERMSIG(status)
        return status


class PtySession:
    """Spawn a command inside a fresh real PTY and inspect terminal behavior."""

    def __init__(self, argv, cols=100, rows=30, env=None, cwd=None, use_pyte=None):
        if not argv:
            raise ValueError("argv must not be empty")
        self.argv = [str(a) for a in argv]
        self.cols = int(cols)
        self.rows = int(rows)
        self._spawn_time = time.monotonic()
        pid, master_fd = pty.fork()
        if pid == 0:
            try:
                if cwd is not None:
                    os.chdir(cwd)
                if env is not None:
                    os.execvpe(self.argv[0], self.argv, env)
                else:
                    os.execvp(self.argv[0], self.argv)
            except Exception as exc:
                try:
                    os.write(2, ("pty_driver exec failed: %s\n" % exc).encode("utf-8"))
                except Exception:
                    pass
                os._exit(127)

        self.pid = pid
        self.master_fd = master_fd
        self._child_pgid = pid
        self._closed = False
        self._reaped = False
        self._exit_code = None
        self._exit_result = None
        self._eof = False

        flags = fcntl.fcntl(self.master_fd, fcntl.F_GETFL)
        fcntl.fcntl(self.master_fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)
        try:
            fcntl.ioctl(
                self.master_fd,
                termios.TIOCSWINSZ,
                struct.pack("HHHH", self.rows, self.cols, 0, 0),
            )
        except OSError:
            pass

        self.enter_alt_screen = False
        self.leave_alt_screen = False
        self.hide_cursor = False
        self.show_cursor = False

        self._raw_bytes = bytearray()
        self._decoded_chunks = []
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._detect_tail = ""
        self.screen = ScreenEmulator(self.cols, self.rows, use_pyte=use_pyte)
        self._started_at = time.monotonic()

    # -- lifecycle ---------------------------------------------------------

    def _reap_child(self):
        if self._reaped:
            return self._exit_code
        try:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
        except ChildProcessError:
            self._reaped = True
            return self._exit_code
        if pid != 0:
            self._reaped = True
            self._exit_code = _exitcode_from_status(status)
        return self._exit_code

    @property
    def exited(self):
        self._reap_child()
        return self._reaped

    def _is_running(self):
        self._reap_child()
        return not self._reaped

    def _terminate_child(self):
        deadline = time.monotonic() + 0.25
        if not self._reaped:
            try:
                os.killpg(self._child_pgid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError, OSError):
                try:
                    os.kill(self.pid, signal.SIGTERM)
                except (ProcessLookupError, PermissionError, OSError):
                    pass
        while time.monotonic() < deadline:
            self._reap_child()
            if self._reaped:
                break
            time.sleep(0.02)
        if not self._reaped:
            try:
                os.killpg(self._child_pgid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError, OSError):
                try:
                    os.kill(self.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError, OSError):
                    pass
        kill_deadline = time.monotonic() + 1.0
        while time.monotonic() < kill_deadline and not self._reaped:
            self._reap_child()
            if not self._reaped:
                time.sleep(0.02)
        if not self._reaped:
            try:
                os.waitpid(self.pid, 0)
                self._reaped = True
            except (ChildProcessError, OSError):
                self._reaped = True

    def close(self):
        if getattr(self, "_closed", False):
            return
        try:
            if not getattr(self, "_reaped", True):
                self._terminate_child()
        finally:
            master_fd = getattr(self, "master_fd", None)
            if master_fd is not None:
                try:
                    os.close(master_fd)
                except OSError:
                    pass
                self.master_fd = None
            self._closed = True

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    # -- input / terminal state --------------------------------------------

    def send_bytes(self, data, timeout=2.0):
        if self._closed or self.master_fd is None:
            return False
        deadline = time.monotonic() + max(0.0, timeout)
        view = memoryview(data)
        while view:
            try:
                written = os.write(self.master_fd, view)
                view = view[written:]
            except BlockingIOError:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                ready, _, _ = select.select([], [self.master_fd], [], remaining)
                if not ready:
                    return False
            except OSError as exc:
                if exc.errno in (errno.EIO, errno.EBADF):
                    return False
                raise
        return True

    def send_keys(self, text):
        return self.send_bytes(_expand_keys(text).encode("utf-8"))

    def termios_state(self):
        empty = {"icanon": False, "echo": False, "isig": False}
        if self.master_fd is None:
            return empty
        try:
            attrs = termios.tcgetattr(self.master_fd)
        except (OSError, termios.error, ValueError):
            return empty
        lflag = attrs[3]
        return {
            "icanon": bool(lflag & termios.ICANON),
            "echo": bool(lflag & termios.ECHO),
            "isig": bool(lflag & termios.ISIG),
        }

    def resize(self, cols, rows):
        self.cols = int(cols)
        self.rows = int(rows)
        if not self._closed and self.master_fd is not None:
            try:
                fcntl.ioctl(
                    self.master_fd,
                    termios.TIOCSWINSZ,
                    struct.pack("HHHH", self.rows, self.cols, 0, 0),
                )
            except OSError:
                pass
        self.screen.resize(self.cols, self.rows)
        if not self._closed and self._is_running():
            try:
                os.killpg(self._child_pgid, signal.SIGWINCH)
            except (ProcessLookupError, PermissionError, OSError):
                try:
                    os.kill(self.pid, signal.SIGWINCH)
                except (ProcessLookupError, PermissionError, OSError):
                    pass

    # -- output draining ---------------------------------------------------

    def _ingest_bytes(self, data):
        self._raw_bytes.extend(data)
        text = self._decoder.decode(data)
        if text:
            self._feed_text(text)

    def _feed_text(self, text):
        combined = self._detect_tail + text
        if re.search(r"\x1b\[\?(?:1049|1047|47)h", combined):
            self.enter_alt_screen = True
        if re.search(r"\x1b\[\?(?:1049|1047|47)l", combined):
            self.leave_alt_screen = True
        if re.search(r"\x1b\[\?25l", combined):
            self.hide_cursor = True
        if re.search(r"\x1b\[\?25h", combined):
            self.show_cursor = True
        self._detect_tail = combined[-32:]
        self._decoded_chunks.append(text)
        self.screen.feed(text)

    def _drain_available(self, timeout):
        if self._closed or self.master_fd is None or self._eof:
            if timeout > 0:
                time.sleep(timeout)
            return False
        try:
            ready, _, _ = select.select([self.master_fd], [], [], max(0.0, timeout))
        except (OSError, ValueError):
            self._eof = True
            return False
        if not ready:
            return False
        got_any = False
        while True:
            try:
                chunk = os.read(self.master_fd, 65536)
            except BlockingIOError:
                break
            except OSError as exc:
                if exc.errno in (errno.EIO, errno.EBADF):
                    self._eof = True
                    break
                self._eof = True
                break
            if not chunk:
                self._eof = True
                break
            got_any = True
            self._ingest_bytes(chunk)
        return got_any

    def pump(self, duration):
        deadline = time.monotonic() + max(0.0, duration)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            self._drain_available(min(0.02, remaining))
            self._reap_child()
            if self._reaped and self._eof:
                break

    def read_until(self, predicate_or_substr, timeout):
        if callable(predicate_or_substr):
            predicate = lambda s: bool(predicate_or_substr(s))  # noqa: E731
        else:
            needle = str(predicate_or_substr)
            predicate = lambda s: needle in s.screen_text()  # noqa: E731
        deadline = time.monotonic() + max(0.0, timeout)
        while True:
            remaining = deadline - time.monotonic()
            slice_s = min(0.02, remaining) if remaining > 0 else 0.0
            self._drain_available(slice_s)
            self._reap_child()
            if predicate(self):
                return True
            if self._reaped and self._eof:
                return predicate(self)
            if time.monotonic() >= deadline:
                return predicate(self)

    def _finalize_decoder(self):
        try:
            tail = self._decoder.decode(b"", final=True)
        except Exception:
            tail = ""
        if tail:
            self._feed_text(tail)

    def screen_lines(self):
        return self.screen.lines()

    def screen_text(self):
        return "\n".join(self.screen_lines())

    def raw_text(self):
        return "".join(self._decoded_chunks)

    # -- wait / collect ----------------------------------------------------

    def wait_exit(self, timeout):
        if self._exit_result is not None:
            return self._exit_result
        deadline = time.monotonic() + max(0.0, timeout)
        timed_out = False
        while True:
            remaining = deadline - time.monotonic()
            self._drain_available(min(0.02, remaining) if remaining > 0 else 0.0)
            self._reap_child()
            if self._reaped:
                drain_deadline = time.monotonic() + 0.25
                while time.monotonic() < drain_deadline and not self._eof:
                    self._drain_available(0.02)
                break
            if time.monotonic() >= deadline:
                timed_out = True
                self._terminate_child()
                drain_deadline = time.monotonic() + 0.25
                while time.monotonic() < drain_deadline and not self._eof:
                    self._drain_available(0.02)
                break

        self._finalize_decoder()
        termios_final = self.termios_state()
        screen_text = self.screen_text()
        raw_tail = self.raw_text()[-32768:]
        elapsed_s = time.monotonic() - self._started_at
        result = {
            "exit_code": self._exit_code,
            "elapsed_s": elapsed_s,
            "timed_out": timed_out,
            "termios_final": termios_final,
            "enter_alt": self.enter_alt_screen,
            "leave_alt": self.leave_alt_screen,
            "hide_cursor": self.hide_cursor,
            "show_cursor": self.show_cursor,
            "raw_tail": raw_tail,
            "screen": screen_text,
        }
        self._exit_result = result
        self.close()
        return result


def find_orphans(names):
    """Scan /proc for surviving processes owned by current uid matching names."""
    wanted = {str(n) for n in names}
    uid = os.getuid()
    found = []
    try:
        entries = os.listdir("/proc")
    except OSError:
        return found
    for entry in entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        base = "/proc/" + entry
        try:
            if os.stat(base).st_uid != uid:
                continue
            with open(base + "/comm", "r", encoding="utf-8", errors="replace") as f:
                comm = f.read().strip()
            with open(base + "/cmdline", "rb") as f:
                raw = f.read()
            args = [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]
            cmdline = " ".join(args)
            with open(base + "/stat", "r", encoding="utf-8", errors="replace") as f:
                stat_text = f.read()
            after = stat_text.rsplit(")", 1)[1].strip().split()
            if after and after[0] == "Z":
                continue
        except OSError:
            continue
        matched = comm in wanted or any(os.path.basename(a) in wanted for a in args)
        if matched:
            found.append({"pid": pid, "comm": comm, "cmdline": cmdline})
    found.sort(key=lambda item: item["pid"])
    return found


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------


def _self_test():
    failures = []

    def check(name, cond, detail=""):
        if cond:
            print("PASS: %s%s" % (name, (" - " + detail) if detail else ""))
        else:
            failures.append((name, detail))
            print("FAIL: %s%s" % (name, (" - " + detail) if detail else ""))

    # 1. Raw alt-screen enter/leave + cursor hide/show + kernel ICANON/ECHO/ISIG.
    child_alt = r"""
import sys, termios
attrs = termios.tcgetattr(0)
attrs[3] &= ~(termios.ICANON | termios.ECHO | termios.ISIG)
termios.tcsetattr(0, termios.TCSANOW, attrs)
sys.stdout.write('\x1b[?1049h\x1b[?25l\x1b[HALT_SCREEN_READY')
sys.stdout.flush()
sys.stdin.read(1)
sys.stdout.write('\x1b[?25h\x1b[?1049l')
sys.stdout.flush()
attrs[3] |= termios.ICANON | termios.ECHO | termios.ISIG
termios.tcsetattr(0, termios.TCSANOW, attrs)
"""
    s1 = PtySession([sys.executable, "-c", child_alt], cols=80, rows=24, use_pyte=False)
    ok_ready = s1.read_until("ALT_SCREEN_READY", 3.0)
    st_mid = s1.termios_state()
    check(
        "alt_screen_raw_enter",
        ok_ready
        and s1.enter_alt_screen
        and s1.hide_cursor
        and not st_mid["icanon"]
        and not st_mid["echo"]
        and not st_mid["isig"],
        "ready=%s enter_alt=%s hide=%s termios=%s" % (ok_ready, s1.enter_alt_screen, s1.hide_cursor, st_mid),
    )
    sent_q = s1.send_keys("q")
    r1 = s1.wait_exit(3.0)
    check(
        "alt_screen_raw_leave",
        sent_q
        and not r1["timed_out"]
        and r1["exit_code"] == 0
        and r1["leave_alt"]
        and r1["show_cursor"]
        and r1["termios_final"]["icanon"]
        and r1["termios_final"]["echo"]
        and r1["termios_final"]["isig"],
        "exit=%s timed_out=%s leave=%s show=%s termios_final=%s"
        % (r1["exit_code"], r1["timed_out"], r1["leave_alt"], r1["show_cursor"], r1["termios_final"]),
    )

    # 2. Ctrl+C delivery & clean exit timing (canonical SIGINT + raw byte).
    child_sigint = r"""
import sys, time
sys.stdout.write('READY_SIGINT')
sys.stdout.flush()
time.sleep(10)
"""
    s2 = PtySession([sys.executable, "-c", child_sigint], cols=80, rows=24, use_pyte=False)
    ok2 = s2.read_until("READY_SIGINT", 3.0)
    t_send = time.monotonic()
    s2.send_keys("<ctrl-c>")
    r2 = s2.wait_exit(3.0)
    elapsed2 = time.monotonic() - t_send
    check(
        "ctrl_c_sigint_clean_exit",
        ok2 and not r2["timed_out"] and elapsed2 < 1.0 and r2["exit_code"] == -signal.SIGINT,
        "elapsed=%.3fs exit=%s timed_out=%s" % (elapsed2, r2["exit_code"], r2["timed_out"]),
    )

    child_raw_byte = r"""
import sys, termios
attrs = termios.tcgetattr(0)
attrs[3] &= ~(termios.ICANON | termios.ECHO | termios.ISIG)
attrs[6][termios.VMIN] = 1
attrs[6][termios.VTIME] = 0
termios.tcsetattr(0, termios.TCSANOW, attrs)
sys.stdout.write('READY_RAW'); sys.stdout.flush()
b = sys.stdin.buffer.read(1)
if b == b'\x03':
    sys.stdout.write('GOT_CTRL_C'); sys.stdout.flush()
"""
    s2b = PtySession([sys.executable, "-c", child_raw_byte], cols=80, rows=24, use_pyte=False)
    ok2b = s2b.read_until("READY_RAW", 3.0)
    s2b.send_keys("<ctrl-c>")
    ok2c = s2b.read_until("GOT_CTRL_C", 2.0)
    r2b = s2b.wait_exit(2.0)
    check(
        "ctrl_c_raw_byte_delivery",
        ok2b and ok2c and r2b["exit_code"] == 0 and not r2b["timed_out"],
        "got=%s exit=%s" % (ok2c, r2b["exit_code"]),
    )

    # 3. PTY resize (TIOCSWINSZ + SIGWINCH) updates child terminal size.
    child_resize = r"""
import sys, signal, time, fcntl, termios, struct, os

def size():
    raw = fcntl.ioctl(1, termios.TIOCGWINSZ, b'\0' * 8)
    rows, cols, _, _ = struct.unpack('HHHH', raw)
    return '%dx%d' % (cols, rows)

def on_winch(signum, frame):
    sys.stdout.write('RESIZED:' + size())
    sys.stdout.flush()
    os._exit(0)

signal.signal(signal.SIGWINCH, on_winch)
sys.stdout.write('INIT:' + size())
sys.stdout.flush()
while True:
    time.sleep(0.05)
"""
    s3 = PtySession([sys.executable, "-c", child_resize], cols=80, rows=24, use_pyte=False)
    init_ok = s3.read_until("INIT:80x24", 3.0)
    s3.resize(120, 40)
    resized_ok = s3.read_until("RESIZED:120x40", 3.0)
    r3 = s3.wait_exit(2.0)
    check(
        "pty_resize_sigwinch",
        init_ok and resized_ok and r3["exit_code"] == 0 and not r3["timed_out"],
        "init=%s resized=%s exit=%s" % (init_ok, resized_ok, r3["exit_code"]),
    )

    # 4. UTF-8 / Braille rendering in fallback emulator (pyte explicitly disabled).
    em = ScreenEmulator(16, 4, use_pyte=False)
    em.feed("MAIN")
    em.feed("\x1b[?1049h\x1b[?25l\x1b[H⠁⠉⠛⣿\r\n\x1b[2;3H╭─╮\x1b[m")
    alt_lines = em.lines()
    alt_ok = (
        alt_lines[0] == "⠁⠉⠛⣿"
        and alt_lines[1] == "  ╭─╮"
        and em.in_alt
    )
    em.feed("\x1b[?25h\x1b[?1049l")
    main_restore_ok = (not em.in_alt) and em.lines()[0] == "MAIN"
    # ?1047 alternate screen and ESC ( X charset designation are handled cleanly.
    em.feed("\x1b[?25l\x1b[?1047h\x1b[H\x1b(B⠿⠿")
    alt1047_ok = em.in_alt and em.lines()[0] == "⠿⠿"
    em.feed("\x1b[?25h\x1b[?1047l")
    main_restore_ok = main_restore_ok and (not em.in_alt) and em.lines()[0] == "MAIN"
    alt_ok = alt_ok and alt1047_ok
    # Cursor positioning, erase, CR/LF/BS/TAB.
    em2 = ScreenEmulator(12, 3, use_pyte=False)
    em2.feed("ABCDE\tX\r\n12345\b\bZ\x1b[1;2H!\x1b[K\x1b[3;1H\x1b[J")
    l2 = em2.lines()
    expected2 = (
        l2[0] == "A!" and l2[1] == "123Z5" and l2[2] == ""
    )
    check(
        "fallback_utf8_braille_screen",
        alt_ok and main_restore_ok and expected2,
        "alt=%s main=%s erase=%s" % (alt_lines[:2], main_restore_ok, l2),
    )

    # Also run a real-PTY child with Braille through fallback (pyte disabled).
    child_braille = r"""
import sys
sys.stdout.write('\x1b[?1049h\x1b[?25l\x1b[H⠁⠉⠛⣿\r\n\x1b[2;3H╭─╮')
sys.stdout.flush()
sys.stdin.read(1)
sys.stdout.write('\x1b[?25h\x1b[?1049l')
sys.stdout.flush()
"""
    s4 = PtySession(
        [sys.executable, "-c", child_braille],
        cols=16,
        rows=4,
        use_pyte=False,
    )
    ok4 = s4.read_until(lambda s: "⠁⠉⠛⣿" in s.screen_text() and "╭─╮" in s.screen_text(), 3.0)
    lines4 = s4.screen_lines()
    s4.send_keys("\r")
    r4 = s4.wait_exit(2.0)
    check(
        "fallback_pty_braille_child",
        ok4 and "⠁⠉⠛⣿" in "\n".join(lines4) and r4["exit_code"] == 0,
        "lines=%s exit=%s" % (lines4[:2], r4["exit_code"]),
    )

    # If pyte is installed, verify optional backend produces identical screen.
    if pyte is not None:
        em_pyte = ScreenEmulator(16, 4, use_pyte=True)
        em_pyte.feed("MAIN")
        em_pyte.feed("\x1b[?1049h\x1b[?25l\x1b[H⠁⠉⠛⣿\r\n\x1b[2;3H╭─╮\x1b[m")
        p_alt = em_pyte.lines()
        em_pyte.feed("\x1b[?25h\x1b[?1049l")
        p_main = em_pyte.lines()
        em_ref = ScreenEmulator(16, 4, use_pyte=False)
        em_ref.feed("MAIN")
        em_ref.feed("\x1b[?1049h\x1b[?25l\x1b[H⠁⠉⠛⣿\r\n\x1b[2;3H╭─╮\x1b[m")
        f_alt = em_ref.lines()
        em_ref.feed("\x1b[?25h\x1b[?1049l")
        f_main = em_ref.lines()
        check(
            "optional_pyte_matches_fallback",
            p_alt == f_alt and p_main == f_main,
            "pyte_alt=%s fallback_alt=%s" % (p_alt[:2], f_alt[:2]),
        )
    else:
        print("PASS: optional_pyte_matches_fallback - pyte not installed (fallback only)")

    if failures:
        print("SELF-TEST FAILED: %d check(s) failed" % len(failures))
        return 1
    print("SELF-TEST PASSED")
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def _usage():
    print(
        "Usage:\n"
        "  pty_driver.py --self-test\n"
        "  pty_driver.py run --cols C --rows R --timeout T "
        "[--send DELAY:KEYS]... [--resize DELAY:COLSxROWS]... -- <cmd...>\n\n"
        "Actions are sorted by DELAY and scheduled DELAY seconds after child start. "
        "--send uses send_keys() syntax (e.g. '0.5:<ctrl-c>'); --resize uses "
        "COLSxROWS (e.g. '2.0:120x34'). --timeout is a total deadline from start."
    )


def _cmd_run(args):
    cols = 100
    rows = 30
    timeout = 10.0
    actions = []
    cmd = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--":
            cmd = args[i + 1:]
            break
        if arg == "--cols":
            if i + 1 >= len(args):
                raise SystemExit("--cols requires a value")
            cols = int(args[i + 1])
            i += 2
        elif arg.startswith("--cols="):
            cols = int(arg.split("=", 1)[1])
            i += 1
        elif arg == "--rows":
            if i + 1 >= len(args):
                raise SystemExit("--rows requires a value")
            rows = int(args[i + 1])
            i += 2
        elif arg.startswith("--rows="):
            rows = int(arg.split("=", 1)[1])
            i += 1
        elif arg == "--timeout":
            if i + 1 >= len(args):
                raise SystemExit("--timeout requires a value")
            timeout = float(args[i + 1])
            i += 2
        elif arg.startswith("--timeout="):
            timeout = float(arg.split("=", 1)[1])
            i += 1
        elif arg == "--send":
            if i + 1 >= len(args):
                raise SystemExit("--send requires DELAY:KEYS")
            spec = args[i + 1]
            delay_s, sep, keys = spec.partition(":")
            if not sep:
                raise SystemExit("--send expects DELAY:KEYS, got %r" % spec)
            actions.append(("send", float(delay_s), keys))
            i += 2
        elif arg.startswith("--send="):
            spec = arg.split("=", 1)[1]
            delay_s, sep, keys = spec.partition(":")
            if not sep:
                raise SystemExit("--send expects DELAY:KEYS, got %r" % spec)
            actions.append(("send", float(delay_s), keys))
            i += 1
        elif arg == "--resize":
            if i + 1 >= len(args):
                raise SystemExit("--resize requires DELAY:COLSxROWS")
            spec = args[i + 1]
            delay_s, sep, size_spec = spec.partition(":")
            match = re.fullmatch(r"(\d+)[xX](\d+)", size_spec)
            if not sep or not match:
                raise SystemExit("--resize expects DELAY:COLSxROWS, got %r" % spec)
            actions.append((
                "resize", float(delay_s), int(match.group(1)), int(match.group(2))
            ))
            i += 2
        elif arg.startswith("--resize="):
            spec = arg.split("=", 1)[1]
            delay_s, sep, size_spec = spec.partition(":")
            match = re.fullmatch(r"(\d+)[xX](\d+)", size_spec)
            if not sep or not match:
                raise SystemExit("--resize expects DELAY:COLSxROWS, got %r" % spec)
            actions.append((
                "resize", float(delay_s), int(match.group(1)), int(match.group(2))
            ))
            i += 1
        elif arg in ("-h", "--help"):
            _usage()
            return 0
        else:
            raise SystemExit("unknown option or missing '--': %s" % arg)

    if not cmd:
        raise SystemExit("run requires a command after '--'")

    session = PtySession(cmd, cols=cols, rows=rows)
    t0 = session._started_at
    deadline = t0 + max(0.0, timeout)
    sends_sent = 0
    resizes_applied = 0
    for action in sorted(actions, key=lambda item: item[1]):
        action_at = t0 + max(0.0, action[1])
        target = min(action_at, deadline)
        now = time.monotonic()
        if target > now and not session.exited:
            session.read_until(lambda _s: False, target - now)
        if session.exited or time.monotonic() >= deadline:
            break
        if action[0] == "send":
            if session.send_keys(action[2]):
                sends_sent += 1
            else:
                break
        else:
            session.resize(action[2], action[3])
            resizes_applied += 1
    remaining = max(0.0, deadline - time.monotonic())
    result = session.wait_exit(remaining)
    result["initial_cols"] = cols
    result["initial_rows"] = rows
    result["cols"] = session.cols
    result["rows"] = session.rows
    result["sends_sent"] = sends_sent
    result["resizes_applied"] = resizes_applied
    print(json.dumps(result, indent=2, ensure_ascii=False))
    return 0 if not result["timed_out"] else 124


def main(argv):
    if len(argv) < 2:
        _usage()
        return 2
    if argv[1] == "--self-test":
        return _self_test()
    if argv[1] == "run":
        try:
            return _cmd_run(argv[2:])
        except ValueError as exc:
            print("ERROR: %s" % exc, file=sys.stderr)
            return 2
    _usage()
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
