#!/usr/bin/env bash
# Benchmarks `cliprs` on macOS / Linux:
#   - Builds release binary (unless --skip-build is given)
#   - Measures process RSS, peak resident memory (/usr/bin/time), and CPU %
#   - Verifies strictly 0 bytes written to the target output MP4 during in-memory buffering
#   - Records live clip-save latency (ms) and peak ring-buffer RAM
#
# Usage:
#   ./scripts/benchmark.sh [--seconds 15] [--window 15] [--fps 30] [--resolution 720p] [--bitrate-kbps 8000] [--skip-build]

set -euo pipefail

SECONDS_RUN=15
WINDOW_SECS=15
FPS=30
RESOLUTION="720p"
BITRATE_KBPS=8000
SKIP_BUILD=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --seconds) SECONDS_RUN="$2"; shift 2 ;;
        --window) WINDOW_SECS="$2"; shift 2 ;;
        --fps) FPS="$2"; shift 2 ;;
        --resolution) RESOLUTION="$2"; shift 2 ;;
        --bitrate-kbps) BITRATE_KBPS="$2"; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

if [[ "${SKIP_BUILD}" -eq 0 ]]; then
    echo "==> Building release binary (cliprs)..."
    cargo build --release -p cliprs
fi

BIN="${REPO_ROOT}/target/release/cliprs"
if [[ ! -x "${BIN}" ]]; then
    echo "Release binary not found at ${BIN}" >&2
    exit 1
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

OUT_MP4="${TMP_DIR}/cliprs_bench.mp4"
OUT_LOG="${TMP_DIR}/stdout.log"
TIME_LOG="${TMP_DIR}/time.log"
OS_NAME="$(uname -s)"
ARCH_NAME="$(uname -m)"

BIN_BYTES="$(wc -c < "${BIN}" | tr -d ' ')"
BIN_MIB="$(awk -v b="${BIN_BYTES}" 'BEGIN { printf "%.2f", b / 1048576 }')"

if [[ "${OS_NAME}" == "Darwin" ]]; then
    CPU_CORES="$(sysctl -n hw.ncpu)"
    TIME_CMD=(/usr/bin/time -l)
else
    CPU_CORES="$(nproc 2>/dev/null || echo 1)"
    TIME_CMD=(/usr/bin/time -v)
fi

echo "==> Running ${SECONDS_RUN}s capture benchmark (${RESOLUTION} @ ${FPS}fps, ${BITRATE_KBPS} kbps) on ${OS_NAME}/${ARCH_NAME} (${CPU_CORES} cores)..."

# Launch benchmarked capture process under /usr/bin/time so we capture exact OS peak RSS & CPU.
"${TIME_CMD[@]}" "${BIN}" test-capture \
    --seconds "${SECONDS_RUN}" \
    --window "${WINDOW_SECS}" \
    --fps "${FPS}" \
    --resolution "${RESOLUTION}" \
    --bitrate-kbps "${BITRATE_KBPS}" \
    --target test \
    --out "${OUT_MP4}" \
    > "${OUT_LOG}" 2> "${TIME_LOG}" &
WRAPPER_PID=$!

PEAK_RSS_KB=0
CPU_SAMPLES=0
CPU_SUM="0"
ZERO_DISK_WRITE_OK="PASS"
CHECK_LIMIT=$((SECONDS_RUN > 2 ? SECONDS_RUN - 1 : 1))
START_EPOCH="$(date +%s)"

while kill -0 "${WRAPPER_PID}" 2>/dev/null; do
    NOW_EPOCH="$(date +%s)"
    ELAPSED=$((NOW_EPOCH - START_EPOCH))

    # Find actual `cliprs` child process (or wrapper if already exec'd).
    CHILD_PID="$(pgrep -P "${WRAPPER_PID}" 2>/dev/null | head -n 1 || true)"
    TARGET_PID="${CHILD_PID:-${WRAPPER_PID}}"

    PS_LINE="$(ps -o rss=,pcpu= -p "${TARGET_PID}" 2>/dev/null | awk '{print $1, $2}' || true)"
    if [[ -n "${PS_LINE}" ]]; then
        CUR_RSS="$(awk '{print $1}' <<< "${PS_LINE}")"
        CUR_CPU="$(awk '{print $2}' <<< "${PS_LINE}")"
        if [[ "${CUR_RSS:-0}" -gt "${PEAK_RSS_KB}" ]]; then
            PEAK_RSS_KB="${CUR_RSS}"
        fi
        CPU_SUM="$(awk -v s="${CPU_SUM}" -v c="${CUR_CPU:-0}" 'BEGIN { printf "%.4f", s + c }')"
        CPU_SAMPLES=$((CPU_SAMPLES + 1))
    fi

    # Strictly verify 0 bytes written to target output path while buffering.
    if [[ "${ELAPSED}" -lt "${CHECK_LIMIT}" ]]; then
        if [[ -e "${OUT_MP4}" || -e "${OUT_MP4}.part" ]]; then
            ZERO_DISK_WRITE_OK="FAIL"
        fi
    fi

    sleep 0.25
done

wait "${WRAPPER_PID}"

if [[ ! -f "${OUT_MP4}" ]]; then
    echo "Benchmark failed: output MP4 was not created" >&2
    cat "${TIME_LOG}" >&2
    exit 1
fi

# Extract OS-reported maximum resident set size from /usr/bin/time.
MAX_RSS_MIB="n/a"
if [[ "${OS_NAME}" == "Darwin" ]]; then
    MAX_RSS_BYTES="$(awk '/maximum resident set size/ { print $1; exit }' "${TIME_LOG}" || true)"
    if [[ -n "${MAX_RSS_BYTES}" ]]; then
        MAX_RSS_MIB="$(awk -v b="${MAX_RSS_BYTES}" 'BEGIN { printf "%.2f", b / 1048576 }')"
    fi
else
    MAX_RSS_KB="$(awk -F: '/Maximum resident set size/ { gsub(/ /, "", $2); print $2; exit }' "${TIME_LOG}" || true)"
    if [[ -n "${MAX_RSS_KB}" ]]; then
        MAX_RSS_MIB="$(awk -v k="${MAX_RSS_KB}" 'BEGIN { printf "%.2f", k / 1024 }')"
    fi
fi

SAMPLED_PEAK_RSS_MIB="$(awk -v k="${PEAK_RSS_KB}" 'BEGIN { printf "%.2f", k / 1024 }')"
AVG_CPU_TOTAL="0.00"
AVG_CPU_NORM="0.00"
if [[ "${CPU_SAMPLES}" -gt 0 ]]; then
    AVG_CPU_TOTAL="$(awk -v s="${CPU_SUM}" -v n="${CPU_SAMPLES}" 'BEGIN { printf "%.2f", s / n }')"
    AVG_CPU_NORM="$(awk -v s="${CPU_SUM}" -v n="${CPU_SAMPLES}" -v c="${CPU_CORES}" 'BEGIN { printf "%.2f", (s / n) / c }')"
fi

SAVE_LATENCY_MS="$(awk '/Save latency/ { sub(/^[^:]*:[[:space:]]*/, ""); print; exit }' "${OUT_LOG}" || echo "n/a")"
RING_RAM="$(awk '/Peak buffer RAM/ { sub(/^[^:]*:[[:space:]]*/, ""); print; exit }' "${OUT_LOG}" || echo "n/a")"
ENCODER_USED="$(awk '/Encoder backend/ { sub(/^[^:]*:[[:space:]]*/, ""); print; exit }' "${OUT_LOG}" || echo "n/a")"
OUT_BYTES="$(wc -c < "${OUT_MP4}" | tr -d ' ')"
OUT_MIB="$(awk -v b="${OUT_BYTES}" 'BEGIN { printf "%.2f", b / 1048576 }')"

echo ""
echo "=== cliprs Local Benchmark Summary ==="
echo "Host platform      : ${OS_NAME} ${ARCH_NAME} (${CPU_CORES} logical CPUs)"
echo "Release binary     : ${BIN_MIB} MiB (${BIN_BYTES} bytes)"
echo "Profile            : ${RESOLUTION} @ ${FPS}fps, ${BITRATE_KBPS} kbps, ${SECONDS_RUN}s capture / ${WINDOW_SECS}s window"
echo "Encoder backend    : ${ENCODER_USED}"
echo "Peak ring buffer   : ${RING_RAM}"
echo "Sampled peak RSS   : ${SAMPLED_PEAK_RSS_MIB} MiB"
echo "OS peak RSS (time) : ${MAX_RSS_MIB} MiB"
echo "Avg CPU (1-core %) : ${AVG_CPU_TOTAL}% (normalized across ${CPU_CORES} cores: ${AVG_CPU_NORM}%)"
echo "0-disk-write check : ${ZERO_DISK_WRITE_OK} (no .mp4 or .mp4.part written during buffering)"
echo "Save latency       : ${SAVE_LATENCY_MS}"
echo "Output MP4 size    : ${OUT_MIB} MiB (${OUT_BYTES} bytes)"
echo ""
cat "${OUT_LOG}"
