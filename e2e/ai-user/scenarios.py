#!/usr/bin/env python3
"""Black-box AI-user QA scenarios for pacbolt inside pacbolt-e2e:arch.

Run inside the Arch container as `tester` with the binary installed ONLY at
/home/tester/.local/bin/pacbolt. Uses real PTYs via pty_driver.py and never
reads rust/src/.
"""

import argparse
import glob
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from pty_driver import PtySession, find_orphans  # noqa: E402

EXPECTED_PATH = "/home/tester/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/bin"
PACBOLT = "/home/tester/.local/bin/pacbolt"
MOCK_SERVERS = "/opt/pacbolt-e2e/mock_servers.py"
AUR_RPC_URL = "http://127.0.0.1:18090/rpc/v5/info"
AUR_GIT_BASE = "/opt/pacbolt-e2e/fixtures/aur-git"
SUDO_PASSWORD = "testpass"
ORPHAN_NAMES = ("fakeroot", "pacman", "makepkg")

ANSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b[()][A-Za-z0-9]|\x1b[=>]")
BARE_SUDO_PACBOLT_RE = re.compile(r"\bsudo\s+(?:-[A-Za-z]+\s+)*pacbolt\b")
BRAILLE_RE = re.compile(r"[\u2801-\u28ff]")
BORDER_CHARS = "╭╮╰╯│─┌┐└┘"


def clean_text(text):
    return ANSI_RE.sub("", text).replace("\r", "")


def base_env(extra=None, remove=True):
    env = os.environ.copy()
    env["PATH"] = EXPECTED_PATH
    env["TERM"] = "xterm-256color"
    env["PACBOLT_AUR_RPC_URL"] = AUR_RPC_URL
    env["PACBOLT_AUR_GIT_BASE"] = AUR_GIT_BASE
    if remove:
        for key in ("PACBOLT_NO_HOLD", "PACBOLT_PLAIN", "PACBOLT_NO_AUTO_SUDO",
                    "PACBOLT_ELEVATED", "PACBOLT_NO_METRICS", "PACBOLT_METRICS_PATH",
                    "PACBOLT_NO_PYTE"):
            env.pop(key, None)
    if extra:
        env.update(extra)
    return env


def extract_hint(text, marker):
    idx = text.lower().rfind(marker.lower())
    if idx < 0:
        return None
    tail = text[idx + len(marker):].strip()
    if not tail:
        return None
    line = tail.splitlines()[0].strip()
    if line.endswith(")"):
        line = line[:-1].strip()
    return line or None


def run_in_pty(argv, cols=100, rows=30, timeout=30.0, env=None, cwd=None,
               password=None):
    session = PtySession(argv, cols=cols, rows=rows, env=env, cwd=cwd)
    prompt_seen = False
    password_sent = False
    aborted_prompt = False
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        remaining = deadline - time.monotonic()
        session.pump(min(0.05, max(0.0, remaining)))
        txt_lower = session.screen_text().lower()
        if not prompt_seen and ("password" in txt_lower or "passwort" in txt_lower):
            prompt_seen = True
            if password is not None:
                session.send_keys(password + "<enter>")
                password_sent = True
            else:
                aborted_prompt = True
                break
        if session.exited:
            session.pump(min(0.05, max(0.0, deadline - time.monotonic())))
            if getattr(session, "_eof", False):
                break
    if aborted_prompt:
        res = session.wait_exit(0.2)
    else:
        remaining = max(0.05, deadline - time.monotonic())
        res = session.wait_exit(remaining)
    raw_clean = clean_text(session.raw_text())
    screen_final = session.screen_text()
    return {
        "result": res,
        "raw": raw_clean,
        "screen": screen_final,
        "prompt_seen": prompt_seen,
        "password_sent": password_sent,
        "command": argv,
    }


def run_pacbolt_pty(args, **kwargs):
    return run_in_pty([PACBOLT] + list(args), **kwargs)


def write_root_file(path, data, mode=0o644):
    if isinstance(data, str):
        data = data.encode("utf-8")
    tmp_path = None
    try:
        fd, tmp_path = tempfile.mkstemp(prefix="ai-user-root-", dir="/tmp")
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        os.chmod(tmp_path, mode)
        proc = subprocess.run(
            ["sudo", "-S", "-p", "", "cp", tmp_path, path],
            input=(SUDO_PASSWORD + "\n").encode("utf-8"),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=15,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                "failed to write %s via sudo cp: %s"
                % (path, proc.stderr.decode("utf-8", "replace").strip())
            )
    finally:
        if tmp_path:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass


def root_remove(paths):
    existing = [
        p for p in paths
        if p and (os.path.exists(p) or os.path.lexists(p))
    ]
    if not existing:
        return
    proc = subprocess.run(
        ["sudo", "-S", "-p", "", "rm", "-f", "--"] + existing,
        input=(SUDO_PASSWORD + "\n").encode("utf-8"),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        timeout=15,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            "failed to remove %r via sudo rm: %s"
            % (existing, proc.stderr.decode("utf-8", "replace").strip())
        )


S1_SNAPSHOT_PATHS = (
    "/etc/pacman.conf",
    "/etc/xdg/reflector/reflector.conf",
    "/etc/makepkg.conf",
    "/etc/makepkg.conf.d/99-pacbolt.conf",
    "/etc/makepkg.conf.d/pacbolt.conf",
    "/etc/pacman.d/mirrorlist",
    "/etc/pacbolt-nope-readonly",
)
S1_BACKUP_GLOBS = (
    "/etc/pacman.conf.pacbolt-*.bak",
    "/etc/pacman.d/mirrorlist.pacbolt-*.bak",
    "/etc/xdg/reflector/*.pacbolt-*.bak",
    "/etc/makepkg.conf.pacbolt-*.bak",
    "/etc/makepkg.conf.d/*.pacbolt-*.bak",
)


def snapshot_files(paths):
    snap = {}
    for path in paths:
        if os.path.exists(path):
            with open(path, "rb") as f:
                data = f.read()
            mode = os.stat(path).st_mode & 0o777
            snap[path] = {"exists": True, "data": data, "mode": mode}
        else:
            snap[path] = {"exists": False, "data": None, "mode": None}
    return snap


def restore_files(snap):
    errors = []
    for path, info in snap.items():
        try:
            if info["exists"]:
                write_root_file(path, info["data"], mode=info["mode"] or 0o644)
            else:
                root_remove([path])
        except Exception as exc:
            errors.append("%s: %s" % (path, exc))
    if errors:
        raise RuntimeError("; ".join(errors))


def list_backups():
    found = set()
    for pattern in S1_BACKUP_GLOBS:
        found.update(glob.glob(pattern))
    return found

class MockServers:
    def __init__(self):
        self.proc = None
        self.log_path = None
        self._log_file = None

    def start(self):
        self.log_path = os.path.join(
            tempfile.gettempdir(), "ai-user-mock-%d.log" % os.getpid()
        )
        self._log_file = open(self.log_path, "wb")
        self.proc = subprocess.Popen(
            [sys.executable, MOCK_SERVERS],
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("mock_servers.py exited early")
            try:
                with open(self.log_path, "rb") as f:
                    if b"MOCK_SERVERS_READY" in f.read():
                        return
            except OSError:
                pass
            time.sleep(0.05)
        raise RuntimeError("mock_servers.py did not become ready in time")

    def stop(self):
        if self.proc is not None and self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGTERM)
            except OSError:
                pass
            try:
                self.proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except OSError:
                    pass
                try:
                    self.proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
        if self._log_file is not None:
            try:
                self._log_file.close()
            except OSError:
                pass
            self._log_file = None
        if self.log_path:
            try:
                os.unlink(self.log_path)
            except OSError:
                pass
            self.log_path = None


class HangingServer:
    """Accepts TCP connections and never replies (holds for 30s or until stop)."""

    def __init__(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(16)
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.stop_event = threading.Event()
        self._lock = threading.Lock()
        self._count = 0
        self._conns = []
        self._accept_thread = threading.Thread(target=self._accept_loop, daemon=True)

    def start(self):
        self._accept_thread.start()

    @property
    def accepted_count(self):
        with self._lock:
            return self._count

    def _accept_loop(self):
        while not self.stop_event.is_set():
            try:
                conn, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            except Exception:
                break
            with self._lock:
                self._count += 1
                self._conns.append(conn)
            threading.Thread(target=self._hold, args=(conn,), daemon=True).start()

    def _hold(self, conn):
        try:
            self.stop_event.wait(30.0)
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def stop(self):
        self.stop_event.set()
        try:
            self.sock.close()
        except OSError:
            pass
        wait_deadline = time.monotonic() + 1.0
        while time.monotonic() < wait_deadline and self._accept_thread.is_alive():
            self._accept_thread.join(timeout=0.05)
        with self._lock:
            conns = list(self._conns)
        for conn in conns:
            try:
                conn.close()
            except OSError:
                pass


class ScenarioChecks:
    def __init__(self, sid, name):
        self.sid = sid
        self.name = name
        self.checks = []
        self.t0 = time.monotonic()

    def add(self, name, ok, detail=""):
        detail = str(detail)
        if len(detail) > 1200:
            detail = detail[:1200] + "...[truncated]"
        self.checks.append({"name": name, "ok": bool(ok), "detail": detail})
        return bool(ok)

    def finish(self, error=None):
        duration_ms = int((time.monotonic() - self.t0) * 1000)
        failed = [c for c in self.checks if not c["ok"]]
        status = "PASS" if (not failed and not error) else "FAIL"
        return {
            "id": self.sid,
            "name": self.name,
            "status": status,
            "duration_ms": duration_ms,
            "checks": self.checks,
            "checks_passed": len(self.checks) - len(failed),
            "checks_total": len(self.checks),
            "error": error,
        }


# ---------------------------------------------------------------------------
# S1: auto-sudo resolution + local-bin hints + tune idempotence + mirrors
# ---------------------------------------------------------------------------


def scenario_s1():
    chk = ScenarioChecks("s1", "auto_sudo_local_bin_and_hints")
    snap = snapshot_files(S1_SNAPSHOT_PATHS)
    backups_before = list_backups()
    error = None
    try:
        _scenario_s1_body(chk)
    except Exception as exc:
        error = "%s: %s" % (type(exc).__name__, exc)
        chk.add("scenario_exception", False, traceback.format_exc()[-1000:])
    finally:
        try:
            restore_files(snap)
            chk.add(
                "s1_snapshot_restored",
                True,
                "restored %d config paths" % len(snap),
            )
        except Exception as exc:
            error = error or str(exc)
            chk.add("s1_snapshot_restored", False, "restore failed: %s" % exc)
        try:
            new_backups = sorted(list_backups() - backups_before)
            root_remove(new_backups)
            leftovers = sorted(list_backups() - backups_before)
            chk.add(
                "s1_new_backups_cleaned",
                len(leftovers) == 0,
                "new_backups=%r leftovers=%r" % (new_backups, leftovers),
            )
        except Exception as exc:
            error = error or str(exc)
            chk.add(
                "s1_new_backups_cleaned",
                False,
                "backup cleanup failed: %s" % exc,
            )
    return chk.finish(error=error)


def _scenario_s1_body(chk):
    # Step 1: dirty config + PACBOLT_NO_AUTO_SUDO=1 -> non-zero and local-bin hint.
    r1 = run_pacbolt_pty(
        ["tune", "--apply"],
        env=base_env({"PACBOLT_NO_AUTO_SUDO": "1"}),
        password=None,
        timeout=25.0,
    )
    out1 = r1["raw"]
    res1 = r1["result"]
    chk.add(
        "s1a_no_auto_sudo_fails_nonzero",
        (not res1["timed_out"]) and res1["exit_code"] not in (0, None),
        "exit=%s timed_out=%s output=%r" % (res1["exit_code"], res1["timed_out"], out1[-600:]),
    )
    chk.add(
        "s1a_hint_contains_local_bin_path",
        PACBOLT in out1,
        "path missing from output=%r" % out1[-600:],
    )
    chk.add(
        "s1a_hint_no_bare_sudo_pacbolt",
        not BARE_SUDO_PACBOLT_RE.search(out1),
        "found bare sudo pacbolt in output=%r" % out1[-600:],
    )
    rr1 = extract_hint(out1, "re-run with:")
    chk.add(
        "s1a_rerun_hint_extracted_verbatim",
        rr1 is not None and PACBOLT in rr1 and not BARE_SUDO_PACBOLT_RE.search(rr1),
        "re-run hint=%r" % rr1,
    )
    chk.add(
        "s1a_rerun_hint_exact_sudo_path",
        rr1 is not None and rr1.startswith("sudo " + PACBOLT + " "),
        "re-run hint=%r" % rr1,
    )
    chk.add(
        "s1a_no_password_prompt",
        (not r1["prompt_seen"]) and (not r1["password_sent"]),
        "prompt_seen=%s password_sent=%s" % (r1["prompt_seen"], r1["password_sent"]),
    )

    # Step 2: preview still dirty -> extract `Apply with: <cmd>` and run verbatim.
    r2 = run_pacbolt_pty(["tune"], password=None, timeout=25.0)
    out2 = r2["raw"]
    res2 = r2["result"]
    chk.add(
        "s1b_preview_exits_zero_and_prints_apply_hint",
        (not res2["timed_out"]) and res2["exit_code"] == 0 and "Apply with:" in out2,
        "exit=%s timed_out=%s output=%r"
        % (res2["exit_code"], res2["timed_out"], out2[-800:]),
    )
    apply_cmd = extract_hint(out2, "Apply with:")
    chk.add(
        "s1b_apply_hint_path_resolved",
        apply_cmd is not None
        and (PACBOLT in apply_cmd or apply_cmd.strip().startswith("pacbolt "))
        and not BARE_SUDO_PACBOLT_RE.search(apply_cmd),
        "apply_cmd=%r" % apply_cmd,
    )
    if apply_cmd:
        r2b = run_in_pty(
            ["/bin/bash", "-c", apply_cmd],
            env=base_env(),
            password=SUDO_PASSWORD,
            timeout=40.0,
        )
    else:
        r2b = {
            "result": {"exit_code": None, "timed_out": True},
            "raw": "",
            "screen": "",
            "prompt_seen": False,
            "password_sent": False,
        }
    out2b = r2b["raw"]
    res2b = r2b["result"]
    low2b = out2b.lower()
    chk.add(
        "s1b_verbatim_apply_exits_zero",
        (not res2b["timed_out"]) and res2b["exit_code"] == 0,
        "cmd=%r exit=%s timed_out=%s output=%r"
        % (apply_cmd, res2b["exit_code"], res2b["timed_out"], out2b[-800:]),
    )
    chk.add(
        "s1b_verbatim_apply_no_command_not_found",
        "command not found" not in low2b,
        "output=%r" % out2b[-800:],
    )
    chk.add(
        "s1b_password_fed_if_prompted",
        (not r2b["prompt_seen"]) or r2b["password_sent"],
        "prompt_seen=%s password_sent=%s" % (r2b["prompt_seen"], r2b["password_sent"]),
    )
    pacman_backups = glob.glob("/etc/pacman.conf.pacbolt-*.bak")
    chk.add(
        "s1b_pacman_conf_backup_created",
        len(pacman_backups) > 0,
        "backups=%r" % pacman_backups,
    )
    pc = subprocess.run(
        ["pacman-conf", "ParallelDownloads"],
        env=base_env(),
        capture_output=True,
        text=True,
        timeout=10,
    )
    chk.add(
        "s1b_tune_changes_applied",
        pc.returncode == 0 and pc.stdout.strip() == "10",
        "pacman-conf rc=%s out=%r err=%r" % (pc.returncode, pc.stdout, pc.stderr),
    )
    try:
        refl = open("/etc/xdg/reflector/reflector.conf", "r", encoding="utf-8").read()
    except OSError as exc:
        refl = "ERROR: %s" % exc
    chk.add(
        "s1b_reflector_comments_and_ipv4_preserved",
        "keep-me" in refl and "--ipv4" in refl,
        "reflector.conf=%r" % refl,
    )
    mkconf = "/etc/makepkg.conf"
    for candidate in (
        "/etc/makepkg.conf.d/99-pacbolt.conf",
        "/etc/makepkg.conf.d/pacbolt.conf",
        "/etc/makepkg.conf",
    ):
        if os.path.exists(candidate):
            mkconf = candidate
            break
    mk = subprocess.run(
        ["bash", "-n", mkconf],
        env=base_env(),
        capture_output=True,
        text=True,
        timeout=10,
    )
    chk.add(
        "s1b_makepkg_conf_bash_n",
        mk.returncode == 0,
        "file=%s rc=%s err=%r" % (mkconf, mk.returncode, mk.stderr),
    )

    # Step 3: already tuned -> exit 0, no password prompt, idempotence message.
    r3 = run_pacbolt_pty(["tune", "--apply"], env=base_env(), password=None, timeout=25.0)
    out3 = r3["raw"]
    res3 = r3["result"]
    chk.add(
        "s1c_tuned_apply_exits_zero",
        (not res3["timed_out"]) and res3["exit_code"] == 0,
        "exit=%s timed_out=%s output=%r"
        % (res3["exit_code"], res3["timed_out"], out3[-600:]),
    )
    chk.add(
        "s1c_tuned_message",
        "All checked configs are already tuned." in out3,
        "output=%r" % out3[-600:],
    )
    chk.add(
        "s1c_zero_password_prompt_on_tuned",
        (not r3["prompt_seen"])
        and (not r3["password_sent"])
        and ("password" not in out3.lower()),
        "prompt_seen=%s output=%r" % (r3["prompt_seen"], out3[-600:]),
    )

    # Step 4: mirrors --apply --help needs no sudo; NO_AUTO_SUDO fallback hint resolves local bin.
    help_proc = subprocess.run(
        [PACBOLT, "mirrors", "--apply", "--help"],
        env=base_env(),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=10,
    )
    help_out = (help_proc.stdout or "") + (help_proc.stderr or "")
    chk.add(
        "s1d_mirrors_apply_help_exits_zero_no_sudo",
        help_proc.returncode == 0 and "password" not in help_out.lower(),
        "rc=%s out=%r" % (help_proc.returncode, help_out[-500:]),
    )
    r4 = run_pacbolt_pty(
        ["mirrors", "--current-only", "--protocol", "any", "--top", "2",
         "--output", "/etc/pacbolt-nope-readonly"],
        env=base_env({"PACBOLT_NO_AUTO_SUDO": "1"}),
        password=None,
        timeout=45.0,
    )
    out4 = r4["raw"]
    res4 = r4["result"]
    chk.add(
        "s1d_mirrors_fallback_resolved_local_bin_hint",
        PACBOLT in out4 and not BARE_SUDO_PACBOLT_RE.search(out4),
        "exit=%s timed_out=%s output=%r"
        % (res4["exit_code"], res4["timed_out"], out4[-1000:]),
    )
    rr4 = extract_hint(out4, "re-run with:")
    chk.add(
        "s1d_mirrors_rerun_hint_exact_sudo_path",
        rr4 is not None
        and rr4.startswith("sudo " + PACBOLT + " ")
        and not BARE_SUDO_PACBOLT_RE.search(rr4),
        "re-run hint=%r" % rr4,
    )
    chk.add(
        "s1d_mirrors_fallback_no_password_prompt",
        (not r4["prompt_seen"]) and (not r4["password_sent"]),
        "prompt_seen=%s output=%r" % (r4["prompt_seen"], out4[-800:]),
    )
    chk.add(
        "s1d_readonly_output_not_created",
        not os.path.exists("/etc/pacbolt-nope-readonly"),
        "path should not exist when NO_AUTO_SUDO=1",
    )

    # Execute the extracted exact-path permission-denied re-run hint verbatim
    # under real sudo + Arch secure_path, feeding SUDO_PASSWORD at the prompt.
    if rr4:
        r4b = run_in_pty(
            ["/bin/bash", "-c", rr4],
            env=base_env(),
            password=SUDO_PASSWORD,
            timeout=45.0,
        )
    else:
        r4b = {
            "result": {"exit_code": None, "timed_out": True},
            "raw": "",
            "screen": "",
            "prompt_seen": False,
            "password_sent": False,
        }
    out4b = r4b["raw"]
    res4b = r4b["result"]
    chk.add(
        "s1d_rerun_hint_executes_under_real_sudo",
        (not res4b["timed_out"]) and res4b["exit_code"] == 0,
        "cmd=%r exit=%s timed_out=%s output=%r"
        % (rr4, res4b["exit_code"], res4b["timed_out"], out4b[-1000:]),
    )
    chk.add(
        "s1d_rerun_hint_sudo_password_prompted",
        r4b["prompt_seen"] and r4b["password_sent"],
        "prompt_seen=%s password_sent=%s output=%r"
        % (r4b["prompt_seen"], r4b["password_sent"], out4b[-800:]),
    )
    chk.add(
        "s1d_rerun_hint_no_command_not_found",
        "command not found" not in out4b.lower(),
        "output=%r" % out4b[-800:],
    )
    chk.add(
        "s1d_rerun_hint_applied_output_file",
        os.path.exists("/etc/pacbolt-nope-readonly"),
        "expected elevated hint execution to write /etc/pacbolt-nope-readonly",
    )

    # Real mirrors --apply auto-sudo PTY run against the local mock mirrors.
    r4c = run_pacbolt_pty(
        ["mirrors", "--current-only", "--protocol", "any", "--top", "2",
         "--apply"],
        env=base_env(),
        password=SUDO_PASSWORD,
        timeout=45.0,
    )
    out4c = r4c["raw"]
    res4c = r4c["result"]
    chk.add(
        "s1e_mirrors_apply_auto_sudo_exits_zero",
        (not res4c["timed_out"]) and res4c["exit_code"] == 0,
        "exit=%s timed_out=%s output=%r"
        % (res4c["exit_code"], res4c["timed_out"], out4c[-1000:]),
    )
    chk.add(
        "s1e_mirrors_apply_prompted_and_fed_password",
        r4c["prompt_seen"] and r4c["password_sent"],
        "prompt_seen=%s password_sent=%s output=%r"
        % (r4c["prompt_seen"], r4c["password_sent"], out4c[-800:]),
    )
    chk.add(
        "s1e_mirrors_apply_no_command_not_found",
        "command not found" not in out4c.lower(),
        "output=%r" % out4c[-800:],
    )
    try:
        with open("/etc/pacman.d/mirrorlist", "r", encoding="utf-8") as f:
            mirrorlist_after = f.read()
    except OSError as exc:
        mirrorlist_after = "ERROR: %s" % exc
    chk.add(
        "s1e_mirrors_apply_updated_mirrorlist",
        ("127.0.0.1:18081" in mirrorlist_after or "127.0.0.1:18082" in mirrorlist_after)
        and "127.0.0.1:18083" not in mirrorlist_after
        and "127.0.0.1:18084" not in mirrorlist_after,
        "mirrorlist=%r" % mirrorlist_after,
    )


# ---------------------------------------------------------------------------
# S2: impatient cancellation while hung in real update flow
# ---------------------------------------------------------------------------


def scenario_s2(hang_server):
    chk = ScenarioChecks("s2", "pty_cancel_chaos")
    original = open("/etc/pacman.d/mirrorlist", "rb").read()
    restored = False
    try:
        content = (
            "Server = http://127.0.0.1:%d/$repo/os/$arch\n" % hang_server.port
        ).encode("utf-8")
        write_root_file("/etc/pacman.d/mirrorlist", content)

        def raw_active(s):
            st = s.termios_state()
            return (
                s.enter_alt_screen
                and not st["icanon"]
                and not st["echo"]
                and not st["isig"]
            )

        for mode, key in (("ctrl-c", "<ctrl-c>"), ("q", "q")):
            before_count = hang_server.accepted_count
            session = PtySession(
                [PACBOLT, "update", "--pacman-only", "--no-install"],
                cols=100,
                rows=30,
                env=base_env(),
            )
            ready = session.read_until(raw_active, 10.0)
            wait_deadline = time.monotonic() + 5.0
            contacted = hang_server.accepted_count > before_count
            while (
                not contacted
                and time.monotonic() < wait_deadline
                and not session.exited
            ):
                session.pump(0.05)
                contacted = hang_server.accepted_count > before_count
            # Give the TUI one tick after the hang connection if not yet raw.
            if not ready:
                ready = session.read_until(raw_active, 2.0)
            st_mid = session.termios_state()
            chk.add(
                "%s_entered_raw_alt_screen" % mode,
                ready and session.enter_alt_screen,
                "ready=%s enter_alt=%s termios=%s"
                % (ready, session.enter_alt_screen, st_mid),
            )
            chk.add(
                "%s_raw_mode_isig_disabled" % mode,
                session.enter_alt_screen
                and (not st_mid["icanon"])
                and (not st_mid["echo"])
                and (not st_mid["isig"]),
                "enter_alt=%s termios=%s" % (session.enter_alt_screen, st_mid),
            )
            chk.add(
                "%s_contacted_hanging_mirror" % mode,
                contacted,
                "accepted_count before=%d after=%d screen=%r"
                % (before_count, hang_server.accepted_count, session.screen_text()[:400]),
            )
            alive_before = not session.exited
            chk.add(
                "%s_child_alive_before_cancel" % mode,
                alive_before,
                "exited=%s screen=%r"
                % (session.exited, session.screen_text()[:400]),
            )
            t_send = time.monotonic()
            sent = False
            if alive_before:
                sent = bool(session.send_keys(key))
            chk.add(
                "%s_cancel_key_sent" % mode,
                sent is True,
                "sent=%s key=%r exited=%s" % (sent, key, session.exited),
            )
            res = session.wait_exit(5.0)
            cancel_latency = time.monotonic() - t_send
            chk.add(
                "%s_exit_within_2_5s" % mode,
                (not res["timed_out"]) and cancel_latency < 2.5,
                "latency=%.3fs timed_out=%s exit=%s"
                % (cancel_latency, res["timed_out"], res["exit_code"]),
            )
            chk.add(
                "%s_terminal_teardown" % mode,
                res["leave_alt"]
                and res["show_cursor"]
                and res["termios_final"]["icanon"]
                and res["termios_final"]["echo"]
                and res["termios_final"]["isig"],
                "leave_alt=%s show_cursor=%s termios_final=%s"
                % (res["leave_alt"], res["show_cursor"], res["termios_final"]),
            )
            orphan_deadline = time.monotonic() + 0.5
            orphans = find_orphans(ORPHAN_NAMES)
            while orphans and time.monotonic() < orphan_deadline:
                time.sleep(0.05)
                orphans = find_orphans(ORPHAN_NAMES)
            chk.add(
                "%s_zero_orphan_processes" % mode,
                len(orphans) == 0,
                "orphans=%r" % orphans,
            )
            for orphan in orphans:
                try:
                    os.kill(orphan["pid"], signal.SIGKILL)
                except OSError:
                    pass
    finally:
        try:
            write_root_file("/etc/pacman.d/mirrorlist", original)
            restored = open("/etc/pacman.d/mirrorlist", "rb").read() == original
        except Exception as exc:
            restored = False
            chk.add("mirrorlist_restore_clean", False, "restore failed: %s" % exc)
        else:
            chk.add(
                "mirrorlist_restore_clean",
                restored,
                "mirrorlist restored byte-for-byte",
            )
    return chk.finish()


# ---------------------------------------------------------------------------
# S3: TUI hold screen, Braille telemetry persistence, keys, resize, receipt
# ---------------------------------------------------------------------------


def _telemetry_title_and_region(lines):
    idx = None
    for i, line in enumerate(lines):
        if "TELEMETRY" in line:
            idx = i
            break
    if idx is None:
        return None, []
    title_line = lines[idx]
    start = title_line.find("╭")
    if start < 0:
        start = 0
    end = title_line.find("╮", start)
    if end < 0:
        end = len(title_line) - 1
    region = []
    for line in lines[idx + 1:]:
        chunk = line[start:end + 1]
        if "╰" in chunk or "└" in chunk:
            break
        region.append(chunk)
    return title_line, region


def _final_waterfall_region(lines):
    idx = None
    title_pos = None
    for i, line in enumerate(lines):
        pos = line.find("FINAL WATERFALL")
        if pos >= 0:
            idx = i
            title_pos = pos
            break
    if idx is None:
        return None, []
    title_line = lines[idx]
    start = title_line.rfind("╭", 0, title_pos)
    if start < 0:
        start = 0
    end = title_line.find("╮", title_pos)
    if end < 0:
        end = len(title_line) - 1
    region = []
    for line in lines[idx + 1:]:
        chunk = line[start:end + 1]
        if "╰" in chunk or "└" in chunk:
            break
        region.append(chunk)
    return title_line, region


def _braille_stats(text):
    chars = BRAILLE_RE.findall(text)
    if not chars:
        return (0, 0, 0, 0)
    distinct = {ch for ch in chars}
    dots = [bin(ord(ch) - 0x2800).count("1") for ch in chars]
    return (len(chars), len(distinct), max(dots), sum(dots))


def _nontrivial_braille(text):
    count, distinct, max_dots, total_dots = _braille_stats(text)
    return count >= 3 and distinct >= 2 and max_dots >= 2 and total_dots >= 4


def _waterfall_header_line(lines):
    for line in lines:
        if "WATERFALL" in line:
            return line
    return None


def _frame_geometry_ok(lines, cols, rows, require_summary=False):
    if len(lines) != rows:
        return False
    if any(len(line) > cols for line in lines):
        return False
    text = "\n".join(lines)
    if "\ufffd" in text:
        return False
    if require_summary and "RESULTS SUMMARY" not in text:
        return False
    right = cols - 1
    has_top = any(len(line) == cols and line[right] == "╮" for line in lines)
    has_side = any(len(line) == cols and line[right] == "│" for line in lines)
    has_bottom = any(len(line) == cols and line[right] == "╯" for line in lines)
    return has_top and has_side and has_bottom


def _pipeline_concurrency_strip_ok(lines):
    header_idx = None
    header = None
    for i, line in enumerate(lines):
        if "WATERFALL" in line:
            header_idx = i
            header = line
            break
    if header_idx is None or header is None:
        return False
    title_pos = header.find("WATERFALL")
    right_start = header.rfind("╭", 0, title_pos)
    if right_start < 0:
        right_start = 0
    right_end = header.find("╮", title_pos)
    if right_end < 0:
        right_end = len(header) - 1
    for line in lines[header_idx + 1:]:
        right_slice = line[right_start:right_end + 1]
        if "╰" in right_slice or "└" in right_slice:
            break
        left_slice = line[:right_start]
        if not re.search(r"Pipeline · (?:serial|max \d+× parallel)", left_slice):
            continue
        count, _distinct, max_dots, total_dots = _braille_stats(right_slice)
        if count >= 2 and max_dots >= 2 and total_dots >= 4:
            return True
    return False


def _zoomed_frame_ok(session):
    lines = session.screen_lines()
    header = _waterfall_header_line(lines)
    text = "\n".join(lines)
    return (
        header is not None
        and "ZOOM" in header
        and "[z] unzoom" in text
        and "RESULTS SUMMARY" in text
        and "\ufffd" not in text
    )


def _unzoomed_frame_ok(session):
    lines = session.screen_lines()
    header = _waterfall_header_line(lines)
    text = "\n".join(lines)
    return (
        header is not None
        and "FINAL WATERFALL" in header
        and "ZOOM" not in header
        and "[z] zoom" in text
        and "RESULTS SUMMARY" in text
        and "\ufffd" not in text
    )


def scenario_s3():
    chk = ScenarioChecks("s3", "pty_tui_hold_braille_resize_receipt")
    session = PtySession(
        [PACBOLT, "update", "--pacman-only", "--no-install"],
        cols=110,
        rows=32,
        env=base_env(),
    )
    hold = session.read_until(
        lambda s: (
            "RESULTS SUMMARY" in s.screen_text()
            and "[Enter/q/Esc] exit" in s.screen_text()
        ),
        60.0,
    )
    chk.add(
        "s3_hold_screen_reached",
        hold,
        "screen=%r" % session.screen_text()[-1200:],
    )
    if not hold:
        res_fail = session.wait_exit(0.2)
        chk.add(
            "s3_did_not_time_out_spawning_hold",
            False,
            "timed_out=%s exit=%s" % (res_fail["timed_out"], res_fail["exit_code"]),
        )
        return chk.finish()

    termios_mid = session.termios_state()
    chk.add(
        "s3_raw_mode_and_alt_screen_active",
        (not termios_mid["icanon"])
        and (not termios_mid["echo"])
        and (not termios_mid["isig"])
        and session.enter_alt_screen
        and session.hide_cursor,
        "termios=%s enter_alt=%s hide_cursor=%s"
        % (termios_mid, session.enter_alt_screen, session.hide_cursor),
    )

    lines = session.screen_lines()
    tele_title, tele_region = _telemetry_title_and_region(lines)
    chk.add(
        "s3_telemetry_pane_present",
        tele_title is not None and len(tele_region) > 0,
        "tele_title=%r region_lines=%d" % (tele_title, len(tele_region)),
    )
    tele_text = "\n".join(tele_region)
    tele_stats = _braille_stats(tele_text)
    tele_count, tele_distinct, tele_max_dots, _tele_total_dots = tele_stats
    chk.add(
        "s3_braille_in_telemetry_persisted_after_fetch",
        tele_count >= 1 and (tele_distinct >= 2 or tele_max_dots >= 4),
        "stats=%s title=%r region=%r"
        % (tele_stats, tele_title, tele_text[:1000]),
    )
    chk.add(
        "s3_telemetry_no_stale_zero_current_speed",
        tele_title is not None and not re.search(r"0\.0\s*MiB/s", tele_title),
        "title=%r" % tele_title,
    )
    wf_title, wf_region = _final_waterfall_region(lines)
    wf_text = "\n".join(wf_region)
    wf_stats = _braille_stats(wf_text)
    chk.add(
        "s3_braille_in_final_waterfall",
        wf_title is not None and _nontrivial_braille(wf_text),
        "stats=%s title=%r region=%r" % (wf_stats, wf_title, wf_text[:1000]),
    )
    chk.add(
        "s3_pipeline_concurrency_strip_braille",
        _pipeline_concurrency_strip_ok(lines),
        "pipeline_row_present=%s screen=%r"
        % ("Pipeline ·" in "\n".join(lines), "\n".join(lines)[:1200]),
    )

    def check_key(key):
        sent = session.send_keys(key)
        session.pump(0.22)
        txt = session.screen_text()
        borders = sum(txt.count(ch) for ch in BORDER_CHARS)
        ok_key = (
            sent is True
            and not session.exited
            and "RESULTS SUMMARY" in txt
            and borders >= 10
            and "\ufffd" not in txt
        )
        chk.add(
            "s3_key_%s_no_crash_borders" % key.replace("<", "").replace(">", ""),
            ok_key,
            "sent=%s exited=%s borders=%d screen=%r"
            % (sent, session.exited, borders, txt[:800]),
        )

    for key in ["j", "k", "l", "m"]:
        check_key(key)

    sent_zoom = session.send_keys("z")
    zoomed = session.read_until(_zoomed_frame_ok, 4.0)
    zoom_text = session.screen_text()
    zoom_header = _waterfall_header_line(session.screen_lines())
    chk.add(
        "s3_z_zoom_header_footer_active",
        sent_zoom is True
        and zoomed
        and not session.exited
        and zoom_header is not None
        and "ZOOM" in zoom_header
        and "[z] unzoom" in zoom_text
        and sum(zoom_text.count(ch) for ch in BORDER_CHARS) >= 10
        and "\ufffd" not in zoom_text,
        "sent=%s zoomed=%s header=%r screen=%r"
        % (sent_zoom, zoomed, zoom_header, zoom_text[:1000]),
    )

    sent_unzoom = session.send_keys("z")
    unzoomed = session.read_until(_unzoomed_frame_ok, 4.0)
    unzoom_text = session.screen_text()
    unzoom_header = _waterfall_header_line(session.screen_lines())
    chk.add(
        "s3_z_zoom_restored_unzoomed",
        sent_unzoom is True
        and unzoomed
        and not session.exited
        and unzoom_header is not None
        and "FINAL WATERFALL" in unzoom_header
        and "ZOOM" not in unzoom_header
        and "[z] zoom" in unzoom_text
        and "\ufffd" not in unzoom_text,
        "sent=%s unzoomed=%s header=%r screen=%r"
        % (sent_unzoom, unzoomed, unzoom_header, unzoom_text[:1000]),
    )

    check_key("<tab>")

    session.resize(80, 24)
    resize80_ok = session.read_until(
        lambda s: _frame_geometry_ok(s.screen_lines(), 80, 24, require_summary=True),
        4.0,
    )
    lines80 = session.screen_lines()
    txt80 = "\n".join(lines80)
    st80 = session.termios_state()
    chk.add(
        "s3_resize_80x24_geometry_redraw",
        resize80_ok
        and not session.exited
        and len(lines80) == 24
        and _frame_geometry_ok(lines80, 80, 24, require_summary=True)
        and not st80["icanon"]
        and not st80["echo"]
        and not st80["isig"],
        "redrawn=%s exited=%s rows=%d termios=%s screen=%r"
        % (resize80_ok, session.exited, len(lines80), st80, txt80[:1000]),
    )

    session.resize(120, 34)
    resize120_ok = session.read_until(
        lambda s: _frame_geometry_ok(s.screen_lines(), 120, 34, require_summary=True),
        4.0,
    )
    lines120 = session.screen_lines()
    txt120 = "\n".join(lines120)
    st120 = session.termios_state()
    chk.add(
        "s3_resize_120x34_geometry_redraw",
        resize120_ok
        and not session.exited
        and len(lines120) == 34
        and _frame_geometry_ok(lines120, 120, 34, require_summary=True)
        and not st120["icanon"]
        and not st120["echo"]
        and not st120["isig"],
        "redrawn=%s exited=%s rows=%d termios=%s screen=%r"
        % (resize120_ok, session.exited, len(lines120), st120, txt120[:1000]),
    )

    session.send_keys("<enter>")
    res = session.wait_exit(5.0)
    chk.add(
        "s3_enter_exits_cleanly",
        (not res["timed_out"]) and res["exit_code"] == 0,
        "exit=%s timed_out=%s" % (res["exit_code"], res["timed_out"]),
    )
    chk.add(
        "s3_terminal_teardown",
        res["leave_alt"]
        and res["show_cursor"]
        and res["termios_final"]["icanon"]
        and res["termios_final"]["echo"]
        and res["termios_final"]["isig"],
        "leave_alt=%s show_cursor=%s termios_final=%s"
        % (res["leave_alt"], res["show_cursor"], res["termios_final"]),
    )
    raw = res["raw_tail"]
    leave_idx = max(
        raw.rfind("\x1b[?1049l"),
        raw.rfind("\x1b[?1047l"),
        raw.rfind("\x1b[?47l"),
    )
    receipt_idx = raw.find("waterfall (total", max(0, leave_idx))
    chk.add(
        "s3_scrollback_receipt_after_alt_exit",
        leave_idx >= 0 and receipt_idx > leave_idx,
        "leave_idx=%d receipt_idx=%d tail=%r"
        % (leave_idx, receipt_idx, raw[-1200:]),
    )
    return chk.finish()


# ---------------------------------------------------------------------------
# Environment check + CLI main
# ---------------------------------------------------------------------------


def verify_environment():
    os.environ["PATH"] = EXPECTED_PATH
    which = shutil.which("pacbolt", path=EXPECTED_PATH)
    errors = []
    if which != PACBOLT:
        errors.append("which pacbolt=%r expected %r" % (which, PACBOLT))
    if not (os.path.isfile(PACBOLT) and os.access(PACBOLT, os.X_OK)):
        errors.append("%s is missing or not executable" % PACBOLT)
    for forbidden in ("/usr/bin/pacbolt", "/usr/local/bin/pacbolt", "/pacbolt-bin"):
        if os.path.exists(forbidden) or os.path.lexists(forbidden):
            errors.append("%s exists (must NOT exist)" % forbidden)
    if errors:
        raise RuntimeError("; ".join(errors))
    return {"path": EXPECTED_PATH, "which_pacbolt": which, "binary": PACBOLT}


def binary_sha256(path):
    try:
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


def parse_only(value):
    if not value:
        return {"s1", "s2", "s3"}
    selected = set()
    for part in value.split(","):
        name = part.strip().lower()
        if not name:
            continue
        if name not in ("s1", "s2", "s3"):
            raise ValueError("unknown scenario in --only: %s" % part.strip())
        selected.add(name)
    if not selected:
        raise ValueError("--only selected no scenarios")
    return selected


def print_table(results, total_passed, total_failed, total_checks_passed,
                total_checks):
    print("SCENARIO  NAME                                       STATUS  CHECKS   DURATION")
    print("--------  -----------------------------------------  ------  -------  --------")
    for sc in results:
        checks_str = "%d/%d" % (sc["checks_passed"], sc["checks_total"])
        print(
            "%-8s  %-41s  %-6s  %-7s  %5d ms"
            % (sc["id"], sc["name"], sc["status"], checks_str, sc["duration_ms"])
        )
        for check in sc["checks"]:
            if not check["ok"]:
                print("          FAIL %s: %s" % (check["name"], check["detail"]))
        if sc.get("error"):
            print("          ERROR: %s" % sc["error"])
    print(
        "TOTAL: %d scenario(s) passed, %d failed; %d/%d checks passed"
        % (total_passed, total_failed, total_checks_passed, total_checks)
    )


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-json", default="")
    parser.add_argument("--only", default="")
    args = parser.parse_args(argv)

    try:
        selected = parse_only(args.only)
    except ValueError as exc:
        print("ERROR: %s" % exc, file=sys.stderr)
        return 2

    try:
        env_info = verify_environment()
    except RuntimeError as exc:
        print("ENVIRONMENT ERROR: %s" % exc, file=sys.stderr)
        result = {
            "passed": 0,
            "failed": len(selected),
            "checks_passed": 0,
            "checks_failed": 0,
            "all_passed": False,
            "error": str(exc),
            "scenarios": [],
        }
        if args.out_json:
            parent = os.path.dirname(os.path.abspath(args.out_json))
            os.makedirs(parent, exist_ok=True)
            with open(args.out_json, "w", encoding="utf-8") as f:
                f.write(json.dumps(result, indent=2) + "\n")
        return 1

    env_info["binary_sha256"] = binary_sha256(PACBOLT)
    mock_servers = MockServers()
    hang_server = HangingServer()
    results = []
    try:
        mock_servers.start()
        if "s2" in selected:
            hang_server.start()

        if "s1" in selected:
            try:
                results.append(scenario_s1())
            except Exception:
                tb = traceback.format_exc()
                chk = ScenarioChecks("s1", "auto_sudo_local_bin_and_hints")
                chk.add("scenario_exception", False, tb[-800:])
                results.append(chk.finish(error=tb.splitlines()[-1]))

        if "s2" in selected:
            try:
                results.append(scenario_s2(hang_server))
            except Exception:
                tb = traceback.format_exc()
                chk = ScenarioChecks("s2", "pty_cancel_chaos")
                chk.add("scenario_exception", False, tb[-800:])
                results.append(chk.finish(error=tb.splitlines()[-1]))

        if "s3" in selected:
            try:
                results.append(scenario_s3())
            except Exception:
                tb = traceback.format_exc()
                chk = ScenarioChecks("s3", "pty_tui_hold_braille_resize_receipt")
                chk.add("scenario_exception", False, tb[-800:])
                results.append(chk.finish(error=tb.splitlines()[-1]))
    finally:
        hang_server.stop()
        mock_servers.stop()

    total_passed = sum(1 for sc in results if sc["status"] == "PASS")
    total_failed = len(results) - total_passed
    total_checks_passed = sum(sc["checks_passed"] for sc in results)
    total_checks = sum(sc["checks_total"] for sc in results)
    all_passed = total_failed == 0 and total_passed == len(selected) and len(results) > 0

    summary = {
        "passed": total_passed,
        "failed": total_failed,
        "checks_passed": total_checks_passed,
        "checks_failed": total_checks - total_checks_passed,
        "all_passed": all_passed,
        "selected": sorted(selected),
        "environment": env_info,
        "scenarios": results,
    }
    if args.out_json:
        parent = os.path.dirname(os.path.abspath(args.out_json))
        os.makedirs(parent, exist_ok=True)
        with open(args.out_json, "w", encoding="utf-8") as f:
            f.write(json.dumps(summary, indent=2) + "\n")

    print_table(results, total_passed, total_failed, total_checks_passed, total_checks)
    return 0 if all_passed else 1


if __name__ == "__main__":
    sys.exit(main())
