#!/usr/bin/env bash
# Only the push workflow on main verifies the exact commit being released.
set -euo pipefail
cd "$(dirname "$0")/.."
tag=$(scripts/check-versions.sh "${1:?tag required}")
repo="repos/${GITHUB_REPOSITORY:?}"
head=$(git rev-parse HEAD)
[[ "$(gh api "$repo/commits/$tag" --jq '.sha')" == "$head" ]] ||
  { echo "Tag no longer points to the checkout" >&2; exit 1; }

gh api --paginate "$repo/actions/workflows/ci.yml/runs?branch=main&event=push&status=success&head_sha=$head" |
  jq -se --arg head "$head" 'any(.[] | .workflow_runs[];
    .event == "push" and .head_branch == "main" and .head_sha == $head and
    .status == "completed" and .conclusion == "success")' >/dev/null ||
  { echo "No successful ci.yml push run on main for $head. Check CI before releasing." >&2; exit 1; }
echo "CI passed on $head"
