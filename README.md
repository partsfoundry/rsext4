# rsext4

[![check](https://github.com/partsfoundry/rsext4/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/partsfoundry/rsext4/actions/workflows/ci.yml?query=branch%3Amain)
[![proofs](https://github.com/partsfoundry/rsext4/actions/workflows/proofs.yml/badge.svg?branch=main)](https://github.com/partsfoundry/rsext4/actions/workflows/proofs.yml?query=branch%3Amain)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/partsfoundry/rsext4#license)
[![minimum Rust version](https://img.shields.io/badge/rust-1.95%2B-blue.svg)](https://github.com/partsfoundry/rsext4/blob/main/Cargo.toml)

A `no_std` ext4 file system in Rust: mount, read, write, format and journal replay over any block
device that implements `BlockIo`.

This repository is a fork of `rsext4`, which lives in
[rcore-os/tgoskits](https://github.com/rcore-os/tgoskits) under `components/fs/rsext4`. It tracks
that directory: it started from the published 0.9.2 release, merges upstream's `dev` branch as a
routine step, and carries fixes upstream has not released yet. Each fix goes upstream as an issue
and a pull request of its own, written to upstream's conventions, and the fork stops carrying it
once upstream releases it. [CHANGES.md](CHANGES.md) lists every file the fork changes, why, and
where each fix stands upstream. The history before the fork is upstream's own, split out of
tgoskits.

[README_CN.md](README_CN.md) is upstream's Chinese README, without its two sections on `ax-sync`,
which this fork does not use.

## EXAMPLES

Format a device, mount it, and write and read one file.
[examples/host_perf.rs](examples/host_perf.rs) runs this sequence and defines `MemoryDevice` (a
`BlockIo` over a byte vector) and `BenchClock` (a fixed clock).

```rust
use core::cell::Cell;
use rsext4::{
    Ext4, FileName, FilePermissions, MkfsOptions, MountOptions, MountServices, MutationContext,
    NoopObserver, format,
};

let device = format(MemoryDevice::new(), BenchClock(Cell::new(1_700_000_000)), MkfsOptions::default())?;
let services = MountServices::new(BenchClock(Cell::new(1_700_000_000)), (), NoopObserver);
let mut filesystem = Ext4::mount(device, services, MountOptions::read_write())?;
let file = filesystem.create_regular_file(
    MutationContext::new(0, 0, 0, 0),
    filesystem.root_inode(),
    FileName::new(b"hello.txt")?,
    FilePermissions::new(0o644)?,
)?;
filesystem.write_inode(file.number, 0, b"hello")?;
let mut buffer = [0; 5];
filesystem.read_inode(file.number, 0, &mut buffer)?;
filesystem.unmount()?;
```

Checksums use the table-driven Castagnoli cyclic redundancy check (CRC32C) code by default, which
runs on any CPU. An environment that can guarantee the CRC32C instructions on every CPU that may
run the crate turns on the hardware path once, before mounting; the documentation of
`enable_hardware_crc32c` names the instructions and where the guarantee can come from.

```rust
// SAFETY: every CPU this program may run on implements the CRC32C instructions.
unsafe { rsext4::crc32c::enable_hardware_crc32c() };
```

A mount that may lose power while it is idle can empty its journal first, so that the next mount
has nothing to replay. The mount stays writable. The superblock keeps the needs-recovery flag until
an unmount or a read-only remount, so `e2fsck` still reports a journal to recover. The device has to
implement `ForkBlockIo`. On a volume without a journal, `prepare_sync_for_checkpoint` returns
`UnsupportedCapability`, and `sync` alone is enough.

```rust
filesystem.sync()?;
let mut commit = filesystem.prepare_sync_for_checkpoint()?.execute();
filesystem.finish_sync(&mut commit)?;
let mut checkpoint = filesystem.prepare_writeback_checkpoint()?.execute();
filesystem.finish_sync(&mut checkpoint)?;
```

## What is proven

Nine Kani harnesses prove the on-disk parsers, each for every input up to the bound it states:

- decoding a superblock, a group descriptor, an extent header, extent or extent index, or a
  directory entry never panics and reads only inside the slice it receives;
- the group descriptor decode accepts exactly the record sizes ext4 defines;
- an extent tree node holds no more entries than fit after its header;
- a directory block walk ends, and every entry it yields lies inside its record and its block;
- a 24-byte directory block that holds two 12-byte records, each with a nonzero inode number and
  a one-byte name, yields both, at offsets 0 and 12, and then ends;
- the one-byte step of the software CRC32C, and every entry of its slicing tables, equal the
  bitwise definition.

Each harness sits in a `kani_proofs` module beside the code it proves, behind `#[cfg(kani)]`,
and each has a patch in [falsifications/](falsifications/) that breaks the property and must turn
the harness red. "Running the proofs" below says how to run them. The bounds are small (24 bytes for the directory and
extent tree walks, 128 for the group descriptor), so a defect that needs a longer input is not
ruled out.

## Building and testing

```sh
cargo build
cargo test --all-features
rustup target add aarch64-unknown-none-softfloat riscv64imac-unknown-none-elf x86_64-unknown-none
cargo build --lib --target aarch64-unknown-none-softfloat
cargo build --lib --target riscv64imac-unknown-none-elf
cargo build --lib --target x86_64-unknown-none
```

Some tests format images with `mke2fs` and check them with `e2fsck`, so they need e2fsprogs 1.47
or newer on the path. Most Linux distributions ship it as the `e2fsprogs` package; on macOS,
`brew install e2fsprogs` installs it outside the default path. The fuzz targets are in `fuzz/`, and [fuzz/README.md](fuzz/README.md)
says how to build their seed corpus and run them. The stand-alone fixture in [fixtures/lock-provider/README.md](fixtures/lock-provider/README.md)
depends only on `rsext4`, and its README gives the commands to link and run the stand-alone program.

### Running the proofs

Install Kani first: run `cargo install --locked kani-verifier --version 0.68.0`, then
`cargo kani setup`. Setup downloads a model checker and the Rust toolchain that Kani pins, so it
needs network access, and `cargo install` compiles Kani from source. Then run every harness:

```sh
cargo kani
```

The nine harnesses take about five minutes on a shared 80-core x86_64 host. Four of them take
most of it: `superblock_decode_reads_only_its_record` (about 132 seconds),
`extent_node_parse_is_total` (about 88), `directory_block_walk_ends_inside_its_block` (about 60)
and `directory_block_yields_two_twelve_byte_records` (about 13). The other five take a few seconds
each. To run one harness, give its full path, because
`--exact` refuses a bare name:

```sh
cargo kani --harness entries::kani_proofs::directory_entry_parse_is_total --exact
```

The full path of each harness is its patch's file name in `falsifications/` without `.patch`, with
each `.` read as `::`.

A passing run prints lines that look alarming and mean nothing. They are the `use of an unstable
feature` warning, the `Found the following unsupported constructs` warning, checks marked
`unreachable`, and many `aborting path on assume(false)` lines, which are paths Kani discards on
purpose. The answer is the last line,
`Complete - 9 successfully verified harnesses, 0 failures, 9 total.`, and `cargo kani` exits 0.

### Running one falsification patch

Each file in `falsifications/` applies a small defect that turns its harness red. Apply one,
confirm the proof fails, then undo it with the same patch reversed:

```sh
patch -p1 --no-backup-if-mismatch < falsifications/entries.kani_proofs.directory_entry_parse_is_total.patch
cargo kani --harness entries::kani_proofs::directory_entry_parse_is_total --exact
patch -R -p1 --no-backup-if-mismatch < falsifications/entries.kani_proofs.directory_entry_parse_is_total.patch
```

The failing run prints a placeholder for the failed slice index.

```text
Failed Checks: This is a placeholder message; Kani doesn't support message formatted at runtime
```

Kani prints that line for a message built at runtime. Then it prints `VERIFICATION:- FAILED` and
ends with `Complete - 0 successfully verified harnesses, 1 failures, 1 total.`, and `cargo kani`
exits 1. Each patch's opening lines name the check it expects to fail.

## BUGS

- `Ext4::mount` refuses, with `UnsupportedFeature`, an image that sets an incompatible feature
  outside the set in [src/superblock/features.rs](src/superblock/features.rs). Of the features
  ext4 defines, that refuses `inline_data`, `meta_bg`, `large_dir`, `ea_inode`, `encrypt`,
  `journal_dev`, `dirdata` and `compression`. A read-only compatible feature outside its set, such
  as `bigalloc`, `quota` or `verity`, refuses a read-write mount and allows a read-only one. A
  journal on a separate device is refused with `UnsupportedCapability`.
- `read_file` reads a whole file into one buffer, holes included, up to the bound its caller
  passes. On a host whose allocator overcommits, the allocator can grant a reservation within that
  bound and run out of memory only when the read fills it; the caller's bound is the control.
  `read_inode_data_into` reads a range into a caller's buffer instead.
- The aarch64 hardware CRC32C path is little-endian only. On big-endian aarch64 the crate has only
  the table-driven path, and `enable_hardware_crc32c` has no effect, as on an architecture with no
  hardware path.
- `punch_hole_inode` needs free blocks when the hole lies inside one extent and the extent tree has
  no room for one more: at most one block for each level of the tree, and one more. Without them it
  returns `NoSpace` and removes nothing. A block range that the same call zeroed at either end of
  the hole stays zeroed.
- Zeroing a range or punching a hole that starts or ends inside a block zeroes that partial block in
  the data cache, and only a sync makes those zeros durable. With the default private data cache, a
  commit such as `prepare_writeback_progress` does not write that cache back. A power loss after it
  can leave the file's own old bytes in the partial blocks, while the whole blocks of the range read
  as zeros. Linux 7.1 and later behave the same.
- A checkpoint writes each journaled block to its home location with a device write of its own,
  where a commit writes each contiguous run of its log blocks in one. Home blocks are scattered more
  often than log blocks, but a checkpoint of many transactions still makes one device request per
  block before its flush.
- A mount keeps the journal inode, not a list of the journal's blocks. It looks a logical block up
  in the inode's extent tree or indirect blocks when the run it last found does not hold it, as
  Linux does through `bmap`. A lookup reads the device directly, not through the block cache. A
  block-mapped journal, as `mke2fs -t ext3` lays it out, therefore costs one to three device reads
  of its indirect blocks each time a commit or replay crosses one of them. While it mounts, and
  again after replay, the mount walks the journal once and holds one entry for each physically
  discontiguous run, to refuse a device block the journal names twice. With block validity on, the
  system zones keep those entries until unmount, as Linux's do.
- `Ext4FileSystem::free_block` refuses a block whose bit is already clear, with `Corrupted`. Every
  operation in the crate that frees blocks runs inside a metadata transaction, so a refusal rolls
  the operation back. A legacy (indirect-block) truncate or punch validates the inode's tree without
  keeping a set of its physical blocks, which keeps the removal's memory bounded (#211). It refuses
  a tree that maps one block twice inside the range at the step that would free it a second time,
  after earlier steps have committed. A block mapped once inside the range and once outside it
  leaves with the removal while the other mapping still uses it. A later free through that mapping
  fails, unless an allocation in between took the block: then its bit reads set, and the stale free
  releases the new owner's block. Only a map of which inode owns each block would catch that, and
  Linux and FreeBSD keep none either. Delete keeps the set and refuses such a tree.
- Delete refuses an extent file whose extents map one block twice, before the reap frees
  anything. A file of more than 1,024 extents and tree nodes loses its mappings in steps, and that
  path checks its extents against the tree's nodes but not against each other. A block two of
  its extents share meets the `free_block` refusal at its second free, after earlier steps have
  committed, and the inode stays orphaned with part of its blocks freed.
- A detached write (`prepare_inode_write`) that covers an initialized block clears the file's
  set-user-ID and set-group-ID bits at preparation, and again when `finish_inode_write` succeeds. If a
  caller sets the bits while the write is pending and the write then fails or its receipt is discarded,
  the bits stay set, though an earlier block can hold the new bytes. A caller that sets them in that
  window clears them itself after a failed or discarded write.
- `ExtentTree::remove_extent` frees blocks without a metadata transaction of its own. If it fails
  part way, including at a refused free, the blocks it freed before the failure stay freed. The
  crate's own truncate, punch and collapse call it inside a transaction; a caller that uses it
  directly has to do the same.
- The crate's names, comments and documentation follow upstream's conventions, not those of the
  other crates that share these workflows, because a change written to upstream's conventions can go
  upstream unchanged.
- The crate needs 64-bit atomic operations: `src/jbd2/journal_map.rs` keeps the journal's last
  run in two `AtomicU64` values. A bare-metal 32-bit target without them, such as
  `riscv32imac-unknown-none-elf`, does not build. The crate's tests pass on
  `i686-unknown-linux-musl`, a 32-bit target that has them.

## Minimum Rust version

Rust 1.95. To check it, run:

```sh
rustup toolchain install 1.95 --profile minimal
rustup target add --toolchain 1.95 aarch64-unknown-none-softfloat riscv64imac-unknown-none-elf x86_64-unknown-none
cargo +1.95 test --all-features
```

then the bare-metal builds above with `+1.95`.

## License

Licensed under the Apache License, Version 2.0 ([LICENSE](LICENSE)), as upstream licenses it.
