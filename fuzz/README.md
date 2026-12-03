# rsext4 fuzzing

English | [中文](README_CN.md)

This directory holds the `cargo fuzz` targets of `rsext4`. All but one hand arbitrary bytes to the parsing and mount paths as disk contents and check that, on a malicious or damaged image, those paths only return errors: no panic, no out-of-bounds access and no endless loop. The other, `power_loss`, takes its bytes as a sequence of operations on a fresh volume.

This directory has its own `[workspace]`, outside the repository workspace, and `cargo xtask` does not build it. It needs a nightly toolchain and `cargo-fuzz` (`cargo install cargo-fuzz`).

The body of each target is a function of the same name in `src/targets.rs`, and the file under `fuzz_targets/` only wraps it in `fuzz_target!`. Another fuzz workspace can run the same targets by depending on this crate (`rsext4-fuzz`) and calling `rsext4_fuzz::targets::<target>`.

## Targets

| Target | Input | Paths covered |
|---|---|---|
| `superblock` | a 1024-byte superblock | decoding, checksum, block size, group count, geometry checks |
| `group_descriptor_table` | a superblock followed by a group descriptor table | decoding each descriptor at the descriptor size and group count the superblock gives |
| `extent_tree` | one extent tree node (the 60 bytes of `i_block` or a whole block) | `ExtentTree::parse_node` |
| `directory_block` | one directory block | the linear entry walk, and the directory block and HTree checksum tails |
| `htree_lookup` | a whole image | after a read-only mount, `lookup_child` of every name in every directory; indexed directories take the HTree lookup |
| `mount_and_walk` | a whole image | a read-only mount, then a bounded walk of directories, metadata, extents, extended attributes and file contents |
| `journal_replay` | a whole image | a read-write mount (replaying the journal when recovery is needed), a read of the root directory, then an unmount |
| `power_loss` | the block size, how the volume commits, then one byte per choice | random file operations through the public interface, with a power loss between any two of them: each loss mounts a copy of the device, and no file may read another file's bytes |

The walks are bounded (at most 512 inodes, and at most 256 KiB read from each file), so no single input can hold up an iteration with a huge image or a directory cycle.

The body of `power_loss` is the model in `../tests/power_loss_fuzz/model.rs`, which the test `../tests/power_loss_fuzz.rs` runs with fixed seeds. The target reads at most 1024 bytes, at most 146 operations, so that one input ends within seconds.

## Seed corpus

```sh
sh make-seeds.sh            # writes ./corpus/<target>/
```

The script uses `mke2fs` (e2fsprogs 1.47 or later) and a fixed time to build a few small images: 1 KiB and 4 KiB blocks, with and without `metadata_csum`, a large directory indexed by `e2fsck -D`, and an image with one committed journal transaction that needs recovery. The seeds of each parser target are cut from these images.

The seeds of `power_loss` are committed under `seeds/power_loss/`: one per block size and way of committing, fifty steps of the generator of the fixed-seed test, and one sequence that failed before fix 29 of `../CHANGES.md`. libFuzzer needs them, since without a seed it starts with inputs of a few bytes, too short for two operations.

## Running

```sh
cargo fuzz run -O mount_and_walk corpus/mount_and_walk -- -max_total_time=600 -max_len=600000
```

The whole-image targets need `-max_len` at least the size of the seed image (the `journal_replay` seed is 3 MiB).

```sh
mkdir -p corpus/power_loss
cargo fuzz run power_loss corpus/power_loss seeds/power_loss -- -max_total_time=600 -max_len=1024
```

A failing `power_loss` input prints its operations before the panic message, and replays the same way each time. With `RSEXT4_POWER_LOSS_TRACE` set, each operation is also printed as it starts, which shows where a run that does not end is:

```sh
RSEXT4_POWER_LOSS_TRACE=1 cargo fuzz run power_loss artifacts/power_loss/<input>
```
