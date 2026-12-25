//! Tests that pin what preallocation reserves: the last logical block an
//! extent can map, the last one `i_blocks` can count without `huge_file`, the
//! longest run it asks for at once, a run that the free
//! space cuts short, the size it publishes, and the times it advances once
//! when nothing is reserved.

use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::Cell;

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num,
    file::{mkfile, write_file},
    mkfs,
    runtime::Clock,
};

const BLOCK: u64 = BLOCK_SIZE as u64;
/// The highest logical block an extent can map.
const LAST_LOGICAL: u64 = u32::MAX as u64 - 1;
/// The highest logical block `i_blocks` counts without `huge_file`: 2^32 - 1
/// sectors of 512 bytes hold 2^29 - 1 blocks of 4 KiB.
const LAST_LOGICAL_WITHOUT_HUGE_FILES: u64 = (1 << 29) - 2;
const RUN: u64 = Ext4Extent::EXT_UNINIT_MAX_LEN as u64;

/// A device that stores only the blocks written to it and reads zeros
/// elsewhere, so a filesystem of several allocation groups stays small.
struct SparseDevice {
    blocks: BTreeMap<u64, Box<[u8]>>,
    total_blocks: u64,
    /// Seconds since the epoch; every reading of the clock advances it.
    seconds: Cell<i64>,
    /// A block whose reads fail.
    failing_read: Rc<Cell<Option<u64>>>,
}

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            self.blocks.insert(block, chunk.into());
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks_mut(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks || self.failing_read.get() == Some(block) {
                return Err(Ext4Error::io());
            }
            match self.blocks.get(&block) {
                Some(stored) => chunk.copy_from_slice(stored),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.seconds.get();
        self.seconds.set(seconds + 1);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

type Device = Jbd2Dev<SparseDevice>;

/// Mounts a fresh filesystem of `total_blocks` blocks holding one empty file.
fn mounted(total_blocks: u64) -> (Device, Ext4FileSystem, InodeNumber) {
    mounted_with_failing_read(total_blocks, Rc::default())
}

/// As `mounted`, with reads of the block that `failing_read` names failing.
fn mounted_with_failing_read(
    total_blocks: u64,
    failing_read: Rc<Cell<Option<u64>>>,
) -> (Device, Ext4FileSystem, InodeNumber) {
    let device = SparseDevice {
        blocks: BTreeMap::new(),
        total_blocks,
        seconds: Cell::new(1_700_000_000),
        failing_read,
    };
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut dev).expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    let file = get_inode_with_num(&mut fs, &mut dev, "/f")
        .expect("lookup")
        .expect("present")
        .0;
    (dev, fs, file)
}

fn small() -> (Device, Ext4FileSystem, InodeNumber) {
    mounted(16 * 1024)
}

/// As `small`, with `huge_file` set, so `i_blocks` no longer limits the size.
fn small_with_huge_files() -> (Device, Ext4FileSystem, InodeNumber) {
    let (dev, mut fs, file) = small();
    fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
    (dev, fs, file)
}

/// Every extent of the file as (logical start, physical start, length).
fn extents(dev: &mut Device, fs: &mut Ext4FileSystem, file: InodeNumber) -> Vec<(u64, u64, u64)> {
    let mut inode = fs.get_inode_by_num(dev, file).unwrap();
    ExtentTree::with_filesystem(&mut inode, fs, file)
        .all_extents(dev)
        .unwrap()
        .iter()
        .map(|extent| {
            (
                u64::from(extent.ee_block),
                extent.start_block(),
                u64::from(extent.len()),
            )
        })
        .collect()
}

fn size(dev: &mut Device, fs: &mut Ext4FileSystem, file: InodeNumber) -> u64 {
    fs.get_inode_by_num(dev, file).unwrap().size()
}

fn reserve(
    dev: &mut Device,
    fs: &mut Ext4FileSystem,
    file: InodeNumber,
    first_block: u64,
    blocks: u64,
) -> Ext4Result<()> {
    preallocate_inode(
        dev,
        fs,
        file,
        first_block * BLOCK,
        blocks * BLOCK,
        PreallocationOptions::EXTEND_SIZE,
    )
}

#[test]
fn the_last_logical_block_an_extent_maps_can_be_reserved() {
    let (mut dev, mut fs, file) = small_with_huge_files();
    reserve(&mut dev, &mut fs, file, LAST_LOGICAL, 1).expect("the block fits one extent");
    let mapped = extents(&mut dev, &mut fs, file);
    assert_eq!(mapped.len(), 1);
    assert_eq!((mapped[0].0, mapped[0].2), (LAST_LOGICAL, 1));
    assert_eq!(size(&mut dev, &mut fs, file), (LAST_LOGICAL + 1) * BLOCK);
}

#[test]
fn a_range_past_the_last_logical_block_reserves_nothing() {
    for blocks in [2, 3] {
        let (mut dev, mut fs, file) = small_with_huge_files();
        let free = fs.superblock.free_blocks_count();
        let error = reserve(&mut dev, &mut fs, file, LAST_LOGICAL, blocks)
            .expect_err("no extent maps block 2^32 - 1");
        assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
        assert_eq!(extents(&mut dev, &mut fs, file), []);
        assert_eq!(fs.superblock.free_blocks_count(), free);
    }
}

#[test]
fn without_huge_files_a_reservation_ends_where_i_blocks_stops_counting() {
    for options in [
        PreallocationOptions::EXTEND_SIZE,
        PreallocationOptions::KEEP_SIZE,
    ] {
        let (mut dev, mut fs, file) = small();
        let free = fs.superblock.free_blocks_count();
        let first = LAST_LOGICAL_WITHOUT_HUGE_FILES * BLOCK;
        let error = preallocate_inode(&mut dev, &mut fs, file, first, BLOCK + 1, options)
            .expect_err("the range ends past the limit");
        assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
        assert_eq!(extents(&mut dev, &mut fs, file), []);
        assert_eq!(fs.superblock.free_blocks_count(), free);
        preallocate_inode(&mut dev, &mut fs, file, first, BLOCK, options).expect("reserve");
        let mapped = extents(&mut dev, &mut fs, file);
        assert_eq!(
            (mapped[0].0, mapped[0].2),
            (LAST_LOGICAL_WITHOUT_HUGE_FILES, 1)
        );
    }
}

#[test]
fn a_reservation_asks_for_at_most_one_unwritten_extent_at_a_time() {
    // No allocation group holds a free run as long as one unwritten extent,
    // so the first request, of exactly that many blocks, is halved once.
    let (mut dev, mut fs, file) = mounted(5 * 32 * 1024);
    reserve(&mut dev, &mut fs, file, 2, 40_000).expect("reserve");
    let (logical, _, length) = extents(&mut dev, &mut fs, file)[0];
    assert_eq!((logical, length), (2, RUN.div_ceil(2)));
}

#[test]
fn a_reservation_that_the_free_space_cuts_short_keeps_what_it_reserved() {
    let (mut dev, mut fs, file) = small();
    let free = fs.superblock.free_blocks_count();
    // More blocks than the filesystem has free: each run is halved until it
    // fits, and the reservation stops with an error once nothing is left.
    let error = reserve(&mut dev, &mut fs, file, 3, free + 1_000).expect_err("the space runs out");
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    let mapped = extents(&mut dev, &mut fs, file);
    let mut next = 3;
    for &(logical, _, length) in &mapped {
        assert_eq!(logical, next, "the reserved runs leave no hole");
        next += length;
    }
    assert_eq!(next - 3, free);
    assert_eq!(fs.superblock.free_blocks_count(), 0);
    assert_eq!(size(&mut dev, &mut fs, file), next * BLOCK);
}

#[test]
fn a_reservation_past_four_gibibytes_publishes_the_full_size() {
    let (mut dev, mut fs, file) = small();
    let first_block = (4 << 30) / BLOCK;
    reserve(&mut dev, &mut fs, file, first_block, 1).expect("reserve");
    assert_eq!(size(&mut dev, &mut fs, file), (4 << 30) + BLOCK);
}

#[test]
fn a_range_that_is_already_mapped_inside_the_size_keeps_the_size_and_advances_the_times() {
    let (mut dev, mut fs, file) = small();
    write_file(&mut dev, &mut fs, "/f", 0, &[7; 2 * BLOCK_SIZE]).expect("write");
    let before = fs.get_inode_by_num(&mut dev, file).unwrap();
    reserve(&mut dev, &mut fs, file, 0, 2).expect("reserve");
    let after = fs.get_inode_by_num(&mut dev, file).unwrap();
    assert_eq!(after.size(), before.size());
    assert_eq!(after.i_mtime, before.i_mtime + 1);
    assert_eq!(after.i_ctime, before.i_ctime + 1);
}

#[test]
fn a_reservation_that_runs_out_of_space_reports_no_space_when_the_tail_also_fails() {
    let failing_read = Rc::new(Cell::new(None));
    let (mut dev, mut fs, file) = mounted_with_failing_read(16 * 1024, failing_read.clone());
    write_file(&mut dev, &mut fs, "/f", 0, &[7; 100]).expect("write");
    fs.umount(&mut dev).expect("unmount");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("remount");
    let (_, tail_block, _) = extents(&mut dev, &mut fs, file)[0];
    failing_read.set(Some(tail_block));
    let free = fs.superblock.free_blocks_count();
    // The reservation runs out of space, and zeroing the tail of the last
    // block past the old size then fails to read that block.
    let error = reserve(&mut dev, &mut fs, file, 1, free + 1_000).expect_err("the space runs out");
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    assert_eq!(size(&mut dev, &mut fs, file), 100);
}

#[test]
fn an_allocation_error_other_than_no_space_is_not_retried_with_fewer_blocks() {
    let (mut dev, mut fs, file) = mounted(2 * 32 * 1024);
    // Group 0 keeps 5000 free blocks and group 1 is in use, so a request of
    // 8000 blocks goes to group 1 and a request of half that fits group 0.
    let free = fs.group_descs[0].free_blocks_count();
    fs.alloc_blocks(&mut dev, free - 5000)
        .expect("fill group 0");
    fs.alloc_blocks(&mut dev, 6000).expect("use group 1");
    fs.group_descs[1].bg_block_bitmap_csum_lo ^= 1;
    let error = reserve(&mut dev, &mut fs, file, 0, 8000).expect_err("group 1 is corrupt");
    assert_eq!(error.kind(), Ext4ErrorKind::ChecksumMismatch);
    assert_eq!(extents(&mut dev, &mut fs, file), []);
    assert_eq!(fs.group_descs[0].free_blocks_count(), 5000);
}

#[test]
fn a_preallocation_can_write_a_dirty_bitmap_out_of_a_full_cache() {
    let (mut dev, mut fs, file) = small();
    fs.bitmap_cache = crate::cache::bitmap::BitmapCache::new(1);
    fs.alloc_inode(&mut dev).expect("dirty the inode bitmap");
    reserve(&mut dev, &mut fs, file, 0, 2).expect("reserve");
}

/// Searching fragmented groups must not write out dirty bitmaps of earlier
/// operations: the handle has no credits for more than one per changed group.
#[cfg(feature = "USE_MULTILEVEL_CACHE")]
#[test]
fn a_search_of_many_fragmented_groups_stays_within_the_handle() {
    let (mut dev, mut fs, file) = mounted(90 * 32 * 1024);
    for group in 0..45 {
        let free = fs.group_descs[group].free_blocks_count();
        let blocks = fs.alloc_blocks(&mut dev, free).expect("fill the group");
        for back in [2, 4, 6, 8] {
            fs.free_block(&mut dev, blocks[blocks.len() - back])
                .expect("free isolated blocks");
        }
    }
    fs.bitmap_cache.flush_all(&mut dev).expect("clean bitmaps");
    fs.bitmap_cache = crate::cache::bitmap::BitmapCache::new(45);
    for group in 45..90 {
        let free = fs.group_descs[group].free_blocks_count();
        let left = if group == 89 { 10 } else { 0 };
        fs.alloc_blocks(&mut dev, free - left)
            .expect("dirty a bitmap");
    }
    assert_eq!(fs.bitmap_cache.stats().dirty_entries, 45);

    reserve(&mut dev, &mut fs, file, 0, 3).expect("the last group has ten adjacent blocks");

    assert_eq!(fs.group_descs[89].free_blocks_count(), 7);
}
