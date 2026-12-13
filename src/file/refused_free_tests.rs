//! Tests that a refused free rolls its whole operation back.
//!
//! `Ext4FileSystem::free_block` refuses a block that is already free. Each
//! test frees one block of a file first, as another owner of a doubly mapped
//! block would, then runs an operation that frees that block again. The
//! operation must fail with `free_block:already_free` and leave the device
//! bytes, the free counts, the inode and the file's data as they were. Each
//! runs with the journal and without it, where the handle writes in place and
//! restores its before-images.

use alloc::{format, rc::Rc, string::String, vec, vec::Vec};
use core::cell::RefCell;

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num, mkfs, runtime::Clock,
};

const DEVICE_BLOCKS: usize = 16 * 1024;
const BLOCK: u64 = BLOCK_SIZE as u64;

/// A memory device whose bytes the test can read while it is mounted.
struct SharedDevice {
    bytes: Rc<RefCell<Vec<u8>>>,
}

impl BlockIo for SharedDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .borrow_mut()
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(
            self.bytes
                .borrow()
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, DEVICE_BLOCKS as u64)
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

impl Clock for SharedDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Device = Jbd2Dev<SharedDevice>;

struct Fixture {
    dev: Device,
    fs: Ext4FileSystem,
    bytes: Rc<RefCell<Vec<u8>>>,
}

/// What a refused operation must leave as it was.
#[derive(Debug, PartialEq)]
struct State {
    device: Vec<u8>,
    free_blocks: u64,
    group_free_blocks: Vec<u32>,
    inode: String,
    data: Option<Vec<u8>>,
}

impl Fixture {
    fn new(use_journal: bool) -> Self {
        let bytes = Rc::new(RefCell::new(vec![0; DEVICE_BLOCKS * BLOCK_SIZE]));
        let device = SharedDevice {
            bytes: Rc::clone(&bytes),
        };
        let mut dev = Jbd2Dev::initial_jbd2dev(0, device, use_journal);
        mkfs(&mut dev).expect("mkfs");
        let fs = Ext4FileSystem::mount(&mut dev).expect("mount");
        Self { dev, fs, bytes }
    }

    /// `/f` holding `blocks` blocks, each filled with its index plus one.
    fn file(&mut self, blocks: u8) -> InodeNumber {
        let data: Vec<u8> = (1..=blocks).flat_map(|fill| [fill; BLOCK_SIZE]).collect();
        mkfile(&mut self.dev, &mut self.fs, "/f", Some(&data), None).expect("mkfile");
        self.number("/f")
    }

    fn number(&mut self, path: &str) -> InodeNumber {
        get_inode_with_num(&mut self.fs, &mut self.dev, path)
            .expect("lookup")
            .expect("present")
            .0
    }

    fn physical(&mut self, inode_number: InodeNumber, logical: u32) -> AbsoluteBN {
        let mut inode = self
            .fs
            .get_inode_by_num(&mut self.dev, inode_number)
            .expect("inode");
        resolve_inode_block(&self.fs, &mut self.dev, inode_number, &mut inode, logical)
            .expect("lookup")
            .expect("mapped")
    }

    /// Frees `block` as another owner would, and writes everything out.
    fn free_elsewhere(&mut self, block: AbsoluteBN) {
        self.fs
            .with_metadata_transaction(&mut self.dev, 4, |fs, dev| fs.free_block(dev, block))
            .expect("first free");
        self.settle();
    }

    fn settle(&mut self) {
        self.fs.sync_filesystem(&mut self.dev).expect("sync");
        self.dev.umount_commit().expect("checkpoint");
    }

    fn state(&mut self, inode_number: InodeNumber, path: Option<&str>) -> State {
        let inode = self
            .fs
            .get_inode_by_num(&mut self.dev, inode_number)
            .expect("inode");
        // The read may write, so it runs before the bytes are borrowed.
        let data = path.map(|path| read_file(&mut self.dev, &mut self.fs, path, 1 << 20).unwrap());
        let device = self.bytes.borrow().clone();
        State {
            device,
            free_blocks: self.fs.superblock.free_blocks_count(),
            group_free_blocks: self
                .fs
                .group_descs
                .iter()
                .map(|desc| desc.free_blocks_count())
                .collect(),
            inode: format!("{inode:?}"),
            data,
        }
    }
}

fn assert_refused<T: core::fmt::Debug>(result: Ext4Result<T>) {
    let error = result.expect_err("the second free must be refused");
    assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
    assert_eq!(
        error.context(),
        Some(ErrorContext::Operation {
            op: "free_block:already_free"
        })
    );
}

/// Runs `check` with the journal and without it.
fn both_modes(check: impl Fn(bool)) {
    check(true);
    check(false);
}

#[test]
fn a_punch_that_frees_a_free_block_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        let file = f.file(4);
        let shared = f.physical(file, 1);
        f.free_elsewhere(shared);
        let before = f.state(file, Some("/f"));
        assert_refused(punch_hole_inode(&mut f.dev, &mut f.fs, file, BLOCK, BLOCK));
        assert_eq!(f.state(file, Some("/f")), before);
    });
}

#[test]
fn a_truncate_that_frees_a_free_block_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        let file = f.file(4);
        let shared = f.physical(file, 3);
        f.free_elsewhere(shared);
        let before = f.state(file, Some("/f"));
        assert_refused(truncate_inode(&mut f.dev, &mut f.fs, file, BLOCK));
        assert_eq!(f.state(file, Some("/f")), before);
    });
}

/// A file of five separate extents has a tree of depth one, so a truncate
/// to nothing frees its leaf as well as its data. The leaf is the block
/// another owner freed.
#[test]
fn a_truncate_that_frees_a_free_extent_leaf_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        mkfile(&mut f.dev, &mut f.fs, "/f", None, None).expect("mkfile");
        for block in 0..5u8 {
            let offset = u64::from(block) * 2 * BLOCK;
            write_file(
                &mut f.dev,
                &mut f.fs,
                "/f",
                offset,
                &[block + 1; BLOCK_SIZE],
            )
            .expect("write");
        }
        let file = f.number("/f");
        let inode = f.fs.get_inode_by_num(&mut f.dev, file).expect("inode");
        // The root header's depth, then the first index entry's leaf.
        assert_eq!(inode.i_block[1] >> 16, 1, "the tree has depth one");
        let leaf = AbsoluteBN::new(u64::from(inode.i_block[4]));
        f.free_elsewhere(leaf);
        let before = f.state(file, Some("/f"));
        assert_refused(truncate_inode(&mut f.dev, &mut f.fs, file, 0));
        assert_eq!(f.state(file, Some("/f")), before);
    });
}

#[test]
fn a_collapse_that_frees_a_free_block_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        let file = f.file(4);
        let shared = f.physical(file, 1);
        f.free_elsewhere(shared);
        let before = f.state(file, Some("/f"));
        assert_refused(collapse_range_inode(
            &mut f.dev, &mut f.fs, file, BLOCK, BLOCK,
        ));
        assert_eq!(f.state(file, Some("/f")), before);
    });
}

/// The unlink commits on its own; the reap that frees the blocks is the
/// operation refused, and the inode stays as the unlink left it, for a later
/// reap or `e2fsck` to finish.
#[test]
fn a_reap_that_frees_a_free_block_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        let file = f.file(4);
        let shared = f.physical(file, 2);
        f.free_elsewhere(shared);
        let outcome = unlink(&mut f.fs, &mut f.dev, "/f").expect("unlink");
        assert!(outcome.requires_reap());
        f.settle();
        let before = f.state(file, None);
        assert_refused(reap_unlinked_inode(&mut f.fs, &mut f.dev, file));
        assert_eq!(f.state(file, None), before);
    });
}

#[test]
fn removing_an_external_xattr_whose_block_is_free_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        let file = f.file(1);
        set_inode_xattr(
            &mut f.dev,
            &mut f.fs,
            file,
            XattrNamespace::User,
            b"big",
            &[0x5a; 512],
            XattrSetMode::Create,
        )
        .expect("set");
        let inode = f.fs.get_inode_by_num(&mut f.dev, file).expect("inode");
        let store = AbsoluteBN::new(inode.file_acl());
        assert_ne!(store.raw(), 0, "the value is stored outside the inode");
        f.free_elsewhere(store);
        let before = f.state(file, Some("/f"));
        assert_refused(remove_inode_xattr(
            &mut f.dev,
            &mut f.fs,
            file,
            XattrNamespace::User,
            b"big",
        ));
        assert_eq!(f.state(file, Some("/f")), before);
    });
}

/// A file whose two extents map the same block is refused before its reap
/// frees anything, as the legacy walk refuses a block it meets twice. The
/// unlink commits on its own, and the inode stays orphaned for `e2fsck`.
#[test]
fn a_reap_of_a_file_whose_extents_overlap_changes_nothing() {
    both_modes(|journal| {
        let mut f = Fixture::new(journal);
        mkfile(&mut f.dev, &mut f.fs, "/f", None, None).expect("mkfile");
        for block in 0..2u8 {
            let offset = u64::from(block) * 2 * BLOCK;
            write_file(
                &mut f.dev,
                &mut f.fs,
                "/f",
                offset,
                &[block + 1; BLOCK_SIZE],
            )
            .expect("write");
        }
        let file = f.number("/f");
        // The root holds two entries of twelve bytes after its header; the
        // second's physical start takes the first's.
        f.fs.modify_inode(&mut f.dev, file, |inode| {
            assert_eq!(inode.i_block[0] >> 16, 2, "two extents in the root");
            inode.i_block[8] = inode.i_block[5];
            inode.i_block[7] = (inode.i_block[7] & 0xffff) | (inode.i_block[4] & 0xffff_0000);
        })
        .expect("map one block twice");
        f.settle();
        let outcome = unlink(&mut f.fs, &mut f.dev, "/f").expect("unlink");
        assert!(outcome.requires_reap());
        f.settle();
        let before = f.state(file, None);
        let error = reap_unlinked_inode(&mut f.fs, &mut f.dev, file).expect_err("refused");
        assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation {
                op: "inode:owned_block_overlap"
            })
        );
        assert_eq!(f.state(file, None), before);
    });
}
