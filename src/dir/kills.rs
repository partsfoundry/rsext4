//! Tests that pin directory creation, the bootstrap of the root and
//! `lost+found`, the insertion of a record and the lookup of a name, each
//! through a mounted filesystem in memory or a directory reader of its own.

mod bootstrap;
mod insert;
mod mkdir;
mod search;

use alloc::{format, string::String, vec, vec::Vec};

use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Error, Ext4Result, Ext4Timestamp, SectorId,
    blockdev::{BlockIo, Jbd2Dev},
    bmalloc::{AbsoluteBN, BGIndex, InodeNumber},
    checksum::update_ext4_dirblock_csum32,
    dir::get_inode_with_num,
    disknode::Ext4Inode,
    ext4::Ext4FileSystem,
    loopfile::resolve_inode_blocks,
    mkfs,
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

/// A fresh filesystem of 32 MiB, mounted.
fn mounted() -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        bytes: vec![0; 32 * 1024 * 1024],
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut journal).expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem)
}

fn lookup(fs: &mut Ext4FileSystem, device: &mut Device, path: &str) -> (InodeNumber, Ext4Inode) {
    get_inode_with_num(fs, device, path)
        .expect("lookup")
        .expect("present")
}

/// The physical block that holds logical block `logical` of the directory at `path`.
fn directory_block(
    fs: &mut Ext4FileSystem,
    device: &mut Device,
    path: &str,
    logical: u32,
) -> AbsoluteBN {
    let (number, mut inode) = lookup(fs, device, path);
    resolve_inode_blocks(fs, device, number, &mut inode).expect("map")[&logical]
}

/// Rewrites logical block `logical` of the directory at `path` and refreshes
/// its checksum, as a corrupting or crafting writer would.
fn rewrite_directory_block(
    fs: &mut Ext4FileSystem,
    device: &mut Device,
    path: &str,
    logical: u32,
    edit: impl FnOnce(&mut [u8]),
) {
    let (number, inode) = lookup(fs, device, path);
    let physical = directory_block(fs, device, path, logical);
    fs.datablock_cache
        .modify_metadata(device, physical, |data| {
            edit(data);
            update_ext4_dirblock_csum32(&fs.superblock, number.raw(), inode.i_generation, data);
        })
        .expect("modify");
    fs.datablock_cache
        .flush_metadata(device, physical)
        .expect("flush");
}

/// Writes one record header and its name at `offset`.
fn record(block: &mut [u8], offset: usize, inode: u32, record_len: u16, name: &[u8]) {
    block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
    block[offset + 4..offset + 6].copy_from_slice(&record_len.to_le_bytes());
    block[offset + 6] = name.len() as u8;
    block[offset + 7] = 1;
    block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
}

/// A name of 250 bytes, so that fifteen of them fill a block of 4 KiB.
fn long_name(index: usize) -> String {
    format!("{index:0>250}")
}

/// The used directory count of every group.
fn used_directories(fs: &Ext4FileSystem) -> Vec<u32> {
    (0..fs.group_count)
        .map(|group| {
            fs.get_group_desc(BGIndex::new(group))
                .expect("descriptor")
                .used_dirs_count()
        })
        .collect()
}

/// Sets the used directory count of every group.
fn set_used_directories(fs: &mut Ext4FileSystem, count: u32) {
    for group in 0..fs.group_count {
        let descriptor = fs
            .get_group_desc_mut(BGIndex::new(group))
            .expect("descriptor");
        descriptor.bg_used_dirs_count_lo = (count & 0xffff) as u16;
        descriptor.bg_used_dirs_count_hi = (count >> 16) as u16;
    }
}
