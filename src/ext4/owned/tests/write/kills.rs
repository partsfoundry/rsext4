//! Write preparation choices, receipt ownership and writeback state.

use super::super::directory_read::ForkFailure;
use super::*;

#[test]
fn prepared_and_completed_writes_describe_their_inode() {
    let (mut mount, number) = shared_file();
    let prepared = mount
        .prepare_inode_write(number, 0, b"hello")
        .unwrap()
        .unwrap();
    let text = alloc::format!("{prepared:?}");
    assert!(
        text.starts_with("PreparedInodeWrite { inode: "),
        "got {text}"
    );
    assert!(text.contains("bytes: 5"), "got {text}");
    let mut completed = prepared.execute();
    let text = alloc::format!("{completed:?}");
    assert!(
        text.starts_with("CompletedInodeWrite { inode: "),
        "got {text}"
    );
    assert!(text.contains("result: Some(Ok(()))"), "got {text}");
    mount.finish_inode_write(&mut completed).unwrap();
}

#[test]
fn an_empty_write_or_a_private_cache_selects_the_serialized_write() {
    let (mut mount, number) = shared_file();
    assert!(matches!(
        mount.prepare_inode_write(number, 0, b""),
        Ok(None)
    ));
    let mut private = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut private);
    assert!(matches!(
        private.prepare_inode_write(number, 0, b"hello"),
        Ok(None)
    ));
}

#[test]
fn a_directory_selects_the_serialized_write() {
    let (mut mount, _) = shared_file();
    let root = mount.root_inode();
    assert!(mount.inode(root).unwrap().mode & 0o170000 == 0o040000);
    assert!(matches!(
        mount.prepare_inode_write(root, 0, b"hello"),
        Ok(None)
    ));
}

#[test]
fn only_a_missing_data_endpoint_selects_the_serialized_write() {
    let (mut mount, number) = shared_file();
    let failure = ForkFailure::new(Ext4Error::new(Ext4ErrorKind::UnsupportedCapability));
    assert!(matches!(
        mount.prepare_inode_write(number, 0, b"hello"),
        Ok(None)
    ));
    drop(failure);
    let failure = ForkFailure::new(Ext4Error::io());
    assert_eq!(
        mount.prepare_inode_write(number, 0, b"hello").err(),
        Some(Ext4Error::io())
    );
    drop(failure);
}

#[test]
fn a_finished_receipt_is_foreign_to_a_later_write_of_the_same_inode() {
    let (mut mount, number) = shared_file();
    let mut first = mount
        .prepare_inode_write(number, 0, b"first")
        .unwrap()
        .unwrap()
        .execute();
    mount.finish_inode_write(&mut first).unwrap();
    let mut second = mount
        .prepare_inode_write(number, 0, b"later")
        .unwrap()
        .unwrap()
        .execute();
    assert_eq!(
        mount.finish_inode_write(&mut first),
        Err(Ext4Error::invalid_input().with_operation("inode:unexpected_write_receipt"))
    );
    mount.finish_inode_write(&mut second).unwrap();
    assert_contents(&mut mount, number, b"later");
}

#[test]
fn checkpoint_preparation_is_pending_until_its_checkpoint_runs() {
    let (mut mount, _) = shared_file();
    assert!(!mount.writeback_checkpoint_pending());
    let batch = mount.prepare_writeback_progress_for_checkpoint().unwrap();
    assert!(mount.writeback_checkpoint_pending());
    let mut receipt = batch.execute();
    mount.finish_sync(&mut receipt).unwrap();
    let mut checkpoint = mount.prepare_writeback_checkpoint().unwrap().execute();
    mount.finish_sync(&mut checkpoint).unwrap();
    assert!(!mount.writeback_checkpoint_pending());
}

#[test]
fn a_failed_commit_is_reported_as_the_writeback_failure() {
    let (mut mount, _) = shared_file();
    assert_eq!(mount.writeback_failure(), None);
    another_file(&mut mount, b"pending");
    let batch = mount.prepare_sync().unwrap();
    let cause = Ext4Error::io().with_operation("test:commit_write");
    let probe = watch(Some(cause), None);
    let mut receipt = batch.execute();
    drop(probe);
    assert!(mount.finish_sync(&mut receipt).is_err());
    assert!(mount.writeback_failure().is_some());
}
