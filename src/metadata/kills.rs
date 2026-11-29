//! Tests that pin which timestamps each metadata update moves, the deletion
//! time a created inode starts with, and how far the extra inode space grows
//! for a requested field.

use alloc::vec;
use core::cell::Cell;

use super::{Ext4InodeMetadataUpdate, utimens};
use crate::{
    BLOCK_SIZE, BlockIo, DeviceCapabilities, DeviceGeometry, Ext4Error, Ext4FileSystem, Ext4Result,
    Ext4TimeSpec, Ext4Timestamp, Jbd2Dev, SectorId,
    bmalloc::InodeNumber,
    dir::get_inode_with_num,
    disknode::Ext4Inode,
    ext4::mkfs,
    file::mkfile,
    metadata::{chown, set_flags, set_project},
    superblock::Ext4Superblock,
};

/// An in-memory device whose clock moves one second forward at every reading,
/// so two updates never record the same time.
struct MemoryBlockDevice {
    bytes: alloc::vec::Vec<u8>,
    block_count: u64,
    now: Cell<i64>,
}

impl MemoryBlockDevice {
    fn new(block_count: u64) -> Self {
        Self {
            bytes: vec![0; block_count as usize * BLOCK_SIZE],
            block_count,
            now: Cell::new(1_700_000_000),
        }
    }
}

impl BlockIo for MemoryBlockDevice {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let required = BLOCK_SIZE * count as usize;
        let start = sector.as_usize()? * BLOCK_SIZE;
        let end = start
            .checked_add(required)
            .ok_or_else(Ext4Error::overflow)?;
        let source = self
            .bytes
            .get(start..end)
            .ok_or_else(Ext4Error::invalid_input)?;
        let provided = buffer.len();
        buffer
            .get_mut(..required)
            .ok_or_else(|| Ext4Error::buffer_too_small(provided, required))?
            .copy_from_slice(source);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let required = BLOCK_SIZE * count as usize;
        let start = sector.as_usize()? * BLOCK_SIZE;
        let end = start
            .checked_add(required)
            .ok_or_else(Ext4Error::overflow)?;
        let target = self
            .bytes
            .get_mut(start..end)
            .ok_or_else(Ext4Error::invalid_input)?;
        target.copy_from_slice(
            buffer
                .get(..required)
                .ok_or_else(|| Ext4Error::buffer_too_small(buffer.len(), required))?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.block_count)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl crate::Clock for MemoryBlockDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.now.get();
        self.now.set(seconds + 1);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

const FILE: &str = "/file";

fn filesystem_with_a_file() -> (Jbd2Dev<MemoryBlockDevice>, Ext4FileSystem) {
    let mut device = Jbd2Dev::initial_jbd2dev(0, MemoryBlockDevice::new(16 * 1024), false);
    mkfs(&mut device).unwrap();
    let mut filesystem = Ext4FileSystem::mount(&mut device).unwrap();
    mkfile(&mut device, &mut filesystem, FILE, Some(b"data"), None).unwrap();
    (device, filesystem)
}

fn file_inode(
    device: &mut Jbd2Dev<MemoryBlockDevice>,
    filesystem: &mut Ext4FileSystem,
) -> (InodeNumber, Ext4Inode) {
    get_inode_with_num(filesystem, device, FILE)
        .unwrap()
        .unwrap()
}

#[test]
fn chown_moves_the_change_time() {
    let (mut device, mut filesystem) = filesystem_with_a_file();
    let before = file_inode(&mut device, &mut filesystem).1.i_ctime;
    chown(&mut device, &mut filesystem, FILE, Some(1000), None).unwrap();
    let after = file_inode(&mut device, &mut filesystem).1;
    assert_eq!(after.uid(), 1000);
    assert!(after.i_ctime > before);
}

#[test]
fn utimens_stores_the_modification_time_it_is_given() {
    let (mut device, mut filesystem) = filesystem_with_a_file();
    utimens(
        &mut device,
        &mut filesystem,
        FILE,
        Ext4TimeSpec::Omit,
        Ext4TimeSpec::Set(Ext4Timestamp::new(1_000, 0)),
    )
    .unwrap();
    assert_eq!(file_inode(&mut device, &mut filesystem).1.i_mtime, 1_000);
}

#[test]
fn a_link_count_change_moves_the_change_time() {
    let (mut device, mut filesystem) = filesystem_with_a_file();
    let (number, before) = file_inode(&mut device, &mut filesystem);
    let after = filesystem
        .set_inode_links_count(&mut device, number, 3)
        .unwrap();
    assert_eq!(after.i_links_count, 3);
    assert!(after.i_ctime > before.i_ctime);
    filesystem
        .touch_inode_ctime_for_link_change(&mut device, number)
        .unwrap();
    assert!(file_inode(&mut device, &mut filesystem).1.i_ctime > after.i_ctime);
}

#[test]
fn setting_flags_moves_the_change_time() {
    let (mut device, mut filesystem) = filesystem_with_a_file();
    let before = file_inode(&mut device, &mut filesystem).1.i_ctime;
    set_flags(
        &mut device,
        &mut filesystem,
        FILE,
        Ext4Inode::EXT4_NOATIME_FL,
    )
    .unwrap();
    let after = file_inode(&mut device, &mut filesystem).1;
    assert_ne!(after.i_flags & Ext4Inode::EXT4_NOATIME_FL, 0);
    assert!(after.i_ctime > before);
}

#[test]
fn setting_the_project_moves_the_change_time() {
    let (mut device, mut filesystem) = filesystem_with_a_file();
    filesystem.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_PROJECT;
    let before = file_inode(&mut device, &mut filesystem).1.i_ctime;
    set_project(&mut device, &mut filesystem, FILE, 77).unwrap();
    let after = file_inode(&mut device, &mut filesystem).1;
    assert_eq!(after.i_projid, 77);
    assert!(after.i_ctime > before);
}

#[test]
fn a_created_inode_has_no_deletion_time() {
    let (device, filesystem) = filesystem_with_a_file();
    let mut inode = Ext4Inode {
        i_dtime: 7,
        ..Ext4Inode::default()
    };
    filesystem
        .apply_loaded_inode_metadata(
            &device,
            &mut inode,
            Ext4InodeMetadataUpdate::create(Ext4Inode::S_IFREG | 0o644),
        )
        .unwrap();
    assert_eq!(inode.i_dtime, 0);
}

#[test]
fn the_default_extra_space_is_the_wanted_size_rounded_down_to_four_bytes() {
    let (_device, mut filesystem) = filesystem_with_a_file();
    assert_eq!(filesystem.default_inode_extra_isize(), 32);
    filesystem.superblock.s_want_extra_isize = 34;
    assert_eq!(filesystem.default_inode_extra_isize(), 32);
    filesystem.superblock.s_want_extra_isize = 400;
    assert_eq!(filesystem.default_inode_extra_isize(), 128);
}

#[test]
fn a_small_inode_has_no_room_for_the_project_field() {
    let (_device, mut filesystem) = filesystem_with_a_file();
    filesystem.superblock.s_inode_size = Ext4Inode::GOOD_OLD_INODE_SIZE;
    let mut inode = Ext4Inode::default();
    assert!(
        filesystem
            .ensure_extra_isize_for_field(&mut inode, Ext4Inode::FIELD_END_I_PROJID)
            .is_err()
    );
    assert_eq!(inode.i_extra_isize, 0);
}

#[test]
fn a_field_that_ends_exactly_at_the_inode_end_fits() {
    let (_device, mut filesystem) = filesystem_with_a_file();
    filesystem.superblock.s_inode_size = Ext4Inode::FIELD_END_I_PROJID;
    let mut inode = Ext4Inode::default();
    filesystem
        .ensure_extra_isize_for_field(&mut inode, Ext4Inode::FIELD_END_I_PROJID)
        .unwrap();
    assert_eq!(inode.i_extra_isize, 32);
}

#[test]
fn the_extra_space_grows_to_the_default_and_never_shrinks() {
    let (_device, filesystem) = filesystem_with_a_file();
    let mut inode = Ext4Inode::default();
    filesystem
        .ensure_extra_isize_for_field(&mut inode, Ext4Inode::FIELD_END_I_CHECKSUM_HI)
        .unwrap();
    assert_eq!(inode.i_extra_isize, 32);

    let mut inode = Ext4Inode {
        i_extra_isize: 8,
        ..Ext4Inode::default()
    };
    filesystem
        .ensure_extra_isize_for_field(&mut inode, Ext4Inode::FIELD_END_I_CHECKSUM_HI)
        .unwrap();
    assert_eq!(inode.i_extra_isize, 8);
}
