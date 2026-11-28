//! Tests that pin the bounds of node validation, the address of a child read, the
//! sector accounting of the inode and the fit check of a root collapse.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId, mkfs, runtime::Clock,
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

fn operation(error: &Ext4Error) -> Option<&'static str> {
    error.context().iter().find_map(|context| match context {
        crate::error::ErrorContext::Operation { op } => Some(*op),
        _ => None,
    })
}

fn header(depth: u16, entries: u16, max: u16) -> Ext4ExtentHeader {
    Ext4ExtentHeader {
        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
        eh_entries: entries,
        eh_max: max,
        eh_depth: depth,
        eh_generation: 0,
    }
}

fn small_superblock() -> Ext4Superblock {
    Ext4Superblock {
        s_blocks_count_lo: 1024,
        ..Ext4Superblock::default()
    }
}

#[test]
fn bind_geometry_takes_every_field_from_the_superblock() {
    let mut inode = Ext4Inode::default();
    let mut tree = ExtentTree::new(&mut inode, 1024);
    let superblock = Ext4Superblock {
        s_log_block_size: 2,
        s_first_data_block: 1,
        s_blocks_count_lo: 1000,
        ..Ext4Superblock::default()
    };
    tree.bind_geometry(&superblock);
    assert_eq!(tree.block_size, 4096);
    assert_eq!(tree.first_data_block, 1);
    assert_eq!(tree.filesystem_blocks, 1000);
}

#[test]
fn a_range_may_end_exactly_at_the_last_block() {
    let superblock = small_superblock();
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::with_checksum(&mut inode, &superblock, InodeNumber::new(12).unwrap());
    tree.validate_physical_range(1000, 24, 2048)
        .expect("a range ending at the filesystem size is inside it");
    let error = tree.validate_physical_range(1000, 25, 2048).unwrap_err();
    assert_eq!(operation(&error), Some("extent:physical_range"));
}

#[test]
fn the_deepest_allowed_node_passes_and_one_deeper_or_a_bad_magic_does_not() {
    let superblock = small_superblock();
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::with_checksum(&mut inode, &superblock, InodeNumber::new(12).unwrap());
    let leaf = |header| ExtentNode::Leaf {
        header,
        entries: Vec::new(),
    };

    tree.validate_node(
        &leaf(header(ExtentTree::MAX_DEPTH, 0, 4)),
        None,
        None,
        1024,
        true,
    )
    .expect("the maximum depth is allowed");
    let error = tree
        .validate_node(
            &leaf(header(ExtentTree::MAX_DEPTH + 1, 0, 4)),
            None,
            None,
            1024,
            true,
        )
        .unwrap_err();
    assert_eq!(operation(&error), Some("extent:header"));

    let mut bad_magic = header(0, 0, 4);
    bad_magic.eh_magic ^= 1;
    let error = tree
        .validate_node(&leaf(bad_magic), None, None, 1024, true)
        .unwrap_err();
    assert_eq!(operation(&error), Some("extent:header"));
}

#[test]
fn a_header_count_that_disagrees_with_the_entries_is_refused() {
    let superblock = small_superblock();
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::with_checksum(&mut inode, &superblock, InodeNumber::new(12).unwrap());
    let node = ExtentNode::Leaf {
        header: header(0, 1, 4),
        entries: Vec::new(),
    };
    let error = tree
        .validate_node(&node, None, None, 1024, true)
        .unwrap_err();
    assert_eq!(operation(&error), Some("extent:node_capacity"));
}

#[test]
fn a_node_with_no_capacity_is_refused_even_when_empty() {
    let superblock = small_superblock();
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::with_checksum(&mut inode, &superblock, InodeNumber::new(12).unwrap());
    let node = ExtentNode::Leaf {
        header: header(0, 0, 0),
        entries: Vec::new(),
    };
    let error = tree
        .validate_node(&node, None, None, 1024, true)
        .unwrap_err();
    assert_eq!(operation(&error), Some("extent:node_capacity"));
}

/// Answers every read with an empty leaf and records the block it was asked for.
struct RecordingReader {
    requested: Vec<u64>,
}

impl MetadataBlockRead for RecordingReader {
    fn total_blocks(&self) -> u64 {
        u64::MAX
    }

    fn with_block<T>(
        &mut self,
        block: AbsoluteBN,
        inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        self.requested.push(block.raw());
        let mut bytes = vec![0u8; BLOCK_SIZE];
        header(0, 0, 340).to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
        inspect(&bytes)
    }
}

#[test]
fn a_child_read_uses_the_high_bits_of_its_address() {
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let mut reader = RecordingReader {
        requested: Vec::new(),
    };
    let index = Ext4ExtentIdx {
        ei_block: 0,
        ei_leaf_lo: 5,
        ei_leaf_hi: 1,
        ei_unused: 0,
    };
    tree.read_child_node(&mut reader, &index, 0).unwrap();
    assert_eq!(reader.requested, vec![(1u64 << 32) + 5]);
}

#[test]
fn adding_one_block_of_sectors_is_bounded_by_the_small_file_limit() {
    let (_dev, mut fs) = mounted();
    fs.superblock.s_feature_ro_compat &= !Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
    let sectors = (BLOCK_SIZE / 512) as u32;

    let mut inode = Ext4Inode {
        i_blocks_lo: u32::MAX - sectors,
        ..Default::default()
    };
    ExtentTree::new(&mut inode, BLOCK_SIZE)
        .can_add_inode_sectors_for_block(&fs)
        .expect("one block still fits below the limit");

    let mut inode = Ext4Inode {
        i_blocks_lo: u32::MAX - sectors / 2,
        ..Default::default()
    };
    let error = ExtentTree::new(&mut inode, BLOCK_SIZE)
        .can_add_inode_sectors_for_block(&fs)
        .unwrap_err();
    assert_eq!(operation(&error), Some("inode:set_blocks_count"));
}

fn leaf_of(fs: &mut Ext4FileSystem, dev: &mut Device, count: u16) -> ExtentNode {
    let entries = (0..count)
        .map(|i| {
            let block = fs.alloc_block(dev).unwrap();
            Ext4Extent::new(u32::from(i) * 10, block.raw(), 1)
        })
        .collect();
    ExtentNode::Leaf {
        header: header(0, count, 340),
        entries,
    }
}

#[test]
fn a_child_that_fills_the_inline_root_exactly_is_collapsed() {
    let (mut dev, mut fs) = mounted();
    let child_block = fs.alloc_block(&mut dev).unwrap();
    let child = leaf_of(&mut fs, &mut dev, 4);
    let mut inode = Ext4Inode {
        i_blocks_lo: (BLOCK_SIZE / 512) as u32,
        ..Default::default()
    };
    let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, InodeNumber::new(12).unwrap());
    assert!(
        tree.collapse_external_root_child(&mut fs, &mut dev, child_block, child)
            .unwrap()
    );
    let root = tree.load_root_from_inode().unwrap();
    assert_eq!(root.header().eh_entries, 4);
    assert_eq!(root.header().eh_max, 4);
    assert_eq!(inode.i_blocks_lo, 0);
}

#[test]
fn a_child_larger_than_the_inline_root_is_left_alone() {
    let (mut dev, mut fs) = mounted();
    let child_block = fs.alloc_block(&mut dev).unwrap();
    let child = leaf_of(&mut fs, &mut dev, 5);
    let mut inode = Ext4Inode {
        i_blocks_lo: (BLOCK_SIZE / 512) as u32,
        ..Default::default()
    };
    let before = inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, InodeNumber::new(12).unwrap());
    assert!(
        !tree
            .collapse_external_root_child(&mut fs, &mut dev, child_block, child)
            .unwrap()
    );
    assert_eq!(inode.i_block, before.i_block);
    assert_eq!(inode.i_blocks_lo, before.i_blocks_lo);
}

/// Reports more than 2^32 blocks and answers every read with an empty leaf.
struct EmptyLeafDevice;

impl BlockIo for EmptyLeafDevice {
    fn write(&mut self, _buffer: &[u8], _sector: SectorId, _count: u32) -> Ext4Result<()> {
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], _sector: SectorId, _count: u32) -> Ext4Result<()> {
        buffer.fill(0);
        for block in buffer.chunks_mut(BLOCK_SIZE) {
            header(0, 0, 340).to_disk_bytes(&mut block[..Ext4ExtentHeader::disk_size()]);
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, 1 << 33)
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

impl Clock for EmptyLeafDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

#[test]
fn external_node_blocks_reports_child_addresses_with_their_high_bits() {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, EmptyLeafDevice, false);
    let mut inode = Ext4Inode::default();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let root = ExtentNode::Index {
        header: header(1, 1, 4),
        entries: vec![Ext4ExtentIdx {
            ei_block: 0,
            ei_leaf_lo: 5,
            ei_leaf_hi: 1,
            ei_unused: 0,
        }],
    };
    tree.store_root_to_inode(&root).unwrap();
    assert_eq!(
        tree.external_node_blocks(&mut dev).unwrap(),
        vec![AbsoluteBN::new((1 << 32) + 5)]
    );
}

fn bare_device() -> Device {
    let device = MemoryDevice {
        bytes: vec![0; 64 * BLOCK_SIZE],
    };
    Jbd2Dev::initial_jbd2dev(0, device, false)
}

fn index_node(count: u16, max: u16) -> ExtentNode {
    ExtentNode::Index {
        header: header(1, count, max),
        entries: (0..u32::from(count))
            .map(|i| Ext4ExtentIdx {
                ei_block: i,
                ei_leaf_lo: 1 + i % 60,
                ei_leaf_hi: 0,
                ei_unused: 0,
            })
            .collect(),
    }
}

fn leaf_node(count: u16, max: u16) -> ExtentNode {
    ExtentNode::Leaf {
        header: header(0, count, max),
        entries: (0..u32::from(count))
            .map(|i| Ext4Extent::new(i, u64::from(1 + i % 60), 1))
            .collect(),
    }
}

fn stored_bytes(dev: &mut Device, block: u64) -> Vec<u8> {
    dev.read_block(AbsoluteBN::new(block)).unwrap();
    dev.buffer().to_vec()
}

#[test]
fn a_full_index_block_is_written_entry_for_entry() {
    let mut dev = bare_device();
    let mut inode = Ext4Inode::default();
    let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let node = index_node(340, 340);
    tree.write_node_to_block(&mut dev, AbsoluteBN::new(10), &node)
        .unwrap();
    let stored = ExtentTree::parse_node_from_bytes(&stored_bytes(&mut dev, 10)).unwrap();
    match (stored, node) {
        (ExtentNode::Index { entries: got, .. }, ExtentNode::Index { entries: want, .. }) => {
            let key = |entries: &[Ext4ExtentIdx]| {
                entries
                    .iter()
                    .map(|index| (index.ei_block, index.ei_leaf_lo, index.ei_leaf_hi))
                    .collect::<Vec<_>>()
            };
            assert_eq!(key(&got), key(&want));
        }
        _ => panic!("expected an index node"),
    }
}

/// A handle that believes blocks are twice the device's size stops writing at the end of
/// the device block instead of running past it.
#[test]
fn entries_past_the_end_of_the_device_block_are_not_written() {
    let entry = Ext4Extent::disk_size();
    let last = Ext4ExtentHeader::disk_size() + 339 * entry;
    for node in [index_node(400, 600), leaf_node(400, 600)] {
        let mut dev = bare_device();
        let mut inode = Ext4Inode::default();
        let tree = ExtentTree::new(&mut inode, 2 * BLOCK_SIZE);
        tree.write_node_to_block(&mut dev, AbsoluteBN::new(10), &node)
            .unwrap();
        let bytes = stored_bytes(&mut dev, 10);
        let mut expected = vec![0u8; entry];
        match &node {
            ExtentNode::Index { entries, .. } => entries[339].to_disk_bytes(&mut expected),
            ExtentNode::Leaf { entries, .. } => entries[339].to_disk_bytes(&mut expected),
        }
        assert_eq!(&bytes[last..last + entry], expected.as_slice());
    }
}
