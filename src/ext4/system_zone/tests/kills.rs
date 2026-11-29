//! Tests that pin the recovery envelope of an unknown last group, the bounds a
//! recovery descriptor must meet, and the fixed metadata of meta block groups.

use super::*;

/// A 1024-byte block filesystem of 300 blocks in groups of 128, so the last
/// group holds only 44 blocks. Every group carries a superblock copy, and the
/// inode table of a group takes one block.
fn three_group_superblock() -> Ext4Superblock {
    Ext4Superblock {
        s_blocks_count_lo: 300,
        s_blocks_per_group: 128,
        s_first_data_block: 0,
        s_log_block_size: 0,
        s_inodes_per_group: 8,
        s_inode_size: 128,
        ..Default::default()
    }
}

fn descriptor(block_bitmap: u32, inode_bitmap: u32, inode_table: u32) -> Ext4GroupDesc {
    Ext4GroupDesc {
        bg_block_bitmap_lo: block_bitmap,
        bg_inode_bitmap_lo: inode_bitmap,
        bg_inode_table_lo: inode_table,
        ..Default::default()
    }
}

fn any_inode() -> InodeNumber {
    InodeNumber::new(12).unwrap()
}

#[test]
fn recovery_protects_the_whole_of_an_unknown_partial_last_group() {
    let superblock = three_group_superblock();
    let descriptors = [
        Some(descriptor(2, 3, 4)),
        Some(descriptor(130, 131, 132)),
        None,
    ];
    let map = SystemZoneMap::for_recovery(&superblock, &descriptors).unwrap();

    // The unknown group starts at block 256 and ends with the filesystem.
    assert!(!map.allows_range(256, 1, any_inode()));
    assert!(!map.allows_range(290, 1, any_inode()));
    assert!(!map.allows_range(299, 1, any_inode()));
    // The known groups protect only their metadata.
    assert!(map.allows_range(5, 123, any_inode()));
    assert!(map.allows_range(133, 123, any_inode()));
}

#[test]
fn a_recovery_descriptor_must_not_overlap_its_own_regions() {
    let superblock = three_group_superblock();
    let base = SystemZoneMap::from_base_metadata(&superblock).unwrap();

    assert!(
        base.accepts_recovery_descriptor(&superblock, &descriptor(10, 11, 12))
            .unwrap()
    );
    assert!(
        !base
            .accepts_recovery_descriptor(&superblock, &descriptor(10, 10, 20))
            .unwrap()
    );
}

#[test]
fn a_recovery_descriptor_may_end_at_the_last_block_but_not_past_it() {
    let superblock = three_group_superblock();
    let base = SystemZoneMap::from_base_metadata(&superblock).unwrap();

    assert!(
        base.accepts_recovery_descriptor(&superblock, &descriptor(10, 11, 299))
            .unwrap()
    );
    assert!(
        !base
            .accepts_recovery_descriptor(&superblock, &descriptor(10, 11, 300))
            .unwrap()
    );
}

#[test]
fn a_recovery_descriptor_may_end_where_fixed_metadata_starts() {
    let superblock = three_group_superblock();
    let base = SystemZoneMap::from_base_metadata(&superblock).unwrap();

    // Group 1 keeps its superblock copy and descriptor block at 128 and 129.
    assert!(
        base.accepts_recovery_descriptor(&superblock, &descriptor(10, 11, 127))
            .unwrap()
    );
    assert!(
        !base
            .accepts_recovery_descriptor(&superblock, &descriptor(10, 11, 128))
            .unwrap()
    );
}

/// A meta block group filesystem with 32 descriptors per 1024-byte block,
/// one legacy descriptor block, five reserved descriptor blocks, and a
/// superblock copy in every group.
fn meta_group_superblock() -> Ext4Superblock {
    Ext4Superblock {
        s_feature_incompat: Ext4Superblock::EXT4_FEATURE_INCOMPAT_META_BG,
        s_first_meta_bg: 1,
        s_reserved_gdt_blocks: 5,
        s_log_block_size: 0,
        ..Default::default()
    }
}

#[test]
fn legacy_groups_before_the_first_meta_group_keep_the_reserved_blocks() {
    let superblock = meta_group_superblock();
    assert_eq!(superblock.descs_per_block(), 32);

    // The superblock, one descriptor block and five reserved blocks.
    assert_eq!(base_metadata_blocks(&superblock, 0, 100).unwrap(), 7);
    assert_eq!(base_metadata_blocks(&superblock, 31, 100).unwrap(), 7);
}

#[test]
fn meta_groups_hold_a_descriptor_copy_in_their_first_second_and_last_group() {
    let superblock = meta_group_superblock();

    // The superblock copy, and one descriptor block where the meta group
    // keeps a copy.
    let expected = [
        (32, 2),
        (33, 2),
        (34, 1),
        (40, 1),
        (62, 1),
        (63, 2),
        (64, 2),
        (65, 2),
        (66, 1),
        (95, 2),
    ];
    for (group, blocks) in expected {
        assert_eq!(
            base_metadata_blocks(&superblock, group, 100).unwrap(),
            blocks,
            "group {group}"
        );
    }
}

#[test]
fn a_group_whose_only_factors_are_three_and_five_has_no_superblock() {
    let sparse = Ext4Superblock {
        s_feature_ro_compat: Ext4Superblock::EXT4_FEATURE_RO_COMPAT_SPARSE_SUPER,
        ..Default::default()
    };
    assert!(!group_has_superblock(&sparse, 15));
    assert!(!group_has_superblock(&sparse, 45));
}
