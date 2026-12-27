#!/usr/bin/env bash
# Linux CI, from the workspace root after cargo build --workspace --all-targets.
set -euo pipefail
umask 077
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
python=${1:-python3}
# Resolve paths here because Cargo starts the test in crates/lmp-ffi.
bin=$(cd "${2:-target/debug}" && pwd -P)
for program in lmp lmp-conformance; do
  if [[ ! -x "$bin/$program" ]]; then
    echo "Missing executable $bin/$program. Build the workspace first." >&2
    exit 1
  fi
done

LMP_RECOVERY_CLI="$bin/lmp" cargo test --locked -p lmp-ffi --test web_interop \
  recovery::sigint_restart -- --ignored --exact --nocapture
LMP_RECOVERY_CLI="$bin/lmp" cargo test --locked -p lmp-ffi --test web_interop \
  recovery::scoped_room_tokens -- --ignored --exact --nocapture

report_capacity_failure() {
  local mode=$1 path
  # The run directory also contains room tokens and TLS private keys.
  for path in "$work/$mode/report.txt" "$work/$mode/worker-1.csv"; do
    if [[ -f "$path" ]]; then
      printf '\n%s capacity diagnostics from %s\n' "$mode" "${path##*/}" >&2
      cat -- "$path" >&2
    fi
  done
}

# Keep real TLS, the coordinator, the /proc sampler and the worker report in
# one check. Mixed mode exercises a host of each transport in separate rooms.
for mode in quic mixed wss; do
  "$python" -B crates/lmp-conformance/capacity_metrics.py collect "$work/$mode" \
    --interval-ms 250 -- --node "$bin/lmp" --worker "$bin/lmp-conformance" \
    --transport "$mode" --rooms 2 --members 4 --workers 1 --sources 4 \
    --max-connections 8 --rounds 6 --round-ms 1000 --timeout 60 || {
      status=$?
      report_capacity_failure "$mode"
      exit "$status"
    }
  "$python" -B crates/lmp-conformance/capacity_metrics.py summary "$work/$mode" --require-pass \
    > "$work/$mode.json" || {
      status=$?
      report_capacity_failure "$mode"
      exit "$status"
    }
  "$python" -B - "$work/$mode.json" "$mode" <<'PY'
import json
from pathlib import Path
import sys

path, mode = sys.argv[1:]
data = json.loads(Path(path).read_text())
web = {"quic": 0, "mixed": 4, "wss": 8}[mode]
expected = dict(transport=mode, connected=8, wss_connected=web, quic_connected=8-web,
                rooms=2, intents=12, receipts=48)
for key, value in expected.items():
    if data[key] != value:
        raise SystemExit(f"{mode}: expected {key}={value}, got {data[key]}")
PY
done
