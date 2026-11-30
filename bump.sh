#!/bin/bash
set -e
cd "$(dirname "$0")"
V=$1
if [ -z "$V" ]; then
  echo "Usage: ./bump.sh <version>"
  exit 1
fi
if ! echo "$V" | grep -qE '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'; then
  echo "Error: version must be X.Y.Z (got '$V')"
  exit 1
fi
CUR=$(sed -n 's/^version = "\(.*\)"/\1/p' src-tauri/Cargo.toml | head -1)
if [ -z "$CUR" ]; then
  echo "Error: cannot read current version from src-tauri/Cargo.toml"
  exit 1
fi
# Equal is allowed so a run that failed halfway can be repeated.
if [ "$(printf '%s\n%s\n' "$CUR" "$V" | sort -V | tail -1)" != "$V" ]; then
  echo "Error: $V is older than current $CUR"
  exit 1
fi
sed -i '' "s/\"version\": \"[^\"]*\"/\"version\": \"$V\"/" package.json src-tauri/tauri.conf.json
sed -i '' "s/^version = \"[^\"]*\"/version = \"$V\"/" src-tauri/Cargo.toml
npm install --package-lock-only --silent
(cd src-tauri && cargo update -p zagorakys --offline --quiet)
echo "Bumped $CUR -> $V"
