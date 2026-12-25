//! Tests that pin how a write reaches the device: whole blocks inside the
//! old size go straight to the device in runs, other blocks go through the
//! data cache, a full block replaces its old contents without reading them,
//! the size of a write past 4 GiB keeps its high half, and a write stops
//! where the extent tree or the `i_blocks` field stops.

use alloc::{rc::Rc, vec, vec::Vec};
use core::cell::{Cell, RefCell};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num,
    metadata::{Ext4MetadataReason, Ext4ModeUpdate},
    mkfile, mkfs,
    runtime::Clock,
};

const BLOCK: u64 = BLOCK_SIZE as u64;
/// Without `huge_file`, `i_blocks` counts at most 2^32 - 1 sectors of 512
/// bytes, so a file of 4 KiB blocks holds at most 2^29 - 1 of them.
const LARGEST_SIZE_WITHOUT_HUGE_FILES: u64 = ((1 << 29) - 1) * BLOCK;

/// A memory device that records the blocks it writes and fails every read
/// that covers one chosen block.
struct MemoryDevice {
    bytes: Vec<u8>,
    written: Rc<RefCell<Vec<u64>>>,
    failing_read: Rc<Cell<Option<u64>>>,
    failing_write: Rc<RefCell<Option<Vec<u8>>>>,
    ticks: Rc<Cell<i64>>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        if self.failing_write.borrow().as_deref() == Some(buffer) {
            return Err(Ext4Error::io().with_operation("test:write_refused"));
        }
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        let first = start as u64 / BLOCK;
        let blocks = buffer.len() as u64 / BLOCK;
        self.written.borrow_mut().extend(first..first + blocks);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let first = start as u64 / BLOCK;
        let blocks = buffer.len() as u64 / BLOCK;
        if self
            .failing_read
            .get()
            .is_some_and(|block| (first..first + blocks).contains(&block))
        {
            return Err(Ext4Error::io());
        }
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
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

impl Clock for MemoryDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.ticks.get();
        self.ticks.set(seconds + 1);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

type Device = Jbd2Dev<MemoryDevice>;

struct Mounted {
    dev: Device,
    fs: Ext4FileSystem,
    file: InodeNumber,
    written: Rc<RefCell<Vec<u64>>>,
    failing_read: Rc<Cell<Option<u64>>>,
    failing_write: Rc<RefCell<Option<Vec<u8>>>>,
    ticks: Rc<Cell<i64>>,
}

/// A mounted filesystem with "/f" holding `blocks` blocks, block n filled
/// with the byte n + 1.
fn written(blocks: u8) -> Mounted {
    let written = Rc::new(RefCell::new(Vec::new()));
    let failing_read = Rc::new(Cell::new(None));
    let failing_write = Rc::new(RefCell::new(None));
    let ticks = Rc::new(Cell::new(1_700_000_000));
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
        written: written.clone(),
        failing_read: failing_read.clone(),
        failing_write: failing_write.clone(),
        ticks: ticks.clone(),
    };
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut dev).expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    mkfile(&mut dev, &mut fs, "/f", Some(&pattern(0, blocks)), None).expect("mkfile");
    let file = get_inode_with_num(&mut fs, &mut dev, "/f")
        .expect("lookup")
        .expect("present")
        .0;
    Mounted {
        dev,
        fs,
        file,
        written,
        failing_read,
        failing_write,
        ticks,
    }
}

/// Blocks `first..first + blocks`, block n filled with the byte n + 1.
fn pattern(first: u8, blocks: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for block in first..first + blocks {
        data.extend(core::iter::repeat_n(block + 1, BLOCK_SIZE));
    }
    data
}

impl Mounted {
    fn physical(&mut self, logical: u32) -> u64 {
        let mut inode = self.fs.get_inode_by_num(&mut self.dev, self.file).unwrap();
        match ExtentTree::with_filesystem(&mut inode, &self.fs, self.file)
            .map_block(&mut self.dev, logical)
            .unwrap()
        {
            ExtentBlockMapping::Initialized(block) => block.raw(),
            other => panic!("block {logical} is not initialized: {other:?}"),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Ext4Result<()> {
        write_inode_data(&mut self.dev, &mut self.fs, self.file, offset, data)
    }

    fn contents(&mut self) -> Vec<u8> {
        crate::file::read_file(&mut self.dev, &mut self.fs, "/f", usize::MAX).expect("read")
    }

    /// Sets `huge_file`, so `i_blocks` no longer limits the file size.
    fn with_huge_files(mut self) -> Self {
        self.fs.superblock.s_feature_ro_compat |=
            crate::superblock::Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
        self
    }

    /// Unmounts and mounts again, so the data cache starts empty.
    fn remount(self) -> Self {
        let Self {
            mut dev,
            mut fs,
            file,
            written,
            failing_read,
            failing_write,
            ticks,
        } = self;
        fs.umount(&mut dev).expect("umount");
        let mut dev = Jbd2Dev::initial_jbd2dev(0, dev.into_inner(), true);
        let fs = Ext4FileSystem::mount(&mut dev).expect("mount");
        Self {
            dev,
            fs,
            file,
            written,
            failing_read,
            failing_write,
            ticks,
        }
    }

    fn seed_metadata(&mut self) {
        let mut inode = self.fs.get_inode_by_num(&mut self.dev, self.file).unwrap();
        self.fs
            .finalize_inode_update(
                &mut self.dev,
                self.file,
                &mut inode,
                Ext4InodeMetadataUpdate {
                    reason: Ext4MetadataReason::Chmod,
                    mode: Some(Ext4ModeUpdate::Replace(
                        Ext4Inode::S_IFREG | Ext4Inode::S_ISUID | Ext4Inode::S_ISGID | 0o777,
                    )),
                    mtime: Some(Ext4TimeSpec::Set(Ext4Timestamp::new(1_222_000_000, 0))),
                    ctime: Some(Ext4TimeSpec::Set(Ext4Timestamp::new(1_333_000_000, 0))),
                    ..Default::default()
                },
            )
            .expect("seed");
    }

    fn assert_write_metadata_applied_once(&mut self, ticks_before: i64) {
        assert_eq!(self.ticks.get(), ticks_before + 1);
        let inode = self.fs.get_inode_by_num(&mut self.dev, self.file).unwrap();
        let inode_size = self.fs.inode_disk_size();
        assert_eq!(inode.i_mode & 0o7777, 0o777);
        assert_eq!(
            inode.mtime_ts(inode_size),
            Ext4Timestamp::new(ticks_before, 0)
        );
        assert_eq!(
            inode.ctime_ts(inode_size),
            Ext4Timestamp::new(ticks_before, 0)
        );
    }
}

#[test]
fn an_aligned_overwrite_of_several_blocks_goes_straight_to_the_device() {
    let mut mounted = written(4);
    let blocks = [mounted.physical(1), mounted.physical(2)];
    mounted.written.borrow_mut().clear();
    mounted.write(BLOCK, &pattern(10, 2)).expect("write");
    let device_writes = mounted.written.borrow().clone();
    assert!(blocks.iter().all(|block| device_writes.contains(block)));
    let mut wanted = pattern(0, 4);
    wanted[BLOCK_SIZE..3 * BLOCK_SIZE].copy_from_slice(&pattern(10, 2));
    assert_eq!(mounted.contents(), wanted);
}

// Without the multilevel cache, the data cache writes each block through to the device, so
// only the cached configuration keeps an unaligned overwrite off the device.
#[cfg(feature = "USE_MULTILEVEL_CACHE")]
#[test]
fn an_overwrite_that_starts_inside_a_block_stays_in_the_data_cache() {
    let mut mounted = written(4);
    let blocks: Vec<u64> = (0..4).map(|logical| mounted.physical(logical)).collect();
    mounted.written.borrow_mut().clear();
    let data = vec![9; 3 * BLOCK_SIZE - 100];
    mounted.write(100, &data).expect("write");
    let device_writes = mounted.written.borrow().clone();
    assert!(blocks.iter().all(|block| !device_writes.contains(block)));
    let mut wanted = pattern(0, 4);
    wanted[100..3 * BLOCK_SIZE].fill(9);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn an_aligned_overwrite_across_two_extents_writes_every_block() {
    let mut mounted = written(5);
    // A second file takes the block after the first extent, so the next
    // blocks of "/f" start a second extent.
    mkfile(
        &mut mounted.dev,
        &mut mounted.fs,
        "/g",
        Some(&[1; BLOCK_SIZE]),
        None,
    )
    .expect("mkfile");
    mounted.write(5 * BLOCK, &pattern(5, 3)).expect("extend");
    assert_ne!(mounted.physical(5), mounted.physical(4) + 1);
    mounted.write(2 * BLOCK, &pattern(20, 6)).expect("write");
    let mut wanted = pattern(0, 8);
    wanted[2 * BLOCK_SIZE..].copy_from_slice(&pattern(20, 6));
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_write_past_four_gibibytes_records_the_high_half_of_the_size() {
    let mut mounted = written(1);
    let offset = 5 << 30;
    mounted.write(offset, b"head").expect("write");
    // The block is now mapped, so this write grows the size without
    // preparing a new mapping.
    mounted.write(offset + 100, b"tail").expect("write");
    let inode = mounted
        .fs
        .get_inode_by_num(&mut mounted.dev, mounted.file)
        .unwrap();
    assert_eq!(inode.size(), offset + 104);
    assert_eq!(inode.i_size_high, 1);
}

#[test]
fn the_last_logical_block_an_extent_maps_can_be_written() {
    let mut mounted = written(1).with_huge_files();
    let offset = u64::from(u32::MAX - 1) * BLOCK;
    mounted.write(offset, b"x").expect("write");
    let inode = mounted
        .fs
        .get_inode_by_num(&mut mounted.dev, mounted.file)
        .unwrap();
    assert_eq!(inode.size(), offset + 1);
}

#[test]
fn a_write_past_the_last_logical_block_an_extent_maps_is_refused() {
    for block in [u64::from(u32::MAX), u64::from(u32::MAX) + 1] {
        let mut mounted = written(1).with_huge_files();
        let error = mounted
            .write(block * BLOCK, b"x")
            .expect_err("no extent maps the block");
        assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
        assert_eq!(mounted.contents(), pattern(0, 1));
    }
}

#[test]
fn without_huge_files_a_write_ends_where_i_blocks_stops_counting() {
    let mut mounted = written(1);
    let last = LARGEST_SIZE_WITHOUT_HUGE_FILES - 1;
    for (offset, data) in [(last, &b"xy"[..]), (last + 1, b"x")] {
        let error = mounted.write(offset, data).expect_err("past the limit");
        assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
        assert_eq!(mounted.contents(), pattern(0, 1));
    }
    mounted.write(last, b"x").expect("write");
    let inode = mounted
        .fs
        .get_inode_by_num(&mut mounted.dev, mounted.file)
        .unwrap();
    assert_eq!(inode.size(), LARGEST_SIZE_WITHOUT_HUGE_FILES);
}

#[test]
fn without_huge_files_a_block_that_i_blocks_cannot_count_is_refused() {
    let mut mounted = written(1);
    // The file's one block and the extent tree blocks of a dense file near
    // the size limit: one more block takes the count past 2^32 - 1 sectors.
    mounted
        .fs
        .modify_inode(&mut mounted.dev, mounted.file, |inode| {
            inode.i_blocks_lo = u32::MAX - 7;
        })
        .unwrap();
    let free = mounted.fs.superblock.free_blocks_count();
    let error = mounted.write(BLOCK, b"x").expect_err("i_blocks is full");
    assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
    assert_eq!(mounted.fs.superblock.free_blocks_count(), free);
    assert_eq!(mounted.contents(), pattern(0, 1));
}

#[test]
fn without_huge_files_a_legacy_write_ends_where_i_blocks_stops_counting() {
    let mut mounted = written(0);
    mounted
        .fs
        .modify_inode(&mut mounted.dev, mounted.file, |inode| {
            inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
            inode.i_block = [0; 15];
        })
        .unwrap();
    // 2^32 - 1 sectors, less the indirect blocks that map them, as Linux
    // ext4_max_bitmap_size computes it for 4 KiB blocks.
    let last = 2_196_873_666_560 - 1;
    let error = mounted.write(last, b"xy").expect_err("past the limit");
    assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
    mounted.write(last, b"x").expect("write");
    let inode = mounted
        .fs
        .get_inode_by_num(&mut mounted.dev, mounted.file)
        .unwrap();
    assert_eq!(inode.size(), last + 1);
}

#[test]
fn a_write_at_the_start_of_a_block_keeps_the_rest_of_that_block() {
    let mut mounted = written(2);
    mounted.write(BLOCK, &[9; 100]).expect("write");
    let mut wanted = pattern(0, 2);
    wanted[BLOCK_SIZE..BLOCK_SIZE + 100].fill(9);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_full_block_overwrite_does_not_read_the_old_block() {
    let mut mounted = written(2).remount();
    let block = mounted.physical(1);
    mounted.failing_read.set(Some(block));
    mounted.write(BLOCK, &pattern(10, 1)).expect("write");
    mounted.failing_read.set(None);
    let mut wanted = pattern(0, 2);
    wanted[BLOCK_SIZE..].copy_from_slice(&pattern(10, 1));
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_partial_write_into_a_new_block_leaves_zeros_around_it() {
    let mut mounted = written(1);
    mounted.write(2 * BLOCK + 100, &[9; 100]).expect("write");
    let mut wanted = pattern(0, 1);
    wanted.resize(2 * BLOCK_SIZE + 200, 0);
    wanted[2 * BLOCK_SIZE + 100..].fill(9);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn an_unaligned_overwrite_that_starts_past_the_second_block_writes_every_block() {
    let mut mounted = written(4);
    mounted
        .write(2 * BLOCK + 100, &[9; BLOCK_SIZE])
        .expect("write");
    let mut wanted = pattern(0, 4);
    wanted[2 * BLOCK_SIZE + 100..3 * BLOCK_SIZE + 100].fill(9);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_failed_write_over_a_hole_clears_setid_and_advances_times_once() {
    let mut mounted = written(0);
    mounted.write(0, &pattern(0, 1)).expect("write block 0");
    mounted
        .write(2 * BLOCK, &pattern(2, 1))
        .expect("write block 2");
    mounted.seed_metadata();
    *mounted.failing_write.borrow_mut() = Some(vec![0xe1; BLOCK_SIZE]);
    let ticks_before = mounted.ticks.get();
    let mut data = vec![0xc0; BLOCK_SIZE];
    data.extend(vec![0xe1; BLOCK_SIZE]);
    data.extend(vec![0xc2; BLOCK_SIZE]);
    let error = mounted.write(0, &data).expect_err("block 1 fails");
    assert_eq!(error.kind(), Ext4ErrorKind::Io);
    mounted.assert_write_metadata_applied_once(ticks_before);
    let mut wanted = vec![0xc0; BLOCK_SIZE];
    wanted.extend(vec![0; BLOCK_SIZE]);
    wanted.extend(pattern(2, 1));
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_failed_write_without_a_hole_clears_setid_and_advances_times_once() {
    let mut mounted = written(1);
    mkfile(
        &mut mounted.dev,
        &mut mounted.fs,
        "/g",
        Some(&[1; BLOCK_SIZE]),
        None,
    )
    .expect("mkfile /g");
    mounted
        .write(BLOCK, &pattern(10, 1))
        .expect("write block 1");
    mkfile(
        &mut mounted.dev,
        &mut mounted.fs,
        "/h",
        Some(&[2; BLOCK_SIZE]),
        None,
    )
    .expect("mkfile /h");
    mounted
        .write(2 * BLOCK, &pattern(20, 1))
        .expect("write block 2");
    mounted
        .fs
        .datablock_cache
        .use_shared_device_cache(&mut mounted.dev)
        .expect("shared cache");
    mounted.seed_metadata();
    *mounted.failing_write.borrow_mut() = Some(vec![0xe2; BLOCK_SIZE]);
    let ticks_before = mounted.ticks.get();
    let mut data = vec![0xd0; BLOCK_SIZE];
    data.extend(vec![0xe2; BLOCK_SIZE]);
    data.extend(vec![0xd2; BLOCK_SIZE]);
    let error = mounted.write(0, &data).expect_err("block 1 fails");
    assert_eq!(error.kind(), Ext4ErrorKind::Io);
    mounted.assert_write_metadata_applied_once(ticks_before);
    let mut wanted = vec![0xd0; BLOCK_SIZE];
    wanted.extend(pattern(10, 1));
    wanted.extend(pattern(20, 1));
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_write_over_mapped_blocks_and_a_hole_advances_times_once() {
    let mut mounted = written(0);
    mounted.write(0, &pattern(0, 1)).expect("write block 0");
    mounted
        .write(2 * BLOCK, &pattern(2, 1))
        .expect("write block 2");
    mounted.seed_metadata();
    let ticks_before = mounted.ticks.get();
    mounted.write(0, &pattern(10, 3)).expect("write over hole");
    mounted.assert_write_metadata_applied_once(ticks_before);
    mounted.seed_metadata();
    let ticks_before = mounted.ticks.get();
    mounted
        .write(0, &pattern(10, 3))
        .expect("write over mapped blocks");
    mounted.assert_write_metadata_applied_once(ticks_before);
}
