//! Reaping a file with unwritten extents: the order in which its blocks come
//! back, and a journal too small for the whole reap.

use super::{
    freed_block_reuse::{blocks_of, commit, write_later_file},
    pending_shrink::{SMALL_JOURNAL_BLOCKS, fail_sector, install_journal, power_loss},
    *,
};
use crate::PreallocationOptions;

const BLOCK: u64 = 4096;

/// A committed file of one written block and eight unwritten ones.
fn committed_unwritten_file() -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    mount.use_shared_device_cache().unwrap();
    mount.write_inode(number, 0, &[0x11; 100]).unwrap();
    mount
        .preallocate_inode(number, BLOCK, 8 * BLOCK, PreallocationOptions::EXTEND_SIZE)
        .unwrap();
    commit(&mut mount);
    (mount, number)
}

fn unlink(mount: &mut TestMount) {
    let outcome = mount
        .unlink(mount.root_inode(), FileName::new(b"input").unwrap())
        .unwrap();
    assert!(outcome.requires_reap());
}

#[test]
fn unwritten_blocks_stay_out_of_allocation_until_the_reap_commits() {
    let (mut mount, number) = committed_unwritten_file();
    let freed = blocks_of(&mut mount, number);
    assert_eq!(freed.len(), 9);
    let free_blocks = mount.statfs().free_blocks;
    unlink(&mut mount);
    mount.reap_unlinked_inode(number).unwrap();
    let held = write_later_file(&mut mount, "held");
    let held = blocks_of(&mut mount, held);
    assert!(held.iter().all(|block| !freed.contains(block)));

    let mut after = power_loss(&mut mount);
    assert_eq!(after.inode(number).unwrap().size, 9 * BLOCK);
    assert_eq!(blocks_of(&mut after, number), freed);

    commit(&mut mount);
    let later = write_later_file(&mut mount, "later");
    let later = blocks_of(&mut mount, later);
    assert!(freed.iter().all(|block| later.contains(block)));
    assert_eq!(
        mount.statfs().free_blocks + (held.len() + later.len()) as u64,
        free_blocks + 9
    );
}

/// A mount whose journal cannot hold the reap of the unlinked file it names,
/// with the free blocks and inodes to expect after that reap.
fn oversized_reap() -> (TestMount, InodeNumber, (u64, u64)) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let before = free_counts(&mount);
    let number = create_file(&mut mount);
    // Every other block, so that the file needs external leaves.
    for block in 0..400 {
        mount
            .preallocate_inode(
                number,
                2 * block * BLOCK,
                BLOCK,
                PreallocationOptions::EXTEND_SIZE,
            )
            .unwrap();
    }
    unlink(&mut mount);
    commit(&mut mount);
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    let limit = mount.device.transaction_credit_limit().unwrap().unwrap();
    assert!(limit < 27, "one transaction must not hold the reap");
    (mount, number, before)
}

fn free_counts(mount: &TestMount) -> (u64, u64) {
    let stats = mount.statfs();
    (stats.free_blocks, stats.free_inodes.into())
}

#[test]
fn a_reap_larger_than_the_journal_frees_every_block() {
    let (mut mount, number, before) = oversized_reap();
    mount.reap_unlinked_inode(number).unwrap();
    assert_eq!(free_counts(&mount), before);
    assert_eq!(mount.filesystem.superblock.s_last_orphan, 0);
    commit(&mut mount);
    assert_eq!(free_counts(&power_loss(&mut mount)), before);
}

#[test]
fn orphan_recovery_finishes_an_interrupted_reap() {
    let (mut mount, number, before) = oversized_reap();
    // The state a power loss leaves between the two halves of such a reap.
    crate::file::truncate_inode_for_reap(&mut mount.device, &mut mount.filesystem, number).unwrap();
    commit(&mut mount);
    assert_eq!(mount.filesystem.superblock.s_last_orphan, number.raw());
    assert_eq!(free_counts(&power_loss(&mut mount)), before);
}

/// The journal of `oversized_reap` grown until one transaction holds exactly
/// the reap: 27 fixed credits, 64 for the data and one revoke block.
#[test]
fn a_reap_that_just_fits_the_journal_is_not_truncated_first() {
    let (mut mount, number, before) = oversized_reap();
    (SMALL_JOURNAL_BLOCKS..1024)
        .find(|blocks| {
            install_journal(&mut mount, *blocks);
            mount.device.transaction_credit_limit().unwrap() == Some(27 + 64 + 1)
        })
        .unwrap();
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| inode.i_mtime = 1)
        .unwrap();
    mount.reap_unlinked_inode(number).unwrap();
    assert_eq!(free_counts(&mount), before);
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    assert_eq!(inode.i_mtime, 1, "the freed inode was truncated first");
}

/// Truncation frees blocks without the revokes that directory blocks need.
#[test]
fn a_directory_too_large_for_the_journal_is_not_truncated() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let root = mount.root_inode();
    let name = FileName::new(b"directory").unwrap();
    let directory = mount
        .create_directory(
            MutationContext::new(0, 0, 0, 0),
            root,
            name,
            FilePermissions::new(0o700).unwrap(),
        )
        .unwrap()
        .number;
    assert!(
        mount
            .remove_empty_directory(root, name)
            .unwrap()
            .requires_reap()
    );
    commit(&mut mount);
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    let error = mount.reap_unlinked_inode(directory).unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, directory)
        .unwrap();
    assert_eq!(inode.i_blocks_lo, 8);
}

/// A committed, unlinked file whose runs pass `REAP_RUN_LIMIT`, so that no
/// one transaction plans its reap, with the free counts from before it was
/// created.
fn file_past_the_run_limit() -> (TestMount, InodeNumber, (u64, u64)) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let before = free_counts(&mount);
    let number = create_file(&mut mount);
    // Every other block, so that each preallocation is its own extent.
    for block in 0..1100 {
        mount
            .preallocate_inode(
                number,
                2 * block * BLOCK,
                BLOCK,
                PreallocationOptions::KEEP_SIZE,
            )
            .unwrap();
    }
    unlink(&mut mount);
    commit(&mut mount);
    (mount, number, before)
}

/// More extents than a reap plans at once: the reap removes the mappings in
/// steps first, as it does for a journal too small for one transaction.
#[test]
fn a_file_with_more_extents_than_one_plan_holds_is_reaped_in_steps() {
    let (mut mount, number, before) = file_past_the_run_limit();
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| inode.i_mtime = 1)
        .unwrap();
    mount.reap_unlinked_inode(number).unwrap();
    assert_eq!(free_counts(&mount), before);
    assert_eq!(mount.filesystem.superblock.s_last_orphan, 0);
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    assert_ne!(inode.i_mtime, 1, "the file was reaped without steps");
    commit(&mut mount);
    assert_eq!(free_counts(&power_loss(&mut mount)), before);
}

/// A step removes many extents, so the transactions a reap takes do not grow
/// with the extents of the file.
#[test]
fn a_reap_commits_once_for_many_extents() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let before = free_counts(&mount);
    let number = create_file(&mut mount);
    // Every other block, so that each preallocation is its own extent.
    for block in 0..1100 {
        mount
            .preallocate_inode(
                number,
                2 * block * BLOCK,
                BLOCK,
                PreallocationOptions::KEEP_SIZE,
            )
            .unwrap();
    }
    unlink(&mut mount);
    commit(&mut mount);
    let sequence = mount.device.journal_sequence().unwrap();
    mount.reap_unlinked_inode(number).unwrap();
    let commits = mount.device.journal_sequence().unwrap() - sequence;
    assert!(commits <= 18, "{commits} commits for 1100 extents");
    assert_eq!(free_counts(&mount), before);
}

/// A write that fails in the middle of a reap in steps leaves the steps
/// committed before it, and orphan recovery at the next mount finishes the
/// reap from there.
#[test]
fn orphan_recovery_finishes_a_reap_stopped_between_two_steps() {
    let (mut mount, number, before) = oversized_reap();
    let blocks = |mount: &mut TestMount| {
        let inode = mount
            .filesystem
            .get_inode_by_num(&mut mount.device, number)
            .unwrap();
        inode.i_blocks_lo
    };
    let reserved = blocks(&mut mount);
    // A log block that the reap's third or fourth step writes.
    let journal = mount.filesystem.journal_sb_block_start.unwrap();
    fail_sector((journal.raw() + 20) * (BLOCK / 512));
    let sequence = mount.device.journal_sequence().unwrap();
    mount.reap_unlinked_inode(number).unwrap_err();
    // The in-memory block count drops in a step that fails too, so only the
    // commit count shows that the failure came after committed steps.
    let commits = mount.device.journal_sequence().unwrap() - sequence;
    assert!(commits >= 2, "{commits} steps committed before the failure");
    let left = blocks(&mut mount);
    assert!(
        0 < left && left < reserved,
        "{left} of {reserved} sectors left"
    );
    let after = power_loss(&mut mount);
    assert_eq!(free_counts(&after), before);
    assert_eq!(after.filesystem.superblock.s_last_orphan, 0);
}

/// The whole reap's reservation if one plan held it:
/// `REAP_BASE_TRANSACTION_CREDITS` (27) fixed credits,
/// `REAP_MAX_TRANSACTION_DATA` (64) for the data, and one revoke block for the
/// extent-tree nodes.
const WHOLE_REAP_CREDITS: usize = 27 + 64 + 1;

/// A power loss between two steps of a reap that steps because the file
/// passes `REAP_RUN_LIMIT`. A walk that passes the limit returns no plan, so
/// the reap steps before the journal's credit limit is consulted, whatever
/// the journal's size. The 512-block journal does two things: installing it
/// restarts the log at its first block, so a fixed log block falls in a known
/// step; and its credit limit holds the whole reap, so the test fails if
/// `REAP_RUN_LIMIT` ever rises above this file's runs and the reap is planned
/// in one transaction.
#[test]
fn orphan_recovery_finishes_a_reap_stopped_between_two_steps_past_the_run_limit() {
    let (mut mount, number, before) = file_past_the_run_limit();
    install_journal(&mut mount, 512);
    let limit = mount.device.transaction_credit_limit().unwrap().unwrap();
    assert!(
        limit >= WHOLE_REAP_CREDITS,
        "{limit} credits cannot hold the whole reap"
    );
    let blocks = |mount: &mut TestMount| {
        let inode = mount
            .filesystem
            .get_inode_by_num(&mut mount.device, number)
            .unwrap();
        inode.i_blocks_lo
    };
    let reserved = blocks(&mut mount);
    // A log block that the reap's third or fourth step writes.
    let journal = mount.filesystem.journal_sb_block_start.unwrap();
    fail_sector((journal.raw() + 20) * (BLOCK / 512));
    let sequence = mount.device.journal_sequence().unwrap();
    mount.reap_unlinked_inode(number).unwrap_err();
    // The in-memory block count drops in a step that fails too, so only the
    // commit count shows that the failure came after committed steps.
    let commits = mount.device.journal_sequence().unwrap() - sequence;
    assert!(commits >= 2, "{commits} steps committed before the failure");
    let left = blocks(&mut mount);
    assert!(
        0 < left && left < reserved,
        "{left} of {reserved} sectors left"
    );
    let after = power_loss(&mut mount);
    assert_eq!(free_counts(&after), before);
    assert_eq!(after.filesystem.superblock.s_last_orphan, 0);
}
