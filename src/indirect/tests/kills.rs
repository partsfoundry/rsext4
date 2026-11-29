//! Tests that pin the file size limit of a legacy inode, the refusal of a
//! zero block size, which inode flags a legacy allocation and its rollback
//! keep, and which legacy roots a truncate plan descends into.

use super::*;
use crate::{
    disknode::Ext4Inode,
    indirect::{plan_legacy_inode_range_removal, plan_legacy_inode_truncate},
    superblock::Ext4Superblock,
};

const POINTERS: u64 = (BLOCK_SIZE / size_of::<u32>()) as u64;
const MAPPABLE_BLOCKS: u64 =
    DIRECT_BLOCKS as u64 + POINTERS + POINTERS * POINTERS + POINTERS * POINTERS * POINTERS;

fn operation(error: Ext4Error) -> Option<ErrorContext> {
    error.context()
}

fn named(op: &'static str) -> Option<ErrorContext> {
    Some(ErrorContext::Operation { op })
}

fn file_inode() -> Ext4Inode {
    Ext4Inode {
        i_mode: Ext4Inode::S_IFREG,
        ..Ext4Inode::default()
    }
}

#[test]
fn a_legacy_file_may_be_exactly_as_large_as_its_mappable_blocks() {
    let (mut device, filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    set_inode_size(&mut inode, MAPPABLE_BLOCKS);
    assert!(
        resolve_legacy_inode_blocks(&filesystem, &mut device, inode_number, &inode)
            .unwrap()
            .is_empty()
    );
    set_inode_size(&mut inode, MAPPABLE_BLOCKS + 1);
    let error =
        resolve_legacy_inode_blocks(&filesystem, &mut device, inode_number, &inode).unwrap_err();
    assert_eq!(operation(error), named("indirect:file_size"));
}

#[test]
fn a_zero_block_size_has_no_pointers_per_block() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    filesystem.superblock.s_log_block_size = 54;
    let error = super::super::resolve_all_legacy_inode_blocks(
        &filesystem,
        &mut device,
        inode_number,
        &file_inode(),
    )
    .unwrap_err();
    assert_eq!(operation(error), named("indirect:pointers_per_block"));
}

#[test]
fn an_extent_inode_is_not_given_a_legacy_block() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    inode.i_flags = Ext4Inode::EXT4_EXTENTS_FL;
    let error =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .err()
            .unwrap();
    assert_eq!(operation(error), named("indirect:allocate_format"));
}

#[test]
fn a_mapped_block_is_not_a_new_allocation() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    let first =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    assert!(first.is_new());
    let again =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    assert!(!again.is_new());
    assert_eq!(again.physical(), first.physical());
}

#[test]
fn allocation_and_rollback_keep_the_other_flags_of_a_small_file() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    inode.i_flags = Ext4Inode::EXT4_NOATIME_FL;
    let allocation =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    assert_eq!(inode.i_flags, Ext4Inode::EXT4_NOATIME_FL);
    allocation
        .rollback(&mut filesystem, &mut device, inode_number, &mut inode)
        .unwrap();
    assert_eq!(inode.i_flags, Ext4Inode::EXT4_NOATIME_FL);
    assert_eq!(inode.i_block, [0; 15]);
}

#[test]
fn rollback_leaves_a_file_with_no_flags_without_the_huge_file_flag() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    let allocation =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    allocation
        .rollback(&mut filesystem, &mut device, inode_number, &mut inode)
        .unwrap();
    assert_eq!(inode.i_flags, 0);
}

#[test]
fn allocation_and_rollback_keep_the_huge_file_flag_and_the_other_flags() {
    let (mut device, mut filesystem) = setup_filesystem();
    filesystem.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
    let inode_number = InodeNumber::new(12).unwrap();
    let flags = Ext4Inode::EXT4_NOATIME_FL | Ext4Inode::EXT4_HUGE_FILE_FL;
    let mut inode = file_inode();
    inode.i_flags = flags;
    // 2^45 filesystem blocks, counted in blocks because the huge file flag is set.
    inode.l_i_blocks_high = 1 << 13;
    let allocation =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    assert_eq!(inode.i_flags, flags);
    assert_eq!(inode.i_blocks_lo, 1);
    allocation
        .rollback(&mut filesystem, &mut device, inode_number, &mut inode)
        .unwrap();
    assert_eq!(inode.i_flags, flags);
    assert_eq!((inode.l_i_blocks_high, inode.i_blocks_lo), (1 << 13, 0));
}

#[test]
fn an_extent_inode_is_not_given_a_legacy_truncate_plan() {
    let (mut device, filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    inode.i_flags = Ext4Inode::EXT4_EXTENTS_FL;
    let error = plan_legacy_inode_truncate(&filesystem, &mut device, inode_number, &inode, 0)
        .err()
        .unwrap();
    assert_eq!(operation(error), named("indirect:truncate_format"));
}

#[test]
fn a_truncate_plan_has_removals_only_when_it_frees_a_block() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    inode.i_block[0] = filesystem
        .alloc_block(&mut device)
        .unwrap()
        .to_u32()
        .unwrap();
    set_inode_size(&mut inode, 1);

    let keep = plan_legacy_inode_truncate(&filesystem, &mut device, inode_number, &inode, 1)
        .ok()
        .unwrap();
    assert!(!keep.has_removals());
    let remove = plan_legacy_inode_truncate(&filesystem, &mut device, inode_number, &inode, 0)
        .ok()
        .unwrap();
    assert!(remove.has_removals());
}

/// An inode whose single indirect root is an empty pointer block, which a
/// plan frees only when its range covers the root's logical blocks.
fn inode_with_an_empty_single_root(
    device: &mut Jbd2Dev<MemBlockDevice>,
    filesystem: &mut Ext4FileSystem,
) -> Ext4Inode {
    let root = filesystem.alloc_block(device).unwrap();
    device.read_block(root).unwrap();
    device.buffer_mut().fill(0);
    device.write_block(root, true).unwrap();
    let mut inode = file_inode();
    inode.i_block[SINGLE_INDIRECT_SLOT] = root.to_u32().unwrap();
    inode
}

#[test]
fn a_truncate_that_starts_where_a_root_ends_leaves_the_root() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let inode = inode_with_an_empty_single_root(&mut device, &mut filesystem);
    let single_end = DIRECT_BLOCKS as u64 + POINTERS;

    let plan =
        plan_legacy_inode_truncate(&filesystem, &mut device, inode_number, &inode, single_end)
            .ok()
            .unwrap();
    assert!(!plan.has_removals());
    let plan = plan_legacy_inode_truncate(
        &filesystem,
        &mut device,
        inode_number,
        &inode,
        single_end - 1,
    )
    .ok()
    .unwrap();
    assert!(plan.has_removals());
}

#[test]
fn a_removal_that_ends_where_a_root_starts_leaves_the_root() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let inode = inode_with_an_empty_single_root(&mut device, &mut filesystem);
    let single_start = DIRECT_BLOCKS as u64;

    let plan = plan_legacy_inode_range_removal(
        &filesystem,
        &mut device,
        inode_number,
        &inode,
        0,
        single_start,
    )
    .ok()
    .unwrap();
    assert!(!plan.has_removals());
    let plan = plan_legacy_inode_range_removal(
        &filesystem,
        &mut device,
        inode_number,
        &inode,
        0,
        single_start + 1,
    )
    .ok()
    .unwrap();
    assert!(plan.has_removals());
}
