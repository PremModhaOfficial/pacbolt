#!/usr/bin/env bash
set -euo pipefail

# Neutral Kiri/Docker Arch Linux E2E Test & Head-to-Head Benchmark Runner
# Usage:
#   ./e2e/run.sh [--rebuild] [--out-json path] [--out-md path] /path/to/pacbolt [label]
#   ./e2e/run.sh [--rebuild] [--rounds N] [--out-json path] [--out-md path] \
#       --compare label1=/path/1 label2=/path/2 ...
# Environment:
#   E2E_CPUS  Docker --cpus limit per container (default: 4)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IMAGE="pacbolt-e2e:arch"
REBUILD=0
ROUNDS=1
OUT_JSON=""
OUT_MD=""
COMPARE=0
CPUS="${E2E_CPUS:-4}"

# Prefer Kiri context when available, otherwise default docker.
if docker --context kiri info >/dev/null 2>&1; then
    DOCKER=(docker --context kiri)
else
    DOCKER=(docker)
fi

POSITIONAL=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --rebuild)
            REBUILD=1
            shift
            ;;
        --rounds)
            [ "$#" -ge 2 ] || { echo "ERROR: --rounds requires a positive integer" >&2; exit 2; }
            ROUNDS="$2"
            shift 2
            ;;
        --rounds=*)
            ROUNDS="${1#*=}"
            shift
            ;;
        --out-json)
            [ "$#" -ge 2 ] || { echo "ERROR: --out-json requires a path" >&2; exit 2; }
            OUT_JSON="$2"
            shift 2
            ;;
        --out-json=*)
            OUT_JSON="${1#*=}"
            shift
            ;;
        --out-md)
            [ "$#" -ge 2 ] || { echo "ERROR: --out-md requires a path" >&2; exit 2; }
            OUT_MD="$2"
            shift 2
            ;;
        --out-md=*)
            OUT_MD="${1#*=}"
            shift
            ;;
        --compare)
            COMPARE=1
            shift
            ;;
        --)
            shift
            POSITIONAL+=("$@")
            break
            ;;
        -h|--help)
            echo "Usage: $0 [--rebuild] [--out-json path] [--out-md path] /path/to/pacbolt [label]"
            echo "       $0 [--rebuild] [--rounds N] [--out-json path] [--out-md path] --compare label1=/path/1 label2=/path/2 ..."
            exit 0
            ;;
        *)
            POSITIONAL+=("$1")
            shift
            ;;
    esac
done

if ! [[ "$ROUNDS" =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: --rounds must be a positive integer, got '$ROUNDS'" >&2
    exit 2
fi

if [ "${#POSITIONAL[@]}" -lt 1 ]; then
    echo "Usage: $0 [--rebuild] [--out-json path] [--out-md path] /path/to/pacbolt [label]" >&2
    echo "       $0 [--rebuild] [--rounds N] [--out-json path] [--out-md path] --compare label1=/path/1 label2=/path/2 ..." >&2
    exit 1
fi

ensure_image() {
    if [ "$REBUILD" = 1 ] || ! "${DOCKER[@]}" image inspect "$IMAGE" >/dev/null 2>&1; then
        echo "==> Building E2E Arch fixture image ($IMAGE) via ${DOCKER[*]}..." >&2
        "${DOCKER[@]}" build -t "$IMAGE" "$SCRIPT_DIR" >&2
    fi
}

run_one() {
    local bin_path="$1"
    local label="$2"
    echo "==> Running Kiri E2E suite for [$label] ($bin_path, cpus=$CPUS)..." >&2
    "${DOCKER[@]}" run --rm \
        --cpus="$CPUS" \
        -v "$bin_path:/pacbolt-bin:ro" \
        -v "$SCRIPT_DIR/suite.sh:/opt/pacbolt-e2e/suite.sh:ro" \
        -v "$SCRIPT_DIR/mock_servers.py:/opt/pacbolt-e2e/mock_servers.py:ro" \
        -e "PACBOLT_LABEL=$label" \
        "$IMAGE"
}

TMPDIR_RUN="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_RUN"' EXIT
mkdir -p "$TMPDIR_RUN/bins" "$TMPDIR_RUN/results"

snapshot_bin() {
    local src="$1"
    local idx="$2"
    local abs_src dst
    abs_src="$(realpath "$src")"
    if [ ! -x "$abs_src" ]; then
        echo "ERROR: $abs_src is not an executable file" >&2
        return 2
    fi
    dst="$TMPDIR_RUN/bins/bin_${idx}"
    cp -p "$abs_src" "$dst"
    chmod 0755 "$dst"
    printf '%s\n' "$dst"
}

ensure_image

if [ "$COMPARE" = 1 ]; then
    LABELS=()
    SNAPS=()
    SHAS=()
    SIZES=()
    IDX=0
    for arg in "${POSITIONAL[@]}"; do
        label="${arg%%=*}"
        bin="${arg#*=}"
        if [ "$label" = "$arg" ] || [ -z "$label" ] || [ -z "$bin" ]; then
            echo "ERROR: invalid --compare argument '$arg' (expected label=/path/to/bin)" >&2
            exit 2
        fi
        snap="$(snapshot_bin "$bin" "$IDX")"
        sha="$(sha256sum "$snap" | awk '{print $1}')"
        sz="$(stat -c%s "$snap")"
        LABELS+=("$label")
        SNAPS+=("$snap")
        SHAS+=("$sha")
        SIZES+=("$sz")
        IDX=$((IDX + 1))
    done

    N="${#LABELS[@]}"
    MANIFEST="$TMPDIR_RUN/manifest.json"
    python3 - "$MANIFEST" "$ROUNDS" "${LABELS[@]}" -- "${SHAS[@]}" -- "${SIZES[@]}" <<'PY'
import json, sys
out, rounds = sys.argv[1], int(sys.argv[2])
rest = sys.argv[3:]
p1 = rest.index("--")
labels = rest[:p1]
rest2 = rest[p1 + 1:]
p2 = rest2.index("--")
shas = rest2[:p2]
sizes = [int(x) for x in rest2[p2 + 1:]]
with open(out, "w", encoding="utf-8") as f:
    json.dump({"rounds": rounds, "entries": [
        {"index": i, "label": labels[i], "binary_sha256": shas[i], "binary_bytes": sizes[i]}
        for i in range(len(labels))
    ]}, f, indent=2)
PY

    ROTATIONS_LOG="$TMPDIR_RUN/rotations.txt"
    : > "$ROTATIONS_LOG"
    for r in $(seq 0 $((ROUNDS - 1))); do
        order_str=""
        for pos in $(seq 0 $((N - 1))); do
            idx=$(( (r + pos) % N ))
            [ -n "$order_str" ] && order_str="${order_str},"
            order_str="${order_str}${idx}"
            out="$TMPDIR_RUN/results/r${r}_i${idx}.json"
            set +e
            run_one "${SNAPS[$idx]}" "${LABELS[$idx]}" > "$out"
            rc=$?
            set -e
            python3 - "$out" "${LABELS[$idx]}" "${SHAS[$idx]}" "${SIZES[$idx]}" "$r" "$rc" <<'PY'
import json, sys
path, label, sha, sz, rnd, rc = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6])
try:
    with open(path, encoding="utf-8") as f:
        data = json.load(f)
except Exception as e:
    data = {
        "label": label,
        "binary_bytes": sz,
        "passed": 0,
        "failed": 1,
        "diagnose_tree_rss_kib": 0,
        "prefetch_ms": 0,
        "install_ms": 0,
        "aur_ms": 0,
        "checks": [],
        "error": f"invalid runner output (rc={rc}): {e}",
    }
data["label"] = label
data["binary_sha256"] = sha
data["binary_bytes"] = sz
data["round"] = rnd + 1
data["exit_code"] = rc
if rc != 0 and int(data.get("failed", 0)) == 0:
    data["failed"] = 1
with open(path, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
PY
        done
        echo "$order_str" >> "$ROTATIONS_LOG"
    done

    python3 - "$MANIFEST" "$TMPDIR_RUN/results" "$ROTATIONS_LOG" "$OUT_JSON" "$OUT_MD" <<'PY'
import json, statistics, sys
from pathlib import Path

manifest_path, results_dir, rot_path, out_json, out_md = sys.argv[1:6]
manifest = json.loads(Path(manifest_path).read_text(encoding="utf-8"))
rounds = int(manifest["rounds"])
entries = manifest["entries"]

rotations = []
for line in Path(rot_path).read_text(encoding="utf-8").splitlines():
    if line.strip():
        idxs = [int(x) for x in line.split(",")]
        rotations.append([entries[i]["label"] for i in idxs])

contestants = []
all_passed = True
metrics = ("diagnose_tree_rss_kib", "prefetch_ms", "install_ms", "aur_ms")

for e in entries:
    idx = e["index"]
    runs = []
    for r in range(rounds):
        p = Path(results_dir) / f"r{r}_i{idx}.json"
        runs.append(json.loads(p.read_text(encoding="utf-8")))
    runs_passed = sum(1 for x in runs if int(x.get("failed", 1)) == 0 and int(x.get("exit_code", 1)) == 0)
    total_failed = sum(int(x.get("failed", 0)) for x in runs)
    total_checks_passed = sum(int(x.get("passed", 0)) for x in runs)
    if runs_passed != rounds or total_failed != 0:
        all_passed = False

    rec = {
        "label": e["label"],
        "binary_bytes": e["binary_bytes"],
        "binary_sha256": e["binary_sha256"],
        "passed": int(statistics.median(int(x.get("passed", 0)) for x in runs)),
        "failed": total_failed,
        "runs_passed": runs_passed,
        "runs_total": rounds,
        "checks_passed_total": total_checks_passed,
        "round_results": runs,
    }
    for m in metrics:
        vals = [int(x.get(m, 0)) for x in runs]
        rec[m] = int(round(statistics.median(vals)))
        rec[f"{m}_min"] = min(vals)
        rec[f"{m}_max"] = max(vals)
    contestants.append(rec)

scorecard = {
    "rounds": rounds,
    "all_passed": all_passed,
    "rotation_orders": rotations,
    "contestants": contestants,
}

def fmt_metric(rec, m):
    if rounds > 1:
        return f"{rec[m]} [{rec[f'{m}_min']}..{rec[f'{m}_max']}]"
    return f"{rec[m]}"

lines = [
    f"| Contestant | Pass ({rounds}r) | Binary (MiB) | Diagnose Tree RSS (KiB) | Prefetch (ms) | Install (ms) | AUR 2-Layer (ms) | SHA-256 (12) |",
    "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |",
]
for c in contestants:
    mb = c["binary_bytes"] / (1024 * 1024)
    p_tot = c["passed"] + (0 if c["failed"] == 0 else max(1, round(c["failed"] / rounds)))
    pass_str = f"{c['passed']}/{p_tot} ({c['runs_passed']}/{c['runs_total']}r)" if rounds > 1 else f"{c['passed']}/{p_tot}"
    lines.append(
        f"| {c['label']} | {pass_str} | {mb:.2f} | {fmt_metric(c, 'diagnose_tree_rss_kib')} | "
        f"{fmt_metric(c, 'prefetch_ms')} | {fmt_metric(c, 'install_ms')} | {fmt_metric(c, 'aur_ms')} | "
        f"`{c['binary_sha256'][:12]}` |"
    )
md = "\n".join(lines) + "\n"

if out_json:
    Path(out_json).parent.mkdir(parents=True, exist_ok=True)
    Path(out_json).write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")
if out_md:
    Path(out_md).parent.mkdir(parents=True, exist_ok=True)
    Path(out_md).write_text(md, encoding="utf-8")

print("\n" + md, end="")
if not all_passed:
    sys.exit(1)
PY
else
    BIN="${POSITIONAL[0]}"
    LABEL="${POSITIONAL[1]:-$(basename "$BIN")}"
    SNAP="$(snapshot_bin "$BIN" 0)"
    SHA="$(sha256sum "$SNAP" | awk '{print $1}')"
    SZ="$(stat -c%s "$SNAP")"
    OUT="$TMPDIR_RUN/results/single.json"
    set +e
    run_one "$SNAP" "$LABEL" > "$OUT"
    RC=$?
    set -e
    python3 - "$OUT" "$LABEL" "$SHA" "$SZ" "$RC" "$OUT_JSON" "$OUT_MD" <<'PY'
import json, sys
from pathlib import Path
path, label, sha, sz, rc, out_json, out_md = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5]), sys.argv[6], sys.argv[7]
try:
    data = json.loads(Path(path).read_text(encoding="utf-8"))
except Exception as e:
    data = {
        "label": label,
        "binary_bytes": sz,
        "passed": 0,
        "failed": 1,
        "diagnose_tree_rss_kib": 0,
        "prefetch_ms": 0,
        "install_ms": 0,
        "aur_ms": 0,
        "checks": [],
        "error": f"invalid runner output (rc={rc}): {e}",
    }
data["label"] = label
data["binary_sha256"] = sha
data["binary_bytes"] = sz
if rc != 0 and int(data.get("failed", 0)) == 0:
    data["failed"] = 1
text = json.dumps(data, indent=2) + "\n"
if out_json:
    Path(out_json).parent.mkdir(parents=True, exist_ok=True)
    Path(out_json).write_text(text, encoding="utf-8")
if out_md:
    tot = int(data.get("passed", 0)) + int(data.get("failed", 0))
    mb = data["binary_bytes"] / (1024 * 1024)
    md = "\n".join([
        "| Contestant | Pass/Total | Binary (MiB) | Diagnose Tree RSS (KiB) | Prefetch (ms) | Install (ms) | AUR 2-Layer (ms) | SHA-256 (12) |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |",
        f"| {data['label']} | {data['passed']}/{tot} | {mb:.2f} | {data['diagnose_tree_rss_kib']} | {data['prefetch_ms']} | {data['install_ms']} | {data['aur_ms']} | `{sha[:12]}` |",
    ]) + "\n"
    Path(out_md).parent.mkdir(parents=True, exist_ok=True)
    Path(out_md).write_text(md, encoding="utf-8")
print(text, end="")
sys.exit(rc if rc != 0 else (0 if int(data.get("failed", 0)) == 0 else 1))
PY
fi
