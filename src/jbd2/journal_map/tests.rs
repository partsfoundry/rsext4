use alloc::{collections::BTreeMap, vec, vec::Vec};

use super::*;
use crate::io::WriteFlags;

const BLOCK_SIZE: usize = 1024;
const JOURNAL_INODE: u32 = 8;

/// A device of 1 KiB blocks, zero where nothing was written, that counts the
/// blocks read from it.
#[derive(Default)]
struct Device {
    blocks: BTreeMap<u64, Vec<u8>>,
    reads: usize,
}

impl Device {
    fn put_pointers(&mut self, block: u64, pointers: &[u32]) {
        let mut bytes = vec![0; BLOCK_SIZE];
        for (slot, pointer) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(pointers) {
            slot.copy_from_slice(&pointer.to_le_bytes());
        }
        self.blocks.insert(block, bytes);
    }
}

impl FilesystemBlockIo for Device {
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn read(&mut self, buffer: &mut [u8], block: AbsoluteBN, _count: u32) -> Ext4Result<()> {
        self.reads += 1;
        match self.blocks.get(&block.raw()) {
            Some(bytes) => buffer.copy_from_slice(bytes),
            None => buffer.fill(0),
        }
        Ok(())
    }

    fn write(&mut self, _buffer: &[u8], _block: AbsoluteBN, _count: u32) -> Ext4Result<()> {
        unreachable!("a lookup only reads")
    }

    fn write_with_flags(
        &mut self,
        buffer: &[u8],
        block: AbsoluteBN,
        count: u32,
        _flags: WriteFlags,
    ) -> Ext4Result<()> {
        self.write(buffer, block, count)
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

fn superblock() -> Ext4Superblock {
    Ext4Superblock {
        s_log_block_size: 0,
        s_blocks_count_lo: 4096,
        s_first_data_block: 1,
        ..Default::default()
    }
}

fn run(logical_start: u32, physical_start: u64, len: u32) -> ExtentRun {
    ExtentRun {
        logical_start,
        physical_start: AbsoluteBN::new(physical_start),
        len,
    }
}

fn operation(error: &Ext4Error) -> Option<&'static str> {
    match error.context() {
        Some(crate::error::ErrorContext::Operation { op }) => Some(op),
        _ => None,
    }
}

/// A block-mapped journal of `blocks` blocks laid out as `mke2fs -t ext3`
/// lays one out: its twelve direct blocks at 100 to 111, its single-indirect
/// block at 112 and the blocks that block maps from 113 on, so the indirect
/// block splits the journal into two runs.
fn block_mapped(blocks: u32) -> (Device, JournalMap) {
    let mut inode = Ext4Inode {
        i_mode: Ext4Inode::S_IFREG | 0o600,
        ..Default::default()
    };
    inode.set_size(u64::from(blocks) * BLOCK_SIZE as u64);
    for (slot, block) in inode.i_block.iter_mut().take(12).zip(100..) {
        *slot = block;
    }
    inode.i_block[12] = 112;
    let mut device = Device::default();
    let mapped: Vec<u32> = (113..).take(blocks as usize - 12).collect();
    device.put_pointers(112, &mapped);
    let map = JournalMap::from_inode(
        &superblock(),
        InodeNumber::new(JOURNAL_INODE).unwrap(),
        &inode,
        blocks as usize,
        AbsoluteBN::new(100),
    );
    (device, map)
}

#[test]
fn a_block_mapped_journal_is_looked_up_through_its_indirect_block() {
    let (mut device, map) = block_mapped(20);
    let start = AbsoluteBN::new(999);
    for logical in 0..12 {
        assert_eq!(
            map.physical(&mut device, start, logical).unwrap(),
            AbsoluteBN::new(100 + u64::from(logical))
        );
    }
    for logical in 12..20 {
        assert_eq!(
            map.physical(&mut device, start, logical).unwrap(),
            AbsoluteBN::new(101 + u64::from(logical))
        );
    }
    assert_eq!(map.first_block(), Some(AbsoluteBN::new(100)));
    assert_eq!(map.len(), 20);
}

#[test]
fn a_lookup_keeps_the_run_it_found_and_reads_no_more_within_it() {
    let (mut device, map) = block_mapped(20);
    assert_eq!(map.run_at(&mut device, 12).unwrap(), run(12, 113, 8));
    let reads = device.reads;
    assert_eq!(reads, 1, "the single-indirect block, once");
    for logical in 13..20 {
        map.physical(&mut device, AbsoluteBN::new(0), logical)
            .unwrap();
    }
    assert_eq!(device.reads, reads);
    assert_eq!(map.run_at(&mut device, 3).unwrap(), run(3, 103, 9));
    assert_eq!(device.reads, reads, "direct blocks are in the inode");
}

#[test]
fn a_run_found_from_its_middle_starts_where_it_was_asked() {
    let (mut device, map) = block_mapped(20);
    assert_eq!(map.run_at(&mut device, 15).unwrap(), run(15, 116, 5));
    assert_eq!(map.run_at(&mut device, 5).unwrap(), run(5, 105, 7));
}

#[test]
fn a_run_ends_at_the_journal_length_however_far_the_device_continues() {
    let (mut device, map) = block_mapped(20);
    device.put_pointers(112, &(113..140).collect::<Vec<u32>>());
    assert_eq!(map.run_at(&mut device, 12).unwrap(), run(12, 113, 8));
    let error = map.run_at(&mut device, 20).unwrap_err();
    assert_eq!(operation(&error), Some("journal:logical_range"));
}

#[test]
fn a_hole_found_by_a_lookup_is_refused() {
    let (mut device, map) = block_mapped(20);
    let mut pointers: Vec<u32> = (113..121).collect();
    pointers[4] = 0;
    device.put_pointers(112, &pointers);
    assert_eq!(map.run_at(&mut device, 12).unwrap(), run(12, 113, 4));
    let error = map.run_at(&mut device, 16).unwrap_err();
    assert_eq!(operation(&error), Some("journal:hole"));
}

#[test]
fn a_map_agrees_only_with_runs_it_puts_where_they_say() {
    let (mut device, map) = block_mapped(20);
    assert!(map.agrees_with(&mut device, run(0, 100, 12)).unwrap());
    assert!(map.agrees_with(&mut device, run(10, 110, 2)).unwrap());
    assert!(map.agrees_with(&mut device, run(12, 113, 8)).unwrap());
    // A run across the indirect block is two runs of this map.
    assert!(!map.agrees_with(&mut device, run(10, 110, 4)).unwrap());
    assert!(!map.agrees_with(&mut device, run(12, 112, 8)).unwrap());
    assert!(!map.agrees_with(&mut device, run(18, 119, 3)).unwrap());
}

#[test]
fn a_clone_looks_up_the_same_blocks() {
    let (mut device, map) = block_mapped(20);
    map.run_at(&mut device, 12).unwrap();
    let reads = device.reads;
    let copy = map.clone();
    assert_eq!(copy.inode_number(), map.inode_number());
    assert_eq!(
        copy.physical(&mut device, AbsoluteBN::new(0), 19).unwrap(),
        AbsoluteBN::new(120)
    );
    assert_eq!(
        device.reads, reads,
        "the copy keeps the run its source found"
    );
}

#[test]
fn a_lookup_in_a_later_run_counts_from_that_run() {
    let map = JournalMap::from_runs(&[run(0, 100, 2), run(2, 200, 3)]);
    assert_eq!(
        map.run_at(&mut Device::default(), 4).unwrap(),
        run(2, 200, 3)
    );
}

#[test]
fn an_extent_journal_is_looked_up_through_its_extents() {
    let mut inode = Ext4Inode {
        i_mode: Ext4Inode::S_IFREG | 0o600,
        i_flags: Ext4Inode::EXT4_EXTENTS_FL,
        ..Default::default()
    };
    inode.set_size(10 * BLOCK_SIZE as u64);
    // An extent header (magic, two entries, room for four, depth zero), then
    // logical 0..4 at 200 and logical 4..10 at 500.
    inode.i_block[0] = 0xF30A | (2 << 16);
    inode.i_block[1] = 4;
    inode.i_block[3] = 0;
    inode.i_block[4] = 4;
    inode.i_block[5] = 200;
    inode.i_block[6] = 4;
    inode.i_block[7] = 6;
    inode.i_block[8] = 500;
    let map = JournalMap::from_inode(
        &superblock(),
        InodeNumber::new(JOURNAL_INODE).unwrap(),
        &inode,
        10,
        AbsoluteBN::new(200),
    );
    let mut device = Device::default();
    assert_eq!(map.run_at(&mut device, 2).unwrap(), run(2, 202, 2));
    assert_eq!(map.run_at(&mut device, 4).unwrap(), run(4, 500, 6));
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(0), 9).unwrap(),
        AbsoluteBN::new(505)
    );
    assert_eq!(device.reads, 0, "a depth-zero tree is in the inode");
}

/// A run found through the extents stops at the map's length even where the
/// inode maps blocks beyond it, counted from the block asked for.
#[test]
fn an_extent_run_ends_at_the_map_length() {
    let mut inode = Ext4Inode {
        i_mode: Ext4Inode::S_IFREG | 0o600,
        i_flags: Ext4Inode::EXT4_EXTENTS_FL,
        ..Default::default()
    };
    inode.set_size(10 * BLOCK_SIZE as u64);
    // An extent header (magic, one entry, room for four, depth zero), then
    // logical 0..10 at 200.
    inode.i_block[0] = 0xF30A | (1 << 16);
    inode.i_block[1] = 4;
    inode.i_block[4] = 10;
    inode.i_block[5] = 200;
    // A fresh map for each lookup, so none is answered from the cached run.
    let map = || {
        JournalMap::from_inode(
            &superblock(),
            InodeNumber::new(JOURNAL_INODE).unwrap(),
            &inode,
            6,
            AbsoluteBN::new(200),
        )
    };
    let mut device = Device::default();
    assert_eq!(map().run_at(&mut device, 2).unwrap(), run(2, 202, 4));
    assert_eq!(map().run_at(&mut device, 5).unwrap(), run(5, 205, 1));
}

#[test]
fn a_contiguous_map_addresses_from_its_first_run() {
    let map = JournalMap::contiguous(AbsoluteBN::new(40), 4);
    let mut device = Device::default();
    assert_eq!(map.len(), 4);
    assert_eq!(map.first_block(), Some(AbsoluteBN::new(40)));
    assert_eq!(map.inode_number(), None);
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(999), 3).unwrap(),
        AbsoluteBN::new(43)
    );
    assert!(map.physical(&mut device, AbsoluteBN::new(999), 4).is_err());
}

#[test]
fn runs_given_whole_translate_across_their_boundaries() {
    let map = JournalMap::from_runs(&[run(0, 200, 4), run(4, 500, 12)]);
    let mut device = Device::default();
    assert_eq!(map.len(), 16);
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(0), 3).unwrap(),
        AbsoluteBN::new(203)
    );
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(0), 4).unwrap(),
        AbsoluteBN::new(500)
    );
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(0), 15).unwrap(),
        AbsoluteBN::new(511)
    );
}

#[test]
fn an_empty_map_addresses_from_the_journal_start() {
    let map = JournalMap::empty();
    let mut device = Device::default();
    assert!(map.is_empty());
    assert_eq!(map.len(), 0);
    assert_eq!(map.first_block(), None);
    assert_eq!(
        map.physical(&mut device, AbsoluteBN::new(40), 3).unwrap(),
        AbsoluteBN::new(43)
    );
    assert!(map.run_at(&mut device, 0).is_err());
}
