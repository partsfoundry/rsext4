//! Tests that pin what a hard link refuses and what it journals: a lookup
//! failure in the parent stops the link, and only a link that grows the
//! directory rewrites the group descriptors and the superblock.

use alloc::{rc::Rc, vec, vec::Vec};
use core::cell::RefCell;

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num, mkfile, mkfs, runtime::Clock,
};

struct MemoryDevice {
    bytes: Vec<u8>,
    written: Rc<RefCell<Vec<u64>>>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        // One entry per block, so a run of blocks in one write counts each.
        let blocks = sector.raw()..sector.raw() + u64::from(count);
        self.written.borrow_mut().extend(blocks);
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

fn mounted() -> (Device, Ext4FileSystem, Rc<RefCell<Vec<u64>>>) {
    let written = Rc::new(RefCell::new(Vec::new()));
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
        written: Rc::clone(&written),
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut journal).expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem, written)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

fn links_count(fs: &mut Ext4FileSystem, dev: &mut Device, file: InodeNumber) -> u16 {
    fs.get_inode_by_num(dev, file).unwrap().i_links_count
}

#[test]
fn a_parent_directory_that_fails_its_checksum_stops_the_link() {
    let (mut dev, mut fs, _) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    crate::mkdir(&mut dev, &mut fs, "/d").unwrap();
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
    let file = number(&mut fs, &mut dev, "/f");

    let error = link(&mut fs, &mut dev, "/d/x", "/f").expect_err("the lookup fails");
    assert_eq!(error.kind(), Ext4ErrorKind::ChecksumMismatch);
    assert_eq!(links_count(&mut fs, &mut dev, file), 1);
}

#[test]
fn only_a_link_that_grows_the_directory_journals_the_group_metadata() {
    let (mut dev, mut fs, written) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    dev.commit().unwrap();
    let mut grew = 0;
    for index in 0..100 {
        written.borrow_mut().clear();
        let name = alloc::format!("/a-long-name-that-fills-the-directory-block-{index}");
        link(&mut fs, &mut dev, &name, "/f").unwrap();
        dev.commit().unwrap();
        // A link into a block with room logs one inode table block and one
        // directory block between the descriptor and the commit block.
        // A link that allocates a directory block also logs the block
        // bitmap, the group descriptors and the superblock.
        let logged = written.borrow().len();
        if logged == 4 {
            continue;
        }
        assert!(logged > 4, "link {index} wrote {logged} blocks");
        grew += 1;
    }
    assert_eq!(grew, 1);
}
