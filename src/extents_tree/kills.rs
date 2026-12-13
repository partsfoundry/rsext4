//! Tests that pin how insertion, unwritten conversion and the freeing of a
//! tree's nodes address tree nodes above 32 bits, keep index keys current,
//! split a full index root and fold a single leaf back into the inode.

use alloc::collections::BTreeMap;
use core::cell::Cell;

use super::*;
use crate::{
    blockdev::TransactionCredits,
    bmalloc::BlockAllocator,
    config::BLOCK_SIZE,
    ext4::{Ext4FileSystem, mkfs},
};

/// The first block number above 32 bits.
const HIGH: u64 = 1 << 32;
/// Physical block of logical block zero, far from every tree node; the data
/// itself is never read.
const DATA_BASE: u64 = HIGH + 1_000_000;
/// Logical distance between neighboring extents, which leaves a physical gap
/// so no two of them merge.
const STEP: u32 = 4;

/// A device that stores only the blocks written to it, so it can report more
/// than 2^32 blocks.
struct SparseDevice {
    blocks: BTreeMap<u64, Vec<u8>>,
    total_blocks: u64,
    now: Cell<i64>,
}

impl SparseDevice {
    fn range(&self, block_id: crate::io::SectorId, count: u32) -> Ext4Result<(u64, u64)> {
        let start = block_id.raw();
        let end = start + u64::from(count);
        if end > self.total_blocks {
            return Err(Ext4Error::corrupted());
        }
        Ok((start, end))
    }
}

impl BlockIo for SparseDevice {
    fn write(
        &mut self,
        buffer: &[u8],
        block_id: crate::io::SectorId,
        count: u32,
    ) -> Ext4Result<()> {
        let (start, end) = self.range(block_id, count)?;
        for (offset, block) in (start..end).enumerate() {
            let bytes = &buffer[offset * BLOCK_SIZE..(offset + 1) * BLOCK_SIZE];
            self.blocks.insert(block, bytes.to_vec());
        }
        Ok(())
    }

    fn read(
        &mut self,
        buffer: &mut [u8],
        block_id: crate::io::SectorId,
        count: u32,
    ) -> Ext4Result<()> {
        let (start, end) = self.range(block_id, count)?;
        for (offset, block) in (start..end).enumerate() {
            let out = &mut buffer[offset * BLOCK_SIZE..(offset + 1) * BLOCK_SIZE];
            match self.blocks.get(&block) {
                Some(bytes) => out.copy_from_slice(bytes),
                None => out.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> crate::io::DeviceGeometry {
        crate::io::DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
    }

    fn capabilities(&self) -> crate::io::DeviceCapabilities {
        crate::io::DeviceCapabilities {
            read_only: false,
            flush: true,
            ..crate::io::DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl crate::runtime::Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let second = self.now.get();
        self.now.set(second + 1);
        Ok(Ext4Timestamp::new(second, 0))
    }
}

/// A small file system whose device and superblock then claim blocks above 32
/// bits, and whose allocator places every new block 2^32 - 1 blocks past its
/// bitmap position, so each tree node it allocates lies above 32 bits.
fn high_filesystem(journaled: bool) -> (Jbd2Dev<SparseDevice>, Ext4FileSystem) {
    let device = SparseDevice {
        blocks: BTreeMap::new(),
        total_blocks: 16 * 1024,
        now: Cell::new(1_700_000_000),
    };
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, false);
    mkfs(&mut dev).unwrap();
    dev.flush().unwrap();
    let mut device = dev.into_inner();
    device.total_blocks = 4 * HIGH;
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, journaled);
    let mut fs = Ext4FileSystem::mount(&mut dev).unwrap();
    fs.superblock.s_blocks_count_hi = 2;
    let mut layout = fs.superblock;
    layout.s_first_data_block = u32::MAX;
    fs.block_allocator = BlockAllocator::new(&layout);
    (dev, fs)
}

fn new_extent_inode() -> Ext4Inode {
    let mut inode = Ext4Inode::default();
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    inode.write_extend_header();
    inode
}

fn data_extent(slot: u32, unwritten: bool) -> Ext4Extent {
    let logical = slot * STEP;
    let physical = DATA_BASE + u64::from(logical);
    if unwritten {
        Ext4Extent::new_unwritten(logical, physical, 2).unwrap()
    } else {
        Ext4Extent::new(logical, physical, 2)
    }
}

fn insert_slot(
    tree: &mut ExtentTree<'_>,
    fs: &mut Ext4FileSystem,
    dev: &mut Jbd2Dev<SparseDevice>,
    slot: u32,
    unwritten: bool,
) {
    tree.insert_extent(fs, data_extent(slot, unwritten), dev)
        .unwrap();
}

fn root_entries(tree: &ExtentTree<'_>) -> Vec<Ext4ExtentIdx> {
    match tree.load_root_from_inode().unwrap() {
        ExtentNode::Index { entries, .. } => entries,
        ExtentNode::Leaf { .. } => Vec::new(),
    }
}

fn child_address(index: &Ext4ExtentIdx) -> u64 {
    (u64::from(index.ei_leaf_hi) << 32) | u64::from(index.ei_leaf_lo)
}

fn read_node(dev: &mut Jbd2Dev<SparseDevice>, block: u64) -> ExtentNode {
    dev.read_block(AbsoluteBN::new(block)).unwrap();
    ExtentTree::parse_node_from_bytes(dev.buffer()).unwrap()
}

/// Logical start and unwritten state of every extent the tree reaches.
fn reached(tree: &mut ExtentTree<'_>, dev: &mut Jbd2Dev<SparseDevice>) -> Vec<(u32, bool)> {
    tree.all_extents(dev)
        .unwrap()
        .iter()
        .map(|extent| (extent.ee_block, extent.is_unwritten()))
        .collect()
}

fn slots(count: u32, unwritten: bool) -> Vec<(u32, bool)> {
    (0..count).map(|slot| (slot * STEP, unwritten)).collect()
}

fn assert_children_lie_above_32_bits(tree: &ExtentTree<'_>) {
    let entries = root_entries(tree);
    assert!(!entries.is_empty());
    for index in &entries {
        assert_eq!(index.ei_leaf_hi, 1);
        assert!(child_address(index) >= HIGH);
    }
}

#[test]
fn a_root_split_above_32_bits_points_at_both_new_leaves() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    for slot in 0..5 {
        insert_slot(&mut tree, &mut fs, &mut dev, slot, false);
    }

    assert_eq!(root_entries(&tree).len(), 2);
    assert_children_lie_above_32_bits(&tree);
    assert_eq!(reached(&mut tree, &mut dev), slots(5, false));
}

#[test]
fn a_leaf_split_below_a_root_above_32_bits_stays_reachable() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let mut count = 0;
    while root_entries(&tree).len() < 3 {
        insert_slot(&mut tree, &mut fs, &mut dev, count, false);
        count += 1;
        assert!(count < 1000);
    }

    assert_children_lie_above_32_bits(&tree);
    assert_eq!(reached(&mut tree, &mut dev), slots(count, false));
}

#[test]
fn a_new_first_extent_lowers_the_key_of_the_first_child() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    for slot in 1..6 {
        insert_slot(&mut tree, &mut fs, &mut dev, slot, false);
    }
    assert_eq!(root_entries(&tree)[0].ei_block, STEP);

    insert_slot(&mut tree, &mut fs, &mut dev, 0, false);
    assert_eq!(root_entries(&tree)[0].ei_block, 0);
    assert_eq!(reached(&mut tree, &mut dev), slots(6, false));
}

#[test]
fn a_full_root_index_splits_into_halves_on_insert() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let mut count = 0;
    while tree.load_root_from_inode().unwrap().header().eh_depth < 2 {
        insert_slot(&mut tree, &mut fs, &mut dev, count, false);
        count += 1;
        assert!(count < 3000);
    }

    // The fifth leaf overflows the four-entry root, which splits two and three.
    let halves: Vec<usize> = root_entries(&tree)
        .iter()
        .map(|index| match read_node(&mut dev, child_address(index)) {
            ExtentNode::Index { entries, .. } => entries.len(),
            ExtentNode::Leaf { .. } => panic!("expected an index child"),
        })
        .collect();
    assert_eq!(halves, vec![2, 3]);
    assert_eq!(reached(&mut tree, &mut dev), slots(count, false));
}

/// Stores a depth-one root whose only child is a leaf of `count` extents, in
/// a block the allocator places above 32 bits. Returns that block.
fn store_single_leaf_root(
    tree: &mut ExtentTree<'_>,
    fs: &mut Ext4FileSystem,
    dev: &mut Jbd2Dev<SparseDevice>,
    count: u32,
) -> AbsoluteBN {
    tree.bind_geometry(&fs.superblock);
    let child_block = fs.alloc_block(dev).unwrap();
    assert!(child_block.raw() >= HIGH);
    tree.add_inode_sectors_for_block(fs).unwrap();
    let entries: Vec<Ext4Extent> = (0..count).map(|slot| data_extent(slot, false)).collect();
    let child = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: entries.len() as u16,
            eh_max: tree.calc_block_eh_max(),
            eh_depth: 0,
            eh_generation: 0,
        },
        entries,
    };
    tree.write_node_to_block(dev, child_block, &child).unwrap();
    let root = ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: vec![Ext4ExtentIdx {
            ei_block: 0,
            ei_leaf_lo: child_block.raw() as u32,
            ei_leaf_hi: (child_block.raw() >> 32) as u16,
            ei_unused: 0,
        }],
    };
    tree.store_root_to_inode(&root).unwrap();
    child_block
}

#[test]
fn a_single_leaf_that_fills_the_inline_root_exactly_is_folded_into_the_inode() {
    let (mut dev, mut fs) = high_filesystem(true);
    let mut inode = new_extent_inode();
    let child_block = {
        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        store_single_leaf_root(&mut tree, &mut fs, &mut dev, 3)
    };
    let free_before = fs.superblock.free_blocks_count();

    fs.with_metadata_transaction(&mut dev, TransactionCredits::metadata(8), |fs, dev| {
        ExtentTree::new(&mut inode, BLOCK_SIZE).insert_extent(fs, data_extent(3, false), dev)
    })
    .unwrap();

    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let root = tree.load_root_from_inode().unwrap();
    assert_eq!(root.header().eh_depth, 0);
    assert_eq!(root.header().eh_entries, 4);
    assert_eq!(reached(&mut tree, &mut dev), slots(4, false));
    // The folded leaf is the block above 32 bits that the allocator hands out again.
    assert_eq!(fs.superblock.free_blocks_count(), free_before + 1);
    assert_eq!(fs.alloc_block(&mut dev).unwrap(), child_block);
}

#[test]
fn an_unwritten_write_below_a_root_above_32_bits_rewrites_the_leaf_in_place() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    for slot in 0..5 {
        insert_slot(&mut tree, &mut fs, &mut dev, slot, true);
    }
    assert_children_lie_above_32_bits(&tree);
    let target = 3 * STEP;

    tree.prepare_unwritten_write(&mut fs, &mut dev, target, 1)
        .unwrap();
    let mut expected = slots(5, true);
    expected.insert(4, (target + 1, true));
    assert_eq!(reached(&mut tree, &mut dev), expected);

    tree.finish_unwritten_write(&mut dev, target, 1).unwrap();
    expected[3] = (target, false);
    assert_eq!(reached(&mut tree, &mut dev), expected);
}

#[test]
fn an_unwritten_write_that_splits_a_full_leaf_above_32_bits_points_at_the_new_leaf() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    tree.bind_geometry(&fs.superblock);
    // The root split leaves two extents on the left, so the right leaf is full
    // once it holds a block's worth of extents.
    let count = 2 + u32::from(tree.calc_block_eh_max());
    for slot in 0..count {
        insert_slot(&mut tree, &mut fs, &mut dev, slot, true);
    }
    assert_eq!(root_entries(&tree).len(), 2);
    let target = (count - 10) * STEP;

    tree.prepare_unwritten_write(&mut fs, &mut dev, target, 1)
        .unwrap();

    assert_eq!(root_entries(&tree).len(), 3);
    assert_children_lie_above_32_bits(&tree);
    let mut expected = slots(count, true);
    expected.insert((count - 9) as usize, (target + 1, true));
    assert_eq!(reached(&mut tree, &mut dev), expected);
}

#[test]
fn a_split_reserves_its_nodes_and_the_groups_it_can_allocate_in() {
    let (_, mut fs) = high_filesystem(false);
    for (groups, depth, credits) in [
        (1, 0, 7),
        (1, 3, 13),
        (2, 0, 10),
        (3, 0, 10),
        (3, 1, 15),
        (100, 3, 25),
    ] {
        fs.group_count = groups;
        assert_eq!(
            extent_split_transaction_credits(&fs, depth),
            Ok(credits),
            "{groups} groups, depth {depth}"
        );
    }
}

#[test]
fn freeing_the_nodes_of_a_tree_above_32_bits_frees_each_leaf_it_points_at() {
    let (mut dev, mut fs) = high_filesystem(false);
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    for slot in 0..5 {
        insert_slot(&mut tree, &mut fs, &mut dev, slot, false);
    }
    assert_children_lie_above_32_bits(&tree);
    let free = fs.superblock.free_blocks_count();

    // Each leaf lies above 32 bits; only its whole address names a block the
    // allocator holds.
    tree.free_external_nodes(&mut fs, &mut dev).unwrap();
    assert_eq!(
        fs.superblock.free_blocks_count(),
        free + root_entries(&tree).len() as u64
    );
}
