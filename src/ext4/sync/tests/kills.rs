//! Tests that pin where descriptor sync writes each dirty descriptor and the
//! free block total that superblock sync stores.
//!
//! The rig formats a four-group filesystem with 1 KiB blocks and 64-byte
//! descriptors, so the descriptor table starts at block 2 and each block holds
//! sixteen descriptors. A test that needs more groups appends descriptors to
//! the mounted filesystem; their records land in the blocks after the table,
//! which nothing else in the test reads.

use ::alloc::rc::Rc;
use core::cell::Cell;

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    mkfs_with_options,
};

const BLOCK: usize = 1024;
const BLOCKS: usize = 30000;
const TABLE_START: usize = 2 * BLOCK;
const DESCRIPTOR: usize = 64;
const DESCRIPTORS_PER_BLOCK: usize = BLOCK / DESCRIPTOR;
const GROUPS: usize = 40;

#[derive(Clone)]
struct MemoryDevice {
    bytes: Vec<u8>,
    writes: Rc<Cell<usize>>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        self.writes.set(self.writes.get() + 1);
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

fn wrap(bytes: Vec<u8>, use_journal: bool, writes: Rc<Cell<usize>>) -> Jbd2Dev<MemoryDevice> {
    let device = MemoryDevice { bytes, writes };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, use_journal);
    journal
        .set_filesystem_block_size(BLOCK)
        .expect("block size");
    journal
}

/// Formats an image and mounts it, then widens the in-memory descriptor table
/// to `GROUPS` groups. Each descriptor carries its group number plus 100 as
/// its used directory count, and none is dirty.
fn mounted_with_many_groups() -> (Ext4FileSystem, Jbd2Dev<MemoryDevice>) {
    let (fs, device, _) = mounted_with_many_groups_through(true);
    (fs, device)
}

/// As `mounted_with_many_groups`, choosing whether metadata goes through the
/// journal or straight to the device, and also returning the count of device
/// writes so far.
fn mounted_with_many_groups_through(
    use_journal: bool,
) -> (Ext4FileSystem, Jbd2Dev<MemoryDevice>, Rc<Cell<usize>>) {
    let writes = Rc::new(Cell::new(0));
    let mut formatting = wrap(vec![0; BLOCKS * BLOCK], true, writes.clone());
    mkfs_with_options(
        &mut formatting,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let mut device = wrap(formatting.into_inner().bytes, use_journal, writes.clone());
    let mut fs = Ext4FileSystem::mount(&mut device).expect("mount");
    fs.sync_filesystem(&mut device).expect("sync");
    assert_eq!(fs.superblock.get_desc_size() as usize, DESCRIPTOR);
    assert_eq!(fs.superblock.primary_gdt_byte_offset().unwrap(), 2 * 1024);
    let template = fs.group_descs[0];
    fs.group_descs.resize(GROUPS, template);
    fs.dirty_group_descs = vec![false; GROUPS];
    for (group, desc) in fs.group_descs.iter_mut().enumerate() {
        desc.bg_used_dirs_count_lo = 100 + group as u16;
    }
    (fs, device, writes)
}

/// The used directory count of the record in descriptor slot `slot` of the
/// table as the device shows it now.
fn on_disk_marker(device: &mut Jbd2Dev<MemoryDevice>, slot: usize) -> u16 {
    let start = TABLE_START + slot * DESCRIPTOR;
    let block = start / BLOCK;
    let mut bytes = vec![0u8; BLOCK];
    device
        .read_blocks(&mut bytes, AbsoluteBN::new(block as u64), 1)
        .expect("read");
    let within = start % BLOCK;
    Ext4GroupDesc::decode_checked(&bytes[within..within + DESCRIPTOR])
        .expect("descriptor")
        .bg_used_dirs_count_lo
}

#[test]
fn a_dirty_descriptor_in_a_later_block_is_found_after_the_first_block_is_written() {
    let (mut fs, mut device) = mounted_with_many_groups();
    // Group 1 sits in the first table block and group 33 in the third, so the
    // second search starts at group 16 and finds group 33 seventeen groups on.
    fs.dirty_group_descs[1] = true;
    fs.dirty_group_descs[33] = true;

    fs.sync_group_descriptors(&mut device)
        .expect("sync descriptors");

    assert_eq!(on_disk_marker(&mut device, 1), 101);
    assert_eq!(on_disk_marker(&mut device, 33), 133);
    assert_ne!(on_disk_marker(&mut device, 20), 120);
    assert!(fs.dirty_group_descs.iter().all(|dirty| !dirty));
}

#[test]
fn a_dirty_descriptor_that_starts_the_next_block_is_written_to_that_block() {
    let (mut fs, mut device) = mounted_with_many_groups();
    let first_slot_before = on_disk_marker(&mut device, 0);
    let last = DESCRIPTORS_PER_BLOCK - 1;
    fs.dirty_group_descs[last] = true;
    fs.dirty_group_descs[last + 1] = true;

    fs.sync_group_descriptors(&mut device)
        .expect("sync descriptors");

    assert_eq!(on_disk_marker(&mut device, last), 100 + last as u16);
    assert_eq!(on_disk_marker(&mut device, last + 1), 101 + last as u16);
    assert_eq!(on_disk_marker(&mut device, 0), first_slot_before);
}

#[test]
fn superblock_sync_stores_the_high_half_of_a_free_block_total_past_32_bits() {
    let (mut fs, mut device) = mounted_with_many_groups();
    fs.group_descs.truncate(2);
    fs.dirty_group_descs.truncate(2);
    for desc in &mut fs.group_descs {
        desc.bg_free_blocks_count_lo = u16::MAX;
        desc.bg_free_blocks_count_hi = u16::MAX;
    }

    fs.sync_superblock(&mut device).expect("sync superblock");

    let total = 2 * u64::from(u32::MAX);
    assert_eq!(fs.superblock.s_free_blocks_count_hi, (total >> 32) as u32);
    assert_eq!(fs.superblock.s_free_blocks_count_lo, total as u32);
}

#[test]
fn dirty_descriptors_that_share_a_block_are_written_with_one_device_write() {
    let (mut fs, mut device, writes) = mounted_with_many_groups_through(false);
    fs.dirty_group_descs[1] = true;
    fs.dirty_group_descs[2] = true;
    fs.dirty_group_descs[3] = true;
    let writes_before = writes.get();

    fs.sync_group_descriptors(&mut device)
        .expect("sync descriptors");

    assert_eq!(writes.get() - writes_before, 1);
    for group in 1..4 {
        assert_eq!(on_disk_marker(&mut device, group), 100 + group as u16);
    }
}
