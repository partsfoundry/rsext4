//! The root directory and `lost+found` keep a used directory count past 65,535,
//! and `lost+found` inherits the flags and project of the root.

use super::*;
use crate::{
    dir::{create_lost_found_directory, create_root_directory_entry},
    file::delete_dir,
    mkdir,
    superblock::Ext4Superblock,
};

const PROJECT: u32 = 7;

#[test]
fn a_new_root_carries_a_used_directory_count_into_its_high_half() {
    let (mut device, mut fs) = mounted();
    set_used_directories(&mut fs, 0xffff);
    create_root_directory_entry(&mut fs, &mut device).expect("root");
    assert_eq!(used_directories(&fs)[0], 0x1_0000);
}

#[test]
fn a_new_lost_and_found_carries_a_used_directory_count_into_its_high_half() {
    let (mut device, mut fs) = mounted();
    delete_dir(&mut fs, &mut device, "/lost+found").expect("remove");
    set_used_directories(&mut fs, 0xffff);
    create_lost_found_directory(&mut fs, &mut device).expect("lost+found");
    let (number, _) = lookup(&mut fs, &mut device, "/lost+found");
    let (group, _) = fs.inode_allocator.global_to_group(number).expect("group");
    assert_eq!(used_directories(&fs)[group.as_usize().unwrap()], 0x1_0000);
    assert_eq!(fs.superblock.s_lpf_ino, number.raw());
}

/// Recreates `/lost+found` below a root with `flags` and project 7, with the
/// project feature on, and returns the new directory.
fn lost_and_found_below_a_root_with(flags: u32) -> Ext4Inode {
    let (mut device, mut fs) = mounted();
    delete_dir(&mut fs, &mut device, "/lost+found").expect("remove");
    fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_PROJECT;
    let root = fs.root_inode;
    fs.modify_inode(&mut device, root, |inode| {
        inode.i_flags |= flags;
        inode.i_projid = PROJECT;
    })
    .expect("root flags");
    mkdir(&mut device, &mut fs, "/lost+found").expect("lost+found");
    lookup(&mut fs, &mut device, "/lost+found").1
}

#[test]
fn lost_and_found_inherits_the_project_of_a_root_that_passes_it_on() {
    let flags = Ext4Inode::EXT4_NOATIME_FL | Ext4Inode::EXT4_PROJINHERIT_FL;
    let lost = lost_and_found_below_a_root_with(flags);
    assert_eq!(lost.i_projid, PROJECT);
    assert_eq!(lost.i_flags & Ext4Inode::EXT4_FL_INHERITED, flags);
}

#[test]
fn lost_and_found_keeps_project_zero_below_a_root_that_does_not_pass_it_on() {
    let lost = lost_and_found_below_a_root_with(Ext4Inode::EXT4_NOATIME_FL);
    assert_eq!(lost.i_projid, 0);
    assert_eq!(
        lost.i_flags & Ext4Inode::EXT4_FL_INHERITED,
        Ext4Inode::EXT4_NOATIME_FL
    );
}
