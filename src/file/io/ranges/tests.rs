//! Tests that pin which bytes punching and zeroing a range change: the
//! partial blocks at its edges, a range inside one block, a range that holds
//! no whole block, and the blocks just past a zeroed range.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num,
    file::{mkfile, read_file, write_file},
    mkfs,
    runtime::Clock,
};

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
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
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Device = Jbd2Dev<MemoryDevice>;

fn mounted() -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut journal).expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

const BLOCK: u64 = BLOCK_SIZE as u64;

/// A mounted filesystem holding "/f" of `blocks` blocks, block n filled with
/// the byte n + 1.
fn written(blocks: u8) -> (Device, Ext4FileSystem, InodeNumber) {
    let (mut dev, mut fs) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    let mut data = Vec::new();
    for block in 0..blocks {
        data.extend(core::iter::repeat_n(block + 1, BLOCK_SIZE));
    }
    write_file(&mut dev, &mut fs, "/f", 0, &data).expect("write");
    let file = number(&mut fs, &mut dev, "/f");
    (dev, fs, file)
}

fn contents(dev: &mut Device, fs: &mut Ext4FileSystem) -> Vec<u8> {
    read_file(dev, fs, "/f", usize::MAX).expect("read")
}

/// The file contents that `written(blocks)` gives with `range` zeroed.
fn expected(blocks: u8, range: core::ops::Range<usize>) -> Vec<u8> {
    let mut data = Vec::new();
    for block in 0..blocks {
        data.extend(core::iter::repeat_n(block + 1, BLOCK_SIZE));
    }
    data[range].fill(0);
    data
}

/// The error `operation` answers for `len` bytes at the start of `number`.
fn refusal(
    dev: &mut Device,
    fs: &mut Ext4FileSystem,
    number: InodeNumber,
    len: u64,
    operation: RangeOperation,
) -> Ext4Error {
    operate_inode_range(dev, fs, number, 0, len, operation).expect_err("refused")
}

#[test]
fn a_directory_and_an_empty_range_are_refused() {
    let (mut dev, mut fs, file) = written(1);
    let root = fs.root_inode;
    let zero = RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE);
    let refused = |operation| Ext4Error::invalid_input().with_operation(operation);
    for operation in [RangeOperation::PunchHole, zero] {
        assert_eq!(
            refusal(&mut dev, &mut fs, root, BLOCK, operation),
            refused("fallocate:not_regular")
        );
    }
    for (operation, name) in [
        (RangeOperation::PunchHole, "fallocate:punch_zero_length"),
        (zero, "fallocate:zero_zero_length"),
    ] {
        assert_eq!(
            refusal(&mut dev, &mut fs, file, 0, operation),
            refused(name)
        );
    }
    assert_eq!(contents(&mut dev, &mut fs), expected(1, 0..0));
}

#[test]
fn a_punch_that_holds_no_whole_block_zeroes_its_bytes() {
    let (mut dev, mut fs, file) = written(2);
    punch_hole_inode(&mut dev, &mut fs, file, 100, BLOCK).expect("punch");
    assert_eq!(
        contents(&mut dev, &mut fs),
        expected(2, 100..100 + BLOCK_SIZE)
    );
}

#[test]
fn a_punch_inside_one_block_keeps_the_bytes_before_it() {
    let (mut dev, mut fs, file) = written(2);
    punch_hole_inode(&mut dev, &mut fs, file, 100, 100).expect("punch");
    assert_eq!(contents(&mut dev, &mut fs), expected(2, 100..200));
}

#[test]
fn a_punch_ending_one_byte_before_a_block_end_zeroes_that_block_only() {
    let (mut dev, mut fs, file) = written(3);
    punch_hole_inode(&mut dev, &mut fs, file, 0, 2 * BLOCK - 1).expect("punch");
    assert_eq!(
        contents(&mut dev, &mut fs),
        expected(3, 0..2 * BLOCK_SIZE - 1)
    );
}

#[test]
fn zeroing_whole_blocks_inside_the_file_keeps_the_blocks_after_them() {
    let (mut dev, mut fs, file) = written(4);
    zero_range_inode(
        &mut dev,
        &mut fs,
        file,
        BLOCK,
        2 * BLOCK,
        ZeroRangeOptions::KEEP_SIZE,
    )
    .expect("zero");
    assert_eq!(
        contents(&mut dev, &mut fs),
        expected(4, BLOCK_SIZE..3 * BLOCK_SIZE)
    );
}

#[test]
fn a_zeroed_block_written_again_holds_zeros_around_the_new_bytes() {
    let (mut dev, mut fs, file) = written(4);
    // The read fills the data cache with every block of the file.
    assert_eq!(contents(&mut dev, &mut fs), expected(4, 0..0));
    zero_range_inode(
        &mut dev,
        &mut fs,
        file,
        BLOCK,
        2 * BLOCK,
        ZeroRangeOptions::KEEP_SIZE,
    )
    .expect("zero");
    write_file(&mut dev, &mut fs, "/f", 2 * BLOCK, &[9]).expect("write");
    let mut wanted = expected(4, BLOCK_SIZE..3 * BLOCK_SIZE);
    wanted[2 * BLOCK_SIZE] = 9;
    assert_eq!(contents(&mut dev, &mut fs), wanted);
}

#[test]
fn zeroing_a_range_that_ends_inside_an_extent_stops_at_its_end() {
    let (mut dev, mut fs, file) = written(4);
    zero_range_inode(
        &mut dev,
        &mut fs,
        file,
        0,
        2 * BLOCK,
        ZeroRangeOptions::KEEP_SIZE,
    )
    .expect("zero");
    assert_eq!(contents(&mut dev, &mut fs), expected(4, 0..2 * BLOCK_SIZE));
}

#[test]
fn zeroing_a_block_of_an_extent_after_a_hole_keeps_later_bytes_not_yet_flushed() {
    let (mut dev, mut fs, file) = written(8);
    // The punch leaves one extent that starts at logical block 1.
    punch_hole_inode(&mut dev, &mut fs, file, 0, BLOCK).expect("punch");
    // A partial write leaves block 4 changed in the data cache only.
    write_file(&mut dev, &mut fs, "/f", 4 * BLOCK, &[9]).expect("write");
    zero_range_inode(
        &mut dev,
        &mut fs,
        file,
        2 * BLOCK,
        BLOCK,
        ZeroRangeOptions::KEEP_SIZE,
    )
    .expect("zero");
    let mut wanted = expected(8, 0..BLOCK_SIZE);
    wanted[2 * BLOCK_SIZE..3 * BLOCK_SIZE].fill(0);
    wanted[4 * BLOCK_SIZE] = 9;
    assert_eq!(contents(&mut dev, &mut fs), wanted);
}

#[test]
fn zeroing_a_range_that_holds_no_whole_block_converts_nothing() {
    let (mut dev, mut fs, file) = written(3);
    // The range starts and ends inside blocks 1 and 2, so the first whole
    // block and the end of the whole blocks are both block 2.
    zero_range_inode(
        &mut dev,
        &mut fs,
        file,
        BLOCK + 100,
        BLOCK,
        ZeroRangeOptions::KEEP_SIZE,
    )
    .expect("zero");
    assert_eq!(
        contents(&mut dev, &mut fs),
        expected(3, BLOCK_SIZE + 100..2 * BLOCK_SIZE + 100)
    );
}
