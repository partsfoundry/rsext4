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

/// An extent inode whose root claims four full-length extents, one /// thirty-one thousand blocks in all, while its size holds a single block.
fn inode_claiming_more_than_its_size(first_free: u64, run_len: u16) -> Ext4Inode {
    let mut inode = Ext4Inode::default();
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    inode.write_extend_header();
    let entries: Vec<Ext4Extent> = (0..4u32)
        .map(|slot| Ext4Extent::new(slot * u32::from(run_len), first_free, run_len))
        .collect();
    let root = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 4,
            eh_max: 4,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries,
    };
    ExtentTree::new(&mut inode, BLOCK)
        .store_root_to_inode(&root)
        .expect("store root");
    inode.i_size_lo = BLOCK as u32;
    inode
}

#[test]
fn the_block_map_holds_no_block_past_the_file_size() {
    let (mut fs, mut journal) = mounted();
    let inode_num = InodeNumber::new(fs.root_inode.raw() + 1).unwrap();
    let first_free = fs.alloc_block(&mut journal).expect("block").raw();
    let mut inode = inode_claiming_more_than_its_size(first_free, 1000);
    let map = resolve_inode_blocks_with_reader(
        BlockMapContext::from_filesystem(&fs),
        &mut journal,
        inode_num,
        &mut inode,
    );
    let mapped = map.map(|blocks| blocks.len());
    // One block is all a one-block file can hold; the walk must not
    // answer with the 4000 blocks the root claims.
    assert!(matches!(mapped, Ok(1)), "mapped {mapped:?}");
}

#[test]
fn the_block_map_refuses_more_blocks_than_the_device_holds() {
    let (mut fs, mut journal) = mounted();
    let inode_num = InodeNumber::new(fs.root_inode.raw() + 1).unwrap();
    let first_free = fs.alloc_block(&mut journal).expect("block").raw();
    // Four runs of 3000 blocks claim 12000 blocks on an 8192-block device,
    // and the size is large enough to hold every one of them.
    let mut inode = inode_claiming_more_than_its_size(first_free, 3000);
    inode.i_mode = Ext4Inode::S_IFREG;
    inode.set_size(1 << 40);
    let error = resolve_inode_blocks_with_reader(
        BlockMapContext::from_filesystem(&fs),
        &mut journal,
        inode_num,
        &mut inode,
    )
    .expect_err("the claimed map is larger than the device");
    assert_eq!(
        error.context(),
        Some(ErrorContext::Operation {
            op: "extent:mapped_blocks"
        })
    );
}

#[test]
fn the_block_map_accepts_as_many_blocks_as_the_device_holds() {
    let (mut fs, mut journal) = mounted();
    let inode_num = InodeNumber::new(fs.root_inode.raw() + 1).unwrap();
    let first_free = fs.alloc_block(&mut journal).expect("block").raw();
    // Four runs of 2048 blocks claim exactly the 8192 blocks of the device.
    let mut inode = inode_claiming_more_than_its_size(first_free, 2048);
    inode.i_mode = Ext4Inode::S_IFREG;
    inode.set_size(1 << 40);
    let blocks = resolve_inode_blocks_with_reader(
        BlockMapContext::from_filesystem(&fs),
        &mut journal,
        inode_num,
        &mut inode,
    )
    .expect("a map as large as the device is not refused");
    assert_eq!(blocks.len(), BLOCKS);
}
