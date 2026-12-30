#!/usr/bin/env bash
set -euo pipefail

# Deterministic check: verify CONTEST-<LANG>.md cites the passing authoritative
# binary_sha256 from e2e/run.sh --out-json scorecard.json.
# Usage: scripts/check-scorecard.sh <scorecard.json> <CONTEST-LANG.md> <label>

if [ "$#" -ne 3 ]; then
    echo "Usage: $0 <scorecard.json> <CONTEST-LANG.md> <label>" >&2
    exit 2
fi

SCORECARD="$1"
REPORT="$2"
LABEL="$3"

python3 - "$SCORECARD" "$REPORT" "$LABEL" <<'PY'
import json, sys
from pathlib import Path

scorecard_path, report_path, label = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.loads(Path(scorecard_path).read_text(encoding="utf-8"))
report = Path(report_path).read_text(encoding="utf-8").lower()

entries = []
if isinstance(data, dict):
    if "contestants" in data and isinstance(data["contestants"], list):
        entries = data["contestants"]
    elif "label" in data:
        entries = [data]
elif isinstance(data, list):
    entries = data

match = next((e for e in entries if e.get("label") == label), None)
if match is None:
    print(f"FAIL: label {label!r} not found in {scorecard_path}", file=sys.stderr)
    sys.exit(1)

failed = int(match.get("failed", match.get("total_failed", 1)))
if failed != 0:
    print(f"FAIL: label {label!r} has failed={failed} (must be 0)", file=sys.stderr)
    sys.exit(1)

sha = str(match.get("binary_sha256", "")).strip().lower()
if len(sha) < 8:
    print(f"FAIL: label {label!r} missing valid binary_sha256 in {scorecard_path}", file=sys.stderr)
    sys.exit(1)

if sha in report or sha[:8] in report:
    print(f"OK: {label} passed (failed=0) and sha256 {sha[:12]}... appears in {report_path}")
    sys.exit(0)

print(
    f"FAIL: binary_sha256 {sha} (or prefix {sha[:8]}) for {label!r} not found in {report_path}",
    file=sys.stderr,
)
sys.exit(1)
PY
