//! Tests that pin how a path walk treats the parent entry at the root.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    mkfs_with_options,
};

const BLOCK: usize = 1024;
const BLOCKS: usize = 8192;

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK as u32, (self.bytes.len() / BLOCK) as u64)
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

fn mounted() -> (Ext4FileSystem, Jbd2Dev<MemoryDevice>) {
    let device = MemoryDevice {
        bytes: vec![0; BLOCKS * BLOCK],
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    journal
        .set_filesystem_block_size(BLOCK)
        .expect("block size");
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let fs = Ext4FileSystem::mount(&mut journal).expect("mount");
    (fs, journal)
}

#[test]
fn the_parent_of_the_root_is_the_root() {
    let (mut fs, mut journal) = mounted();
    let root = fs.root_inode;
    let (inode, _) = get_file_inode(&mut fs, &mut journal, "/..")
        .expect("walk")
        .expect("the root exists");
    assert_eq!(inode, root);
    let (inode, _) = get_file_inode(&mut fs, &mut journal, "/lost+found/../..")
        .expect("walk")
        .expect("the root exists");
    assert_eq!(inode, root);
}
