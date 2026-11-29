//! Tests that pin the root, internal node, lookup and readdir boundaries.

use alloc::{vec, vec::Vec};

use super::{
    MockBlockDevice, create_test_dir_inode, create_test_fs, directory_leaf, linux_htree_root_block,
};
use crate::{
    blockdev::Jbd2Dev,
    dir::MountedDirectoryRead,
    disknode::Ext4Inode,
    entries::{Ext4DirEntry2, Ext4DxRootInfo},
    error::{Ext4Error, Ext4ErrorKind},
    ext4::Ext4FileSystem,
    hashtree::{
        HashTreeError, HashTreeManager, HashTreeNode, calculate_hash, read_indexed_directory_range,
    },
    superblock::Ext4Superblock,
};

const BLOCK_SIZE_BYTES: usize = 4096;
const FIRST_PHYSICAL_BLOCK: usize = 10;

/// A mounted test directory whose logical block `n` is physical block `10 + n`.
fn mounted_directory(
    blocks: &[Vec<u8>],
    superblock_flags: u32,
) -> (Ext4FileSystem, Jbd2Dev<MockBlockDevice>, Ext4Inode) {
    let mut fs = create_test_fs();
    fs.superblock.s_flags = superblock_flags;
    fs.superblock.s_blocks_count_lo = 256;

    let mut device = MockBlockDevice::new(1024 * 1024);
    device.is_open = true;
    for (index, data) in blocks.iter().enumerate() {
        let offset = (FIRST_PHYSICAL_BLOCK + index) * BLOCK_SIZE_BYTES;
        device.data[offset..offset + BLOCK_SIZE_BYTES].copy_from_slice(data);
    }
    let block_dev = Jbd2Dev::initial_jbd2dev(0, device, false);

    let count = u32::try_from(blocks.len()).unwrap();
    let mut inode = create_test_dir_inode();
    inode.i_size_lo = count * 4096;
    inode.i_blocks_lo = count * 8;
    for (index, pointer) in inode.i_block.iter_mut().take(blocks.len()).enumerate() {
        *pointer = u32::try_from(FIRST_PHYSICAL_BLOCK + index).unwrap();
    }
    (fs, block_dev, inode)
}

/// A leaf block holding the given `(inode, record length, name length, name)` records in order.
fn leaf_records(records: &[(u32, u16, u8, &[u8])]) -> Vec<u8> {
    let mut block = vec![0_u8; BLOCK_SIZE_BYTES];
    let mut offset = 0;
    for (inode, record_len, name_len, name) in records {
        block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
        block[offset + 4..offset + 6].copy_from_slice(&record_len.to_le_bytes());
        block[offset + 6] = *name_len;
        block[offset + 7] = Ext4DirEntry2::EXT4_FT_REG_FILE;
        block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
        offset += usize::from(*record_len);
    }
    block
}

/// The smallest root a parser accepts: both dot records and one index entry.
fn smallest_root() -> Vec<u8> {
    let mut root = vec![0_u8; 40];
    root[0..4].copy_from_slice(&2_u32.to_le_bytes());
    root[4..6].copy_from_slice(&12_u16.to_le_bytes());
    root[6] = 1;
    root[8] = b'.';
    root[12..16].copy_from_slice(&2_u32.to_le_bytes());
    root[16..18].copy_from_slice(&28_u16.to_le_bytes());
    root[18] = 2;
    root[20..22].copy_from_slice(b"..");
    root[28] = Ext4DxRootInfo::DX_HASH_HALF_MD4;
    root[29] = Ext4DxRootInfo::INFO_LENGTH;
    root[32..34].copy_from_slice(&1_u16.to_le_bytes());
    root[34..36].copy_from_slice(&1_u16.to_le_bytes());
    root[36..40].copy_from_slice(&1_u32.to_le_bytes());
    root
}

/// The smallest internal node a parser accepts: an empty record and one index entry.
fn smallest_internal_node() -> Vec<u8> {
    let mut node = vec![0_u8; 16];
    node[4..6].copy_from_slice(&16_u16.to_le_bytes());
    node[8..10].copy_from_slice(&1_u16.to_le_bytes());
    node[10..12].copy_from_slice(&1_u16.to_le_bytes());
    node[12..16].copy_from_slice(&1_u32.to_le_bytes());
    node
}

fn manager() -> HashTreeManager {
    HashTreeManager::new(create_test_fs().superblock.s_hash_seed)
}

fn is_corrupted(error: &Ext4Error) -> bool {
    error.kind() == Ext4ErrorKind::Corrupted
}

#[test]
fn a_root_of_exactly_the_header_and_one_entry_parses() {
    let node = manager()
        .parse_root_node(&smallest_root(), false, 1)
        .unwrap();
    let HashTreeNode::Root {
        hash_version,
        indirect_levels,
        entries,
    } = node
    else {
        panic!("expected a root node");
    };
    assert_eq!(hash_version, Ext4DxRootInfo::DX_HASH_HALF_MD4);
    assert_eq!(indirect_levels, 0);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].block, 1);
}

#[test]
fn a_root_shorter_than_its_header_is_too_small() {
    assert_eq!(
        manager().parse_root_node(&[0_u8; 30], false, 1).err(),
        Some(HashTreeError::BufferTooSmall)
    );
}

#[test]
fn each_root_info_field_alone_marks_the_root_corrupted() {
    let corruptions: [(usize, u8); 3] = [(29, Ext4DxRootInfo::INFO_LENGTH + 1), (31, 1), (30, 2)];
    for (offset, value) in corruptions {
        let mut root = linux_htree_root_block(false);
        root[offset] = value;
        assert_eq!(
            manager().parse_root_node(&root, false, 1).err(),
            Some(HashTreeError::CorruptedHashTree),
            "byte {offset} set to {value}"
        );
    }
}

#[test]
fn a_root_whose_dot_record_names_another_byte_is_corrupted() {
    let mut root = linux_htree_root_block(false);
    root[8] = b'x';
    assert_eq!(
        manager().parse_root_node(&root, false, 1).err(),
        Some(HashTreeError::CorruptedHashTree)
    );
}

#[test]
fn consecutive_index_entries_may_share_a_hash() {
    let mut root = linux_htree_root_block(false);
    root[34..36].copy_from_slice(&2_u16.to_le_bytes());
    root[40..44].copy_from_slice(&0_u32.to_le_bytes());
    root[44..48].copy_from_slice(&2_u32.to_le_bytes());
    let node = manager().parse_root_node(&root, false, 1).unwrap();
    let HashTreeNode::Root { entries, .. } = node else {
        panic!("expected a root node");
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].hash, 0);
    assert_eq!(entries[1].block, 2);
}

#[test]
fn an_internal_node_of_exactly_the_header_and_one_entry_parses() {
    let node = manager()
        .parse_internal_node(&smallest_internal_node(), false)
        .unwrap();
    let HashTreeNode::Internal { entries } = node else {
        panic!("expected an internal node");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].block, 1);
}

#[test]
fn an_internal_node_shorter_than_its_header_is_too_small() {
    // The length is checked first, so a short node whose first record also
    // names an inode is too small rather than corrupted.
    let mut node = [0_u8; 12];
    node[0] = 1;
    assert_eq!(
        manager().parse_internal_node(&node, false).err(),
        Some(HashTreeError::BufferTooSmall)
    );
}

#[test]
fn each_internal_record_field_alone_marks_the_node_corrupted() {
    let corruptions: [(usize, u8); 4] = [(0, 5), (4, 12), (6, 1), (7, 1)];
    for (offset, value) in corruptions {
        let mut node = smallest_internal_node();
        node[offset] = value;
        assert_eq!(
            manager().parse_internal_node(&node, false).err(),
            Some(HashTreeError::CorruptedHashTree),
            "byte {offset} set to {value}"
        );
    }
}

#[test]
fn an_indexed_lookup_does_not_search_leaves_outside_the_hash_range() {
    let blocks = [
        linux_htree_root_block(false),
        directory_leaf(41, b"indexed-entry"),
        directory_leaf(42, b"stray-entry"),
    ];
    let (mut fs, mut block_dev, inode) =
        mounted_directory(&blocks, Ext4Superblock::EXT4_FLAGS_SIGNED_HASH);
    let root_inode = fs.root_inode;
    let manager = HashTreeManager::new(fs.superblock.s_hash_seed);

    let found = manager
        .lookup(
            &mut fs,
            &mut block_dev,
            root_inode,
            &inode,
            b"indexed-entry",
        )
        .unwrap();
    assert_eq!(found.inode.raw(), 41);
    assert_eq!(
        manager
            .lookup(&mut fs, &mut block_dev, root_inode, &inode, b"stray-entry")
            .err(),
        Some(HashTreeError::EntryNotFound)
    );
}

#[test]
fn the_unsigned_hash_flag_selects_the_unsigned_variant_of_the_root_hash() {
    let name = "\u{e9}t\u{e9}".as_bytes();
    let cases = [
        (
            Ext4Superblock::EXT4_FLAGS_UNSIGNED_HASH,
            Ext4DxRootInfo::DX_HASH_HALF_MD4_UNSIGNED,
        ),
        (
            Ext4Superblock::EXT4_FLAGS_SIGNED_HASH,
            Ext4DxRootInfo::DX_HASH_HALF_MD4,
        ),
    ];
    for (flags, expected_version) in cases {
        let blocks = [linux_htree_root_block(false)];
        let (mut fs, mut block_dev, inode) = mounted_directory(&blocks, flags);
        let directory = fs.root_inode;
        let manager = HashTreeManager::new(fs.superblock.s_hash_seed);
        let mut reader = MountedDirectoryRead::new(&mut fs, &mut block_dev, directory, inode);
        let (search, _) = manager.prepare_search(&mut reader, name).unwrap();
        assert_eq!(search.hash_version, expected_version, "flags {flags}");
        assert_eq!(
            search.target_hash,
            calculate_hash(name, expected_version, &manager.hash_seed)
                .unwrap()
                .major,
            "flags {flags}"
        );
    }
}

fn read_range(leaf: Vec<u8>) -> Result<Vec<Vec<u8>>, Ext4Error> {
    let blocks = [linux_htree_root_block(false), leaf];
    let (mut fs, mut block_dev, inode) =
        mounted_directory(&blocks, Ext4Superblock::EXT4_FLAGS_SIGNED_HASH);
    let directory = fs.root_inode;
    let range =
        read_indexed_directory_range(&mut fs, &mut block_dev, directory, &inode, (0, 0, 0))?;
    Ok(range
        .records
        .into_iter()
        .map(|record| record.name)
        .collect())
}

#[test]
fn readdir_accepts_a_bare_header_record_and_a_name_that_fills_its_record() {
    let leaf = leaf_records(&[
        (0, 8, 0, b""),
        (31, 12, 4, b"abcd"),
        (32, 4096 - 20, 4, b"last"),
    ]);
    let mut names = read_range(leaf).unwrap();
    names.sort();
    assert_eq!(
        names,
        [
            b".".to_vec(),
            b"..".to_vec(),
            b"abcd".to_vec(),
            b"last".to_vec()
        ]
    );
}

#[test]
fn readdir_refuses_a_record_shorter_than_its_header() {
    let leaf = leaf_records(&[(31, 4, 0, b"")]);
    let error = read_range(leaf).unwrap_err();
    assert!(is_corrupted(&error), "{error:?}");
}

#[test]
fn readdir_refuses_a_record_that_runs_past_the_block() {
    let leaf = leaf_records(&[(31, 12, 1, b"a"), (32, 4096, 1, b"b")]);
    let error = read_range(leaf).unwrap_err();
    assert!(is_corrupted(&error), "{error:?}");
}

#[test]
fn readdir_refuses_a_name_longer_than_its_record() {
    let leaf = leaf_records(&[(31, 12, 5, b"abcd"), (0x41, 4096 - 12, 1, b"b")]);
    let error = read_range(leaf).unwrap_err();
    assert!(is_corrupted(&error), "{error:?}");
}

#[test]
fn readdir_reads_a_collision_continuation_leaf_into_the_same_range() {
    let mut root = linux_htree_root_block(false);
    root[34..36].copy_from_slice(&2_u16.to_le_bytes());
    root[40..44].copy_from_slice(&0x1000_0001_u32.to_le_bytes());
    root[44..48].copy_from_slice(&2_u32.to_le_bytes());
    let blocks = [
        root,
        directory_leaf(41, b"first"),
        directory_leaf(42, b"continued"),
    ];
    let (mut fs, mut block_dev, inode) =
        mounted_directory(&blocks, Ext4Superblock::EXT4_FLAGS_SIGNED_HASH);
    let directory = fs.root_inode;

    let range = read_indexed_directory_range(&mut fs, &mut block_dev, directory, &inode, (0, 0, 0))
        .unwrap();
    assert_eq!(range.next_start, None);
    let mut names: Vec<_> = range
        .records
        .iter()
        .map(|record| record.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            b".".to_vec(),
            b"..".to_vec(),
            b"continued".to_vec(),
            b"first".to_vec()
        ]
    );
    for record in &range.records {
        assert_eq!(record.collision, 0, "{:?}", record.name);
    }
}
