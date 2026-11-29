//! A writable mount must publish the needs-recovery flag before the journal
//! holds anything to replay.
//!
//! Linux wipes the journal of a volume whose superblock lacks `RECOVER`, and
//! e2fsck reports such a journal as a problem. So the superblock with
//! `RECOVER` set must reach its home location, and a flush must follow it,
//! before the journal superblock records a nonzero start and before any
//! descriptor or commit block is written. These tests record every write and
//! flush of a mount, a replaying mount and a remount, and check that order.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{cell::RefCell, rc::Rc};

use rsext4::{endian::DiskFormat, superblock::Ext4Superblock, *};

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
/// The magic number that opens every journal superblock, descriptor, commit
/// and revoke block (big-endian).
const JOURNAL_MAGIC: u32 = 0xC03B_3998;
/// Journal block types 3 and 4 are the version 1 and version 2 superblocks.
const JOURNAL_SUPERBLOCK_TYPES: [u32; 2] = [3, 4];
/// Byte offset of `s_start` in the journal superblock (big-endian).
const JOURNAL_START_OFFSET: usize = 28;

#[derive(Default)]
struct Order {
    /// A block 0 write carrying `RECOVER` that no flush has yet followed.
    recovery_written: bool,
    /// `RECOVER` is on the medium and a flush has made it durable.
    recovery_durable: bool,
    /// Writes into the journal that came before `recovery_durable`.
    early_journal_writes: Vec<String>,
    /// Journal writes seen while recording, so a test cannot pass vacuously.
    journal_writes: usize,
}

struct Storage {
    bytes: Vec<u8>,
    order: Option<Order>,
}

#[derive(Clone)]
struct TraceDevice(Rc<RefCell<Storage>>);

impl TraceDevice {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(Storage { bytes, order: None })))
    }

    fn record(&self) {
        self.0.borrow_mut().order = Some(Order::default());
    }

    fn finish(&self) -> Order {
        self.0.borrow_mut().order.take().expect("recording armed")
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.borrow().bytes.clone()
    }
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Describes a journal write that makes the log non-empty, or returns `None`
/// for a block outside the journal format and for a journal superblock that
/// records an empty log.
fn journal_write(block: &[u8], number: usize) -> Option<String> {
    if be32(block, 0) != JOURNAL_MAGIC {
        return None;
    }
    let kind = be32(block, 4);
    if JOURNAL_SUPERBLOCK_TYPES.contains(&kind) {
        let start = be32(block, JOURNAL_START_OFFSET);
        return (start != 0).then(|| format!("journal superblock at {number}, s_start {start}"));
    }
    Some(format!("journal block of type {kind} at {number}"))
}

impl BlockIo for TraceDevice {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let mut storage = self.0.borrow_mut();
        if let Some(order) = storage.order.as_mut() {
            for (index, block) in input.chunks(BLOCK_SIZE).enumerate() {
                let number = start / BLOCK_SIZE + index;
                if number == 0 {
                    let superblock = Ext4Superblock::from_disk_bytes(
                        &block[SUPERBLOCK_OFFSET as usize
                            ..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE],
                    );
                    let recover = superblock
                        .has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER);
                    order.recovery_written = recover;
                    order.recovery_durable &= recover;
                } else if let Some(write) = journal_write(block, number) {
                    order.journal_writes += 1;
                    if !order.recovery_durable {
                        order.early_journal_writes.push(write);
                    }
                }
            }
        }
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            BLOCK_SIZE as u32,
            (self.0.borrow().bytes.len() / BLOCK_SIZE) as u64,
        )
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        if let Some(order) = self.0.borrow_mut().order.as_mut() {
            order.recovery_durable |= order.recovery_written;
        }
        Ok(())
    }
}

impl Clock for TraceDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        FixedClock.now()
    }
}

/// The mount clock for the owned boundary, which needs one it can send.
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

fn assert_recovery_published_first(order: Order) {
    assert_ne!(
        order.journal_writes, 0,
        "the test must observe the mount's first journal transaction"
    );
    assert!(
        order.early_journal_writes.is_empty(),
        "the journal was written before a durable superblock with RECOVER: {:?}",
        order.early_journal_writes
    );
}

/// A formatted, cleanly unmounted volume.
fn clean_volume() -> TraceDevice {
    let device = TraceDevice::new(vec![0; DEVICE_BYTES]);
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
    mkfs(&mut journal).unwrap();
    let filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
    umount(filesystem, &mut journal).unwrap();
    device
}

#[test]
fn writable_mount_publishes_recover_before_the_first_journal_write() {
    let device = clean_volume();
    device.record();
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
    let filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
    assert_recovery_published_first(device.finish());
    umount(filesystem, &mut journal).unwrap();
}

#[test]
fn replaying_mount_publishes_recover_before_its_next_journal_write() {
    let device = clean_volume();
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
    let mut filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
    mkfile(
        &mut journal,
        &mut filesystem,
        "/replayed",
        Some(b"journaled"),
        None,
    )
    .unwrap();
    filesystem.sync_filesystem(&mut journal).unwrap();
    let journal_superblock = filesystem.journal_sb_block_start.unwrap().raw() as usize
        * filesystem.superblock.block_size() as usize;

    // Power is cut here: the volume keeps whatever reached the medium.
    let crashed = TraceDevice::new(device.bytes());
    assert_ne!(
        be32(&crashed.bytes(), journal_superblock + JOURNAL_START_OFFSET),
        0,
        "the test must leave a journal that the next mount replays"
    );
    crashed.record();
    let mut journal = Jbd2Dev::initial_jbd2dev(0, crashed.clone(), true);
    let mut filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
    assert_recovery_published_first(crashed.finish());
    let contents = read_file(&mut journal, &mut filesystem, "/replayed", 1 << 20).unwrap();
    assert_eq!(contents, b"journaled");
    umount(filesystem, &mut journal).unwrap();
}

#[test]
fn remount_read_write_publishes_recover_before_the_first_journal_write() {
    let device = clean_volume();
    let read_only = MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    };
    let services = MountServices::new(FixedClock, (), NoopObserver);
    let mut filesystem = Ext4::mount(device.clone(), services, read_only).unwrap();
    device.record();
    filesystem.remount(MountOptions::read_write()).unwrap();
    assert_recovery_published_first(device.finish());
}

#[test]
fn remount_read_only_writes_a_clean_superblock_over_an_empty_journal() {
    let device = clean_volume();
    let journal_superblock = {
        let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
        let filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
        let offset = filesystem.journal_sb_block_start.unwrap().raw() as usize
            * filesystem.superblock.block_size() as usize;
        umount(filesystem, &mut journal).unwrap();
        offset
    };
    let services = MountServices::new(FixedClock, (), NoopObserver);
    let mut filesystem = Ext4::mount(device.clone(), services, MountOptions::read_write()).unwrap();
    let read_only = MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    };
    filesystem.remount(read_only).unwrap();

    let bytes = device.bytes();
    let superblock = Ext4Superblock::from_disk_bytes(
        &bytes[SUPERBLOCK_OFFSET as usize..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE],
    );
    assert!(
        !superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER),
        "a read-only remount must leave RECOVER clear on the medium"
    );
    assert_ne!(
        superblock.s_state & Ext4Superblock::EXT4_VALID_FS,
        0,
        "a read-only remount must leave the volume marked clean on the medium"
    );
    assert_eq!(
        be32(&bytes, journal_superblock + JOURNAL_START_OFFSET),
        0,
        "a read-only remount must leave the journal empty"
    );
}
