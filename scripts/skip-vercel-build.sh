#!/bin/sh
# Vercel's Ignored Build Step: exit 0 skips a build, and exit 1 runs it. Skips one when none of the
# paths given has changed since the branch's last deployment or, when it has none yet, since the
# branch left main. Production's first deployment, and any command that fails, builds.
#
# Usage, from site/ or docs/: sh ../scripts/skip-vercel-build.sh <path>...
repo=https://github.com/nubjs/nub.git
export GIT_TERMINAL_PROMPT=0

# Vercel clones ten commits. The fetches below leave out file contents, which the comparison doesn't read.
base=$VERCEL_GIT_PREVIOUS_SHA
if [ -z "$base" ]; then
  [ "$VERCEL_ENV" = preview ] || exit 1
  git fetch -q --unshallow --filter=blob:none "$repo" main "$(git rev-parse HEAD)" || exit 1
  base=$(git merge-base FETCH_HEAD HEAD) || exit 1
fi
git cat-file -e "$base^{tree}" 2>/dev/null || git fetch -q --depth=1 --filter=blob:none "$repo" "$base" || exit 1
git diff --quiet "$base" HEAD -- "$@" || exit 1
