//! Directory enumeration and lookup refuse malformed records and reuse
//! cached hash ranges only while they stay current.

use crate::{
    bmalloc::AbsoluteBN,
    checksum::{update_ext4_dirblock_csum32, update_ext4_dx_checksum},
    crc32c::ext4_superblock_has_metadata_csum,
    error::ErrorContext,
};

use super::*;

const LONG_NAME_COUNT: usize = 60;

fn operation(error: Ext4Error) -> &'static str {
    match error.context() {
        Some(ErrorContext::Operation { op }) => op,
        _ => panic!("the error names its operation"),
    }
}

fn context() -> MutationContext {
    MutationContext::new(0, 0, 0, 0)
}

fn create_subdirectory(mount: &mut TestMount, name: &[u8]) -> InodeNumber {
    let root = mount.root_inode();
    mount
        .create_directory(
            context(),
            root,
            FileName::new(name).unwrap(),
            FilePermissions::new(0o755).unwrap(),
        )
        .unwrap()
        .number
}

/// Physical block that holds `logical` of `directory`.
fn physical_block(mount: &mut TestMount, directory: InodeNumber, logical: u32) -> AbsoluteBN {
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap();
    crate::loopfile::resolve_inode_blocks(
        &mut mount.filesystem,
        &mut mount.device,
        directory,
        &mut inode,
    )
    .unwrap()[&logical]
}

/// Edits one directory leaf block and seals it with a matching checksum.
fn rewrite_leaf(
    mount: &mut TestMount,
    directory: InodeNumber,
    logical: u32,
    edit: impl FnOnce(&mut [u8]),
) {
    let block = physical_block(mount, directory, logical);
    let generation = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap()
        .i_generation;
    let superblock = mount.filesystem.superblock;
    mount
        .filesystem
        .datablock_cache
        .modify_metadata(&mut mount.device, block, |data| {
            edit(data);
            update_ext4_dirblock_csum32(&superblock, directory.raw(), generation, data);
        })
        .unwrap();
}

/// Edits one hash-tree index block and seals it with a matching checksum.
fn rewrite_index(
    mount: &mut TestMount,
    directory: InodeNumber,
    logical: u32,
    edit: impl FnOnce(&mut [u8]),
) {
    let block = physical_block(mount, directory, logical);
    let generation = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap()
        .i_generation;
    let superblock = mount.filesystem.superblock;
    mount
        .filesystem
        .datablock_cache
        .modify_metadata(&mut mount.device, block, |data| {
            edit(data);
            assert!(update_ext4_dx_checksum(
                &superblock,
                directory.raw(),
                generation,
                data
            ));
        })
        .unwrap();
}

fn put_record(block: &mut [u8], offset: usize, inode: u32, record_len: usize, name_len: u8) {
    block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
    block[offset + 4..offset + 6].copy_from_slice(&(record_len as u16).to_le_bytes());
    block[offset + 6] = name_len;
    block[offset + 7] = 0;
}

/// Returns the end of the record area, before any checksum tail.
fn record_area_end(mount: &TestMount) -> usize {
    let tail = if ext4_superblock_has_metadata_csum(&mount.filesystem.superblock) {
        12
    } else {
        0
    };
    mount.filesystem.block_size() - tail
}

/// Builds a linear directory whose records after `..` are written by
/// `edit`, which receives the block and the end of its record area.
fn linear_directory_with(edit: impl FnOnce(&mut [u8], usize)) -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let directory = create_subdirectory(&mut mount, b"linear");
    let end = record_area_end(&mount);
    rewrite_leaf(&mut mount, directory, 0, |block| {
        // `..` keeps its inode and name and gives up its slack.
        block[16..18].copy_from_slice(&12_u16.to_le_bytes());
        edit(block, end);
    });
    (mount, directory)
}

fn read_all(mount: &mut TestMount, directory: InodeNumber) -> Ext4Result<Vec<DirectoryEntry>> {
    mount.read_directory(directory, DirectoryCursor::Start, usize::MAX)
}

fn names(entries: &[DirectoryEntry]) -> Vec<&[u8]> {
    entries.iter().map(|entry| entry.name.as_slice()).collect()
}

#[test]
fn an_eight_byte_deleted_record_is_the_smallest_accepted_record() {
    let (mut mount, directory) = linear_directory_with(|block, end| {
        put_record(block, 24, 0, 8, 0);
        put_record(block, 32, 0, end - 32, 0);
    });
    let entries = read_all(&mut mount, directory).unwrap();
    assert_eq!(names(&entries), [b".".as_slice(), b"..".as_slice()]);
}

#[test]
fn a_record_shorter_than_its_header_is_corruption() {
    let (mut mount, directory) = linear_directory_with(|block, end| {
        put_record(block, 24, 0, 4, 0);
        put_record(block, 28, 0, end - 28, 0);
    });
    let error = read_all(&mut mount, directory).unwrap_err();
    assert_eq!(operation(error), "directory:record");
}

#[test]
fn a_record_that_runs_past_the_block_is_corruption() {
    let (mut mount, directory) = linear_directory_with(|block, _| {
        let past_end = block.len() - 24 + 4;
        put_record(block, 24, 0, past_end, 0);
    });
    let error = read_all(&mut mount, directory).unwrap_err();
    assert_eq!(operation(error), "directory:record");
}

#[test]
fn a_name_longer_than_its_record_is_corruption() {
    let (mut mount, directory) = linear_directory_with(|block, end| {
        put_record(block, 24, 0, 12, 8);
        put_record(block, 36, 0, end - 36, 0);
    });
    let error = read_all(&mut mount, directory).unwrap_err();
    assert_eq!(operation(error), "directory:record");
}

#[test]
fn a_record_without_a_file_type_reads_as_unknown() {
    let (mut mount, directory) = linear_directory_with(|block, end| {
        block[7] = 0;
        put_record(block, 24, 0, end - 24, 0);
    });
    let entries = read_all(&mut mount, directory).unwrap();
    assert_eq!(entries[0].name, b".");
    assert_eq!(entries[0].file_type, DirectoryEntryType::Unknown);
}

#[test]
fn lookup_reports_a_damaged_directory_instead_of_a_missing_name() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    assert!(ext4_superblock_has_metadata_csum(
        &mount.filesystem.superblock
    ));
    let directory = create_subdirectory(&mut mount, b"damaged");
    let block = physical_block(&mut mount, directory, 0);
    mount
        .filesystem
        .datablock_cache
        .modify_metadata(&mut mount.device, block, |data| {
            let last = data.len() - 1;
            data[last] ^= 1;
        })
        .unwrap();
    let missing = FileName::new(b"missing").unwrap();
    assert_eq!(
        mount
            .lookup_child_number(directory, missing)
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::ChecksumMismatch
    );
    let root = mount.root_inode();
    assert_eq!(mount.lookup_child_number(root, missing).unwrap(), None);
}

/// Builds a directory with enough long names to grow a hash-tree index of
/// several leaves, then drops every cached directory block.
fn indexed_directory() -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let directory = create_subdirectory(&mut mount, b"indexed");
    for index in 0..LONG_NAME_COUNT {
        let name = alloc::format!("{index:03}{}", "n".repeat(200));
        mount
            .create_regular_file(
                context(),
                directory,
                FileName::new(name.as_bytes()).unwrap(),
                FilePermissions::new(0o600).unwrap(),
            )
            .unwrap();
    }
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap();
    assert!(inode.is_htree_indexed());
    drop_directory_blocks(&mut mount);
    (mount, directory)
}

fn drop_directory_blocks(mount: &mut TestMount) {
    mount.sync().unwrap();
    mount.device.flush().unwrap();
    mount.filesystem.datablock_cache.clear();
}

fn first_range_record_count(mount: &mut TestMount, directory: InodeNumber) -> usize {
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap();
    let range = mount
        .load_indexed_directory_range(directory, &inode, (0, 0, 0))
        .unwrap();
    assert!(range.next_start.is_some(), "the index has a second range");
    range.records.len()
}

#[test]
fn a_cursor_inside_the_cached_range_reads_no_block() {
    let (mut mount, directory) = indexed_directory();
    let mut reader = mount.open_directory_reader(directory).unwrap();
    let first = mount
        .read_directory_with_reader(&mut reader, DirectoryCursor::Start, 1)
        .unwrap();
    mount.filesystem.datablock_cache.clear();
    let before = super::directory_read::reads();
    let second = mount
        .read_directory_with_reader(&mut reader, first[0].next_cursor, 1)
        .unwrap();
    assert_eq!(super::directory_read::reads(), before);
    assert_eq!(second.len(), 1);
}

#[test]
fn reset_discards_the_cached_range() {
    let (mut mount, directory) = indexed_directory();
    let mut reader = mount.open_directory_reader(directory).unwrap();
    let first = mount
        .read_directory_with_reader(&mut reader, DirectoryCursor::Start, 1)
        .unwrap();
    mount.filesystem.datablock_cache.clear();
    reader.reset();
    let before = super::directory_read::reads();
    let second = mount
        .read_directory_with_reader(&mut reader, first[0].next_cursor, 1)
        .unwrap();
    assert!(super::directory_read::reads() > before);
    assert_eq!(second.len(), 1);
}

#[test]
fn a_full_range_does_not_load_the_next_range() {
    let (mut mount, directory) = indexed_directory();
    let count = first_range_record_count(&mut mount, directory);
    mount.filesystem.datablock_cache.clear();
    let before = super::directory_read::reads();
    first_range_record_count(&mut mount, directory);
    let one_range = super::directory_read::reads() - before;
    mount.filesystem.datablock_cache.clear();

    // Asking for one record fewer than the range holds fills the lookahead
    // from this range alone.
    let mut reader = mount.open_directory_reader(directory).unwrap();
    let before = super::directory_read::reads();
    let entries = mount
        .read_directory_with_reader(&mut reader, DirectoryCursor::Start, count - 1)
        .unwrap();
    assert_eq!(entries.len(), count - 1);
    assert_eq!(super::directory_read::reads() - before, one_range);
}

#[test]
fn a_next_range_below_the_current_one_is_a_cycle() {
    let (mut mount, directory) = indexed_directory();
    let tail = if ext4_superblock_has_metadata_csum(&mount.filesystem.superblock) {
        8
    } else {
        0
    };
    // Two index levels: the root points at internal nodes in logical blocks
    // one and two. The first node leads to leaf three. The second node's
    // first entry starts with an odd boundary, which continues the range into
    // leaf four, and its next entry starts at hash two, below the cursor.
    rewrite_index(&mut mount, directory, 0, |block| {
        block[24 + 6] = 1;
        set_index_entries(block, 32, tail, &[(0, 1), (0xffff_fff3, 2)]);
    });
    rewrite_index(&mut mount, directory, 1, |block| {
        internal_node_header(block);
        set_index_entries(block, 8, tail, &[(0, 3)]);
    });
    rewrite_index(&mut mount, directory, 2, |block| {
        internal_node_header(block);
        set_index_entries(block, 8, tail, &[(0, 4), (2, 5)]);
    });
    let mut reader = mount.open_directory_reader(directory).unwrap();
    let cursor = DirectoryCursor::HTree {
        major: 0xffff_fff0,
        minor: 0,
        collision: 0,
    };
    let error = mount
        .read_directory_with_reader(&mut reader, cursor, 1)
        .unwrap_err();
    assert_eq!(operation(error), "directory:reader_cycle");
}

fn internal_node_header(block: &mut [u8]) {
    block.fill(0);
    let record_len = block.len() as u16;
    block[4..6].copy_from_slice(&record_len.to_le_bytes());
}

/// Writes count, limit and `(hash, logical block)` entries at `offset`.
fn set_index_entries(block: &mut [u8], offset: usize, tail: usize, entries: &[(u32, u32)]) {
    let limit = (block.len() - offset - tail) / 8;
    block[offset..offset + 2].copy_from_slice(&(limit as u16).to_le_bytes());
    block[offset + 2..offset + 4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    block[offset + 4..offset + 8].copy_from_slice(&entries[0].1.to_le_bytes());
    for (index, (hash, logical)) in entries.iter().enumerate().skip(1) {
        let at = offset + index * 8;
        block[at..at + 4].copy_from_slice(&hash.to_le_bytes());
        block[at + 4..at + 8].copy_from_slice(&logical.to_le_bytes());
    }
}

/// A linear directory of several blocks reads back whole, a page at a time,
/// with each page resuming from the cursor the last one ended on.
#[test]
fn a_linear_directory_of_several_blocks_reads_back_in_pages() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    mount.filesystem.superblock.s_feature_compat &=
        !crate::superblock::Ext4Superblock::EXT4_FEATURE_COMPAT_DIR_INDEX;
    let directory = create_subdirectory(&mut mount, b"linear");
    let mut expected = alloc::vec![b".".to_vec(), b"..".to_vec()];
    for index in 0..LONG_NAME_COUNT {
        let name = alloc::format!("{index:03}{}", "n".repeat(200));
        mount
            .create_regular_file(
                context(),
                directory,
                FileName::new(name.as_bytes()).unwrap(),
                FilePermissions::new(0o600).unwrap(),
            )
            .unwrap();
        expected.push(name.into_bytes());
    }
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap();
    assert!(!inode.is_htree_indexed());
    assert!(inode.size() >= 3 * mount.filesystem.block_size() as u64);
    drop_directory_blocks(&mut mount);

    let mut found = Vec::new();
    let mut cursor = DirectoryCursor::Start;
    while cursor != DirectoryCursor::End {
        let page = mount.read_directory(directory, cursor, 7).unwrap();
        let Some(last) = page.last() else { break };
        cursor = last.next_cursor;
        found.extend(page.into_iter().map(|entry| entry.name));
    }
    assert_eq!(found, expected);
}
