//! Boundaries of independent read preparation and completion.

use super::*;
use crate::file::MAX_READ_BYTES;

fn old_access() -> Ext4Timestamp {
    Ext4Timestamp::new(1_000_000_000, 0)
}

fn is_read(phase: &InodeReadPreparation<MemoryDevice>) -> bool {
    matches!(phase, InodeReadPreparation::Read(_))
}

fn is_serialized(phase: &InodeReadPreparation<MemoryDevice>) -> bool {
    matches!(phase, InodeReadPreparation::Serialized)
}

#[test]
fn a_cached_read_of_the_largest_run_is_independent() {
    let (mut mount, number) = cold_file(b"hello");
    let largest = mount
        .prepare_inode_read(number, 0, MAX_READ_BYTES)
        .unwrap();
    assert!(is_read(&largest), "got {largest:?}");
    let oversized = mount
        .prepare_inode_read(number, 0, MAX_READ_BYTES + 1)
        .unwrap();
    assert!(is_serialized(&oversized), "got {oversized:?}");
}

fn load_then_prepare(length: usize) -> InodeReadPreparation<MemoryDevice> {
    let (mut mount, number) = cold_file(b"hello");
    mount
        .filesystem
        .inodetable_cache
        .evict(&mut mount.device, number)
        .unwrap();
    let InodeReadPreparation::Inode(prepared) = mount.prepare_inode_read(number, 0, 5).unwrap()
    else {
        panic!("expected a cold inode load");
    };
    let completed = prepared.execute();
    mount
        .finish_read_inode_load(completed, 0, length)
        .unwrap()
        .unwrap()
}

#[test]
fn a_loaded_inode_read_of_the_largest_run_is_independent() {
    let largest = load_then_prepare(MAX_READ_BYTES);
    assert!(is_read(&largest), "got {largest:?}");
    let oversized = load_then_prepare(MAX_READ_BYTES + 1);
    assert!(is_serialized(&oversized), "got {oversized:?}");
}

#[test]
fn output_exactly_as_large_as_the_bytes_is_enough() {
    let (mut mount, number) = cold_file(b"hello");
    let completed = prepare(&mut mount, number, 5).execute(&mut Visible(&mut mount));
    let validated = mount.finish_inode_read(&completed, 5).unwrap().unwrap();
    let mut output = [0; 5];
    assert_eq!(validated.copy_to(&mut output), Ok(5));
    assert_eq!(&output, b"hello");
}

fn age_access_time(mount: &mut TestMount, number: InodeNumber) {
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                atime: Some(old_access()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[test]
fn a_read_that_returns_bytes_publishes_the_access_time() {
    let (mut mount, number) = cold_file(b"hello");
    age_access_time(&mut mount, number);
    let completed = prepare(&mut mount, number, 5).execute(&mut Visible(&mut mount));
    let _ = mount.finish_inode_read(&completed, 5).unwrap().unwrap();
    assert_ne!(mount.inode(number).unwrap().atime, old_access());
}

#[test]
fn a_read_at_end_of_file_leaves_the_access_time() {
    let (mut mount, number) = cold_file(b"hello");
    age_access_time(&mut mount, number);
    let InodeReadPreparation::Read(prepared) = mount.prepare_inode_read(number, 5, 5).unwrap()
    else {
        panic!("expected an independent read");
    };
    let completed = prepared.execute(&mut Visible(&mut mount));
    let validated = mount.finish_inode_read(&completed, 5).unwrap().unwrap();
    assert_eq!(validated.copy_to(&mut [0; 5]), Ok(0));
    assert_eq!(mount.inode(number).unwrap().atime, old_access());
}

#[test]
fn a_directory_is_read_serially_before_its_end_and_independently_at_it() {
    let (mut mount, _) = cold_file(b"hello");
    let root = mount.root_inode();
    let size = mount.inode(root).unwrap().size;
    let inside = mount.prepare_inode_read(root, 0, 5).unwrap();
    assert!(is_serialized(&inside), "got {inside:?}");
    let at_end = mount.prepare_inode_read(root, size, 5).unwrap();
    assert!(is_read(&at_end), "got {at_end:?}");
}

#[test]
fn preparation_phases_describe_themselves() {
    let (mut mount, number) = cold_file(b"hello");
    let read = mount.prepare_inode_read(number, 0, 5).unwrap();
    assert!(
        alloc::format!("{read:?}").starts_with("Read(PreparedInodeRead {"),
        "got {read:?}"
    );
    let empty = mount.prepare_inode_read(number, 0, 0).unwrap();
    assert_eq!(alloc::format!("{empty:?}"), "Empty");
    let serialized = mount
        .prepare_inode_read(number, 0, MAX_READ_BYTES + 1)
        .unwrap();
    assert_eq!(alloc::format!("{serialized:?}"), "Serialized");
}
