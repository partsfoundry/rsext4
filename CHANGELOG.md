# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- A writable mount and a read-write remount clear `EXT4_VALID_FS` in the superblock only when no
  journal is in use, as Linux does. Before, every writable mount cleared it, so after a power loss
  `e2fsck -p` checked the whole volume in addition to replaying the journal. A reader that took
  the clear flag as the mark of a mounted volume must read `RECOVER` on a journaled one.

- `Ext4FileSystem::free_block` refuses a block whose bit is already clear in its group's block
  bitmap, with `Ext4ErrorKind::Corrupted` and the operation `free_block:already_free`, and changes
  no free count. Through 0.9.2 it returned `Ok(())` for such a block. A second free of one block
  means the block is mapped twice, and accepting it let the next allocation give the block to a
  second owner. The crate's file operations free inside a metadata transaction, so a refused free
  rolls the whole operation back. An extent removal, a range shift, a delete or an extended
  attribute change that reaches a block already free now fails with `Corrupted` and leaves the
  image as it was. `ExtentTree::remove_extent` has no transaction of its own, so the blocks it
  freed before the refusal stay freed unless its caller wraps it. A caller of `free_block` that
  relied on the old answer has to handle the error. The check reads only the bitmap. A block freed
  through one mapping, allocated again and then freed through a stale mapping still goes back to
  the free pool.

- Deleting a file whose extents map one block more than once fails with
  `Ext4ErrorKind::Corrupted` and the operation `inode:owned_block_overlap`, and the reap frees
  nothing. Through 0.9.2 the reap dropped a run that repeated another exactly and freed the rest,
  so two extents that partly overlapped freed their shared blocks twice. The unlink still
  commits, and the inode stays on the orphan list for `e2fsck`.

- `InodeMetadataUpdate` has a new public field `ctime: Option<Ext4TimeSpec>`, so a struct literal
  that names every field no longer compiles without it. `None` advances `ctime` to the filesystem
  clock when another field is set, and leaves the inode unchanged when all fields are `None`.
  `Some(Ext4TimeSpec::Omit)` preserves the existing `ctime`. `Some(Ext4TimeSpec::Now)` advances
  `ctime` even when all other fields are `None`. `Some(Ext4TimeSpec::Set(ts))` stores `ts`
  explicitly.

- Preallocation and `ZERO_RANGE` now clear the set-ID bits and advance the modification and change
  times once, before they allocate a block or change any data or size. A call that then fails leaves
  no changed data under the old bits and times. They do so too when the range is already mapped
  inside the file size, where they left the bits and times alone before. A content change now
  clears both the set-user-ID and set-group-ID bits of a regular file. Before, it cleared the
  set-group-ID bit only on an executable file. Non-regular inodes keep both bits. A write that
  covers only holes or unwritten blocks now changes the bits and times when it completes, and no
  longer when it allocates.

### Removed

- `Ext4::freeze`, `Ext4::is_frozen` and `FreezeOutcome`, which no release carried. A read-only
  remount writes the clean superblock that `freeze` wrote. To empty the journal of a mount that
  stays writable, call `sync`, then `prepare_sync_for_checkpoint` and `prepare_writeback_checkpoint`,
  as the README shows. That sequence leaves `RECOVER` set.

### Fixed

- A write that covers part of a block, into a hole or an unwritten extent of a file, no longer shows
  the old contents of the disk block after a power loss. With the default private data cache, the
  blocks of such a write stayed in memory while a commit could already mark them written. They now
  reach the device before that, as the blocks of a write of whole blocks did.
- A reap, truncate, unlink or rename that walks an orphan list longer than the inode cache no longer
  fails with `NoSpace` at `jbd2:handle_credits` when the inode cache holds dirty inodes. The reads
  the filesystem itself makes no longer write another cached inode out, and a changed inode is
  written through when the cache is full of dirty ones. `InodeCache::get_or_load` keeps its behavior.
- A write through `write_inode`, or a detached write through `prepare_inode_write`, that changes a
  mapped block in place now clears the file's set-user-ID and set-group-ID bits and advances its
  modification and change times before the first such write. A later block that fails therefore no
  longer leaves new bytes under the old bits. A detached write does this at preparation when it covers
  an initialized block. If a caller sets the bits again while that write is pending, a successful
  completion clears them without advancing the times, and a failed write leaves them set. A detached
  write that covers only unwritten blocks still changes the bits and times at completion.

## [0.9.2](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.9.1...rsext4-v0.9.2) - 2026-09-21

### Other

- *(rsext4)* batch mkfs metadata zeroing ([#2452](https://github.com/rcore-os/tgoskits/pull/2452))

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.9.0...rsext4-v0.9.1) - 2026-09-18

### Fixed

- *(rsext4)* preserve indexed directory and freed inode consistency ([#2447](https://github.com/rcore-os/tgoskits/pull/2447))

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.8.1...rsext4-v0.9.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))
- *(rsext4)* retain recovery state after writable journal replay ([#2298](https://github.com/rcore-os/tgoskits/pull/2298))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))
- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

### Added

- Add Linux-compatible signed and unsigned legacy, half-MD4, and TEA directory
  hashes with typed major/minor results and checked HTree root/index parsing.
- Add Linux-compatible one-block linear-to-HTree conversion, leaf insertion and
  splitting, collision separator encoding, root promotion, internal-node
  splitting, leaf-only indexed deletion, checksums, and transactional rollback
  across directory, index, inode, and allocation metadata.
- Add typed extent preallocation with Linux-compatible unwritten extent encoding,
  `KEEP_SIZE`, partial-write conversion, remount, and e2fsck coverage.
- Add typed `ZERO_RANGE` and `PUNCH_HOLE` operations for extent-backed files,
  finite legacy-indirect hole punching, and unwritten-aware truncate cleanup.
- Add cluster-aligned `COLLAPSE_RANGE` and `INSERT_RANGE` extent transforms with
  dynamic block-size, multi-leaf, unwritten-state, remount, and e2fsck coverage.
- Add typed inode extent inspection for extent and legacy mappings, including
  sparse, unwritten, directory, bounded, inline/external xattr, and dynamic
  block-size coverage.
- Add typed inode-number extended-attribute operations with checked inline and
  external-block codecs, Linux hashes/checksums, create/replace policy, and
  dynamic block-size Linux-image coverage.
- Add a durable external-xattr benchmark workload and report its final
  Linux/dev comparison without retaining development-only raw samples.
- Add typed user-visible inode flags and project identifiers to the owned core
  metadata DTOs without exposing the on-disk inode representation.
- Add typed linear/HTree directory cursors, bounded hash-range leaf
  enumeration, Linux 64-bit directory-cookie encoding, private collision
  continuation, and a machine-readable HTree readdir benchmark workload.
- Add a persistent directory change attribute to the stable inode DTO and bind
  private VFS directory continuation state to the observed value.
- Add Linux-style per-open HTree hash-range caching behind an opaque directory
  reader, with mutation invalidation and VFS/Starry open-description ownership.

### Removed

- Remove the fabricated inode-only HTree root metadata query; hash version and
  depth now come exclusively from the checked on-disk root block.
- Remove the public HTree parser/manager module; wire structures and lookup
  state are private core implementation details.
- Remove the non-Linux `set_symlink_target` mutation; symbolic-link targets are
  now supplied only as part of atomic inode creation or inode replacement.
- Remove misspelled compatibility entry points and replace the misspelled
  `BlcokGroupLayout` type and pluralized layout fields with the canonical
  `BlockGroupLayout` API.
- Remove the descriptor-style `OpenFile/open/read_at/write_at/lseek` API, the
  redundant `mv`/`rename_with_options` aliases, and unused crypto/key mount
  provider placeholders; callers now use inode-owned operations and one typed
  rename entry point directly.
- Remove prefix-only group-descriptor checksum methods; checksum ownership now
  stays inside full-record mount and persistence paths.
- Rename the misspelled `JournalSuperBllockS` disk type to
  `JournalSuperBlock` without a compatibility alias.

### Fixed

- Validate HTree root and internal-node geometry, count/limit headers, entry
  ordering, logical block ranges, cycles, and index/data checksums before lookup,
  including mandatory directory-entry tails on metadata-checksummed leaf blocks.
- Preserve all 28 logical block bits in HTree index entries and decode Linux's
  compact directory record lengths when checking large index blocks.
- Use the HTree hash-space EOF for indexed-directory `SEEK_END` while retaining
  byte-size endpoints for linear directories through a typed VFS capability.
- Increment the ext4 on-disk inode version for directory entry mutations and
  discard stale HTree collision continuation after concurrent changes.
- Follow Linux HTree collision continuations across leaf and parent-index
  boundaries, preserve continuation I/O errors, and report the true byte offset
  of matched directory entries.
- Return owned HTree lookup results instead of extending cache borrows to
  `'static`, and limit linear fallback to Linux-style bad-index errors while
  preserving I/O and checksum failures.
- Reject invalid default directory-hash versions during feature negotiation and
  persist an unambiguous signed-byte policy on writable indexed filesystems.
- Reuse the current Linux-style JBD2 owner for nested metadata helpers without
  reserving a second credit budget, while rolling back only a failed nested
  scope and keeping the outer handle usable.
- Restore filesystem metadata caches and allocation counters when an xattr
  journal handle aborts, and queue its inode, bitmap, group descriptor, and
  superblock images under one bounded transaction.
- Prevent dirty journal-owned metadata buffers from reaching home blocks before
  commit or while rolling back a failed handle.
- Preserve unmodeled inline-xattr bytes across inode-cache mutations and include
  the complete raw inode record in metadata checksums.
- Preserve extent allocation and inode block accounting when publishing an
  updated external extent leaf fails during removal.
- Replay JBD2 in scan, revoke, and replay passes so a later transaction can
  revoke an earlier transaction's logged payload without hiding newer data.
- Create the internal journal explicitly during mkfs, and reject missing,
  unlinked, non-regular, or encrypted journal inodes on mount instead of
  repairing them.
- Reject ambiguous internal/external journal declarations before mount
  mutation, and report an external-only journal as a missing injected device
  capability instead of silently using the filesystem device.
- Copy only metadata payloads touched by a transaction while retaining complete
  rollback ownership for allocator, bitmap, inode, and superblock state.
- Restore physical metadata preimages when a journal-disabled transaction
  fails, including shared external-xattr COW allocation and inode state.
- Reject short inode records and invalid `i_extra_isize` values with typed
  corruption errors before the inode cache decodes any on-disk fields.
- Validate Linux group-descriptor sizes before decoding, use 32-byte strides
  without `64bit`, and preserve/checksum extension bytes through byte 1024.
- Decode and encode JBD2 superblocks through checked 1024-byte prefixes and
  accept Linux V1 journals without interpreting their V2-only extension area.
- Publish hard-link target and parent inode records together with the directory
  metadata block under one bounded transaction, restoring disk and cache state
  when directory publication fails.
- Keep directory-growth block bitmaps, group descriptors, the superblock, and
  extent metadata inside the Linux-sized hard-link transaction boundary.
- Publish unlink and empty-directory removal atomically with parent/target
  inode updates and the classic orphan head under Linux-sized transactions.
- Reclaim orphaned inodes under Linux-sized truncate credits while atomically
  persisting block/inode bitmaps, group counters, orphan links, and checksums.
- Create regular, special, symlink, and directory inodes under one Linux-sized
  namespace transaction with ordered payload publication and full cache undo.
- Write and replay one JBD2 transaction across multiple descriptor blocks while
  accounting descriptor overhead in journal-ring credit reservations.
- Publish replace and exchange rename operations atomically across both names,
  parent links, directory parent records, target links, and orphan state.
- Keep ext4 directory names as raw bytes through VFS and commit Starry/ArceOS
  open-directory positions only after the corresponding output record succeeds.

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.8.0...rsext4-v0.8.1) - 2026-08-27

### Added

- *(ax-fs-ng)* add shared block cache between block and filesystem layers ([#2171](https://github.com/rcore-os/tgoskits/pull/2171))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.8...rsext4-v0.8.0) - 2026-08-20

### Fixed

- *(rsext4)* reject empty internal extent nodes ([#1968](https://github.com/rcore-os/tgoskits/pull/1968))
- *(rsext4)* propagate journal I/O failures without panicking ([#1967](https://github.com/rcore-os/tgoskits/pull/1967))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.7.8](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.7...rsext4-v0.7.8) - 2026-08-09

### Fixed

- *(axvisor)* correct shell filesystem command handling ([#1616](https://github.com/rcore-os/tgoskits/pull/1616))
- *(rsext4)* fix misspelled public API names in rsext4 ([#1881](https://github.com/rcore-os/tgoskits/pull/1881))

### Other

- *(repo)* move filesystem crates to fs/ directory ([#1867](https://github.com/rcore-os/tgoskits/pull/1867))

## [0.7.7](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.6...rsext4-v0.7.7) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.7.6](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.5...rsext4-v0.7.6) - 2026-07-23

### Added

- *(starry)* run x86_64 self-build through the Starry app ([#1076](https://github.com/rcore-os/tgoskits/pull/1076))

## [0.7.5](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.4...rsext4-v0.7.5) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.7.4](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.3...rsext4-v0.7.4) - 2026-07-07

### Added

- *(starry)* add nix test (no sandbox currently) and kernel regression suite ([#1125](https://github.com/rcore-os/tgoskits/pull/1125))

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.2...rsext4-v0.7.3) - 2026-07-02

### Other

- updated the following local packages: ax-kspin

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.1...rsext4-v0.7.2) - 2026-06-23

### Other

- updated the following local packages: ax-kspin

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.7.0...rsext4-v0.7.1) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.6.0...rsext4-v0.7.0) - 2026-06-11

### Fixed

- fix typos in code and comments across the codebase ([#1206](https://github.com/rcore-os/tgoskits/pull/1206))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.5.0...rsext4-v0.6.0) - 2026-06-09

### Added

- *(rsext4)* fine-grained locking for SMP scalability ([#1057](https://github.com/rcore-os/tgoskits/pull/1057))
- *(vfs)* pass uid/gid through creation path to filesystem nodes ([#1097](https://github.com/rcore-os/tgoskits/pull/1097))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.4.1...rsext4-v0.5.0) - 2026-06-03

### Added

- *(rsext4)* replace single-block cache with multi-entry clock LRU (CACHE_ENTRIES=4, 16 KiB) ([#971](https://github.com/rcore-os/tgoskits/pull/971))
- *(starry)* add SG2002 board boot support ([#834](https://github.com/rcore-os/tgoskits/pull/834))

### Fixed

- *(rsext4)* use physical byte offset in readdir to fix rm -rf skipping entries ([#1001](https://github.com/rcore-os/tgoskits/pull/1001))
- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))
- *(rsext4)* rmdir returns ENOTEMPTY on non-empty dirs, rename rejects cross-type overwrites ([#854](https://github.com/rcore-os/tgoskits/pull/854))

### Other

- *(ci)* bump Rust toolchain to nightly-2026-05-28 and fix clippy ([#1027](https://github.com/rcore-os/tgoskits/pull/1027))
- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))
- Refactor journal recovery and partition scanning logic ([#927](https://github.com/rcore-os/tgoskits/pull/927))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.4.0...rsext4-v0.4.1) - 2026-05-22

### Fixed

- *(repo)* improve rsext4 recovery mount and Axvisor board CI ([#830](https://github.com/rcore-os/tgoskits/pull/830))
- *(rsext4)* preserve directory inode generation ([#828](https://github.com/rcore-os/tgoskits/pull/828))
- *(axfs-ng-vfs)* allow file rename into child dirs and fix ext4 dentry delete ([#807](https://github.com/rcore-os/tgoskits/pull/807))

### Other

- Revert " fix(repo): improve rsext4 recovery mount and Axvisor board CI ([#830](https://github.com/rcore-os/tgoskits/pull/830))" ([#838](https://github.com/rcore-os/tgoskits/pull/838))

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.3.7...rsext4-v0.4.0) - 2026-05-15

### Fixed

- *(loop)* replace map_or with is_none_or to silence clippy unnecessary_map_or ([#501](https://github.com/rcore-os/tgoskits/pull/501))
- *(rsext4)* avoid replaying clean journals on mount ([#539](https://github.com/rcore-os/tgoskits/pull/539))
- *(rsext4)* replay journal before mount repairs ([#531](https://github.com/rcore-os/tgoskits/pull/531))
- *(delete)* simplify debug message for inode link count ([#411](https://github.com/rcore-os/tgoskits/pull/411))
- *(rsext4)* bound data block cache growth ([#408](https://github.com/rcore-os/tgoskits/pull/408))
- *(rsext4)* repair JBD2 journal replay for Linux rootfs recovery ([#398](https://github.com/rcore-os/tgoskits/pull/398))

### Other

- *(repo)* remove tgmath example and refresh docs/deps
- *(sys_fallocate)* validate negative offset/len, use EOPNOTSUPP for unsupported modes,   reject huge offsets ([#441](https://github.com/rcore-os/tgoskits/pull/441))
- *(rsext4)* inherit workspace metadata
- *(repo)* split non-USB clippy cleanups ([#372](https://github.com/rcore-os/tgoskits/pull/372))
- *(starry)* drop outdated and unmaintained stuffs ([#353](https://github.com/rcore-os/tgoskits/pull/353))

## [0.3.7](https://github.com/rcore-os/tgoskits/compare/rsext4-v0.3.6...rsext4-v0.3.7) - 2026-04-27

### Other

- sync ext4/rsext4 crash-consistency fixes from x-kernel ([#284](https://github.com/rcore-os/tgoskits/pull/284))
