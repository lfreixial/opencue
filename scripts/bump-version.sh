#!/usr/bin/env bash
# Bump OpenCUE's version: bump-version.sh patch|minor|major [--print]
#
# Changes the workspace version in Cargo.toml, the opencue-core version the other crates ask for,
# and Cargo.lock. With --print, changes nothing and prints `current=X` and `next=Y` instead.
set -euo pipefail
cd "$(dirname "$0")/.."

bump=${1:-}
current=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
IFS=. read -r major minor patch <<<"$current"
case "$bump" in
  major) next="$((major + 1)).0.0" ;;
  minor) next="$major.$((minor + 1)).0" ;;
  patch) next="$major.$minor.$((patch + 1))" ;;
  *) echo "usage: $0 patch|minor|major [--print]" >&2; exit 2 ;;
esac

if [ "${2:-}" = --print ]; then
  printf 'current=%s\nnext=%s\n' "$current" "$next"
  exit 0
fi

sed -i "0,/^version = \"$current\"/s//version = \"$next\"/" Cargo.toml
sed -i "s/^opencue-core = { version = \"$current\"/opencue-core = { version = \"$next\"/" \
  crates/opencue/Cargo.toml crates/opencue-gui/Cargo.toml
cargo update --workspace --quiet

# Every place should now say the new version: stop rather than release a half-bumped tree.
for file in Cargo.toml crates/opencue/Cargo.toml crates/opencue-gui/Cargo.toml; do
  if ! grep -q "version = \"$next\"" "$file"; then
    echo "$file still doesn't have version $next" >&2
    exit 1
  fi
done
echo "$current -> $next"
