#!/usr/bin/env bash
# Linux x86-64 integration fixture. Accept only the pinned upstream build.
set -euo pipefail
dist=$(mktemp -d)
trap 'rm -rf -- "$dist"' EXIT
cached="$HOME/.cache/listenmesh/navidrome-0.65.0"
if [[ -z "${NAVIDROME_BIN:-}" && -x "$cached" ]]; then
  export NAVIDROME_BIN="$cached"
fi
if [[ -z "${NAVIDROME_BIN:-}" ]]; then
  archive=navidrome_0.65.0_linux_amd64.tar.gz
  curl --fail --silent --show-error --location --retry 3 --proto '=https' \
    "https://github.com/navidrome/navidrome/releases/download/v0.65.0/$archive" -o "$dist/$archive"
  (
    cd "$dist"
    printf '27a0509daa301c42a8e2b72acbec5152ac549b53f34f882eb48354c68ee7a3e8  %s\n' "$archive" | sha256sum -c -
    tar -xzf "$archive" navidrome
  )
  export NAVIDROME_BIN="$dist/navidrome"
fi
printf '5b2f75e996207354535dec7cc2bdeed3d8fd5321c9e08d814a837139f8ada8df  %s\n' "$NAVIDROME_BIN" | sha256sum -c -
command -v ffmpeg >/dev/null
python="${1:-python3}"
if (( $# > 1 )); then
  shift
  "$python" -B "$@"
else
  "$python" -B tools/test_navidrome_fixture.py
fi
