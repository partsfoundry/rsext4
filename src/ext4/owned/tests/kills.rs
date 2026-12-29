//! Metadata updates, cached geometry, group descriptor publication and a
//! write that starts inside the first block of a file.

use super::*;
use crate::ext4::fs::GroupCounters;

fn age_access_time(mount: &mut TestMount, number: InodeNumber) -> Ext4Timestamp {
    let old = Ext4Timestamp::new(1_000_000_000, 0);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                atime: Some(old),
                ..Default::default()
            },
        )
        .unwrap();
    old
}

#[test]
fn reading_bytes_through_the_mount_publishes_the_access_time() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    mount.write_inode(number, 0, b"hello").unwrap();
    let old = age_access_time(&mut mount, number);
    let mut output = [0; 5];
    assert_eq!(mount.read_inode(number, 5, &mut output).unwrap(), 0);
    assert_eq!(mount.inode(number).unwrap().atime, old);
    assert_eq!(mount.read_inode(number, 0, &mut output).unwrap(), 5);
    assert_ne!(mount.inode(number).unwrap().atime, old);
}

#[test]
fn a_metadata_update_publishes_the_status_change_time() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_ctime = 1;
        })
        .unwrap();
    let before = mount.inode(number).unwrap().ctime;
    let updated = mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o640).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_ne!(updated.ctime, before);
    assert_eq!(updated.ctime, Ext4Timestamp::new(1_700_000_000, 0));
}

#[test]
fn a_metadata_update_sets_the_requested_modification_time() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    let modified = Ext4Timestamp::new(1_200_000_000, 0);
    let updated = mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                mtime: Some(modified),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.mtime, modified);
}

#[test]
fn an_owner_change_clears_the_set_identity_bits() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    let set_identity = mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(set_identity.mode & 0o7777, 0o6755);
    let owned = mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                owner: Some((7, 8)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((owned.uid, owned.gid), (7, 8));
    assert_eq!(owned.mode & 0o7777, 0o755);
}

#[test]
fn the_metadata_reader_reports_the_mounted_block_size() {
    let mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let reader = mount.inode_metadata_reader();
    assert_eq!(reader.block_size(), 4096);
    assert_eq!(reader.block_size() as usize, mount.filesystem.block_size());
}

#[test]
fn a_changed_directory_count_alone_publishes_its_group_descriptor() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let before: Vec<GroupCounters> = mount.filesystem.group_counter_snapshot();
    let descriptor = &mut mount.filesystem.group_descs[0];
    descriptor.bg_used_dirs_count_lo += 1;
    mount.filesystem.dirty_group_descs[0] = true;
    mount
        .filesystem
        .flush_changed_group_metadata(&mut mount.device, &before)
        .unwrap();
    assert!(!mount.filesystem.dirty_group_descs[0]);
}

/// A write that starts inside the first block covers logical block 0 alone,
/// so the walk must start at `offset / block size`, not at the offset itself.
/// The test sorts before `pending_shrink`, whose fixtures grow a file one
/// block at a time, so a walk that starts at the wrong block fails here
/// before those slow fixtures begin.
#[test]
fn a_write_inside_the_first_block_lands_at_its_offset() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    mount.write_inode(number, 10, b"abc").unwrap();
    let mut output = [0xa5; 13];
    assert_eq!(mount.read_inode(number, 0, &mut output).unwrap(), 13);
    let mut expected = [0; 13];
    expected[10..].copy_from_slice(b"abc");
    assert_eq!(output, expected);
}
