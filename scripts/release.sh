#!/usr/bin/env bash
# Opens the pull request that releases dizzi VERSION.
#
#   scripts/release.sh 0.0.8
#
# It branches from origin/main (never from a feature branch, so the bump
# cannot be stranded on a branch that merges elsewhere), sets the version
# in Cargo.toml and Cargo.lock, and opens the PR. Merging it is the
# release: .github/workflows/auto-release.yml publishes to GitHub,
# Homebrew and npm once ci passes on main.
set -euo pipefail

version=${1:?usage: scripts/release.sh VERSION (for example 0.0.8)}
if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
  echo "not a version: $version" >&2; exit 2
fi
cd "$(git rev-parse --show-toplevel)"
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  echo "commit or stash your changes first" >&2; exit 1
fi

git fetch -q origin main --tags
current=$(git show origin/main:Cargo.toml | sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p')
if [ "$current" = "$version" ]; then
  echo "main is already at $version" >&2; exit 1
fi
if git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
  echo "v$version is already tagged" >&2; exit 1
fi

branch="release/$version"
git switch -c "$branch" origin/main
sed -i.bak "/^\[workspace\.package\]/,/^\[/s/^version = \".*\"$/version = \"$version\"/" Cargo.toml
rm Cargo.toml.bak
cargo update --workspace --quiet
if git diff --quiet -- Cargo.toml; then
  echo "Cargo.toml did not change; is the version under [workspace.package]?" >&2; exit 1
fi

git commit -q -am "Release $version" -m "Merging this releases v$version (auto-release.yml), bumped from $current."
git push -q -u origin "$branch"
gh pr create --base main --head "$branch" --title "Release $version" \
  --body "Bumps the version from $current to $version. Merging releases v$version to GitHub, Homebrew and npm once ci passes on main (.github/workflows/auto-release.yml)."
