#!/bin/sh
# Split rsext4's history out of a clone of rcore-os/tgoskits, as the history this fork merges.
#
#   .github/split-upstream.sh <tgoskits clone> <dev commit>
#
# Prints the split commit on standard output and leaves it in the clone as the branch
# rsext4-upstream. It writes nothing else in the clone and never touches this repository.
#
# Upstream moved the crate from fs/rsext4 to components/fs/rsext4 in b4183d802. `git subtree split`
# follows one path, so a split of the new path starts at that move with a commit that has no parent,
# and git would find no common history with this fork. So this splits the old path up to the move,
# splits the current path, and replays the second history onto the first. Every commit keeps its tree,
# message, author, committer and dates, so a second run gives the same hashes, which is what lets the
# next merge find the commits this fork already holds.
#
# If upstream moves the crate again, this stops at the check that the new history starts at the move.

set -eu

# The parent of b4183d802, the last commit with the old path, and what its split must be.
before_move=886b9e37136c34f831974d390186a04f27803f44
old_path=fs/rsext4
old_split=627185ff1253690e1fdc98baee88bbc6bb4a2c0b
# The move itself. The replay's first commit must hold the crate as of this commit.
move=b4183d802
# The oldest commit of the split that this fork holds.
oldest=359e66d0136c5b6acf44f0f3aba070b5a3457998

die() {
	echo "split-upstream: $*" >&2
	exit 1
}

[ $# -eq 2 ] || die "usage: $0 <tgoskits clone> <dev commit>"
clone=$1
toml=$(dirname "$0")/fork-upstream.toml
path=$(sed -n 's/^path = "\(.*\)"$/\1/p' "$toml")
[ -n "$path" ] || die "no path in $toml"
target=$(git -C "$clone" rev-parse --verify --quiet "$2^{commit}") || die "$clone has no commit $2"
# git subtree writes its progress to standard error; its cache lives in the clone's .git directory.
top=$(git -C "$clone" rev-parse --show-toplevel)
cd "$top"

split=$(git subtree split -q --prefix="$old_path" "$before_move")
[ "$split" = "$old_split" ] || die "$old_path splits to $split, not to $old_split"
git merge-base --is-ancestor "$oldest" "$old_split" || die "$oldest is not in the split of $old_path"

current=$(git subtree split -q --prefix="$path" "$target")
map=$(mktemp -d)
trap 'rm -rf "$map"' EXIT

roots=$(git rev-list --max-parents=0 "$current")
[ "$(git rev-parse "$roots^{tree}")" = "$(git rev-parse "$move:$path")" ] ||
	die "the history of $path does not start at $move"

# $map/<split commit> holds the replayed commit. A parent always comes before its children.
git rev-list --topo-order --reverse "$current" > "$map/list"
while read -r commit; do
	parents=$(git log -1 --format=%P "$commit")
	set --
	if [ -z "$parents" ]; then
		set -- -p "$old_split"
	fi
	for parent in $parents; do
		set -- "$@" -p "$(cat "$map/$parent")"
	done
	git log -1 --format=%B "$commit" > "$map/message"
	GIT_AUTHOR_NAME=$(git log -1 --format=%an "$commit") \
	GIT_AUTHOR_EMAIL=$(git log -1 --format=%ae "$commit") \
	GIT_AUTHOR_DATE=$(git log -1 --date=raw --format=%ad "$commit") \
	GIT_COMMITTER_NAME=$(git log -1 --format=%cn "$commit") \
	GIT_COMMITTER_EMAIL=$(git log -1 --format=%ce "$commit") \
	GIT_COMMITTER_DATE=$(git log -1 --date=raw --format=%cd "$commit") \
		git commit-tree "$commit^{tree}" "$@" -F "$map/message" > "$map/$commit"
done < "$map/list"

replayed=$(cat "$map/$current")
[ "$(git rev-parse "$replayed^{tree}")" = "$(git rev-parse "$target:$path")" ] ||
	die "$replayed does not hold $path as of $target"
git branch -f rsext4-upstream "$replayed" > /dev/null
echo "$replayed"
