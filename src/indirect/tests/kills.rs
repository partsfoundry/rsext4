//! Tests that pin the file size limit of a legacy inode, the refusal of a
//! zero block size, which inode flags a legacy allocation and its rollback
//! keep, which legacy roots a truncate plan descends into, when a run lookup
//! finds no run, and where a run it finds ends.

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
fn a_mapped_block_is_not_allocated_again() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    let first =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    let again =
        allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0)
            .unwrap();
    assert_eq!(again, first);
}

#[test]
fn allocation_keeps_the_other_flags_of_a_small_file() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let mut inode = file_inode();
    inode.i_flags = Ext4Inode::EXT4_NOATIME_FL;
    allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0).unwrap();
    assert_eq!(inode.i_flags, Ext4Inode::EXT4_NOATIME_FL);
}

#[test]
fn allocation_keeps_the_huge_file_flag_and_the_other_flags() {
    let (mut device, mut filesystem) = setup_filesystem();
    filesystem.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
    let inode_number = InodeNumber::new(12).unwrap();
    let flags = Ext4Inode::EXT4_NOATIME_FL | Ext4Inode::EXT4_HUGE_FILE_FL;
    let mut inode = file_inode();
    inode.i_flags = flags;
    // 2^45 filesystem blocks, counted in blocks because the huge file flag is set.
    inode.l_i_blocks_high = 1 << 13;
    allocate_legacy_inode_block(&mut filesystem, &mut device, inode_number, &mut inode, 0).unwrap();
    assert_eq!(inode.i_flags, flags);
    assert_eq!(inode.i_blocks_lo, 1);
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

#[test]
fn a_run_lookup_at_or_past_its_end_or_in_a_fast_symlink_finds_no_run() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let physical = filesystem.alloc_block(&mut device).unwrap();
    let mut inode = file_inode();
    set_inode_size(&mut inode, 1);
    inode.i_block[0] = physical.to_u32().unwrap();
    let mut run = |inode: &Ext4Inode, logical_block, logical_end| {
        crate::indirect::resolve_legacy_run_with_reader(
            BlockMapContext::from_filesystem(&filesystem),
            &mut device,
            inode_number,
            inode,
            logical_block,
            logical_end,
        )
        .ok()
        .unwrap()
    };

    assert_eq!(run(&inode, 0, 1).map(|run| run.len), Some(1));
    // Block 0 is mapped, but a lookup that starts at its end has no room.
    assert!(run(&inode, 0, 0).is_none());
    // A fast symlink keeps its target in `i_block`, so the same first word
    // is text and not a pointer.
    let symlink = Ext4Inode {
        i_mode: Ext4Inode::S_IFLNK,
        i_size_lo: 4,
        i_block: inode.i_block,
        ..Ext4Inode::default()
    };
    assert!(run(&symlink, 0, 1).is_none());
}

#[test]
fn a_run_lookup_from_a_later_block_stops_at_its_end() {
    let (mut device, mut filesystem) = setup_filesystem();
    let inode_number = InodeNumber::new(12).unwrap();
    let first = filesystem.alloc_block(&mut device).unwrap();
    let mut inode = file_inode();
    set_inode_size(&mut inode, 4);
    for (index, slot) in inode.i_block[..4].iter_mut().enumerate() {
        let block = if index == 0 {
            first
        } else {
            filesystem.alloc_block(&mut device).unwrap()
        };
        assert_eq!(
            block.raw(),
            first.raw() + index as u64,
            "four adjacent blocks"
        );
        *slot = block.to_u32().unwrap();
    }
    let run = crate::indirect::resolve_legacy_run_with_reader(
        BlockMapContext::from_filesystem(&filesystem),
        &mut device,
        inode_number,
        &inode,
        1,
        3,
    )
    .ok()
    .unwrap()
    .unwrap();
    // Blocks 1 to 3 continue the run on the device, but the lookup ends at 3.
    assert_eq!((run.logical_start, run.len), (1, 2));
    assert_eq!(run.physical_start.raw(), first.raw() + 1);
}
