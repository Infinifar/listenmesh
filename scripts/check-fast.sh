#!/usr/bin/env bash
# Offline documentation and protocol checks. Safe in a read-only source checkout.
set -euo pipefail
cd "$(dirname -- "$0")/.."
python=${1:-python3}
"$python" -B tools/check_docs.py
"$python" -B crates/lmp-conformance/validate.py
"$python" -B crates/lmp-conformance/test_capacity_report.py
