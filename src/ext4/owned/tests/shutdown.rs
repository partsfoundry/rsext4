//! The final unmount owner refuses undrained state and foreign receipts.

use crate::{
    SyncTicket,
    bmalloc::{AbsoluteBN, BGIndex},
    cache::bitmap::CacheKey,
};

use super::*;

fn drained_filesystem() -> TestMount {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    create_file(&mut mount);
    drain(&mut mount);
    mount
}

/// Commits and checkpoints every change, returning the commit's ticket.
fn drain(mount: &mut TestMount) -> SyncTicket {
    let commit = mount.prepare_sync_for_checkpoint().unwrap();
    let ticket = commit.ticket();
    let mut receipt = commit.execute();
    mount.finish_sync(&mut receipt).unwrap();
    let mut receipt = mount.prepare_writeback_checkpoint().unwrap().execute();
    mount.finish_sync(&mut receipt).unwrap();
    ticket
}

fn assert_undrained(mount: &mut TestMount) {
    assert_eq!(
        mount.prepare_unmount().err(),
        Some(Ext4Error::busy().with_operation("unmount:undrained_metadata"))
    );
}

#[test]
fn a_drained_mount_publishes_its_clean_unmount() {
    let mut mount = drained_filesystem();
    let prepared = mount.prepare_unmount().unwrap();
    let text = alloc::format!("{prepared:?}");
    assert!(text.starts_with("PreparedUnmount { ticket: "), "got {text}");
    let receipt = prepared.execute();
    mount.finish_unmount(&receipt).unwrap();
}

#[test]
fn each_undrained_record_alone_refuses_the_unmount() {
    let mut mount = drained_filesystem();
    mount.filesystem.superblock.s_last_orphan = 12;
    assert_undrained(&mut mount);

    let mut mount = drained_filesystem();
    mount.filesystem.superblock_dirty = true;
    assert_undrained(&mut mount);

    let mut mount = drained_filesystem();
    mount.filesystem.dirty_group_descs[0] = true;
    assert_undrained(&mut mount);

    let mut mount = drained_filesystem();
    let root = mount.root_inode();
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, root)
        .unwrap();
    let block = crate::loopfile::resolve_inode_blocks(
        &mut mount.filesystem,
        &mut mount.device,
        root,
        &mut inode,
    )
    .unwrap()[&0];
    mount
        .filesystem
        .datablock_cache
        .get_or_load(&mut mount.device, block)
        .unwrap();
    mount.filesystem.datablock_cache.mark_dirty(block);
    assert_eq!(mount.filesystem.datablock_cache.stats().dirty_entries, 1);
    assert_undrained(&mut mount);

    let mut mount = drained_filesystem();
    mount.filesystem.inodetable_cache.mark_dirty(root);
    assert_eq!(mount.filesystem.inodetable_cache.stats().dirty_entries, 1);
    assert_undrained(&mut mount);

    let mut mount = drained_filesystem();
    let key = CacheKey::new_block(BGIndex::new(0));
    let bitmap = AbsoluteBN::new(u64::from(
        mount.filesystem.group_descs[0].bg_block_bitmap_lo,
    ));
    mount
        .filesystem
        .bitmap_cache
        .get_or_load(&mut mount.device, key, bitmap)
        .unwrap();
    mount.filesystem.bitmap_cache.mark_dirty(&key);
    assert_eq!(mount.filesystem.bitmap_cache.stats().dirty_entries, 1);
    assert_undrained(&mut mount);
}

#[test]
fn a_receipt_of_another_durable_generation_is_foreign() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    create_file(&mut mount);
    let older_ticket = drain(&mut mount);
    mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(b"newer").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap();
    drain(&mut mount);
    let receipt = mount.prepare_unmount().unwrap().execute();
    assert!(mount.ticket_is_durable(&older_ticket).unwrap());
    assert_ne!(
        older_ticket.generation(),
        mount.shutdown_ticket.as_ref().unwrap().generation()
    );
    mount.shutdown_ticket = Some(older_ticket);
    assert_eq!(
        mount.finish_unmount(&receipt),
        Err(Ext4Error::invalid_input().with_operation("unmount:foreign_receipt"))
    );
}
