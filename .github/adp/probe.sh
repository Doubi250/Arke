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
