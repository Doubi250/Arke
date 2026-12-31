#!/usr/bin/env bash
# Only the trusted default branch runs this entry point. Candidate code is tested on isolated runners.
set -euo pipefail
base=$(git rev-parse HEAD)
src=$SOURCE
export GIT_AUTHOR_NAME='github-actions[bot]' GIT_AUTHOR_EMAIL='41898282+github-actions[bot]@users.noreply.github.com'
export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
upstream=https://github.com/Koimsurai/Arke.git
if [[ "$src" == adp/integration ]]; then
  git fetch --no-tags origin "refs/heads/$src"
elif [[ "$src" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]]; then
  git fetch --no-tags "$upstream" "refs/tags/$src"
else
  echo "Expected an upstream stable/RC tag or adp/integration" >&2
  exit 2
fi
head=$(git rev-parse 'FETCH_HEAD^{commit}')
if [[ -n "${EXPECTED:-}" && "$EXPECTED" != "$head" ]]; then
  echo 'Candidate has changed, refusing to run on another commit' >&2
  exit 3
fi
git switch --detach "$base"

# Only ignore the upstream repository's workflows. Refuse changes to our own
# review code, and never resolve conflicts in program code by picking a side.
merge_into_candidate() {
  local rev=$1 title=$2 external=$3
  if git merge-base --is-ancestor "$rev" HEAD; then return; fi
  local rc=0
  git -c core.hooksPath=/dev/null merge --no-ff --no-commit --no-edit "$rev" || rc=$?
  git rev-parse --verify MERGE_HEAD >/dev/null
  if [[ "$external" == yes ]] && ! git diff --cached --quiet "$base" -- .github/workflows; then
    # Restore cannot remove unmerged paths absent from the base (modify/delete).
    # Collapse their index stages before restoring the fork's complete workflow tree.
    if [[ -n "$(git ls-files -u -- .github/workflows)" ]]; then
      git add -u -- .github/workflows
    fi
    git restore --source="$base" --staged --worktree -- .github/workflows
  fi
  if (( rc > 1 )) || [[ -n "$(git ls-files -u)" ]]; then
    git diff --name-only --diff-filter=U
    git merge --abort
    exit 4
  fi
  git -c core.hooksPath=/dev/null commit -q -m "$title"
}
target=${TARGET:-adp/stable}
if [[ "$src" == adp/integration ]]; then
  merge_into_candidate "$head" "chore(sync): integrate $src at ${head:0:12}" no
else
  if [[ "$src" == *-rc.* ]]; then
    [[ "$target" == "adp/preview/$(echo "$src" | cut -d- -f1 | cut -c2-)" ]]
    if git show-ref --verify --quiet "refs/remotes/origin/$target"; then
      prior=$(git rev-parse "refs/remotes/origin/$target")
      merge_into_candidate "$prior" "chore(sync): continue $target" no
    fi
  else
    [[ "$target" == adp/stable ]]
  fi
  # A reviewed merge resolves the five overlaps introduced in the Linux port.
  # Reuse that history only for releases descended from the exact upstream RC2.
  rc2=a0d6fe84fb0c8c3865b60decaa9d27506015b3d3
  port=37cb7ceffc3e5ed2fc9c4c6793ce5d2e52e76e98
  if git cat-file -e "$rc2^{commit}" 2>/dev/null && git merge-base --is-ancestor "$rc2" "$head" &&
     ! git merge-base --is-ancestor "$rc2" HEAD; then
    anchor=$(git rev-list --first-parent --merges --max-count=1 "$port")
    test "$(git rev-parse "$anchor^2")" = "$rc2"
    git merge-base --is-ancestor "$anchor^1" "$base"
    merge_into_candidate "$port" "chore(sync): reuse verified RC2 port for $src" no
  fi
  # The pooled-drive Home and search fixes are based on upstream RC3. Keep
  # both the preview and the eventual stable version on the same implementation.
  rc3=b7254b96c246b9927871c9611f3a24505cf2d61f
  search_fix=c0887f47fc080546e0d46c266ee98aca0c053f24
  if git cat-file -e "$rc3^{commit}" 2>/dev/null && git merge-base --is-ancestor "$rc3" "$head"; then
    merge_into_candidate "$search_fix" "fix(adp): carry pooled-drive Home and search into $src" no
  fi
  merge_into_candidate "$head" "chore(sync): integrate $src at ${head:0:12}" yes
  # Follow the two path packages in Arke's own lock. Since v0.13.1 they
  # omit the package version (Cargo records 0.0.0), unlike app and indexd.
  if git merge-base --is-ancestor "$search_fix" HEAD 2>/dev/null; then
    # Keep this in the trusted script. Never import or execute merged code.
    python3 -I - <<'PY'
import json
import re
import tomllib
from pathlib import Path

main = Path("Cargo.lock")
adp = Path("adp/Cargo.lock")
if any(p.is_symlink() for p in (main, adp.parent, adp)):
    raise SystemExit("Expected regular Cargo lock files")

def local(records, name, lock):
    matches = [p for p in records if p["name"] == name and "source" not in p]
    if len(matches) != 1:
        raise SystemExit(f"{lock.as_posix()}: expected one local {name}")
    return matches[0]

upstream = tomllib.loads(main.read_text(encoding="utf-8"))["package"]
raw = adp.read_bytes().decode("utf-8")
expected = tomllib.loads(raw)
# Only replace a local package's version line. Preserve registry entries,
# comments, line endings and dependency records byte for byte.
parts = re.split(r"(?m)(?=^\[\[package\]\]\r?$)", raw)
for name in ("arke-core", "arke-formats"):
    version = local(upstream, name, main)["version"]
    item = local(expected["package"], name, adp)
    if item["version"] == version:
        continue
    index = expected["package"].index(item) + 1
    parts[index] = re.sub(r'(?m)^version = "[^"\r\n]+"', lambda _: "version = " + json.dumps(version), parts[index], count=1)
    item["version"] = version
updated = "".join(parts)
if tomllib.loads(updated) != expected:
    raise SystemExit("Unexpected Cargo.lock layout, review the local dependency versions")
if updated != raw:
    adp.write_bytes(updated.encode("utf-8"))
PY
    if ! git diff --quiet -- adp/Cargo.lock; then
      git -c core.hooksPath=/dev/null commit -q -m "chore(adp): align path versions with Cargo.lock" -- adp/Cargo.lock
    fi
  fi
fi
merge=$(git rev-parse HEAD)
git merge-base --is-ancestor "$base" "$merge"
git merge-base --is-ancestor "$head" "$merge"
if ! git diff --quiet "$base" "$merge" -- .github/workflows .github/adp; then
  echo 'Review and install workflow changes separately on the protected base.' >&2
  exit 5
fi
workspace=$(sed -n 's/^version = "\([0-9.]*\)"$/\1/p' Cargo.toml | head -1)
[[ "$workspace" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 6
version=$workspace
if [[ "$src" == v* ]]; then
  version=${src#v}
  # Arke sets ARKE_VERSION at release time. RC Cargo.toml can still name the
  # previous stable version. A final release must match its workspace.
  [[ "$src" == *-rc.* || "$version" == "$workspace" ]] || exit 6
fi
tag=${TAG:-}
if [[ "${MODE:-verify}" == sync ]]; then
  [[ "$tag" == "adp-ci-v$version-0" ]] || exit 6
elif [[ -n "$tag" ]]; then
  [[ "${tag%-*}" == "adp-v$version" && "${tag##*-}" =~ ^[1-9][0-9]*$ ]] || exit 6
fi
git branch adp-verified "$merge"
git bundle create "$RUNNER_TEMP/verified.bundle" refs/heads/adp-verified
{
  echo "base=$base"
  echo "sha=$merge"
  echo "source=$head"
  echo "version=$version"
} >> "$GITHUB_OUTPUT"
echo "Base: $base / candidate: $head / tree under test: $merge"
