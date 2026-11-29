//! Directory creation inherits a project only when the parent passes it on,
//! and gives a `lost+found` below another directory an inode of its own.

use super::*;
use crate::{mkdir, superblock::Ext4Superblock};

const PROJECT: u32 = 7;

/// Creates `/parent/child` below a parent with `flags` and project 7, with the
/// project feature on, and returns the child.
fn child_of_a_parent_with(flags: u32) -> Ext4Inode {
    let (mut device, mut fs) = mounted();
    mkdir(&mut device, &mut fs, "/parent").expect("parent");
    fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_PROJECT;
    let (parent, _) = lookup(&mut fs, &mut device, "/parent");
    fs.modify_inode(&mut device, parent, |inode| {
        inode.i_flags |= flags;
        inode.i_projid = PROJECT;
    })
    .expect("parent flags");
    mkdir(&mut device, &mut fs, "/parent/child").expect("child");
    lookup(&mut fs, &mut device, "/parent/child").1
}

#[test]
fn a_directory_inherits_the_project_of_a_parent_that_passes_it_on() {
    let child = child_of_a_parent_with(Ext4Inode::EXT4_PROJINHERIT_FL);
    assert_eq!(child.i_projid, PROJECT);
}

#[test]
fn a_directory_keeps_project_zero_below_a_parent_that_does_not_pass_it_on() {
    let child = child_of_a_parent_with(Ext4Inode::EXT4_NOATIME_FL);
    assert_eq!(child.i_projid, 0);
}

#[test]
fn a_lost_and_found_below_another_directory_is_a_directory_of_its_own() {
    let (mut device, mut fs) = mounted();
    mkdir(&mut device, &mut fs, "/a").expect("a");
    let created = mkdir(&mut device, &mut fs, "/a/lost+found").expect("nested");
    assert!(created.is_dir());
    let (nested, _) = lookup(&mut fs, &mut device, "/a/lost+found");
    let (top, _) = lookup(&mut fs, &mut device, "/lost+found");
    assert_ne!(nested, top);
    assert_eq!(fs.superblock.s_lpf_ino, top.raw());
}
