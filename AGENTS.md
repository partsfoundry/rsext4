# Working in this repository

This repository is a fork of `rsext4` from rcore-os/tgoskits (`components/fs/rsext4`). Read
[CONTRIBUTING.md](CONTRIBUTING.md) for what the gates ask of a change and [CHANGES.md](CHANGES.md)
for every file the fork changes and where each fix stands upstream. This file holds the rules for
working in the fork: fork work comes first, and upstream `dev` is merged in as a routine step.

## Fork work comes first

- A fix lands here first, through a pull request of this repository and its gates. Only then is it
  carried to tgoskits `dev`, as an issue and a pull request of its own, written to upstream's
  conventions.
- An answer to an upstream review lands here first too: change the fork, pass the gates, merge,
  then update the upstream pull request to match.
- The upstream pull request is a copy of the fork's change, never the other way round. CHANGES.md
  names the upstream issue and pull request for each fix and says whether upstream has merged it.
- Never push to rcore-os/tgoskits. An upstream pull request comes from a fork of tgoskits.

## Five upstream pull requests at a time

`rcore-os/tgoskits` sets GitHub's limit on how many pull requests a user without write access may
have open at once. The limit was measured on 2026-12-15 as five. A sixth is refused when it is
created, and a slot frees only when one is merged or closed. `gh pr create` reports that refusal as
`GraphQL: ... does not have the correct permissions to execute CreatePullRequest`, which is the limit
and not a credential problem ([cli/cli#14874](https://github.com/cli/cli/issues/14874)); the
repository's web compare page names the limit instead.

- The setting cannot be read from here:
  `GET /repos/rcore-os/tgoskits/interaction-limits/pulls/creation-cap` answers 403 without admin
  rights, so whether a draft counts towards it is unknown. Do not hold upstream work in a draft to
  stay under five. Marking a draft ready counts it, and is refused while the limit is reached, so a
  slot given back that way costs closing another pull request.
- A stack costs one slot per branch. Three pull requests for one change that merges front to back
  leave two slots for everything else; keep a stack to two links, and open the next link after the
  first merges.
- A pull request the review bot blocks costs a slot too. A large fix whose upstream issue the
  maintainer has not accepted is refused for that reason alone, so five of them waiting on one
  maintainer leave nothing else open. Confirm the issue is accepted before the branch takes a slot.
- The limit is per repository. Work in this fork, and in any other repository, is unaffected.

## Merging upstream `dev`

The fork's history is a subtree split of the crate's directory in tgoskits, so upstream's commits
are merged in as the split makes them, never squashed or rebased. `.github/fork-upstream.toml` names
that directory and the upstream commit the fork tracks; the sync moves the commit forward. Upstream
moved the crate from `fs/rsext4` to `components/fs/rsext4` in `b4183d802`. `git subtree split` does
not follow a move, so `.github/split-upstream.sh` splits both directories and replays the second
history onto the first, with every tree, message, author and date kept. The `upstream sync` workflow
(`.github/workflows/upstream-sync.yml`) does steps 1 and 2 every week and opens a draft pull request
when the merge is clean, or an issue naming the conflicting files when it is not. Steps 3 to 6 are
always done by hand.

1. Split upstream. In a clone of rcore-os/tgoskits with `origin` pointing at it:

   ```sh
   git -C <path to the tgoskits clone> fetch origin dev
   .github/split-upstream.sh <path to the tgoskits clone> origin/dev
   ```

   Run the second command from this repository, with git 2.54.0 or later. It leaves the split in the
   clone as the branch `rsext4-upstream` and prints its commit. The split is deterministic: it
   reproduces the upstream commits this fork already holds. The script checks that the newest of them
   in `HEAD` holds the crate as of the commit in `.github/fork-upstream.toml`, and that the result
   holds the crate as upstream has it. If a check fails, the split is not the fork's history; stop
   and find out why before merging anything. If upstream moves the crate again, change `path`
   in `.github/fork-upstream.toml` and teach the script that move.

2. Merge it. In this repository, on a new branch from `origin/main`:

   ```sh
   git fetch <path to the tgoskits clone> rsext4-upstream
   git merge --no-ff FETCH_HEAD -m "Merge upstream tgoskits dev at <upstream commit> (components/fs/rsext4)"
   ```

   Here `<upstream commit>` is the tgoskits `dev` commit that was split, not the split commit.
   Never rebase, squash or cherry-pick upstream's commits: the next split must find them here.

3. Resolve conflicts by this rule:
   - A fix of ours that upstream has merged takes upstream's version, unless this fork holds a
     later fix to the same lines; then the later fix stays and its CHANGES.md row says so.
     `gh pr list -R rcore-os/tgoskits --author <our account> --state merged` lists them.
   - A fix upstream has not merged, and a change listed under "Changes only this fork needs" in
     CHANGES.md, stay, applied to upstream's new code: among them the literal `Cargo.toml` keys and
     version, `spinning_top` in place of `ax-sync`, the Miri gates, the Kani harnesses in
     `proofs.rs` and their falsification patches, the removed workflows and the added license
     file.
   - Anything else takes upstream's version.
   - A new upstream test module gets the Miri gate the other test modules carry, unless it reaches
     unsafe code or stays cheap under Miri (no file system image). Run `cargo +nightly miri test` to
     see that the tests build and how long they take; the `weekly / miri` job ends at 60 minutes.
   - A new dependency in upstream's `Cargo.toml` is added here too, and holds the pull request
     until a maintainer approves it, as CONTRIBUTING.md says.

4. Update the records in the same pull request:
   - `.github/fork-upstream.toml`: `commit` is the `dev` commit that was split.
   - CHANGES.md: the opening paragraph names that commit. A fix upstream has merged moves to say
     so, with the upstream commit; once upstream releases it, the fork stops carrying it. A row
     whose files upstream renamed names the new files.
   - The exemption files under `.github/` (file length, function length, acronyms, coverage) list
     upstream code at its measured size; an entry for code upstream changed is updated to the new
     measure, and one for code that is gone is removed. An entry whose file also holds code of the
     fork names that code in its reason. New upstream code under the coverage floor is exempted at
     its measured figure in a commit of its own, and the pull request says so.

5. Run the gates before opening the pull request:

   ```sh
   cargo fmt --all -- --check
   cargo clippy --all-targets --all-features
   cargo test
   cargo test --no-default-features
   cargo build --target aarch64-unknown-none-softfloat
   cargo build --target riscv64imac-unknown-none-elf
   cargo build --target x86_64-unknown-none
   cargo kani
   cargo +nightly miri test
   cargo +<rust-version> test --all-features
   ```

   An upstream change that breaks a gate is reported in the pull request, with the change that
   fixes it in a commit of its own; a gate is never weakened to let the merge through.

6. Open the pull request against `main`. Its description names the upstream commit, the
   conflicts and how each was resolved, and the gate results.

## The fork is not published

The fork is not published to crates.io: `Cargo.toml` sets `publish = false`, and the repository
carries no release workflow. Users pin a commit of this repository.
