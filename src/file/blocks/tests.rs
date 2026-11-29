//! Tests that pin how initial data blocks become a block map: contiguous
//! blocks share one extent, and an inode without extents holds at most the
//! twelve direct pointers.

use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId, mkfile, mkfs,
    runtime::Clock,
};

/// A device that stores only the blocks written to it and reads zeros
/// elsewhere, so a filesystem of many allocation groups stays small.
struct MemoryDevice {
    blocks: BTreeMap<u64, Box<[u8]>>,
    total_blocks: u64,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            self.blocks.insert(block, chunk.into());
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks_mut(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            match self.blocks.get(&block) {
                Some(stored) => chunk.copy_from_slice(stored),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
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
    mounted_with_blocks(16 * 1024)
}

fn mounted_with_blocks(total_blocks: u64) -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        blocks: BTreeMap::new(),
        total_blocks,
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

fn blocks(numbers: &[u64]) -> Vec<AbsoluteBN> {
    numbers
        .iter()
        .map(|&number| AbsoluteBN::new(number))
        .collect()
}

fn mapped_extents(numbers: &[u64]) -> Vec<(u32, u64, u16)> {
    mapped_extents_on(mounted(), numbers)
}

fn mapped_extents_on(
    (mut dev, mut fs): (Device, Ext4FileSystem),
    numbers: &[u64],
) -> Vec<(u32, u64, u16)> {
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    let mut inode = Ext4Inode::default();
    build_file_block_mapping_with_inode_num(&mut fs, &mut inode, file, &blocks(numbers), &mut dev)
        .unwrap();
    ExtentTree::with_filesystem(&mut inode, &fs, file)
        .all_extents(&mut dev)
        .unwrap()
        .iter()
        .map(|extent| (extent.ee_block, extent.start_block(), extent.ee_len))
        .collect()
}

fn without_extents() -> (Device, Ext4FileSystem, InodeNumber) {
    let (mut dev, mut fs) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
    let file = number(&mut fs, &mut dev, "/f");
    fs.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    (dev, fs, file)
}

#[test]
fn contiguous_blocks_share_one_extent() {
    assert_eq!(mapped_extents(&[15000, 15001, 15002]), vec![(0, 15000, 3)]);
}

#[test]
fn a_physical_gap_starts_a_new_extent() {
    assert_eq!(
        mapped_extents(&[15000, 15001, 15005]),
        vec![(0, 15000, 2), (2, 15005, 1)]
    );
}

#[test]
fn a_run_longer_than_one_initialized_extent_is_split() {
    // Two allocation groups, so that the run fits on the device. Block
    // validity is off because the run crosses the superblock backup at the
    // start of group 1; only the shape of the map matters here.
    let (mut dev, mut fs) = mounted_with_blocks(2 * 32 * 1024);
    fs.set_block_validity(&mut dev, false).unwrap();
    let longest = u64::from(Ext4Extent::EXT_INIT_MAX_LEN);
    let start = 15000;
    let numbers: Vec<u64> = (start..start + longest + 1).collect();
    assert_eq!(
        mapped_extents_on((dev, fs), &numbers),
        vec![
            (0, start, Ext4Extent::EXT_INIT_MAX_LEN),
            (Ext4Extent::EXT_INIT_MAX_LEN.into(), start + longest, 1)
        ]
    );
}

#[test]
fn an_inode_without_extents_maps_twelve_direct_blocks() {
    let (mut dev, mut fs, file) = without_extents();
    let numbers: Vec<u64> = (15000..15012).collect();
    let mut inode = Ext4Inode::default();
    build_file_block_mapping_with_inode_num(&mut fs, &mut inode, file, &blocks(&numbers), &mut dev)
        .expect("twelve direct pointers fit");
    assert_eq!(
        &inode.i_block[..12],
        &numbers.iter().map(|&n| n as u32).collect::<Vec<_>>()[..]
    );
    assert_eq!(&inode.i_block[12..], &[0, 0, 0]);
}

#[test]
fn an_inode_without_extents_refuses_a_thirteenth_block() {
    let (mut dev, mut fs, file) = without_extents();
    let numbers: Vec<u64> = (15000..15013).collect();
    let mut inode = Ext4Inode::default();
    let error = build_file_block_mapping_with_inode_num(
        &mut fs,
        &mut inode,
        file,
        &blocks(&numbers),
        &mut dev,
    )
    .expect_err("only the direct pointers are written here");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::Unsupported);
}
