#!/usr/bin/env bash
# Runs scripts/ci/tests as ci-gate sees them. ci-gate takes these tests from the
# base branch, checked out with `sparse-checkout: scripts/ci` in cone mode: the
# files at the root, those directly in scripts/, and scripts/ci. A test that
# reads another file would pass in its own pull request, then fail in the
# ci-gate of every pull request after its merge; run here on the head, from the
# same checkout, it fails in its own (release-check).
#
# Usage, from the repository: test-ci-gate-view.sh [commit]   (HEAD by default)
# The checkout is a throwaway clone sharing the objects of the repository, whose
# config and worktrees are left untouched; it is removed whatever happens. Exits
# with the code of `node --test`.
set -euo pipefail

commit="$(git rev-parse --verify "${1:-HEAD}^{commit}")"
repository="$(cd "$(git rev-parse --git-common-dir)" && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
view="$scratch/view"
git clone --quiet --shared --no-checkout "$repository" "$view"
git -C "$view" sparse-checkout set --cone scripts/ci
git -C "$view" checkout --quiet --detach "$commit"
echo "scripts/ci/tests of $commit, from the checkout ci-gate makes"
# Last command: the script exits with its code, after the trap.
(cd "$view" && node --test scripts/ci/tests/*.test.mjs)
