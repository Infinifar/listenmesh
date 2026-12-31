#!/usr/bin/env bash
# Run the Linux tooling fixtures without building the SDKs or starting external services.
set -euo pipefail
cd "$(dirname -- "$0")/.."
python=${1:-python3}
scripts/check-fast.sh "$python"

# Release tests create commits and tags in temporary repositories. Keep them
# independent of the caller's worktree, index, signing settings and hooks.
git_vars=$(git rev-parse --local-env-vars)
while read -r name; do
  unset "$name"
done <<< "$git_vars"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TEMPLATE_DIR=

# Use separate interpreters because each platform has its own package.py and smoke.py.
failed=()
for suite in \
  tools/test_check_docs.py \
  crates/lmp-conformance/test_capacity_local.py \
  crates/lmp-conformance/test_capacity_metrics.py \
  tools/test_m2_check.py \
  tools/test_m3_chaos.py \
  tools/test_package_cli.py \
  tools/test_prepare_release.py \
  tools/test_stage_mobile_sdk.py \
  tools/test_prepare_mobile_distribution.py \
  tools/test_verify_mobile_sdk.py \
  sdk/ios/test_package.py \
  sdk/android/test_maven_smoke.py \
  sdk/android/test_room_music.py
do
  printf '\nRunning %s\n' "$suite"
  "$python" -B "$suite" || failed+=("$suite")
done

if (( ${#failed[@]} )); then
  printf 'Failed suite: %s\n' "${failed[@]}" >&2
  exit 1
fi
