#!/usr/bin/env bash
set -euo pipefail

# Real-PTY Arch container runner for pacbolt AI-user QA scenarios.
# Usage:
#   ./e2e/ai-user/run.sh [--rebuild] [--out-json path] [--only s1,s2,s3] /path/to/pacbolt
#   ./e2e/ai-user/run.sh [--rebuild] --exec '<shell-cmd>' /path/to/pacbolt
# Environment:
#   E2E_CPUS             Docker --cpus limit per container (default: 4)
#   E2E_DOCKER_CONTEXT   Force a Docker context instead of auto-detecting kiri

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
E2E_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE="pacbolt-e2e:arch"
REBUILD=0
OUT_JSON=""
ONLY=""
EXEC_CMD=""
CPUS="${E2E_CPUS:-4}"

if [ -n "${E2E_DOCKER_CONTEXT:-}" ]; then
    DOCKER=(docker --context "$E2E_DOCKER_CONTEXT")
elif docker --context kiri info >/dev/null 2>&1; then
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
        --out-json)
            [ "$#" -ge 2 ] || { echo "ERROR: --out-json requires a path" >&2; exit 2; }
            OUT_JSON="$2"
            shift 2
            ;;
        --out-json=*)
            OUT_JSON="${1#*=}"
            shift
            ;;
        --only)
            [ "$#" -ge 2 ] || { echo "ERROR: --only requires a scenario list" >&2; exit 2; }
            ONLY="$2"
            shift 2
            ;;
        --only=*)
            ONLY="${1#*=}"
            shift
            ;;
        --exec)
            [ "$#" -ge 2 ] || { echo "ERROR: --exec requires a shell command" >&2; exit 2; }
            EXEC_CMD="$2"
            shift 2
            ;;
        --exec=*)
            EXEC_CMD="${1#*=}"
            shift
            ;;
        --)
            shift
            POSITIONAL+=("$@")
            break
            ;;
        -h|--help)
            echo "Usage: $0 [--rebuild] [--out-json path] [--only s1,s2,s3] /path/to/pacbolt"
            echo "       $0 [--rebuild] --exec '<shell-cmd>' /path/to/pacbolt"
            exit 0
            ;;
        -*)
            echo "ERROR: unknown option '$1'" >&2
            exit 2
            ;;
        *)
            POSITIONAL+=("$1")
            shift
            ;;
    esac
done

if [ -n "$EXEC_CMD" ] && [ -n "$OUT_JSON" ]; then
    echo "ERROR: --exec cannot be combined with --out-json" >&2
    exit 2
fi

if [ "${#POSITIONAL[@]}" -lt 1 ]; then
    echo "Usage: $0 [--rebuild] [--out-json path] [--only s1,s2,s3] /path/to/pacbolt" >&2
    echo "       $0 [--rebuild] --exec '<shell-cmd>' /path/to/pacbolt" >&2
    exit 2
fi

BIN_PATH="${POSITIONAL[0]}"
if [ ! -x "$BIN_PATH" ]; then
    echo "ERROR: binary is not executable: $BIN_PATH" >&2
    exit 2
fi
BIN_ABS="$(realpath "$BIN_PATH")"

ensure_image() {
    if [ "$REBUILD" = 1 ] || ! "${DOCKER[@]}" image inspect "$IMAGE" >/dev/null 2>&1; then
        printf '==> Building Arch E2E fixture image (%s) via %s...\n' \
            "$IMAGE" "${DOCKER[*]}" >&2
        "${DOCKER[@]}" build -t "$IMAGE" "$E2E_DIR" >&2
    fi
}

TMPDIR_RUN="$(mktemp -d)"
CONTAINER_NAME="pacbolt-ai-user-$$-$RANDOM"
cleanup() {
    rc=$?
    trap - EXIT INT TERM
    if [ -n "${CONTAINER_NAME:-}" ]; then
        "${DOCKER[@]}" rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
    fi
    rm -rf "$TMPDIR_RUN"
    exit "$rc"
}
trap cleanup EXIT INT TERM
mkdir -p "$TMPDIR_RUN/out"
chmod 0777 "$TMPDIR_RUN/out"
SNAP_BIN="$TMPDIR_RUN/pacbolt-src"
cp "$BIN_ABS" "$SNAP_BIN"
chmod 0755 "$SNAP_BIN"

ensure_image

OUT_JSON_ABS=""
if [ -n "$OUT_JSON" ]; then
    OUT_JSON_ABS="$(realpath -m "$OUT_JSON")"
fi

INNER_SCRIPT=$(cat <<'CONTAINER_EOF'
set -euo pipefail
mkdir -p /home/tester/.local/bin
cp /tmp/pacbolt-src /home/tester/.local/bin/pacbolt
chmod 0755 /home/tester/.local/bin/pacbolt
export PATH="/home/tester/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/bin"
for forbidden in /usr/bin/pacbolt /usr/local/bin/pacbolt /pacbolt-bin; do
    if [ -e "$forbidden" ]; then
        echo "ERROR: $forbidden must not exist inside the container" >&2
        exit 2
    fi
done
if [ "$(command -v pacbolt || true)" != "/home/tester/.local/bin/pacbolt" ]; then
    echo "ERROR: PATH resolution failed; command -v pacbolt=$(command -v pacbolt || true)" >&2
    exit 2
fi
if [ -n "${AI_USER_EXEC:-}" ]; then
    exec /bin/bash -c "$AI_USER_EXEC"
fi
ARGS=(/opt/ai-user/scenarios.py)
if [ -n "${AI_USER_ONLY:-}" ]; then
    ARGS+=(--only "$AI_USER_ONLY")
fi
if [ -n "${AI_USER_OUT_JSON:-}" ]; then
    ARGS+=(--out-json "$AI_USER_OUT_JSON")
fi
exec python3 "${ARGS[@]}"
CONTAINER_EOF
)

DOCKER_ARGS=(
    run --rm
    --name "$CONTAINER_NAME"
    --cpus="$CPUS"
    --entrypoint /bin/bash
    -v "$SNAP_BIN:/tmp/pacbolt-src:ro"
    -v "$SCRIPT_DIR:/opt/ai-user:ro"
    -v "$TMPDIR_RUN/out:/tmp/ai-user-out:rw"
    -e "AI_USER_EXEC=$EXEC_CMD"
    -e "AI_USER_ONLY=$ONLY"
)

INNER_OUT_JSON=""
if [ -n "$OUT_JSON_ABS" ]; then
    INNER_OUT_JSON="/tmp/ai-user-out/result.json"
fi
DOCKER_ARGS+=(-e "AI_USER_OUT_JSON=$INNER_OUT_JSON")
DOCKER_ARGS+=("$IMAGE" -c "$INNER_SCRIPT")

set +e
"${DOCKER[@]}" "${DOCKER_ARGS[@]}"
RC=$?
set -e

if [ -n "$OUT_JSON_ABS" ]; then
    if [ -f "$TMPDIR_RUN/out/result.json" ]; then
        mkdir -p "$(dirname "$OUT_JSON_ABS")"
        cp "$TMPDIR_RUN/out/result.json" "$OUT_JSON_ABS"
    else
        echo "ERROR: container did not emit JSON result for --out-json" >&2
        if [ "$RC" -eq 0 ]; then
            RC=1
        fi
    fi
fi

exit "$RC"
