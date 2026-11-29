//! Tests that pin the two halves of a stored block count, the tail bitmap
//! check of the capacity preflight, and when growth reports committed progress.

use ::alloc::{collections::BTreeMap, vec, vec::Vec};

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    error::ErrorContext,
    mkfs_with_options,
    runtime::{Event, GrowthEvent, Observer},
};

/// A device whose sectors are one filesystem block each, and which keeps only
/// the sectors written to it, so a filesystem of several GiB fits in a test.
struct SparseDevice {
    sector_size_bytes: usize,
    sectors: u64,
    written: BTreeMap<u64, Vec<u8>>,
}

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let first = sector.raw();
        for (index, chunk) in buffer.chunks(self.sector_size_bytes).enumerate() {
            let number = first + index as u64;
            if number >= self.sectors {
                return Err(Ext4Error::io());
            }
            self.written.insert(number, chunk.to_vec());
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let first = sector.raw();
        for (index, chunk) in buffer.chunks_mut(self.sector_size_bytes).enumerate() {
            let number = first + index as u64;
            if number >= self.sectors {
                return Err(Ext4Error::io());
            }
            match self.written.get(&number) {
                Some(bytes) => chunk.copy_from_slice(bytes),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(self.sector_size_bytes as u32, self.sectors)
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

/// Makes a filesystem of `before` blocks of `block` bytes on a device of
/// `after` blocks, and mounts it.
fn mounted(block: usize, before: u64, after: u64) -> (Jbd2Dev<SparseDevice>, Ext4FileSystem) {
    let device = SparseDevice {
        sector_size_bytes: block,
        sectors: before,
        written: BTreeMap::new(),
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: block as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let mut device = journal.into_inner();
    device.sectors = after;
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    journal
        .set_filesystem_block_size(block)
        .expect("block size");
    let fs = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, fs)
}

#[derive(Default)]
struct Recorder {
    events: Vec<GrowthEvent>,
}

impl Observer for Recorder {
    fn event(&mut self, event: Event) {
        if let Event::Growth(event) = event {
            self.events.push(event);
        }
    }
}

fn committed(events: &[GrowthEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            GrowthEvent::Committed { current_bytes } => Some(*current_bytes),
            GrowthEvent::Started { .. } => None,
        })
        .collect()
}

#[test]
fn a_block_count_above_four_billion_keeps_its_high_half() {
    let mut superblock = Ext4Superblock::default();
    set_blocks(&mut superblock, (3 << 32) | 5);
    assert_eq!(superblock.s_blocks_count_lo, 5);
    assert_eq!(superblock.s_blocks_count_hi, 3);
    assert_eq!(superblock.blocks_count(), (3 << 32) | 5);
}

#[test]
fn the_tail_bitmap_checksum_is_checked_only_when_the_target_grows() {
    let (mut journal, mut fs) = mounted(1024, 12000, 30000);
    let last = fs.group_descs.len() - 1;
    assert!(!fs.group_descs[last].is_block_bitmap_uninit());
    fs.group_descs[last].bg_block_bitmap_csum_lo ^= 1;

    let current = 12000 * 1024;
    assert_eq!(fs.growth_capacity(&mut journal, current).unwrap(), current);
    let Err(error) = fs.growth_capacity(&mut journal, 30000 * 1024) else {
        panic!("a tail bitmap with a stale checksum must be refused");
    };
    assert_eq!(
        error.context(),
        Some(ErrorContext::Operation {
            op: "grow:tail_bitmap_checksum"
        })
    );
}

#[test]
fn a_small_growth_reports_only_its_final_commit() {
    let (mut journal, mut fs) = mounted(1024, 12000, 30000);
    let mut recorder = Recorder::default();
    fs.grow_before_publish(&mut journal, &mut recorder).unwrap();

    assert_eq!(fs.superblock.blocks_count(), 30000);
    assert_eq!(committed(&recorder.events), vec![30000 * 1024]);
}

#[test]
fn a_growth_of_less_than_a_gibibyte_per_batch_reports_only_the_last_batch() {
    // The first batch fills the partial last group of 4 KiB blocks, about
    // 100 MiB, and the second batch reaches the end of the device.
    let (mut journal, mut fs) = mounted(4096, 40_000, 1_000_000);
    let mut recorder = Recorder::default();
    fs.grow_before_publish(&mut journal, &mut recorder).unwrap();

    assert_eq!(fs.superblock.blocks_count(), 1_000_000);
    assert_eq!(committed(&recorder.events), vec![1_000_000 * 4096]);
}
