//! Detached writes that start inside an extent, grow the size of a file
//! within blocks it already maps, or would grow it past what `i_blocks` counts.

use super::*;

const BLOCK: usize = 4096;

#[test]
fn a_detached_write_that_starts_past_the_first_block_of_an_extent_lands_in_place() {
    let (mut mount, number) = shared_file();
    let mut expected = alloc::vec![0xa5; 4 * BLOCK];
    mount.write_inode(number, 0, &expected).unwrap();
    let patch = alloc::vec![0x32; BLOCK + 13];
    let offset = 2 * BLOCK + 17;
    let mut completed = mount
        .prepare_inode_write(number, offset as u64, &patch)
        .unwrap()
        .unwrap()
        .execute();
    mount.finish_inode_write(&mut completed).unwrap();
    expected[offset..offset + patch.len()].copy_from_slice(&patch);
    assert_contents(&mut mount, number, &expected);
}

#[test]
fn a_detached_write_past_the_size_inside_a_mapped_block_grows_the_size() {
    let (mut mount, number) = shared_file();
    mount.write_inode(number, 0, b"head").unwrap();
    let mut completed = mount
        .prepare_inode_write(number, 100, b"tail")
        .unwrap()
        .unwrap()
        .execute();
    mount.finish_inode_write(&mut completed).unwrap();
    let mut expected = alloc::vec![0; 104];
    expected[..4].copy_from_slice(b"head");
    expected[100..].copy_from_slice(b"tail");
    assert_contents(&mut mount, number, &expected);
}

#[test]
fn a_detached_write_that_grows_a_file_past_four_gibibytes_keeps_the_high_half_of_the_size() {
    let (mut mount, number) = shared_file();
    let start = 5 << 30;
    mount.write_inode(number, start, b"head").unwrap();
    let mut completed = mount
        .prepare_inode_write(number, start + 100, b"tail")
        .unwrap()
        .unwrap()
        .execute();
    mount.finish_inode_write(&mut completed).unwrap();
    assert_eq!(mount.inode(number).unwrap().size, start + 104);
}

#[test]
fn without_huge_files_a_detached_write_ends_where_i_blocks_stops_counting() {
    // 2^32 - 1 sectors of 512 bytes hold 2^29 - 1 blocks of 4 KiB.
    let last = ((1 << 29) - 1) * BLOCK as u64 - 1;
    let (mut mount, number) = shared_file();
    let error = mount
        .prepare_inode_write(number, last, b"xy")
        .expect_err("past the limit");
    assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
    assert_eq!(mount.inode(number).unwrap().size, 0);
    let mut completed = mount
        .prepare_inode_write(number, last, b"x")
        .unwrap()
        .unwrap()
        .execute();
    mount.finish_inode_write(&mut completed).unwrap();
    assert_eq!(mount.inode(number).unwrap().size, last + 1);
}
