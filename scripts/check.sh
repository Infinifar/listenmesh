#!/usr/bin/env bash
# Shared Linux workspace checks. Platform, packaging and live-room jobs run separately.
set -euo pipefail
cd "$(dirname -- "$0")/.."
python=${1:-python3}
scripts/check-fast.sh "$python"
cargo fmt --all --check
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
"$python" -B crates/lmp-conformance/test_capacity_local.py
"$python" -B crates/lmp-conformance/test_capacity_metrics.py
