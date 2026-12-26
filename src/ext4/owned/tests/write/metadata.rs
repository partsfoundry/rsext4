//! Completion must preserve metadata changed while file data owns its mapping.

use core::sync::atomic::{AtomicI64, Ordering};

use super::*;

#[test]
fn external_extent_conversion_preserves_concurrent_links_owner_and_xattr_blocks() {
    let (mut mount, number) = shared_file();
    for block in (0..16).step_by(2) {
        mount
            .preallocate_inode(number, block * 4096, 4096, PreallocationOptions::KEEP_SIZE)
            .unwrap();
    }
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    assert!(
        crate::extents_tree::ExtentTree::with_filesystem(&mut inode, &mount.filesystem, number)
            .load_root_from_inode()
            .unwrap()
            .header()
            .eh_depth
            > 0
    );
    let input = alloc::vec![0x83; 16 * 4096];
    let prepared = mount
        .prepare_inode_write(number, 0, &input)
        .unwrap()
        .unwrap();
    mount
        .hard_link(
            number,
            mount.root_inode(),
            FileName::new(b"second").unwrap(),
        )
        .unwrap();
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                owner: Some((73, 91)),
                ..Default::default()
            },
        )
        .unwrap();
    let attribute = alloc::vec![0xc5; 1024];
    mount
        .set_xattr(
            number,
            XattrNamespace::User,
            b"concurrent",
            &attribute,
            XattrSetMode::Create,
        )
        .unwrap();
    let before = mount.inode(number).unwrap();
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();
    let after = mount.inode(number).unwrap();
    assert_eq!(after.links, 2);
    assert_eq!((after.uid, after.gid), (73, 91));
    assert_eq!(after.blocks, before.blocks);
    assert_eq!(
        mount
            .get_xattr(number, XattrNamespace::User, b"concurrent")
            .unwrap(),
        attribute
    );
    assert_contents(&mut mount, number, &input);
    mount.sync().unwrap();
}

struct CountingTestClock(Arc<AtomicI64>);

impl Clock for CountingTestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

fn shared_counting_mount() -> (TestMount, Arc<AtomicI64>) {
    let ticks = Arc::new(AtomicI64::new(1_800_000_000));
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(alloc::vec![0; 64 * 1024 * 1024])),
    };
    let device = format(device, TestClock, MkfsOptions::default()).unwrap();
    let mut mount = Ext4::mount(
        device,
        MountServices::new(CountingTestClock(ticks.clone()), (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    mount.use_shared_device_cache().unwrap();
    (mount, ticks)
}

#[test]
fn detached_write_over_hole_preserves_metadata_on_cancel_and_updates_once_on_finish() {
    let (mut mount, ticks) = shared_counting_mount();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);

    // 1. Preparing a detached write over a real hole allocates unwritten extents
    //    without touching logical timestamps, set-id bits, or the clock; cancelling
    //    must keep them unchanged.
    let cancel_file = another_file(&mut mount, b"hole-cancel");
    mount
        .update_inode_metadata(
            cancel_file,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    let before_cancel = mount.inode(cancel_file).unwrap();
    assert_eq!(before_cancel.blocks, 0);

    let ticks_before = ticks.load(Ordering::SeqCst);
    let input = alloc::vec![0x99; 8192];
    let prepared = mount
        .prepare_inode_write(cancel_file, 0, &input)
        .unwrap()
        .unwrap();
    let after_prepare = mount.inode(cancel_file).unwrap();
    assert!(
        after_prepare.blocks > before_cancel.blocks,
        "prepare over hole must allocate unwritten extents"
    );
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_prepare.mode & 0o7777, 0o6755);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, fixed_mtime);
    assert_eq!(after_prepare.ctime, fixed_ctime);

    let mut cancelled = prepared.cancel();
    let err = mount
        .finish_inode_write(&mut cancelled)
        .expect_err("cancelled write must fail finish");
    assert_eq!(err.kind(), Ext4ErrorKind::Busy);

    let after_cancel = mount.inode(cancel_file).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_cancel.mode & 0o7777, 0o6755);
    assert_eq!(after_cancel.atime, fixed_atime);
    assert_eq!(after_cancel.mtime, fixed_mtime);
    assert_eq!(after_cancel.ctime, fixed_ctime);

    // 2. Under the same hole condition, completing execute + finish clears set-id
    //    and advances mtime/ctime exactly once during completion.
    let finish_file = another_file(&mut mount, b"hole-finish");
    mount
        .update_inode_metadata(
            finish_file,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(mount.inode(finish_file).unwrap().blocks, 0);

    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount
        .prepare_inode_write(finish_file, 0, &input)
        .unwrap()
        .unwrap();
    let after_prepare = mount.inode(finish_file).unwrap();
    assert!(after_prepare.blocks > 0);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_prepare.mode & 0o7777, 0o6755);
    assert_eq!(after_prepare.mtime, fixed_mtime);
    assert_eq!(after_prepare.ctime, fixed_ctime);

    let mut completed = prepared.execute();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    mount.finish_inode_write(&mut completed).unwrap();

    let after_finish = mount.inode(finish_file).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    assert_eq!(after_finish.mode & 0o7777, 0o0755);
    assert_eq!(after_finish.atime, fixed_atime);
    assert_eq!(after_finish.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_finish.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, finish_file, &input);
}

#[test]
fn a_failed_legacy_write_that_changed_a_mapped_block_clears_setid_and_advances_times_once() {
    let (mut mount, ticks) = shared_counting_mount();
    let number = another_file(&mut mount, b"legacy");
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
            inode.i_block = [0; 15];
        })
        .unwrap();
    let mut old = alloc::vec![0x11; 4096];
    old.extend(alloc::vec![0x22; 4096]);
    mount.write_inode(number, 0, &old).unwrap();

    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    let seed = |mount: &mut TestMount| {
        mount
            .update_inode_metadata(
                number,
                InodeMetadataUpdate {
                    permissions: Some(FilePermissions::new(0o6777).unwrap()),
                    atime: Some(fixed_atime),
                    mtime: Some(fixed_mtime),
                    ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    seed(&mut mount);

    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    let sector = u64::from(inode.i_block[1]) * (4096 / 512);
    super::super::pending_shrink::fail_sector(sector);

    let mut new = alloc::vec![0x91; 4096];
    new.extend(alloc::vec![0x92; 4096]);
    let ticks_before = ticks.load(Ordering::SeqCst);
    let error = mount
        .write_inode(number, 0, &new)
        .expect_err("block 1 fails");
    assert_eq!(error.kind(), Ext4ErrorKind::Io);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    let mut expected = alloc::vec![0x91; 4096];
    expected.extend(alloc::vec![0x22; 4096]);
    assert_contents(&mut mount, number, &expected);

    seed(&mut mount);
    let ticks_before = ticks.load(Ordering::SeqCst);
    mount.write_inode(number, 0, &new).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, number, &new);
}

#[test]
fn a_legacy_write_over_mapped_and_missing_blocks_advances_times_once() {
    let (mut mount, ticks) = shared_counting_mount();
    let number = another_file(&mut mount, b"legacy-mapped-missing");
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
            inode.i_block = [0; 15];
        })
        .unwrap();
    mount.write_inode(number, 0, &[0x11; 4096]).unwrap();

    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();

    let mut new = alloc::vec![0x91; 4096];
    new.extend(alloc::vec![0x92; 4096]);
    let ticks_before = ticks.load(Ordering::SeqCst);
    mount.write_inode(number, 0, &new).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, number, &new);
}

#[test]
fn cancelled_detached_write_on_preallocated_range_preserves_metadata_and_setid() {
    let (mut mount, number) = shared_file();
    mount
        .preallocate_inode(number, 0, 8192, PreallocationOptions::KEEP_SIZE)
        .unwrap();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();

    let input = alloc::vec![0x99; 4096];
    let prepared = mount
        .prepare_inode_write(number, 0, &input)
        .unwrap()
        .unwrap();
    let mut cancelled = prepared.cancel();
    let err = mount
        .finish_inode_write(&mut cancelled)
        .expect_err("cancelled write must fail finish");
    assert_eq!(err.kind(), Ext4ErrorKind::Busy);

    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o6755);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, fixed_mtime);
    assert_eq!(after.ctime, fixed_ctime);
}

#[test]
fn a_failed_detached_write_that_changed_a_mapped_block_clears_setid_and_advances_times_once() {
    let (mut mount, ticks) = shared_counting_mount();
    let number = another_file(&mut mount, b"detached-failed-mapped");
    let mut old = alloc::vec![0x21; 4096];
    old.extend(alloc::vec![0x22; 4096]);
    old.extend(alloc::vec![0x23; 4096]);
    mount.write_inode(number, 0, &old).unwrap();
    mount
        .operate_inode_range(number, 4096, 4096, RangeOperation::PunchHole)
        .unwrap();
    let spacer = another_file(&mut mount, b"detached-spacer");
    mount.write_inode(spacer, 0, &[0x44; 4096]).unwrap();

    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();

    let mut new = alloc::vec![0x91; 4096];
    new.extend(alloc::vec![0x92; 4096]);
    new.extend(alloc::vec![0x93; 4096]);
    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount.prepare_inode_write(number, 0, &new).unwrap().unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after_prepare = mount.inode(number).unwrap();
    assert_eq!(after_prepare.mode & 0o7777, 0o777);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_prepare.ctime, Ext4Timestamp::new(ticks_before, 0));

    let mapping = mount
        .inode_extents(number, 4096, 4096, FileExtentTarget::Data, 1)
        .unwrap();
    assert_eq!(mapping.extents.len(), 1);
    super::super::pending_shrink::fail_sector(mapping.extents[0].physical_start / 512);

    let mut completed = prepared.execute();
    let error = mount
        .finish_inode_write(&mut completed)
        .expect_err("block 1 fails");
    assert_eq!(error.kind(), Ext4ErrorKind::Io);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    let mut expected = alloc::vec![0x91; 4096];
    expected.extend(alloc::vec![0; 4096]);
    expected.extend(alloc::vec![0x23; 4096]);
    assert_contents(&mut mount, number, &expected);
}

#[test]
fn setid_bits_set_while_a_detached_write_is_pending_are_cleared_on_finish() {
    let (mut mount, ticks) = shared_counting_mount();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    let mut old = alloc::vec![0x21; 4096];
    old.extend(alloc::vec![0x22; 4096]);
    let mut new = alloc::vec![0x91; 4096];
    new.extend(alloc::vec![0x92; 4096]);

    // Without a hole, the write takes the no-unwritten path at completion.
    let mapped = another_file(&mut mount, b"detached-mapped");
    mount.write_inode(mapped, 0, &old).unwrap();
    mount
        .update_inode_metadata(
            mapped,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount.prepare_inode_write(mapped, 0, &new).unwrap().unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after_prepare = mount.inode(mapped).unwrap();
    assert_eq!(after_prepare.mode & 0o7777, 0o777);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_prepare.ctime, Ext4Timestamp::new(ticks_before, 0));
    let pending = mount
        .update_inode_metadata(
            mapped,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                ctime: Some(Ext4TimeSpec::Omit),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(pending.mode & 0o7777, 0o6777);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(mapped).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, mapped, &new);

    // With a hole, the write takes the finish_detached path at completion.
    let holed = another_file(&mut mount, b"detached-holed");
    mount.write_inode(holed, 0, &old).unwrap();
    mount
        .operate_inode_range(holed, 4096, 4096, RangeOperation::PunchHole)
        .unwrap();
    mount
        .update_inode_metadata(
            holed,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount.prepare_inode_write(holed, 0, &new).unwrap().unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after_prepare = mount.inode(holed).unwrap();
    assert_eq!(after_prepare.mode & 0o7777, 0o777);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_prepare.ctime, Ext4Timestamp::new(ticks_before, 0));
    let pending = mount
        .update_inode_metadata(
            holed,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                ctime: Some(Ext4TimeSpec::Omit),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(pending.mode & 0o7777, 0o6777);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(holed).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, holed, &new);
}

#[test]
fn a_cancelled_detached_write_over_a_mapped_block_keeps_the_write_metadata() {
    let (mut mount, ticks) = shared_counting_mount();
    let number = another_file(&mut mount, b"detached-cancel-mapped");
    let mut old = alloc::vec![0x21; 4096];
    old.extend(alloc::vec![0x22; 4096]);
    mount.write_inode(number, 0, &old).unwrap();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6777).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    let mut new = alloc::vec![0x91; 4096];
    new.extend(alloc::vec![0x92; 4096]);
    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount.prepare_inode_write(number, 0, &new).unwrap().unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after_prepare = mount.inode(number).unwrap();
    assert_eq!(after_prepare.mode & 0o7777, 0o777);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_prepare.ctime, Ext4Timestamp::new(ticks_before, 0));

    let mut cancelled = prepared.cancel();
    let error = mount
        .finish_inode_write(&mut cancelled)
        .expect_err("cancelled write must fail finish");
    assert_eq!(error.kind(), Ext4ErrorKind::Busy);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o777);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after.ctime, Ext4Timestamp::new(ticks_before, 0));
}

#[test]
fn setid_bits_set_while_a_detached_write_is_pending_stay_set_when_it_fails() {
    let (mut mount, _ticks) = shared_counting_mount();
    let new = alloc::vec![0x91; 4096];
    for cancel in [false, true] {
        let name: &[u8] = if cancel {
            b"pending-cancel"
        } else {
            b"pending-fail"
        };
        let number = another_file(&mut mount, name);
        mount.write_inode(number, 0, &[0x21; 4096]).unwrap();
        let prepared = mount.prepare_inode_write(number, 0, &new).unwrap().unwrap();
        mount
            .update_inode_metadata(
                number,
                InodeMetadataUpdate {
                    permissions: Some(FilePermissions::new(0o6777).unwrap()),
                    ..Default::default()
                },
            )
            .unwrap();
        let (mut completed, kind) = if cancel {
            (prepared.cancel(), Ext4ErrorKind::Busy)
        } else {
            let mapping = mount
                .inode_extents(number, 0, 4096, FileExtentTarget::Data, 1)
                .unwrap();
            super::super::pending_shrink::fail_sector(mapping.extents[0].physical_start / 512);
            (prepared.execute(), Ext4ErrorKind::Io)
        };
        let error = mount.finish_inode_write(&mut completed).unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(mount.inode(number).unwrap().mode & 0o7777, 0o6777);
    }
}

#[cfg(feature = "USE_MULTILEVEL_CACHE")]
#[test]
fn a_mapped_block_overwrite_succeeds_when_a_checkpoint_is_due() {
    let (mut mount, _ticks) = shared_counting_mount();
    let number = another_file(&mut mount, b"checkpoint-overwrite");
    mount.write_inode(number, 0, &[0x5a; 4096]).unwrap();
    mount.sync().unwrap();
    mount.enable_background_writeback().unwrap();
    let second = another_file(&mut mount, b"checkpoint-second");
    mount.write_inode(second, 0, &[0x5b; 4096]).unwrap();
    let mut receipt = mount.prepare_sync().unwrap().execute();
    mount.finish_sync(&mut receipt).unwrap();
    mount.set_pending_checkpoint_bytes_maximum(0);
    assert!(mount.writeback_checkpoint_needed().unwrap());
    mount.write_inode(number, 0, &[0x5c; 4096]).unwrap();
    assert_contents(&mut mount, number, &[0x5c; 4096]);
}
