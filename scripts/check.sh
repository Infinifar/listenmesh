#!/usr/bin/env bash
# Shared Linux workspace checks. Platform, packaging and live-room jobs run separately.
set -euo pipefail
cd "$(dirname -- "$0")/.."
python=${1:-python3}
# A verification run must compare the fixtures and exercise the CLI built here.
unset LMP_BLESS LISTENMESH_TEST_LMP
scripts/check-tools.sh "$python"
cargo fmt --all --check
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
