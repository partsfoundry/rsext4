//! Tests that pin the header geometry checks of node parsing, the end of the
//! at-or-after search, the leaf block that owns a logical block, and which
//! children a range collection descends into.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{blockdev::MetadataBlockRead, error::ErrorContext};

/// A metadata reader that serves whole node blocks from a list, at any block
/// number, and records each block it is asked for.
struct SparseReader {
    total_blocks: u64,
    nodes: Vec<(u64, Vec<u8>)>,
    reads: Vec<u64>,
}

impl SparseReader {
    fn new(total_blocks: u64) -> Self {
        Self {
            total_blocks,
            nodes: Vec::new(),
            reads: Vec::new(),
        }
    }

    fn put_leaf(&mut self, block: u64, extents: &[Ext4Extent]) {
        let mut bytes = vec![0u8; BLOCK_SIZE];
        let entry_size = Ext4Extent::disk_size();
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: extents.len() as u16,
            eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size()) / entry_size) as u16,
            eh_depth: 0,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
        for (slot, extent) in extents.iter().enumerate() {
            let start = Ext4ExtentHeader::disk_size() + slot * entry_size;
            extent.to_disk_bytes(&mut bytes[start..start + entry_size]);
        }
        self.nodes.push((block, bytes));
    }
}

impl MetadataBlockRead for SparseReader {
    fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    fn with_block<T>(
        &mut self,
        block: AbsoluteBN,
        inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        self.reads.push(block.raw());
        let bytes = self
            .nodes
            .iter()
            .find(|(number, _)| *number == block.raw())
            .map(|(_, bytes)| bytes.as_slice())
            .ok_or_else(Ext4Error::io)?;
        inspect(bytes)
    }
}

fn inline_header(entries: u16, max: u16, depth: u16) -> [u8; 60] {
    let mut bytes = raw_leaf(&[], depth);
    Ext4ExtentHeader {
        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
        eh_entries: entries,
        eh_max: max,
        eh_depth: depth,
        eh_generation: 0,
    }
    .to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
    bytes
}

fn leaf_with_header(extents: &[Ext4Extent], entries: u16, max: u16) -> [u8; 60] {
    let mut bytes = raw_leaf(extents, 0);
    bytes[..Ext4ExtentHeader::disk_size()]
        .copy_from_slice(&inline_header(entries, max, 0)[..Ext4ExtentHeader::disk_size()]);
    bytes
}

fn parse_error(bytes: &[u8]) -> Ext4Error {
    match ExtentTree::parse_node(bytes) {
        Ok(_) => panic!("the node must be refused"),
        Err(error) => error,
    }
}

fn operation(error: Ext4Error) -> Option<ErrorContext> {
    error.context()
}

fn geometry() -> Option<ErrorContext> {
    Some(ErrorContext::Operation {
        op: "extent:header_geometry",
    })
}

fn index_root(children: &[(u32, u64)]) -> ExtentNode {
    ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: children.len() as u16,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: children
            .iter()
            .map(|&(key, block)| Ext4ExtentIdx {
                ei_block: key,
                ei_leaf_lo: block as u32,
                ei_leaf_hi: (block >> 32) as u16,
                ei_unused: 0,
            })
            .collect(),
    }
}

fn inode_with_root(root: &ExtentNode) -> Ext4Inode {
    let mut inode = new_extent_inode();
    ExtentTree::new(&mut inode, BLOCK_SIZE)
        .store_root_to_inode(root)
        .unwrap();
    inode
}

#[test]
fn a_node_shorter_than_its_header_is_truncated() {
    let error = parse_error(&[0u8; 5]);
    assert_eq!(
        operation(error),
        Some(ErrorContext::Operation {
            op: "extent:header_truncated",
        })
    );
}

#[test]
fn a_bare_header_has_no_room_for_its_entries() {
    let bytes = inline_header(0, 4, 0);
    let error = parse_error(&bytes[..Ext4ExtentHeader::disk_size()]);
    assert_eq!(operation(error), geometry());
}

#[test]
fn an_empty_leaf_with_no_capacity_is_refused() {
    let error = parse_error(&inline_header(0, 0, 0));
    assert_eq!(operation(error), geometry());
}

#[test]
fn more_entries_than_the_header_maximum_are_refused() {
    let extents = [
        Ext4Extent::new(0, 100, 1),
        Ext4Extent::new(1, 101, 1),
        Ext4Extent::new(2, 102, 1),
    ];
    let error = parse_error(&leaf_with_header(&extents, 3, 2));
    assert_eq!(operation(error), geometry());
}

#[test]
fn the_header_maximum_may_be_below_the_buffer_capacity_but_not_above_it() {
    let extents = [Ext4Extent::new(0, 100, 1)];
    let Some(ExtentNode::Leaf { header, entries }) =
        ExtentTree::parse_node(&leaf_with_header(&extents, 1, 3)).ok()
    else {
        panic!("a depth 0 node within capacity is a leaf");
    };
    assert_eq!((header.eh_max, entries.len()), (3, 1));

    let error = parse_error(&leaf_with_header(&extents, 1, 5));
    assert_eq!(operation(error), geometry());
}

#[test]
fn an_index_node_without_entries_is_refused() {
    let error = parse_error(&inline_header(0, 4, 1));
    assert_eq!(
        operation(error),
        Some(ErrorContext::Operation {
            op: "extent:empty_index",
        })
    );
}

#[test]
fn the_search_at_or_after_skips_an_extent_that_ends_at_the_target() {
    let first = Ext4Extent::new(0, 100, 2);
    let second = Ext4Extent::new(5, 200, 1);
    let mut inode = new_extent_inode();
    write_raw_inline_node(&mut inode, &raw_leaf(&[first, second], 0));
    let mut reader = SparseReader::new(1 << 20);
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);

    let found = tree.find_extent_at_or_after(&mut reader, 1).unwrap();
    assert_eq!(found.map(|extent| extent.ee_block), Some(0));
    let found = tree.find_extent_at_or_after(&mut reader, 2).unwrap();
    assert_eq!(found.map(|extent| extent.ee_block), Some(5));
    assert!(
        tree.find_extent_at_or_after(&mut reader, 6)
            .unwrap()
            .is_none()
    );
}

#[test]
fn the_owning_leaf_block_keeps_both_halves_of_its_address() {
    let child = (1u64 << 32) + 7;
    let mut reader = SparseReader::new((1 << 32) + 1024);
    reader.put_leaf(child, &[Ext4Extent::new(0, 1000, 2)]);
    let mut inode = inode_with_root(&index_root(&[(0, child)]));
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);

    assert_eq!(
        tree.external_leaf_block(&mut reader, 1).unwrap(),
        Some(AbsoluteBN::new(child))
    );
    let error = tree.external_leaf_block(&mut reader, 2).unwrap_err();
    assert_eq!(
        operation(error),
        Some(ErrorContext::Operation {
            op: "extent:leaf_mapping_missing",
        })
    );
}

fn three_leaf_tree() -> (Ext4Inode, SparseReader) {
    let mut reader = SparseReader::new(1 << 20);
    reader.put_leaf(50, &[Ext4Extent::new(0, 1000, 10)]);
    reader.put_leaf(51, &[Ext4Extent::new(10, 2000, 10)]);
    reader.put_leaf(52, &[Ext4Extent::new(20, 3000, 5)]);
    let inode = inode_with_root(&index_root(&[(0, 50), (10, 51), (20, 52)]));
    (inode, reader)
}

#[test]
fn a_range_on_the_last_block_of_a_child_descends_into_that_child_alone() {
    let (mut inode, mut reader) = three_leaf_tree();
    let runs = ExtentTree::new(&mut inode, BLOCK_SIZE)
        .initialized_runs_with_reader(&mut reader, 9, 9)
        .unwrap();
    assert_eq!(
        runs,
        [ExtentRun {
            logical_start: 9,
            physical_start: AbsoluteBN::new(1009),
            len: 1,
        }]
    );
    assert_eq!(reader.reads, [50]);
}

#[test]
fn a_range_on_the_first_block_of_a_child_descends_into_that_child_alone() {
    let (mut inode, mut reader) = three_leaf_tree();
    let runs = ExtentTree::new(&mut inode, BLOCK_SIZE)
        .initialized_runs_with_reader(&mut reader, 10, 10)
        .unwrap();
    assert_eq!(
        runs,
        [ExtentRun {
            logical_start: 10,
            physical_start: AbsoluteBN::new(2000),
            len: 1,
        }]
    );
    assert_eq!(reader.reads, [51]);
}
