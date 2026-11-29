//! Detached writes that start inside an extent or grow the size of a file
//! within blocks it already maps.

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
