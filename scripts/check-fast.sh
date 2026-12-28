#!/usr/bin/env bash
# Independent codec and capacity fixtures. Safe in a read-only source checkout.
set -euo pipefail
cd "$(dirname -- "$0")/.."
python=${1:-python3}
"$python" -B crates/lmp-conformance/validate.py
"$python" -B crates/lmp-conformance/test_capacity_report.py
