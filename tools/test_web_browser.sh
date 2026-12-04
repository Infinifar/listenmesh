#!/usr/bin/env bash
set -euo pipefail

chrome=${CHROME_BIN:-}
if [[ -z "$chrome" ]]; then
    chrome=$(command -v google-chrome-stable || command -v google-chrome || true)
fi
if [[ -z "$chrome" ]]; then
    printf 'Chrome not found. Set CHROME_BIN to the browser executable.\n' >&2
    exit 1
fi

browser_dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/listenmesh-browser.XXXXXX")
trap 'rm -rf -- "$browser_dir"' EXIT
cp tools/browser-tests/package.json tools/browser-tests/package-lock.json "$browser_dir/"
npm ci --prefix "$browser_dir" --include=dev --ignore-scripts --no-audit --no-fund

CHROME_BIN="$chrome" PLAYWRIGHT_MODULE="$browser_dir/node_modules/playwright-core/index.mjs" \
    node tools/m4_browser.mjs "$@"
