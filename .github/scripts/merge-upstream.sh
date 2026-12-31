#!/usr/bin/env bash
# Adds what changed between two upstream releases to the current branch, as one
# commit. Usage: merge-upstream.sh <current tag> <latest tag>, with the releases
# fetched as refs/upstream/current and refs/upstream/latest.
#
# It leaves .github/workflows as it is: GitHub rejects a workflow's push that
# changes workflow files, and this fork doesn't run upstream's.
set -euo pipefail

current="$1"
latest="$2"
base="$(git rev-parse "refs/upstream/current^{commit}")"
theirs="$(git rev-parse "refs/upstream/latest^{commit}")"

status=0
merged="$(git merge-tree --write-tree --name-only --no-messages --merge-base="$base" HEAD "$theirs")" || status=$?
if [ "$status" -gt 1 ]; then
  echo "git merge-tree failed with status $status" >&2
  exit "$status"
fi

conflicts="$(sed 1d <<< "$merged" | grep -v '^\.github/workflows/' || true)"
if [ -n "$conflicts" ]; then
  {
    echo "### Handy $latest needs a person to merge it"
    echo "Upstream and this fork both changed the same lines in:"
    sed 's/^/- /' <<< "$conflicts"
  } | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
  echo "::error::Handy $latest conflicts with this fork's changes: $(paste -sd ' ' <<< "$conflicts")"
  exit 1
fi

git read-tree -m -u HEAD "$(head -n 1 <<< "$merged")"
git restore --source=HEAD --staged --worktree -- .github/workflows
printf '%s\n' "$latest" > .remote-mic-upstream-base
git add .remote-mic-upstream-base
git -c user.name="github-actions[bot]" \
  -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
  commit --quiet -m "chore: update to upstream Handy $latest"
echo "Merged Handy $latest over $current."
