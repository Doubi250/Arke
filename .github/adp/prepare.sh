#!/usr/bin/env bash
# Run only from the trusted fork's default branch. Never execute code from the merge target here.
set -euo pipefail
base=$(git rev-parse HEAD)
src=${SOURCE:-latest}
export GIT_AUTHOR_NAME='github-actions[bot]' GIT_AUTHOR_EMAIL='41898282+github-actions[bot]@users.noreply.github.com'
export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
upstream=https://github.com/Koimsurai/Arke.git
if [[ "$src" == latest ]]; then
  src=$(gh api repos/Koimsurai/Arke/releases/latest --jq .tag_name)
fi
if [[ "$src" == adp/integration ]]; then
  git fetch --no-tags origin "refs/heads/$src"
elif [[ "$src" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  git fetch --no-tags "$upstream" "refs/tags/$src"
else
  echo "Expected latest, a stable upstream vX.Y.Z tag or adp/integration" >&2
  exit 2
fi
head=$(git rev-parse 'FETCH_HEAD^{commit}')
if [[ -n "${EXPECTED:-}" && "$EXPECTED" != "$head" ]]; then
  echo 'Candidate has changed, refusing to run on another commit' >&2
  exit 3
fi
git switch --detach "$base"
if ! git merge-base --is-ancestor "$head" "$base"; then
  git -c core.hooksPath=/dev/null merge --no-ff --no-edit -m "chore(sync): integrate $src at ${head:0:12}" "$head" || {
    git diff --name-only --diff-filter=U
    git merge --abort
    exit 4
  }
fi
merge=$(git rev-parse HEAD)
git merge-base --is-ancestor "$base" "$merge"
git merge-base --is-ancestor "$head" "$merge"
# No candidate can promote changes to the gate that verifies it.
if ! git diff --quiet "$base" "$merge" -- .github/workflows .github/adp; then
  echo 'Review and install workflow changes separately on the protected base.' >&2
  exit 5
fi
version=$(sed -n 's/^version = "\([0-9.]*\)"$/\1/p' Cargo.toml | head -1)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 6
tag=${TAG:-}
if [[ -n "$tag" && ! "$tag" =~ ^adp-v[0-9]+\.[0-9]+\.[0-9]+-[1-9][0-9]*$ ]]; then exit 6; fi
if [[ -n "$tag" && "${tag%-*}" != "adp-v$version" ]]; then exit 6; fi
git branch adp-verified "$merge"
git bundle create "$RUNNER_TEMP/verified.bundle" refs/heads/adp-verified
{
  echo "base=$base"
  echo "sha=$merge"
  echo "source=$head"
  echo "version=$version"
} >> "$GITHUB_OUTPUT"
echo "Base: $base / candidate: $head / tree under test: $merge"
