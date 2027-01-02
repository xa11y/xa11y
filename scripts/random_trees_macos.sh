#!/usr/bin/env bash
# Run xa11y-macos/tests/random_trees.rs, granting it Accessibility first.
#
# macOS grants the permission to a path and cargo puts a hash in the test's, so
# this runs a copy from a fixed place.
set -euo pipefail
cd "$(dirname "$0")/.."

built="$(cargo test --locked -p xa11y-macos --test random_trees --no-run --message-format=json |
    python3 -c '
import json, sys
found = [m["executable"] for m in map(json.loads, sys.stdin) if m.get("executable")]
assert len(found) == 1, found
print(found[0])')"
test="$PWD/target/xa11y-random-trees"
cp "$built" "$test"
bash scripts/grant_macos_tcc.sh "$test"
exec "$test" --ignored
