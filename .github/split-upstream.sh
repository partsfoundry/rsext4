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
# next merge find the commits this fork already holds. The script checks that it did: the newest split
# commit in this repository's HEAD must hold the crate as of the commit in fork-upstream.toml.
#
# It needs git 2.54.0 or later. Before that, `git subtree split` refuses a path that is not checked
# out, and the old path never is.
#
# If upstream moves the crate again, this stops at the check that the new history starts at the move.

set -eu

# The parent of b4183d802, the last commit with the old path, and what its split must be.
before_move=886b9e37136c34f831974d390186a04f27803f44
old_path=fs/rsext4
old_split=627185ff1253690e1fdc98baee88bbc6bb4a2c0b
# The move itself. The replay's first commit must hold the crate as of this commit.
move=b4183d8022c5a833bd2500a6bbfe685616db04c0

die() {
	echo "split-upstream: $*" >&2
	exit 1
}

[ $# -eq 2 ] || die "usage: $0 <tgoskits clone> <dev commit>"
version=$(git version | sed 's/^git version \([0-9]*\.[0-9]*\).*/\1/')
if [ "${version%.*}" -lt 2 ] || { [ "${version%.*}" -eq 2 ] && [ "${version#*.}" -lt 54 ]; }; then
	die "needs git 2.54.0 or later, this is $(git version)"
fi
clone=$1
fork=$(cd "$(dirname "$0")/.." && pwd)
toml=$fork/.github/fork-upstream.toml
path=$(sed -n 's/^path = "\(.*\)"$/\1/p' "$toml")
[ -n "$path" ] || die "no path in $toml"
tracked=$(sed -n 's/^commit = "\(.*\)"$/\1/p' "$toml")
[ -n "$tracked" ] || die "no commit in $toml"
target=$(git -C "$clone" rev-parse --verify --quiet "$2^{commit}") || die "$clone has no commit $2"
# git subtree writes its progress to standard error; its cache lives in the clone's .git directory.
top=$(git -C "$clone" rev-parse --show-toplevel)
cd "$top"

split=$(git subtree split -q --prefix="$old_path" "$before_move")
[ "$split" = "$old_split" ] || die "$old_path splits to $split, not to $old_split"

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

# The newest replayed commit that this repository holds is where the next merge starts from.
git -C "$fork" rev-list HEAD > "$map/fork"
held=$(git rev-list --topo-order "$replayed" | grep -F -x -m 1 -f "$map/fork") ||
	die "$fork holds no commit of $replayed"
[ "$(git rev-parse "$held^{tree}")" = "$(git rev-parse "$tracked:$path")" ] ||
	die "$held, the newest split commit in $fork, does not hold $path as of $tracked"

git branch -f rsext4-upstream "$replayed" > /dev/null
echo "$replayed"
