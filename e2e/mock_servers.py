#!/usr/bin/env python3
"""Zero-dependency local mock servers for pacbolt Kiri/Docker E2E testing:
  :18081 - Fast Mirror A (HTTP Range/206 + Content-Range + If-Modified-Since/304)
  :18082 - Fast Mirror B (HTTP Range/206 + Content-Range + If-Modified-Since/304)
  :18083 - Broken Mirror C (always 503 Service Unavailable -> tests circuit breaker!)
  :18084 - Captive Portal Mirror D (200 OK text/html -> tests captive portal rejection!)
  :18090 - Mock AUR RPC v5 + /stats JSON endpoint
"""

import email.utils
import http.server
import json
import os
import socketserver
import sys
import threading
import time
import urllib.parse

REPO_ROOT = "/opt/pacbolt-e2e/fixtures/repo-v2"
STATS_LOCK = threading.Lock()
STATS = {
    "mirror_a_hits": 0,
    "mirror_b_hits": 0,
    "mirror_a_pkg_hits": 0,
    "mirror_b_pkg_hits": 0,
    "mirror_a_custom_pkg_hits": 0,
    "mirror_b_custom_pkg_hits": 0,
    "mirror_a_nested_pkg_hits": 0,
    "mirror_b_nested_pkg_hits": 0,
    "mirror_c_503_hits": 0,
    "mirror_d_html_hits": 0,
    "total_404_hits": 0,
    "aur_rpc_hits": 0,
}

AUR_CATALOG = {
    "aur-libdemo": {
        "Name": "aur-libdemo",
        "PackageBase": "aur-libdemo",
        "Version": "2.0-1",
        "Description": "Mock AUR layer-1 library",
        "NumVotes": 100,
        "Depends": [],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": [],
    },
    "aur-newdep": {
        "Name": "aur-newdep",
        "PackageBase": "aur-newdep",
        "Version": "1.0-1",
        "Description": "Mock uninstalled transitive AUR dependency",
        "NumVotes": 90,
        "Depends": [],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": [],
    },
    "aur-appdemo": {
        "Name": "aur-appdemo",
        "PackageBase": "aur-appdemo",
        "Version": "2.0-1",
        "Description": "Mock AUR layer-2 app",
        "NumVotes": 80,
        "Depends": ["aur-libdemo>=2.0", "aur-newdep"],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": [],
    },
    "aur-split": {
        "Name": "aur-split",
        "PackageBase": "aur-split",
        "Version": "2.0-1",
        "Description": "Mock AUR split package",
        "NumVotes": 60,
        "Depends": [],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": [],
    },
    "aur-srcpkg": {
        "Name": "aur-srcpkg",
        "PackageBase": "aur-srcpkg",
        "Version": "1.0-1",
        "Description": "Mock AUR source package with -bin alternative",
        "NumVotes": 50,
        "Depends": [],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": [],
    },
    "aur-srcpkg-bin": {
        "Name": "aur-srcpkg-bin",
        "PackageBase": "aur-srcpkg-bin",
        "Version": "1.0-1",
        "Description": "Prebuilt binary replacement for aur-srcpkg",
        "NumVotes": 250,
        "Depends": [],
        "MakeDepends": [],
        "CheckDepends": [],
        "Provides": ["aur-srcpkg"],
    },
}


class ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def make_mirror_handler(mode: str, stat_key: str, pkg_key: str = "", pace_ms: int = 0):
    class MirrorHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            with STATS_LOCK:
                STATS[stat_key] += 1
                if pkg_key and self.path.endswith(".pkg.tar.zst"):
                    STATS[pkg_key] += 1
                    if stat_key in ("mirror_a_hits", "mirror_b_hits"):
                        mirror = "a" if stat_key == "mirror_a_hits" else "b"
                        if "/custom/" in self.path:
                            STATS[f"mirror_{mirror}_custom_pkg_hits"] += 1
                        if "/e2e-nested/" in self.path:
                            STATS[f"mirror_{mirror}_nested_pkg_hits"] += 1

            if mode == "503":
                body = b"mirror temporarily unavailable"
                self.send_response(503)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            if mode == "portal":
                body = b"<html><body>Captive Portal WiFi Login</body></html>"
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            rel = urllib.parse.unquote(self.path.split("?", 1)[0]).lstrip("/")
            full = os.path.normpath(os.path.join(REPO_ROOT, rel))
            if not full.startswith(REPO_ROOT) or not os.path.isfile(full):
                with STATS_LOCK:
                    STATS["total_404_hits"] += 1
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return

            st = os.stat(full)
            size = st.st_size
            mtime = int(st.st_mtime)
            last_mod = email.utils.formatdate(mtime, usegmt=True)

            # Honor If-Modified-Since accurately (tests isolated DB mtime preservation!)
            ims = self.headers.get("If-Modified-Since")
            if ims:
                try:
                    ims_dt = email.utils.parsedate_to_datetime(ims)
                    if int(ims_dt.timestamp()) >= mtime:
                        self.send_response(304)
                        self.send_header("Last-Modified", last_mod)
                        self.send_header("Content-Length", "0")
                        self.end_headers()
                        return
                except Exception:
                    pass

            start, end = 0, size - 1
            status = 200
            rng = self.headers.get("Range")
            if rng and rng.startswith("bytes="):
                spec = rng[6:].split(",")[0].strip()
                s_str, _, e_str = spec.partition("-")
                try:
                    start = int(s_str) if s_str else 0
                    end = int(e_str) if e_str else size - 1
                    if start >= size or end < start:
                        self.send_response(416)
                        self.send_header("Content-Range", f"bytes */{size}")
                        self.send_header("Content-Length", "0")
                        self.end_headers()
                        return
                    if end >= size:
                        end = size - 1
                    status = 206
                except ValueError:
                    start, end, status = 0, size - 1, 200

            length = end - start + 1
            self.send_response(status)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Last-Modified", last_mod)
            if status == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.send_header("Content-Length", str(length))
            self.end_headers()

            if pace_ms > 0 and length > 65536:
                time.sleep(pace_ms / 1000.0)

            with open(full, "rb") as f:
                f.seek(start)
                rem = length
                while rem > 0:
                    chunk = f.read(min(65536, rem))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    rem -= len(chunk)

    return MirrorHandler


class AURHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/stats":
            with STATS_LOCK:
                body = json.dumps(STATS).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if parsed.path == "/stats/reset":
            with STATS_LOCK:
                for k in STATS:
                    STATS[k] = 0
                body = json.dumps(STATS).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if parsed.path.startswith("/rpc/v5/search/"):
            with STATS_LOCK:
                STATS["aur_rpc_hits"] += 1
            term = urllib.parse.unquote(parsed.path[len("/rpc/v5/search/"):])
            qs = urllib.parse.parse_qs(parsed.query)
            by = (qs.get("by", ["name-desc"]) or ["name-desc"])[0]
            results = []
            for pkg in AUR_CATALOG.values():
                if by == "provides":
                    provs = [p.split("=", 1)[0] for p in pkg.get("Provides", [])]
                    if pkg["Name"] == term or term in provs:
                        results.append(pkg)
                elif term in pkg["Name"]:
                    results.append(pkg)
            body = json.dumps({
                "version": 5,
                "type": "search",
                "resultcount": len(results),
                "results": results,
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if parsed.path == "/rpc/v5/info":
            with STATS_LOCK:
                STATS["aur_rpc_hits"] += 1
            qs = urllib.parse.parse_qs(parsed.query)
            args = qs.get("arg[]", [])
            results = [AUR_CATALOG[n] for n in args if n in AUR_CATALOG]
            body = json.dumps({
                "version": 5,
                "type": "multiinfo",
                "resultcount": len(results),
                "results": results,
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()


def main():
    servers = [
        ThreadingHTTPServer(("127.0.0.1", 18081), make_mirror_handler("ok", "mirror_a_hits", "mirror_a_pkg_hits", pace_ms=25)),
        ThreadingHTTPServer(("127.0.0.1", 18082), make_mirror_handler("ok", "mirror_b_hits", "mirror_b_pkg_hits", pace_ms=25)),
        ThreadingHTTPServer(("127.0.0.1", 18083), make_mirror_handler("503", "mirror_c_503_hits")),
        ThreadingHTTPServer(("127.0.0.1", 18084), make_mirror_handler("portal", "mirror_d_html_hits")),
        ThreadingHTTPServer(("127.0.0.1", 18090), AURHandler),
    ]
    for s in servers:
        t = threading.Thread(target=s.serve_forever, daemon=True)
        t.start()
    print("MOCK_SERVERS_READY", flush=True)
    while True:
        time.sleep(60)


if __name__ == "__main__":
    main()
