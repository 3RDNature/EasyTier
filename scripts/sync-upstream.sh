#!/usr/bin/env bash
set -euo pipefail

# Sync this easytier-zoned fork onto the latest upstream EasyTier main (or a specific tag).
# Usage:
#   ./scripts/sync-upstream.sh              # rebase onto upstream/main (nightly)
#   ./scripts/sync-upstream.sh v2.7.1       # rebase onto a specific tag

TARGET="${1:-upstream/main}"

echo "==> Fetching upstream EasyTier..."
git fetch upstream --tags

if [[ "$TARGET" == "upstream/main" ]]; then
  echo "==> Rebasing current branch onto upstream/main..."
  git rebase upstream/main
else
  echo "==> Rebasing current branch onto tag ${TARGET}..."
  git rebase "${TARGET}"
fi

echo "==> Running zone & core verification tests..."
mise exec -- cargo test -p easytier-core --lib config::zone
mise exec -- cargo test -p easytier-core --lib peers::zone_policy
mise exec -- cargo test -p easytier-core --lib peers::route::peer_ospf_route

echo "==> Done! Current HEAD: $(git rev-parse --short HEAD)"
