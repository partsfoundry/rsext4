//! Tests for collapse and insert range: the request checks, the extent
//! transform, and the count of replacement tree nodes.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4ErrorKind, Ext4Timestamp, MkfsOptions,
    SectorId, dir::get_inode_with_num, error::ErrorContext, metadata::Ext4InodeMetadataUpdate,
    mkdir, mkfile, mkfs_with_options, read_file, runtime::Clock, truncate_inode,
};

struct MemoryDevice {
    bytes: Vec<u8>,
    block_size: usize,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            self.block_size as u32,
            (self.bytes.len() / self.block_size) as u64,
        )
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

const BLOCK: u64 = BLOCK_SIZE as u64;

fn mounted() -> (Device, Ext4FileSystem) {
    mounted_with_block_size(BLOCK_SIZE)
}

/// A 64 MiB filesystem with blocks of `block_size` bytes.
fn mounted_with_block_size(block_size: usize) -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        bytes: vec![0; 64 * 1024 * 1024],
        block_size,
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    journal
        .set_filesystem_block_size(block_size)
        .expect("block size");
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: block_size as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

/// `blocks` blocks of data, each filled with its own index plus one.
fn numbered_blocks(blocks: u8) -> Vec<u8> {
    (1..=blocks).flat_map(|fill| [fill; BLOCK_SIZE]).collect()
}

/// A mounted filesystem holding `/f` with `blocks` numbered blocks.
fn numbered_file(blocks: u8) -> (Device, Ext4FileSystem, InodeNumber) {
    let (mut dev, mut fs) = mounted();
    mkfile(
        &mut dev,
        &mut fs,
        "/f",
        Some(&numbered_blocks(blocks)),
        None,
    )
    .unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    (dev, fs, file)
}

/// The fill byte of each block of `/f`.
fn block_fills(fs: &mut Ext4FileSystem, dev: &mut Device) -> Vec<u8> {
    let bytes = read_file(dev, fs, "/f", 1 << 20).unwrap();
    assert_eq!(bytes.len() % BLOCK_SIZE, 0);
    bytes
        .chunks(BLOCK_SIZE)
        .map(|block| {
            assert!(block.iter().all(|byte| *byte == block[0]));
            block[0]
        })
        .collect()
}

fn operation<T: core::fmt::Debug>(result: Ext4Result<T>) -> &'static str {
    match result.expect_err("the request must be refused").context() {
        Some(ErrorContext::Operation { op }) => op,
        _ => panic!("the error names its operation"),
    }
}

#[test]
fn collapse_removes_the_blocks_and_shifts_the_rest_left() {
    let (mut dev, mut fs, file) = numbered_file(4);
    collapse_range_inode(&mut dev, &mut fs, file, BLOCK, 2 * BLOCK).unwrap();
    assert_eq!(block_fills(&mut fs, &mut dev), [1, 4]);
}

#[test]
fn insert_opens_a_hole_and_shifts_the_rest_right() {
    let (mut dev, mut fs, file) = numbered_file(3);
    insert_range_inode(&mut dev, &mut fs, file, 2 * BLOCK, 2 * BLOCK).unwrap();
    assert_eq!(block_fills(&mut fs, &mut dev), [1, 2, 0, 0, 3]);
}

#[test]
fn an_unaligned_offset_or_length_is_refused() {
    let (mut dev, mut fs, file) = numbered_file(4);
    for (offset, len) in [(1, BLOCK), (BLOCK, 1)] {
        assert_eq!(
            operation(collapse_range_inode(&mut dev, &mut fs, file, offset, len)),
            "fallocate:collapse_alignment"
        );
        assert_eq!(
            operation(insert_range_inode(&mut dev, &mut fs, file, offset, len)),
            "fallocate:insert_alignment"
        );
    }
    assert_eq!(block_fills(&mut fs, &mut dev), [1, 2, 3, 4]);
}

#[test]
fn collapse_must_end_before_the_end_of_the_file() {
    let (mut dev, mut fs, file) = numbered_file(4);
    assert_eq!(
        operation(collapse_range_inode(
            &mut dev,
            &mut fs,
            file,
            BLOCK,
            3 * BLOCK
        )),
        "fallocate:collapse_eof"
    );
    collapse_range_inode(&mut dev, &mut fs, file, BLOCK, 2 * BLOCK).unwrap();
}

#[test]
fn insert_must_start_before_the_end_of_the_file() {
    let (mut dev, mut fs, file) = numbered_file(2);
    assert_eq!(
        operation(insert_range_inode(
            &mut dev,
            &mut fs,
            file,
            2 * BLOCK,
            BLOCK
        )),
        "fallocate:insert_eof"
    );
    insert_range_inode(&mut dev, &mut fs, file, BLOCK, BLOCK).unwrap();
}

/// A file of one block, empty of data, on a filesystem with or without
/// `huge_file`.
fn one_block_file(huge_files: bool) -> (Device, Ext4FileSystem, InodeNumber) {
    let (mut dev, mut fs) = mounted();
    if huge_files {
        fs.superblock.s_feature_ro_compat |=
            crate::superblock::Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
    }
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    truncate_inode(&mut dev, &mut fs, file, BLOCK).unwrap();
    (dev, fs, file)
}

/// Inserts `len` bytes at the start of the file, and asserts that one block
/// more is refused as too large and leaves the size alone.
fn insert_grows_to(dev: &mut Device, fs: &mut Ext4FileSystem, file: InodeNumber, len: u64) {
    assert_eq!(
        insert_range_inode(dev, fs, file, 0, len + BLOCK)
            .expect_err("past the limit")
            .kind(),
        Ext4ErrorKind::FileTooLarge
    );
    assert_eq!(fs.get_inode_by_num(dev, file).unwrap().size(), BLOCK);
    insert_range_inode(dev, fs, file, 0, len).unwrap();
    assert_eq!(fs.get_inode_by_num(dev, file).unwrap().size(), BLOCK + len);
}

#[test]
fn insert_may_grow_a_file_to_the_last_logical_block_an_extent_maps() {
    let (mut dev, mut fs, file) = one_block_file(true);
    // An extent ends at or below block 2^32 - 1, so a file holds at most
    // 2^32 - 1 blocks.
    insert_grows_to(&mut dev, &mut fs, file, (u64::from(u32::MAX) - 1) * BLOCK);
}

#[test]
fn without_huge_files_insert_grows_a_file_only_as_far_as_i_blocks_counts() {
    let (mut dev, mut fs, file) = one_block_file(false);
    // 2^32 - 1 sectors of 512 bytes hold 2^29 - 1 blocks of 4 KiB.
    insert_grows_to(&mut dev, &mut fs, file, ((1 << 29) - 2) * BLOCK);
}

#[test]
fn only_a_regular_file_mapped_by_extents_can_shift() {
    let (mut dev, mut fs, file) = numbered_file(2);
    mkdir(&mut dev, &mut fs, "/d").unwrap();
    let directory = number(&mut fs, &mut dev, "/d");
    assert_eq!(
        operation(collapse_range_inode(&mut dev, &mut fs, directory, 0, BLOCK)),
        "fallocate:not_regular"
    );

    let mut inode = fs.get_inode_by_num(&mut dev, file).unwrap();
    inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
    fs.finalize_inode_update(
        &mut dev,
        file,
        &mut inode,
        Ext4InodeMetadataUpdate::write_access(),
    )
    .unwrap();
    assert_eq!(
        operation(insert_range_inode(&mut dev, &mut fs, file, 0, BLOCK)),
        "fallocate:insert_not_extent"
    );
}

/// A physical block above 32 bits, so its high half is not zero.
const HIGH: u64 = 0x1_0000_0100;

/// `(logical start, length, physical start)` of each extent.
fn shape(extents: &[Ext4Extent]) -> Vec<(u32, u32, u64)> {
    extents
        .iter()
        .map(|extent| (extent.ee_block, extent.len(), extent.start_block()))
        .collect()
}

fn released(transformed: &TransformedExtents) -> Vec<(u64, u32)> {
    transformed
        .released_data
        .iter()
        .map(|(block, count)| (block.raw(), *count))
        .collect()
}

#[test]
fn collapse_keeps_extents_before_shifts_those_after_and_splits_one_across() {
    let collapse = ExtentRangeTransform::Collapse { start: 10, end: 20 };
    let extents = [
        Ext4Extent::new(0, HIGH, 5),
        Ext4Extent::new(5, HIGH + 100, 5),
        Ext4Extent::new(20, HIGH + 200, 5),
    ];
    let transformed = transform_extents(&extents, collapse).unwrap();
    assert_eq!(
        shape(&transformed.mappings),
        [(0, 5, HIGH), (5, 5, HIGH + 100), (10, 5, HIGH + 200)]
    );
    assert!(transformed.released_data.is_empty());

    let across = transform_extents(&[Ext4Extent::new(8, HIGH, 15)], collapse).unwrap();
    assert_eq!(shape(&across.mappings), [(8, 2, HIGH), (10, 3, HIGH + 12)]);
    assert_eq!(released(&across), [(HIGH + 2, 10)]);
}

#[test]
fn collapse_drops_extents_inside_the_range() {
    let collapse = ExtentRangeTransform::Collapse { start: 10, end: 20 };
    let extents = [
        Ext4Extent::new(10, HIGH, 5),
        Ext4Extent::new(15, HIGH + 50, 5),
    ];
    let transformed = transform_extents(&extents, collapse).unwrap();
    assert!(transformed.mappings.is_empty());
    assert_eq!(released(&transformed), [(HIGH, 5), (HIGH + 50, 5)]);
}

#[test]
fn insert_keeps_extents_before_shifts_those_after_and_splits_one_across() {
    let insert = ExtentRangeTransform::Insert { start: 10, len: 5 };
    let extents = [
        Ext4Extent::new(0, HIGH, 10),
        Ext4Extent::new(10, HIGH + 100, 5),
    ];
    let transformed = transform_extents(&extents, insert).unwrap();
    assert_eq!(
        shape(&transformed.mappings),
        [(0, 10, HIGH), (15, 5, HIGH + 100)]
    );

    let across = transform_extents(&[Ext4Extent::new(8, HIGH, 5)], insert).unwrap();
    assert_eq!(shape(&across.mappings), [(8, 2, HIGH), (15, 3, HIGH + 2)]);
    assert!(across.released_data.is_empty());
}

#[test]
fn replacement_node_counts_follow_the_split_occupancy() {
    let (_dev, fs) = mounted();
    assert_eq!(fs.block_size(), 4096);
    // A 4 KiB node holds 340 entries, and a split leaves 170 in each half.
    for (extents, nodes) in [(0, 0), (4, 0), (5, 2), (173, 3), (400, 4), (600, 7)] {
        assert_eq!(
            replacement_extent_metadata_blocks(&fs, extents).unwrap(),
            nodes,
            "{extents} extents"
        );
    }
    // The 1 KiB five-level count fits a 32-bit `usize`; the 4 KiB one needs a
    // wider one.
    let (_dev_1k, fs_1k) = mounted_with_block_size(1024);
    assert_eq!(
        replacement_extent_metadata_blocks(&fs_1k, 395_261_288).unwrap(),
        9_640_524
    );
    assert_eq!(
        operation(replacement_extent_metadata_blocks(&fs_1k, 395_261_289)),
        "extent:depth_overflow"
    );
    #[cfg(target_pointer_width = "64")]
    {
        // The largest count that still fits five levels, and one more.
        assert_eq!(
            replacement_extent_metadata_blocks(&fs, 426_797_252_072).unwrap(),
            2_525_427_532
        );
        assert_eq!(
            operation(replacement_extent_metadata_blocks(&fs, 426_797_252_073)),
            "extent:depth_overflow"
        );
    }
}

/// Leaves a dirty inode bitmap in a cache that holds one bitmap, so that the
/// next block bitmap to load writes it out.
fn fill_the_cache_with_a_dirty_bitmap(fs: &mut Ext4FileSystem, dev: &mut Device) {
    fs.bitmap_cache = crate::cache::bitmap::BitmapCache::new(1);
    fs.alloc_inode(dev).unwrap();
}

#[test]
fn a_shift_can_write_a_dirty_bitmap_out_of_a_full_cache() {
    let (mut dev, mut fs, file) = numbered_file(4);
    fill_the_cache_with_a_dirty_bitmap(&mut fs, &mut dev);
    collapse_range_inode(&mut dev, &mut fs, file, BLOCK, 2 * BLOCK).unwrap();
    assert_eq!(block_fills(&mut fs, &mut dev), [1, 4]);

    let (mut dev, mut fs, file) = numbered_file(3);
    fill_the_cache_with_a_dirty_bitmap(&mut fs, &mut dev);
    insert_range_inode(&mut dev, &mut fs, file, 2 * BLOCK, 2 * BLOCK).unwrap();
    assert_eq!(block_fills(&mut fs, &mut dev), [1, 2, 0, 0, 3]);
}

#[test]
fn a_shift_has_a_write_out_credit_only_when_the_cache_can_be_full() {
    let (_, mut fs, _) = numbered_file(1);
    let (group, _) = fs
        .block_allocator
        .global_to_group(AbsoluteBN::new(1))
        .unwrap();
    let footprint = ShiftedExtentFootprint {
        mappings: 0,
        released_data_blocks: 1,
        released_groups: vec![group],
        old_nodes: 0,
    };
    let credits = |fs: &Ext4FileSystem| shifted_extent_transaction_credits(fs, &footprint).unwrap();
    assert_eq!(credits(&fs), TransactionCredits::metadata(4));
    fs.bitmap_cache = crate::cache::bitmap::BitmapCache::new(1);
    assert_eq!(credits(&fs), TransactionCredits::metadata(5));
}

/// A leaf node that holds `extent` alone, with room for a checksum tail.
fn leaf(extent: Ext4Extent) -> ExtentNode {
    ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size() - 4) / Ext4Extent::disk_size())
                as u16,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries: vec![extent],
    }
}

#[test]
fn a_shift_refuses_leaves_that_overlap_across_their_boundary() {
    let (mut dev, mut fs, file) = numbered_file(8);
    let mut inode = fs.get_inode_by_num(&mut dev, file).unwrap();
    let data = ExtentTree::with_filesystem(&mut inode, &fs, file)
        .find_extent(&mut dev, 0)
        .unwrap()
        .unwrap()
        .start_block();
    let first_leaf = fs.alloc_block(&mut dev).unwrap();
    let second_leaf = fs.alloc_block(&mut dev).unwrap();
    // The first leaf maps blocks 0 to 5 and the second maps block 4 again,
    // elsewhere on the device, though each leaf is in order on its own. A
    // lookup past block 5 never finds the second, while a walk counts it.
    let hidden = fs.alloc_block(&mut dev).unwrap();
    let root = ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 2,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: [(0, first_leaf), (4, second_leaf)]
            .into_iter()
            .map(|(key, leaf)| Ext4ExtentIdx {
                ei_block: key,
                ei_leaf_lo: leaf.raw() as u32,
                ei_leaf_hi: (leaf.raw() >> 32) as u16,
                ei_unused: 0,
            })
            .collect(),
    };
    {
        let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, file);
        tree.write_node_to_block(&mut dev, first_leaf, &leaf(Ext4Extent::new(0, data, 6)))
            .unwrap();
        tree.write_node_to_block(
            &mut dev,
            second_leaf,
            &leaf(Ext4Extent::new(4, hidden.raw(), 1)),
        )
        .unwrap();
        tree.store_root_to_inode(&root).unwrap();
    }
    let root_words = inode.i_block;
    fs.modify_inode(&mut dev, file, |inode| {
        inode.i_block = root_words;
        inode.i_blocks_lo += 2 * (BLOCK_SIZE / 512) as u32;
    })
    .unwrap();

    let before = fs.get_inode_by_num(&mut dev, file).unwrap();
    assert_eq!(
        operation(collapse_range_inode(
            &mut dev,
            &mut fs,
            file,
            4 * BLOCK,
            BLOCK
        )),
        "extent:overlap_or_order"
    );
    // Nothing changed: the inode still names the overlapping tree.
    let after = fs.get_inode_by_num(&mut dev, file).unwrap();
    assert_eq!(after.i_block, before.i_block);
    assert_eq!(after.i_blocks_lo, before.i_blocks_lo);
}
