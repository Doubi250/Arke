#!/usr/bin/env bash
# Hermetic tests on a disposable repository. No remote account, token or checkout needed.
set -euo pipefail
script=$(realpath "$(dirname "$0")/prepare.sh")
work=$(mktemp -d "$PWD/adp-test-XXXXXXXX")
[[ "$work" == "$PWD"/adp-test-???????? ]] || exit 1
trap 'cd "$work/.." && rm -rf -- "$work"' EXIT
cd "$work"
unset EXPECTED TAG
export RUNNER_TEMP="$work" GITHUB_OUTPUT="$work/out" SOURCE=adp/integration
git init -q -b adp/stable
git config core.autocrlf false
git config user.name tester
git config user.email test@example.invalid
git remote add origin .
echo 'version = "0.12.3"' > Cargo.toml
git add Cargo.toml
git commit -qm baseline
base=$(git rev-parse HEAD)
git checkout -qb adp/integration
echo 'feature' > feature
git add feature
git commit -qm incoming
head=$(git rev-parse HEAD)
git checkout -q adp/stable
echo independent > stable
git add stable
git commit -qm diverged
stable=$(git rev-parse HEAD)
EXPECTED=$head bash "$script"
merged=$(git rev-parse HEAD)
test "$(git rev-parse "$merged^1")" = "$stable"
test "$(git rev-parse "$merged^2")" = "$head"
test "$(git rev-parse adp/stable)" = "$stable"
git bundle verify verified.bundle
git branch -D adp-verified
bash "$script"
test "$(git rev-parse HEAD)" = "$merged"
git branch -D adp-verified
if EXPECTED=$base bash "$script"; then exit 10; fi
if SOURCE='refs/pull/999' bash "$script"; then exit 11; fi
if TAG=adp-v9.9.9-1 bash "$script"; then exit 12; fi
git checkout -q adp/integration
mkdir -p .github/workflows
echo 'changed' > .github/workflows/gate.yml
git add .github
git commit -qm change-gate
git checkout -q adp/stable
if bash "$script"; then exit 13; fi
git checkout -q adp/integration
echo candidate > Cargo.toml
git commit -qam candidate
git checkout -q adp/stable
echo stable > Cargo.toml
git commit -qam competing
before=$(git rev-parse HEAD)
if bash "$script"; then exit 14; fi
test "$(git rev-parse HEAD)" = "$before"
test -z "$(git status --porcelain --untracked-files=no)"
echo 'Verified clean merge, no-op, version and SHA guards, workflow isolation and abort on conflict.'

# Exercise the full stable/RC path offline. Bind only the remote and the
# historical feature anchor to this disposable repository.
git checkout -qb lock-base
mkdir -p adp
make_lock() {
  cat <<EOF
version = 4

[[package]]
name = "arke-core"
version = "9.8.7"
source = "registry+https://example.invalid/index"
checksum = "fixture"

[[package]]
name = "arke-core"
version = "$1"
dependencies = [
 "arke-formats",
]

[[package]]
name = "arke-formats"
version = "$2"

[[package]]
name = "unrelated"
version = "1.0.0"
EOF
}
echo 'version = "0.13.0"' > Cargo.toml
make_lock 0.13.0 0.13.0 > Cargo.lock
cp Cargo.lock adp/Cargo.lock
git add Cargo.toml Cargo.lock adp/Cargo.lock
git commit -qm 'Local path dependencies'
anchor=$(git rev-parse HEAD)
sed -e 's|^upstream=.*|upstream=.|' -e "s/^  search_fix=.*/  search_fix=$anchor/" "$script" > local-prepare.sh
check_lock() {
  local tag=$1 target=$2 core=$3 formats=$4
  git checkout -q --detach lock-base
  echo 'version = "0.13.1"' > Cargo.toml
  make_lock "$core" "$formats" > Cargo.lock
  git commit -qam "upstream $tag"
  git tag "$tag"
  git checkout -q --detach lock-base
  SOURCE=$tag TARGET=$target bash local-prepare.sh
  cmp Cargo.lock adp/Cargo.lock
  local result
  result=$(git rev-parse HEAD)
  git branch -D adp-verified
  SOURCE=$tag TARGET=$target bash local-prepare.sh
  test "$(git rev-parse HEAD)" = "$result"
  git branch -D adp-verified
}
check_lock v0.13.1-rc.1 adp/preview/0.13.1 0.13.1 0.13.1
check_lock v0.13.1 adp/stable 0.0.0 0.0.0
check_lock v0.13.2-rc.1 adp/preview/0.13.2 0.0.0 0.13.1
for defect in missing duplicate; do
  git checkout -q --detach lock-base
  if [[ "$defect" == missing ]]; then
    tag=v0.13.2
    lock=Cargo.lock
    sed -i 's/name = "arke-formats"/name = "no-formats"/' Cargo.lock
  else
    tag=v0.13.3
    lock=adp/Cargo.lock
    printf '\n[[package]]\nname = "arke-formats"\nversion = "1.0.1"\n' >> adp/Cargo.lock
  fi
  echo "version = \"${tag#v}\"" > Cargo.toml
  git commit -qam "$defect local package"
  git tag "$tag"
  before=$(git rev-parse HEAD:adp/Cargo.lock)
  if SOURCE=$tag TARGET=adp/stable bash local-prepare.sh 2> defect.log; then exit 15; fi
  grep -Fx "$lock: expected one local arke-formats" defect.log
  test "$(git hash-object --path=adp/Cargo.lock adp/Cargo.lock)" = "$before"
  if git show-ref --verify --quiet refs/heads/adp-verified; then exit 16; fi
done
echo 'Verified old, versionless and mixed local crates, registry isolation, no-op and fail-closed lock alignment.'
