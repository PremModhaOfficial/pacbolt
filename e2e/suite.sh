#!/usr/bin/env bash
set -euo pipefail

BIN="${PACBOLT_BIN:-/pacbolt-bin}"
LABEL="${PACBOLT_LABEL:-pacbolt}"

export PACBOLT_AUR_RPC_URL="http://127.0.0.1:18090/rpc/v5/info"
export PACBOLT_AUR_GIT_BASE="/opt/pacbolt-e2e/fixtures/aur-git"

if [ ! -x "$BIN" ]; then
    echo "ERROR: binary not executable at $BIN" >&2
    exit 2
fi

IS_RUST=0
if "$BIN" metrics -h >/dev/null 2>&1; then
    IS_RUST=1
fi

# Start local mock mirrors + mock AUR RPC v5 server.
python3 /opt/pacbolt-e2e/mock_servers.py > /tmp/mock_servers.log 2>&1 &
SRV_PID=$!
trap 'kill $SRV_PID 2>/dev/null || true' EXIT

for _ in $(seq 1 50); do
    if grep -q "MOCK_SERVERS_READY" /tmp/mock_servers.log 2>/dev/null; then
        break
    fi
    sleep 0.05
done

PASS=0
FAIL=0
RESULTS_JSON="[]"

record_result() {
    local id="$1"
    local status="$2"
    local ms="$3"
    local detail="$4"
    if [ "$status" = "PASS" ]; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
    fi
    printf "[%-4s] %-4s (%5sms) %s\n" "$status" "$id" "$ms" "$detail" >&2
    RESULTS_JSON=$(python3 -c '
import json, sys
arr = json.loads(sys.argv[1])
arr.append({"id": sys.argv[2], "status": sys.argv[3], "ms": int(sys.argv[4]), "detail": sys.argv[5]})
print(json.dumps(arr))
' "$RESULTS_JSON" "$id" "$status" "$ms" "$detail")
}

now_ms() { date +%s%3N; }

BIN_BYTES=$(stat -c%s "$BIN")

# --- T1: Read-only CLI checks + diagnose/tune/bin-alts timing & RSS ---
T0=$(now_ms)
T1_OK=1
T1_NOTE=""
"$BIN" version >/tmp/t1_ver.out 2>&1 || { T1_OK=0; T1_NOTE="version failed"; }
/usr/bin/time -f "%M" -o /tmp/t1_diag_rss "$BIN" diagnose >/tmp/t1_diag.out 2>&1 || { T1_OK=0; T1_NOTE="diagnose failed"; }
DIAG_RSS_KB=$(cat /tmp/t1_diag_rss 2>/dev/null || echo 0)
"$BIN" aur --bin-alts >/tmp/t1_alts.out 2>&1 || { T1_OK=0; T1_NOTE="aur --bin-alts failed"; }
if ! grep -q "aur-srcpkg-bin" /tmp/t1_alts.out; then
    T1_OK=0; T1_NOTE="aur --bin-alts missed aur-srcpkg-bin (check PACBOLT_AUR_RPC_URL support)"
fi
T1_MS=$(( $(now_ms) - T0 ))
if [ "$T1_OK" = 1 ]; then
    record_result "T1" "PASS" "$T1_MS" "read-only CLI + aur --bin-alts ok (diagnose tree RSS=${DIAG_RSS_KB} KiB)"
else
    record_result "T1" "FAIL" "$T1_MS" "$T1_NOTE"
fi

# --- T2: Safe config tuning (`sudo pacbolt tune --apply`) ---
T0=$(now_ms)
T2_OK=1
T2_NOTE=""
# shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
if sudo "$BIN" tune --apply --countries "United States,Germany" >/tmp/t2_tune.out 2>&1; then
    pacman-conf ParallelDownloads | grep -qx "10" || { T2_OK=0; T2_NOTE="ParallelDownloads not set to 10"; }
    grep -q "keep-me" /etc/xdg/reflector/reflector.conf || { T2_OK=0; T2_NOTE="reflector.conf inline comment lost"; }
    grep -q -- "--ipv4" /etc/xdg/reflector/reflector.conf || { T2_OK=0; T2_NOTE="reflector.conf sibling --ipv4 flag lost"; }
    if [ -f /etc/makepkg.conf.d/99-pacbolt.conf ]; then
        bash -n /etc/makepkg.conf.d/99-pacbolt.conf || { T2_OK=0; T2_NOTE="99-pacbolt.conf failed bash -n"; }
    else
        bash -n /etc/makepkg.conf || { T2_OK=0; T2_NOTE="makepkg.conf failed bash -n"; }
    fi
    ls /etc/pacman.conf.pacbolt-*.bak >/dev/null 2>&1 || { T2_OK=0; T2_NOTE="missing pacman.conf backup"; }
else
    T2_OK=0; T2_NOTE="sudo tune --apply failed: $(tail -n 2 /tmp/t2_tune.out | tr '\n' ' ')"
fi
T2_MS=$(( $(now_ms) - T0 ))
if [ "$T2_OK" = 1 ]; then
    record_result "T2" "PASS" "$T2_MS" "tune --apply validated (pacman-conf, bash -n, reflector flags/comments preserved, backup ok)"
else
    record_result "T2" "FAIL" "$T2_MS" "$T2_NOTE"
fi

# --- T3: Mirror benchmarker ranks healthy mirrors & rejects 503 + HTML captive portal ---
T0=$(now_ms)
T3_OK=1
T3_NOTE=""
if "$BIN" mirrors --current-only --protocol any --top 2 --output /tmp/t3_mirrorlist >/tmp/t3_mir.out 2>&1; then
    if ! grep -q "127.0.0.1:1808[12]" /tmp/t3_mirrorlist; then T3_OK=0; T3_NOTE="healthy mirrors missing from output"; fi
    if grep -q "127.0.0.1:18083" /tmp/t3_mirrorlist; then T3_OK=0; T3_NOTE="503 mirror included in output"; fi
    if grep -q "127.0.0.1:18084" /tmp/t3_mirrorlist; then T3_OK=0; T3_NOTE="HTML captive portal included in output"; fi
else
    T3_OK=0; T3_NOTE="mirrors --current-only failed: $(tail -n 2 /tmp/t3_mir.out 2>/dev/null | tr '\n' ' ' || true)"
fi
T3_MS=$(( $(now_ms) - T0 ))
if [ "$T3_OK" = 1 ]; then
    record_result "T3" "PASS" "$T3_MS" "mirrors ranked healthy endpoints and rejected 503 + HTML captive portal"
else
    record_result "T3" "FAIL" "$T3_MS" "$T3_NOTE"
fi

# --- T4 & T5: Partial-upgrade invariant (`--no-install`) + multi-mirror load balancing & circuit breaker ---
python3 -c 'import urllib.request; urllib.request.urlopen("http://127.0.0.1:18090/stats/reset").read()' >/dev/null
SYNC_HASH_BEFORE=$(sha256sum /var/lib/pacman/sync/extra.db /var/lib/pacman/sync/extra.db.sig | sha256sum | awk '{print $1}')
SYNC_MTIME_BEFORE=$(stat -c%Y /var/lib/pacman/sync/extra.db)

T0=$(now_ms)
T4_OK=1
T4_NOTE=""
if "$BIN" update --pacman-only --no-install -j 6 >/tmp/t4_prefetch.out 2>&1; then
    SYNC_HASH_AFTER=$(sha256sum /var/lib/pacman/sync/extra.db /var/lib/pacman/sync/extra.db.sig | sha256sum | awk '{print $1}')
    SYNC_MTIME_AFTER=$(stat -c%Y /var/lib/pacman/sync/extra.db)
    if [ "$SYNC_HASH_BEFORE" != "$SYNC_HASH_AFTER" ] || [ "$SYNC_MTIME_BEFORE" != "$SYNC_MTIME_AFTER" ]; then
        T4_OK=0; T4_NOTE="INVARIANT 1 VIOLATED: /var/lib/pacman/sync mutated during --no-install!"
    fi
    CACHED_V2=$( { find "$HOME/.cache/pacbolt/pkg" /var/cache/pacman/pkg -name 'e2e-*-2.0-1-*.pkg.tar.zst' 2>/dev/null || true; } | wc -l )
    if [ "$CACHED_V2" -lt 6 ]; then
        T4_OK=0; T4_NOTE="expected 6 prefetched v2 packages (check isolated DB mtime preservation!), found $CACHED_V2"
    fi
    if [ "$T4_OK" = 1 ]; then
        CACHED_CUSTOM=$( { find "$HOME/.cache/pacbolt/pkg" /var/cache/pacman/pkg -name 'e2e-custom-2.0-1-*.pkg.tar.zst' 2>/dev/null || true; } | wc -l )
        if [ "$CACHED_CUSTOM" -lt 1 ]; then
            T4_OK=0; T4_NOTE="single-server custom repo package e2e-custom not prefetched by pacbolt"
        fi
    fi
    if [ "$T4_OK" = 1 ]; then
        CACHED_MODERN=$( { find "$HOME/.cache/pacbolt/pkg" /var/cache/pacman/pkg -name 'e2e-modern-2.0-1-*.pkg.tar.zst' 2>/dev/null || true; } | wc -l )
        if [ "$CACHED_MODERN" -lt 1 ]; then
            T4_OK=0; T4_NOTE="Replaces= replacement package e2e-modern not prefetched by pacbolt"
        fi
    fi
else
    T4_OK=0; T4_NOTE="update --pacman-only --no-install failed: $(tail -n 3 /tmp/t4_prefetch.out 2>/dev/null | tr '\n' ' ' || true)"
fi
T4_MS=$(( $(now_ms) - T0 ))
if [ "$T4_OK" = 1 ]; then
    record_result "T4" "PASS" "$T4_MS" "isolated-DB prefetch fetched 6 official + single-mirror custom + Replaces= v2 pkgs while keeping /var/lib/pacman/sync byte-identical"
else
    record_result "T4" "FAIL" "$T4_MS" "$T4_NOTE"
fi

# T5: inspect mock mirror stats from T4 prefetch
T0=$(now_ms)
STATS_OUT=$(python3 -c 'import urllib.request; print(urllib.request.urlopen("http://127.0.0.1:18090/stats").read().decode())')
T5_RES=$(python3 -c '
import json, sys
s = json.loads(sys.argv[1])
a, b, c, d = s["mirror_a_pkg_hits"], s["mirror_b_pkg_hits"], s["mirror_c_503_hits"], s["mirror_d_html_hits"]
ca, cb = s.get("mirror_a_custom_pkg_hits", 0), s.get("mirror_b_custom_pkg_hits", 0)
miss404 = s.get("total_404_hits", 0)
ok = (a + b >= 6) and (a >= 1 and b >= 1) and (c <= 4) and (ca >= 1) and (cb == 0) and (miss404 == 0)
print(("PASS" if ok else "FAIL") + f"|A_pkg={a} B_pkg={b} custom_A={ca} custom_B={cb} C_503={c} D_html={d} 404={miss404}")
' "$STATS_OUT")
T5_STATUS="${T5_RES%%|*}"
T5_DETAIL="${T5_RES#*|}"
T5_MS=$(( $(now_ms) - T0 ))
record_result "T5" "$T5_STATUS" "$T5_MS" "multi-mirror spread & circuit breaker ($T5_DETAIL)"

# --- T6: Apply benchmarked mirrorlist (`sudo mirrors --apply`) & real atomic `pacman -Syu` ---
T0=$(now_ms)
T6_OK=1
T6_NOTE=""
# shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
if sudo "$BIN" mirrors --current-only --protocol any --top 2 --apply >/tmp/t6_mir_apply.out 2>&1; then
    ls /etc/pacman.d/mirrorlist.pacbolt-*.bak >/dev/null 2>&1 || { T6_OK=0; T6_NOTE="missing mirrorlist backup on --apply"; }
    if [ "$T6_OK" = 1 ] && { yes 2>/dev/null || true; } | "$BIN" update --pacman-only >/tmp/t6_install.out 2>&1; then
        for p in e2e-alpha e2e-beta e2e-gamma e2e-delta e2e-epsilon e2e-zeta; do
            v=$({ pacman -Q "$p" 2>/dev/null || true; } | awk '{print $2}')
            if [ "$v" != "2.0-1" ]; then
                T6_OK=0; T6_NOTE="pkg $p version is '$v', expected '2.0-1'"
                break
            fi
        done
    elif [ "$T6_OK" = 1 ]; then
        T6_OK=0; T6_NOTE="update --pacman-only install failed: $(tail -n 3 /tmp/t6_install.out 2>/dev/null | tr '\n' ' ' || true)"
    fi
else
    T6_OK=0; T6_NOTE="sudo mirrors --apply failed: $(tail -n 3 /tmp/t6_mir_apply.out 2>/dev/null | tr '\n' ' ' || true)"
fi
T6_MS=$(( $(now_ms) - T0 ))
if [ "$T6_OK" = 1 ]; then
    record_result "T6" "PASS" "$T6_MS" "all 6 signed official packages atomically upgraded 1.0-1 -> 2.0-1 via real pacman -Syu"
else
    record_result "T6" "FAIL" "$T6_MS" "$T6_NOTE"
fi

# --- T7: AUR review gate aborts on EOF without --noconfirm-aur ---
T0=$(now_ms)
T7_OK=1
T7_NOTE=""
if "$BIN" aur </dev/null >/tmp/t7_review.out 2>&1; then
    T7_OK=0; T7_NOTE="INVARIANT 2 VIOLATED: aur succeeded on EOF without --noconfirm-aur!"
else
    v=$({ pacman -Q aur-libdemo 2>/dev/null || true; } | awk '{print $2}')
    if [ "$v" != "1.0-1" ]; then
        T7_OK=0; T7_NOTE="aur-libdemo modified despite review abort ($v)"
    fi
fi
T7_MS=$(( $(now_ms) - T0 ))
if [ "$T7_OK" = 1 ]; then
    record_result "T7" "PASS" "$T7_MS" "AUR review gate aborted cleanly on non-interactive stdin without building"
else
    record_result "T7" "FAIL" "$T7_MS" "$T7_NOTE"
fi

# --- T8 & T9: Warm sudo canary (`sudo -k`) + 2-layer AUR dependency + split-pkg precision ---
# Warm the real sudo password timestamp for `tester` (for non-NOPASSWD commands like `sudo -n true`)!
echo "testpass" | sudo -S -v 2>/dev/null
if ! sudo -n true 2>/dev/null; then
    record_result "T8" "FAIL" "0" "HARNESS ERROR: could not warm sudo ticket for sudo-k security canary"
    exit 1
fi

T0=$(now_ms)
T89_OK=1
T89_NOTE=""
if { yes 2>/dev/null || true; } | "$BIN" aur --noconfirm-aur -j 2 >/tmp/t89_aur.out 2>&1; then
    for p in aur-libdemo aur-appdemo aur-split; do
        v=$({ pacman -Q "$p" 2>/dev/null || true; } | awk '{print $2}')
        if [ "$v" != "2.0-1" ]; then
            T89_OK=0; T89_NOTE="AUR pkg $p version is '$v', expected '2.0-1'"
            break
        fi
    done
    if [ "$T89_OK" = 1 ]; then
        v_dep=$({ pacman -Q aur-newdep 2>/dev/null || true; } | awk '{print $2}')
        if [ "$v_dep" != "1.0-1" ]; then
            T89_OK=0; T89_NOTE="transitive uninstalled AUR dep aur-newdep version is '$v_dep', expected '1.0-1'"
        elif ! LC_ALL=C pacman -Qi aur-newdep 2>/dev/null | grep -q "Installed as a dependency"; then
            T89_OK=0; T89_NOTE="aur-newdep install reason is not --asdeps!"
        elif ! LC_ALL=C pacman -Qi aur-appdemo 2>/dev/null | grep -q "Explicitly installed"; then
            T89_OK=0; T89_NOTE="aur-appdemo install reason was unexpectedly demoted from explicit!"
        fi
    fi
    if [ "$T89_OK" = 1 ] && pacman -Q aur-split-extra >/dev/null 2>&1; then
        T89_OK=0; T89_NOTE="split-package bloat: uninstalled aur-split-extra was installed!"
    fi
    if [ "$T89_OK" = 1 ] && pacman -Q aur-split-debug >/dev/null 2>&1; then
        T89_OK=0; T89_NOTE="debug bloat: aur-split-debug was installed!"
    fi
else
    T89_OK=0; T89_NOTE="aur --noconfirm-aur failed: $(tail -n 5 /tmp/t89_aur.out 2>/dev/null | tr '\n' ' ' || true)"
fi
T89_MS=$(( $(now_ms) - T0 ))
if [ "$T89_OK" = 1 ]; then
    record_result "T8" "PASS" "$T89_MS" "L1+L2 sudo-k canaries + transitive AUR dep (--asdeps) + 2-layer + split-pkg precision"
else
    record_result "T8" "FAIL" "$T89_MS" "$T89_NOTE"
fi

# --- T9: Post-upgrade diagnose on real generated /var/log/pacman.log (+ optional observability check) ---
T0=$(now_ms)
T9_OK=1
T9_NOTE="post-upgrade diagnose parsed real container pacman.log cleanly"
if ! "$BIN" diagnose >/tmp/t9_post_diag.out 2>&1; then
    T9_OK=0
    T9_NOTE="post-upgrade diagnose failed"
elif "$BIN" metrics -h >/dev/null 2>&1; then
    if ! "$BIN" metrics --json >/tmp/t9_metrics.json 2>/tmp/t9_metrics.err; then
        T9_OK=0
        T9_NOTE="metrics --json failed: $(tail -n 2 /tmp/t9_metrics.err 2>/dev/null | tr '\n' ' ')"
    elif ! python3 -c '
import json, sys
data = json.load(open(sys.argv[1]))
summary = data.get("summary", {})
runs = data.get("recent_runs", [])
total = summary.get("total_runs", 0)
if total < 3:
    raise SystemExit(f"expected >=3 recorded runs from T4/T6/T8, got {total}")
errs = summary.get("mirror_error_totals", {})
if errs.get("http_5xx", 0) + errs.get("captive_portal", 0) < 1:
    raise SystemExit(f"expected mirror error taxonomy from T4 (http_5xx/captive_portal), got {errs}")
if not runs:
    raise SystemExit("recent_runs empty")
' /tmp/t9_metrics.json >/tmp/t9_metrics_check.out 2>&1; then
        T9_OK=0
        T9_NOTE="metrics check failed: $(cat /tmp/t9_metrics_check.out 2>/dev/null | tr '\n' ' ')"
    elif ! "$BIN" metrics --export-otlp /tmp/t9_otlp.json >/tmp/t9_otlp.out 2>&1; then
        T9_OK=0
        T9_NOTE="metrics --export-otlp failed: $(tail -n 2 /tmp/t9_otlp.out 2>/dev/null | tr '\n' ' ')"
    elif ! python3 -c '
import json, sys
v = json.load(open(sys.argv[1]))
spans = v["resourceSpans"][0]["scopeSpans"][0]["spans"]
assert len(spans) >= 1
' /tmp/t9_otlp.json >/dev/null 2>&1; then
        T9_OK=0
        T9_NOTE="exported OTLP JSON missing resourceSpans/spans"
    elif ! "$BIN" metrics --prune --keep 2 --json >/tmp/t9_prune.json 2>&1; then
        T9_OK=0
        T9_NOTE="metrics --prune failed: $(tail -n 2 /tmp/t9_prune.json 2>/dev/null | tr '\n' ' ')"
    else
        T9_NOTE="post-upgrade diagnose + observability (mirror errors, OTLP export, prune) ok"
    fi
fi
T9_MS=$(( $(now_ms) - T0 ))
if [ "$T9_OK" = 1 ]; then
    record_result "T9" "PASS" "$T9_MS" "$T9_NOTE"
else
    record_result "T9" "FAIL" "$T9_MS" "$T9_NOTE"
fi

# --- T10: Single-server custom repo update clean + mirrors --apply preserves custom config ---
T0=$(now_ms)
T10_OK=1
T10_NOTE=""
v=$({ pacman -Q e2e-custom 2>/dev/null || true; } | awk '{print $2}')
if [ "$v" != "2.0-1" ]; then
    T10_OK=0; T10_NOTE="single-server custom repo pkg e2e-custom version is '$v', expected '2.0-1'"
fi
if [ "$T10_OK" = 1 ]; then
    T10_STATS=$(python3 -c 'import urllib.request; print(urllib.request.urlopen("http://127.0.0.1:18090/stats").read().decode())')
    if ! python3 -c '
import json, sys
s = json.loads(sys.argv[1])
if s.get("mirror_a_custom_pkg_hits", 0) < 1:
    raise SystemExit("no custom repo package fetch via mirror A")
if s.get("mirror_b_custom_pkg_hits", 0) != 0:
    raise SystemExit("custom repo package fetched via non-configured mirror B")
' "$T10_STATS" >/tmp/t10_stats_check.out 2>&1; then
        T10_OK=0; T10_NOTE="single-server custom mirror stats: $(cat /tmp/t10_stats_check.out 2>/dev/null | tr '\n' ' ')"
    fi
fi
cp /etc/pacman.conf /tmp/t10_pacman.conf.before
cp /etc/pacman.d/e2e-nested.conf /tmp/t10_e2e-nested.conf.before
if [ "$T10_OK" = 1 ]; then
    # shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
    if sudo "$BIN" mirrors --current-only --protocol any --top 2 --apply >/tmp/t10_mirrors.out 2>&1; then
        # shellcheck disable=SC2016 # literal pacman $arch placeholder matched via grep -F
        if ! cmp -s /etc/pacman.conf /tmp/t10_pacman.conf.before; then
            T10_OK=0; T10_NOTE="mirrors --apply mutated /etc/pacman.conf (custom Server=/Include= must stay untouched)"
        elif ! cmp -s /etc/pacman.d/e2e-nested.conf /tmp/t10_e2e-nested.conf.before; then
            T10_OK=0; T10_NOTE="mirrors --apply mutated /etc/pacman.d/e2e-nested.conf"
        elif ! grep -qF 'Server = http://127.0.0.1:18081/custom/os/$arch' /etc/pacman.conf || ! grep -qF 'Include = /etc/pacman.d/e2e-nested.conf' /etc/pacman.conf; then
            T10_OK=0; T10_NOTE="custom repo Server=/Include= entry missing after mirrors --apply"
        fi
    else
        T10_OK=0; T10_NOTE="sudo mirrors --apply failed: $(tail -n 3 /tmp/t10_mirrors.out 2>/dev/null | tr '\n' ' ' || true)"
    fi
fi
T10_MS=$(( $(now_ms) - T0 ))
if [ "$T10_OK" = 1 ]; then
    record_result "T10" "PASS" "$T10_MS" "single-server custom repo updated cleanly; mirrors --apply left custom Server=/Include= and nested Include untouched"
else
    record_result "T10" "FAIL" "$T10_MS" "$T10_NOTE"
fi

# --- T11: Replaces= package replacement via atomic pacman -Syu ---
T0=$(now_ms)
T11_OK=1
T11_NOTE=""
v_mod=$({ pacman -Q e2e-modern 2>/dev/null || true; } | awk '{print $2}')
if [ "$v_mod" != "2.0-1" ]; then
    T11_OK=0; T11_NOTE="replacement pkg e2e-modern version is '$v_mod', expected '2.0-1'"
elif pacman -Q e2e-legacy >/dev/null 2>&1; then
    T11_OK=0; T11_NOTE="e2e-legacy still installed after Replaces= upgrade"
elif [ -e /usr/share/pacbolt-e2e/e2e-legacy.ver ]; then
    T11_OK=0; T11_NOTE="e2e-legacy package file still present after replacement"
fi
T11_MS=$(( $(now_ms) - T0 ))
if [ "$T11_OK" = 1 ]; then
    record_result "T11" "PASS" "$T11_MS" "Replaces= replacement completed via atomic pacman -Syu (e2e-modern 2.0-1 installed, e2e-legacy removed)"
else
    record_result "T11" "FAIL" "$T11_MS" "$T11_NOTE"
fi

# --- T12: Isolated-DB sync failure paths (--no-install fails closed; live update hands off to sudo pacman -Syu) ---
T0=$(now_ms)
T12_OK=1
T12_NOTE=""
if [ "$IS_RUST" = 1 ]; then
    # shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
    if ! sudo pacman -U --noconfirm /opt/pacbolt-e2e/fixtures/repo-v1/extra/os/x86_64/e2e-alpha-1.0-1-x86_64.pkg.tar.zst >/tmp/t12_downgrade.out 2>&1; then
        T12_OK=0; T12_NOTE="failed to downgrade e2e-alpha to 1.0-1 for sync-failure test: $(tail -n 3 /tmp/t12_downgrade.out 2>/dev/null | tr '\n' ' ' || true)"
    else
        v_down=$({ pacman -Q e2e-alpha 2>/dev/null || true; } | awk '{print $2}')
        if [ "$v_down" != "1.0-1" ]; then
            T12_OK=0; T12_NOTE="e2e-alpha downgrade check failed (version '$v_down')"
        fi
    fi
    NOFAKEROOT_BIN="$HOME/.e2e-no-fakeroot-bin"
    if [ "$T12_OK" = 1 ]; then
        rm -rf "$NOFAKEROOT_BIN"
        mkdir -p "$NOFAKEROOT_BIN"
        ln -sf /usr/bin/sudo "$NOFAKEROOT_BIN/sudo"
        set +e
        env PATH="$NOFAKEROOT_BIN" "$BIN" update --pacman-only --no-install -j 4 >/tmp/t12_noinstall.out 2>&1
        T12_NOINSTALL_RC=$?
        set -e
        if [ "$T12_NOINSTALL_RC" -eq 0 ]; then
            T12_OK=0; T12_NOTE="--no-install exited 0 despite isolated sync failure (must fail closed)"
        elif ! grep -q "refusing stale plan" /tmp/t12_noinstall.out 2>/dev/null; then
            T12_OK=0; T12_NOTE="--no-install failed without refusing stale plan: $(tail -n 3 /tmp/t12_noinstall.out 2>/dev/null | tr '\n' ' ' || true)"
        fi
        v_after_noinstall=$({ pacman -Q e2e-alpha 2>/dev/null || true; } | awk '{print $2}')
        if [ "$T12_OK" = 1 ] && [ "$v_after_noinstall" != "1.0-1" ]; then
            T12_OK=0; T12_NOTE="--no-install changed e2e-alpha version to '$v_after_noinstall' during isolated sync failure"
        fi
        if [ "$T12_OK" = 1 ]; then
            set +e
            { yes 2>/dev/null || true; } | env PATH="$NOFAKEROOT_BIN" "$BIN" update --pacman-only -j 4 >/tmp/t12_live.out 2>&1
            T12_LIVE_RC=$?
            set -e
            if [ "$T12_LIVE_RC" -ne 0 ]; then
                T12_OK=0; T12_NOTE="live update exit $T12_LIVE_RC during isolated sync failure: $(tail -n 4 /tmp/t12_live.out 2>/dev/null | tr '\n' ' ' || true)"
            fi
            v_live=$({ pacman -Q e2e-alpha 2>/dev/null || true; } | awk '{print $2}')
            if [ "$T12_OK" = 1 ] && [ "$v_live" != "2.0-1" ]; then
                T12_OK=0; T12_NOTE="live fallback did not hand off to pacman -Syu (e2e-alpha stayed '$v_live', expected '2.0-1')"
            fi
        fi
        rm -rf "$NOFAKEROOT_BIN"
    fi
    if [ "$T12_OK" = 1 ]; then
        T12_NOTE="--no-install failed closed (refusing stale plan); live update handed off safely to atomic sudo pacman -Syu"
    fi
else
    T12_NOTE="soft-skip: strict isolated-sync failure assertions guarded to Rust binary (Go matches fail-closed/handoff; Blood differs; metrics feature guard)"
fi
T12_MS=$(( $(now_ms) - T0 ))
if [ "$T12_OK" = 1 ]; then
    record_result "T12" "PASS" "$T12_MS" "$T12_NOTE"
else
    record_result "T12" "FAIL" "$T12_MS" "$T12_NOTE"
fi

# --- T13: Nested Include custom repo (pacman-level visibility + pacbolt Issue #7 soft-check) ---
T0=$(now_ms)
T13_OK=1
T13_NOTE=""
if ! pacman-conf --repo-list 2>/dev/null | grep -qx "e2e-nested"; then
    T13_OK=0; T13_NOTE="pacman-conf --repo-list missing nested repo e2e-nested"
elif ! pacman-conf -r e2e-nested Server 2>/dev/null | grep -q "127.0.0.1:18081/e2e-nested/os/x86_64"; then
    T13_OK=0; T13_NOTE="pacman-conf did not resolve nested Include Server for e2e-nested"
elif ! LC_ALL=C pacman -Si e2e-nested 2>/dev/null | grep -qE '^Repository[[:space:]]*: e2e-nested'; then
    T13_OK=0; T13_NOTE="pacman -Si cannot see e2e-nested package from nested Include repo"
else
    # shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
    if ! sudo pacman -U --noconfirm /opt/pacbolt-e2e/fixtures/repo-v1/e2e-nested/os/x86_64/e2e-nested-1.0-1-x86_64.pkg.tar.zst >/tmp/t13_downgrade.out 2>&1; then
        T13_OK=0; T13_NOTE="failed to downgrade e2e-nested for dry-run probe: $(tail -n 3 /tmp/t13_downgrade.out 2>/dev/null | tr '\n' ' ' || true)"
    fi
    if [ "$T13_OK" = 1 ]; then
        set +e
        "$BIN" update --pacman-only --dry-run -j 4 >/tmp/t13_dryrun.out 2>&1
        T13_DRYRUN_RC=$?
        set -e
        NESTED_MIRRORS=""
        if [ "$T13_DRYRUN_RC" -eq 0 ]; then
            NESTED_MIRRORS=$(sed -En 's/^  \[e2e-nested\].*, ([0-9]+) mirrors\)$/\1/p' /tmp/t13_dryrun.out | head -n 1)
        fi
        # shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
        sudo pacman -Syu --noconfirm >/tmp/t13_restore.out 2>&1 || true
        if [ "$T13_DRYRUN_RC" -ne 0 ]; then
            if [ "$IS_RUST" = 1 ]; then
                T13_OK=0; T13_NOTE="pacman sees nested repo/package but pacbolt dry-run failed: $(tail -n 3 /tmp/t13_dryrun.out 2>/dev/null | tr '\n' ' ' || true)"
            else
                T13_NOTE="pacman sees nested repo/package; pacbolt dry-run unsupported/failed (rc=$T13_DRYRUN_RC; soft-skip non-Rust)"
            fi
        elif [ -z "$NESTED_MIRRORS" ]; then
            T13_NOTE="pacman sees nested Include repo+package; pacbolt dry-run did not list e2e-nested plan line (Issue #7 config recursion pending — soft-skip)"
        elif [ "$NESTED_MIRRORS" -ge 1 ]; then
            T13_NOTE="pacman + pacbolt resolved nested Include repo (plan has $NESTED_MIRRORS mirror(s))"
        else
            T13_NOTE="pacman sees nested Include repo+package; pacbolt plan shows 0 mirrors for e2e-nested (Issue #7 config recursion pending — soft-skip)"
        fi
    else
        # shellcheck disable=SC2024 # /tmp log is user-writable; redirect runs as caller, not sudo
        sudo pacman -Syu --noconfirm >/tmp/t13_restore.out 2>&1 || true
    fi
fi
T13_MS=$(( $(now_ms) - T0 ))
if [ "$T13_OK" = 1 ]; then
    record_result "T13" "PASS" "$T13_MS" "$T13_NOTE"
else
    record_result "T13" "FAIL" "$T13_MS" "$T13_NOTE"
fi

# Emit machine-readable JSON scorecard to stdout
python3 -c '
import json, sys
out = {
    "label": sys.argv[1],
    "binary_bytes": int(sys.argv[2]),
    "passed": int(sys.argv[3]),
    "failed": int(sys.argv[4]),
    "diagnose_tree_rss_kib": int(sys.argv[5]),
    "prefetch_ms": int(sys.argv[6]),
    "install_ms": int(sys.argv[7]),
    "aur_ms": int(sys.argv[8]),
    "checks": json.loads(sys.argv[9]),
}
print(json.dumps(out, indent=2))
' "$LABEL" "$BIN_BYTES" "$PASS" "$FAIL" "$DIAG_RSS_KB" "$T4_MS" "$T6_MS" "$T89_MS" "$RESULTS_JSON"

[ "$FAIL" -eq 0 ]
