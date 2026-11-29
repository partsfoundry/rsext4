//! Tests that pin the values the deterministic identifier helpers and the group layout produce.

use super::*;

#[test]
fn the_word_identifier_is_the_same_on_every_call() {
    assert_eq!(generate_uuid().0, [1, 0, 0, 1]);
}

#[test]
fn the_byte_identifier_is_the_same_on_every_call() {
    assert_eq!(
        generate_uuid_8(),
        [1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1]
    );
}

#[test]
fn the_first_group_counts_its_metadata_from_the_first_data_block_to_the_end_of_its_inode_table() {
    let superblock = Ext4Superblock {
        s_first_data_block: 1,
        ..Ext4Superblock::default()
    };

    let layout = calc_group_layout(0, &superblock, 8192, 256, 3, 4, 5, 1);

    assert_eq!(layout.group_inode_table_start_block, 5);
    assert_eq!(layout.metadata_blocks_in_group, 5 + 256 - 1);
}
