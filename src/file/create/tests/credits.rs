//! Tests of the journal credits a create reserves: initial data spread over
//! many groups, and a directory insertion that allocates in as many groups as
//! it can.

use alloc::{boxed::Box, collections::BTreeMap};

use super::*;
use crate::{
    bmalloc::BGIndex,
    cache::bitmap::{BitmapCache, CacheKey},
};

const BLOCKS_PER_GROUP: u64 = 8 * BLOCK_SIZE as u64;

/// A device that stores only the blocks that are not zero, so a filesystem of
/// many allocation groups stays small.
struct SparseDevice {
    blocks: BTreeMap<u64, Box<[u8]>>,
    total_blocks: u64,
}

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            if chunk.iter().all(|byte| *byte == 0) {
                self.blocks.remove(&block);
            } else {
                self.blocks.insert(block, chunk.into());
            }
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

impl Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Sparse = Jbd2Dev<SparseDevice>;

fn sparse(groups: u64) -> (Sparse, Ext4FileSystem) {
    let device = SparseDevice {
        blocks: BTreeMap::new(),
        total_blocks: groups * BLOCKS_PER_GROUP,
    };
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut dev).expect("mkfs");
    let fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    assert_eq!(u64::from(fs.group_count), groups);
    (dev, fs)
}

/// Allocates blocks until each group has `left(group)` free blocks.
fn fill(dev: &mut Sparse, fs: &mut Ext4FileSystem, left: impl Fn(u32) -> u32) {
    let mut kept = Vec::new();
    for group in 0..fs.group_count {
        let free = fs
            .get_group_desc(BGIndex::new(group))
            .unwrap()
            .free_blocks_count();
        let taken = fs.alloc_blocks(dev, free).unwrap();
        kept.extend_from_slice(&taken[..left(group) as usize]);
    }
    for block in kept {
        fs.free_block(dev, block).unwrap();
    }
    fs.sync_filesystem(dev).unwrap();
}

fn pattern(blocks: usize) -> Vec<u8> {
    (0..blocks * BLOCK_SIZE).map(|at| (at / 7) as u8).collect()
}

/// Creates a file of `blocks` blocks in `groups` groups of one free block each.
fn create_over_groups(groups: u64, blocks: usize) {
    let (mut dev, mut fs) = sparse(groups);
    fill(&mut dev, &mut fs, |_| 1);
    let data = pattern(blocks);
    mkfile(&mut dev, &mut fs, "/f", Some(&data), None).expect("mkfile");
    assert_eq!(read_file(&mut dev, &mut fs, "/f", data.len()).unwrap(), data);
}

#[test]
fn initial_data_spreads_over_thirty_one_groups() {
    create_over_groups(31, 26);
}

#[test]
fn initial_data_spreads_over_forty_one_groups() {
    create_over_groups(41, 36);
}
