//! Tests that pin where an extended attribute report looks: the room an
//! inline store needs inside the inode record, and the bounds an external
//! block must lie within.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num,
    file::{FileExtentTarget, inspect_inode_extents, xattr::XATTR_MAGIC},
    mkfile, mkfs,
    runtime::Clock,
};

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

fn attribute_report(
    fs: &mut Ext4FileSystem,
    dev: &mut Device,
    file: InodeNumber,
) -> Vec<FileExtent> {
    inspect_inode_extents(
        dev,
        fs,
        file,
        0,
        1 << 20,
        FileExtentTarget::ExtendedAttributes,
        16,
    )
    .expect("report")
    .extents
}

#[test]
fn an_inline_store_that_ends_exactly_at_the_record_end_is_reported() {
    let (mut dev, mut fs) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    let record_size = fs.inode_disk_size() as usize;
    // The extra fields stop eight bytes before the record end, which leaves
    // room for the store header and its terminator and nothing more.
    let extra = (record_size - 128 - 8) as u16;
    fs.modify_inode_record(&mut dev, file, |inode, raw| {
        inode.i_extra_isize = extra;
        let start = record_size - 8;
        raw[start..start + 4].copy_from_slice(&XATTR_MAGIC.to_le_bytes());
        raw[start + 4..].fill(0);
        Ok(())
    })
    .unwrap();

    let extents = attribute_report(&mut fs, &mut dev, file);
    assert_eq!(extents.len(), 1);
    assert_eq!(extents[0].state, FileExtentState::Inline);
    assert_eq!(extents[0].length, 8);
    assert_eq!(
        extents[0].physical_start % fs.block_size() as u64,
        record_size as u64 - 8
    );
}

#[test]
fn an_attribute_block_past_the_filesystem_end_is_refused_even_inside_the_device() {
    let (mut dev, mut fs) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    let device_blocks = dev.total_blocks();
    // A superblock that counts one block fewer than the device holds.
    fs.superblock.s_blocks_count_lo -= 1;
    fs.modify_inode(&mut dev, file, |inode| {
        inode.set_file_acl(device_blocks - 1).unwrap();
    })
    .unwrap();

    let error = inspect_inode_extents(
        &mut dev,
        &mut fs,
        file,
        0,
        1 << 20,
        FileExtentTarget::ExtendedAttributes,
        16,
    )
    .expect_err("the block is outside the filesystem");
    assert_eq!(
        error.context(),
        Some(crate::error::ErrorContext::Operation {
            op: "inode:extent_query_xattr_block"
        })
    );
}
