//! Tests that pin what creating an inode refuses and what it builds: a
//! directory mode, a lookup failure in the parent, the blocks one block of
//! data takes, data on a filesystem without extents, project inheritance,
//! the inode released when the entry cannot be inserted, and the mode of a
//! link made through mkfile.

use alloc::{format, vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num, extents_tree::ExtentTree, file::read_file, mkdir, mkfs,
    runtime::Clock,
};

mod budget;
mod staged;

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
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

impl Clock for MemoryDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Device = Jbd2Dev<MemoryDevice>;

fn mounted() -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut journal).expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

fn request(parent: InodeNumber, name: &[u8], mode: u16) -> CreateEntryRequest<'_> {
    CreateEntryRequest {
        parent,
        name: FileName::new(name).unwrap(),
        mode,
        uid: 0,
        gid: 0,
    }
}

#[test]
fn a_directory_mode_is_refused_before_its_payload_is_checked() {
    let (mut dev, mut fs) = mounted();
    let root = number(&mut fs, &mut dev, "/");
    let error = create_inode_at(
        &mut dev,
        &mut fs,
        request(root, b"d", Ext4Inode::S_IFDIR | 0o755),
        CreateInodePayload::Empty,
        Ext4DirEntry2::EXT4_FT_DIR,
    )
    .expect_err("a directory is not created here");
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
    assert_eq!(error.context(), None);
}

#[test]
fn a_parent_directory_that_fails_its_checksum_stops_the_create() {
    let (mut dev, mut fs) = mounted();
    mkdir(&mut dev, &mut fs, "/d").unwrap();
    let directory = number(&mut fs, &mut dev, "/d");
    let mut inode = fs.get_inode_by_num(&mut dev, directory).unwrap();
    let block = ExtentTree::with_filesystem(&mut inode, &fs, directory)
        .all_extents(&mut dev)
        .unwrap()[0]
        .start_block();
    fs.umount(&mut dev).unwrap();
    let mut device = dev.into_inner();
    // One byte inside the first entry of the directory block, so the block
    // no longer matches its checksum.
    device.bytes[block as usize * BLOCK_SIZE + 13] ^= 0xff;
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    let mut fs = Ext4FileSystem::mount(&mut dev).unwrap();
    let free_inodes = fs.superblock.s_free_inodes_count;

    let error = create_inode_at(
        &mut dev,
        &mut fs,
        request(directory, b"x", Ext4Inode::S_IFREG | 0o644),
        CreateInodePayload::Empty,
        Ext4DirEntry2::EXT4_FT_REG_FILE,
    )
    .expect_err("the lookup fails");
    assert_eq!(error.kind(), Ext4ErrorKind::ChecksumMismatch);
    assert_eq!(fs.superblock.s_free_inodes_count, free_inodes);
}

#[test]
fn a_regular_file_of_exactly_one_block_takes_one_block() {
    let (mut dev, mut fs) = mounted();
    let data = vec![7; BLOCK_SIZE];
    let inode = mkfile(&mut dev, &mut fs, "/f", Some(&data), None).unwrap();
    assert_eq!(inode.size(), BLOCK_SIZE as u64);
    assert_eq!(u64::from(inode.i_blocks_lo), BLOCK_SIZE as u64 / 512);
    assert_eq!(
        read_file(&mut dev, &mut fs, "/f", usize::MAX).unwrap(),
        data
    );
}

#[test]
fn a_filesystem_without_extents_creates_a_file_with_data() {
    let (mut dev, mut fs) = mounted();
    fs.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    let inode = mkfile(&mut dev, &mut fs, "/f", Some(b"data"), None).unwrap();
    assert!(!inode.uses_extents());
    assert_eq!(inode.size(), 4);
    assert_ne!(inode.i_block[0], 0);
}

fn project_of_child(parent_flags: u32) -> u32 {
    let (mut dev, mut fs) = mounted();
    fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_PROJECT;
    mkdir(&mut dev, &mut fs, "/d").unwrap();
    let directory = number(&mut fs, &mut dev, "/d");
    fs.modify_inode(&mut dev, directory, |inode| {
        inode.i_flags |= parent_flags;
        inode.i_projid = 5;
    })
    .unwrap();
    mkfile(&mut dev, &mut fs, "/d/f", None, None)
        .unwrap()
        .i_projid
}

#[test]
fn a_child_takes_the_project_of_a_parent_that_passes_it_on() {
    assert_eq!(project_of_child(Ext4Inode::EXT4_PROJINHERIT_FL), 5);
}

#[test]
fn a_child_keeps_no_project_when_the_parent_does_not_pass_it_on() {
    assert_eq!(project_of_child(0), 0);
}

#[test]
fn an_entry_that_cannot_be_inserted_releases_its_inode() {
    let (mut dev, mut fs) = mounted();
    mkdir(&mut dev, &mut fs, "/d").unwrap();
    // With no free block left, the directory cannot grow, so the create
    // that needs a new directory block fails after it allocates its inode.
    for group in 0..fs.group_descs.len() {
        let free = fs.group_descs[group].free_blocks_count();
        if free > 0 {
            fs.alloc_blocks(&mut dev, free).unwrap();
        }
    }
    let long_name = "n".repeat(200);
    for index in 0.. {
        let free_inodes = fs.superblock.s_free_inodes_count;
        let path = format!("/d/{long_name}{index}");
        if let Err(error) = mkfile(&mut dev, &mut fs, &path, None, None) {
            assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
            assert_eq!(fs.superblock.s_free_inodes_count, free_inodes);
            assert!(
                get_inode_with_num(&mut fs, &mut dev, &path)
                    .unwrap()
                    .is_none()
            );
            return;
        }
    }
}

#[test]
fn a_file_made_with_the_symbolic_link_type_is_a_link_open_to_everyone() {
    let (mut dev, mut fs) = mounted();
    mkfile(
        &mut dev,
        &mut fs,
        "/link",
        Some(b"target"),
        Some(Ext4DirEntry2::EXT4_FT_SYMLINK),
    )
    .unwrap();
    let link = number(&mut fs, &mut dev, "/link");
    let inode = fs.get_inode_by_num(&mut dev, link).unwrap();
    assert_eq!(inode.i_mode, Ext4Inode::S_IFLNK | 0o777);
}

#[test]
fn finish_keeps_unknown_evidence_when_completion_succeeds_without_installation() {
    let (dev, _fs) = mounted();
    let entry = CreatedEntry {
        parent: InodeNumber::new(2).unwrap(),
        parent_generation: 7,
        name: FileName::new(b"entry").unwrap(),
        inode: InodeNumber::new(12).unwrap(),
        generation: 9,
        uid: 1,
        gid: 2,
    };
    for insertion in [
        DirectoryInsertion::NotInstalled,
        DirectoryInsertion::Unknown,
    ] {
        let outcome = CreateProgress {
            entry: Some(entry),
            insertion,
        }
        .finish(&dev, Ok(Ext4Inode::default()));
        assert!(outcome.completion.is_ok());
        assert_eq!(outcome.effect, CreateEffect::Unknown(entry));
    }
}
