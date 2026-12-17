#!/bin/sh
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"

echo "== Rust fmt & clippy & test =="
cargo fmt --check
cargo clippy --all-targets -- -D warnings
env -u HC_TERMINAL_ID -u HC_TERMINAL_SOCKET -u HC_SCOPE cargo test

echo "== JS syntax & unit tests =="
for f in app/mods/flightdeck/*.js; do
  node --input-type=module --check < "$f"
done
node --test tests/js/*.test.mjs

if [ -x "$HOME/.local/bin/herdr-app" ]; then
  echo "== Herdr app mod check (isolated sandbox home) =="
  box=$(mktemp -d /tmp/fd-chk.XXXX)
  trap 'rm -rf "$box"' EXIT
  mkdir -p "$box/mods"
  cp -R app/mods/flightdeck "$box/mods/flightdeck"
  HERDR_APP_HOME="$box" "$HOME/.local/bin/herdr-app" check "$box/mods/flightdeck"
fi

echo "== All checks passed =="
