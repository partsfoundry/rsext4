//! Tests that pin each clause of journal superblock validation, the bytes a
//! replay-preview read returns across a block boundary, the refusal of empty
//! credits, the read-only report and when the journal may be switched off.

use super::*;
use crate::error::ErrorContext;

fn operation(op: &'static str) -> Option<ErrorContext> {
    Some(ErrorContext::Operation { op })
}

fn install(superblock: JournalSuperBlock) -> Ext4Result<()> {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(superblock, AbsoluteBN::new(128))
}

fn install_error(superblock: JournalSuperBlock) -> Option<ErrorContext> {
    install(superblock)
        .expect_err("the journal superblock must be refused")
        .context()
}

#[test]
fn a_superblock_with_the_magic_but_another_block_type_is_refused() {
    let mut superblock = small_journal_superblock();
    superblock.s_header.h_blocktype = JBD2_BLOCKTYPE_REVOKE;
    assert_eq!(
        install_error(superblock),
        operation("jbd2:superblock_header")
    );
}

#[test]
fn each_ring_geometry_clause_refuses_on_its_own() {
    // The journal starts at block 128 of 256, so 128 blocks are mapped.
    let ring = |edit: fn(&mut JournalSuperBlock)| {
        let mut superblock = small_journal_superblock();
        edit(&mut superblock);
        superblock
    };
    assert_eq!(
        install_error(ring(|sb| sb.s_maxlen = 129)),
        operation("jbd2:ring_geometry")
    );
    install(ring(|sb| sb.s_maxlen = 128)).expect("a ring of every mapped block is valid");
    assert_eq!(
        install_error(ring(|sb| sb.s_first = 0)),
        operation("jbd2:ring_geometry")
    );
    assert_eq!(
        install_error(ring(|sb| sb.s_first = 16)),
        operation("jbd2:ring_geometry")
    );
    assert_eq!(
        install_error(ring(|sb| sb.s_start = 16)),
        operation("jbd2:ring_geometry")
    );
    assert_eq!(
        install_error(ring(|sb| {
            sb.s_first = 4;
            sb.s_start = 2;
        })),
        operation("jbd2:ring_geometry")
    );
    install(ring(|sb| sb.s_start = 15)).expect("a start inside the ring is valid");
}

#[test]
fn an_unknown_compatible_or_read_only_compatible_feature_is_refused_on_its_own() {
    let mut superblock = small_journal_superblock();
    superblock.s_feature_ro_compat = 1;
    assert_eq!(install_error(superblock), operation("jbd2:features"));

    let mut superblock = small_journal_superblock();
    superblock.s_feature_compat = JBD2_FEATURE_COMPAT_CHECKSUM << 1;
    assert_eq!(install_error(superblock), operation("jbd2:features"));
}

#[test]
fn a_preview_read_across_a_block_boundary_returns_both_halves() {
    let mut device = MemBlockDev::new(256);
    for (index, byte) in device.data[10 * BLOCK_SIZE..12 * BLOCK_SIZE]
        .iter_mut()
        .enumerate()
    {
        *byte = (index % 251) as u8;
    }
    let expected: Vec<u8> = (11 * BLOCK_SIZE - 4..11 * BLOCK_SIZE + 4)
        .map(|position| ((position - 10 * BLOCK_SIZE) % 251) as u8)
        .collect();
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");

    let bytes = dev
        .validate_replay(|dev| {
            let mut output = [0u8; 8];
            dev.read_device_bytes((11 * BLOCK_SIZE - 4) as u64, &mut output)?;
            Ok(output)
        })
        .expect("read through the replay preview");
    assert_eq!(bytes[..], expected[..]);
}

#[test]
fn a_handle_with_no_credits_is_refused() {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");
    let error = dev
        .with_journal_handle(TransactionCredits::metadata(0), |_| Ok(()))
        .expect_err("a handle must reserve at least one credit");
    assert_eq!(error.context(), operation("jbd2:handle_credits"));
}

struct ReadOnlyDevice;

impl BlockIo for ReadOnlyDevice {
    fn write(
        &mut self,
        _buffer: &[u8],
        _sector: crate::io::SectorId,
        _count: u32,
    ) -> Ext4Result<()> {
        Err(Ext4Error::read_only())
    }

    fn read(
        &mut self,
        buffer: &mut [u8],
        _sector: crate::io::SectorId,
        _count: u32,
    ) -> Ext4Result<()> {
        buffer.fill(0);
        Ok(())
    }

    fn geometry(&self) -> crate::io::DeviceGeometry {
        crate::io::DeviceGeometry::new(BLOCK_SIZE as u32, 16)
    }

    fn capabilities(&self) -> crate::io::DeviceCapabilities {
        crate::io::DeviceCapabilities {
            read_only: true,
            flush: true,
            ..crate::io::DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

#[test]
fn a_read_only_device_is_reported_as_read_only() {
    let dev = Jbd2Dev::with_clock(0, ReadOnlyDevice, FixedCommitClock, false);
    assert!(dev.device_is_read_only());
    assert!(!dev.growth_durability_supported());

    let dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(16), false);
    assert!(!dev.device_is_read_only());
}

#[test]
fn enabling_an_enabled_journal_inside_a_handle_changes_nothing() {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");
    dev.with_journal_handle(1, |dev| dev.set_journal_use(true))
        .expect("enabling an enabled journal is not a mode change");
    assert!(dev.is_use_journal());
}

#[test]
fn a_committed_transaction_waiting_for_checkpoint_keeps_the_journal_on() {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");
    dev.write_blocks(&vec![0x6b; BLOCK_SIZE], AbsoluteBN::new(10), 1, true)
        .expect("queue metadata update");
    dev.commit().expect("commit running transaction");
    let system = dev.system.as_ref().expect("journal state");
    assert!(system.running_transaction.updates.is_empty());
    assert!(system.running_transaction.revoked_blocks.is_empty());
    assert!(system.committing_transaction.is_none());
    assert_eq!(system.checkpoint_transactions.len(), 1);

    let error = dev
        .set_journal_use(false)
        .expect_err("a transaction still to checkpoint keeps the journal on");
    assert_eq!(
        error.context(),
        operation("jbd2:disable_with_pending_commit")
    );
    assert!(dev.is_use_journal());
}

#[test]
fn a_preview_read_leaves_the_tail_of_an_oversized_buffer_alone() {
    let mut device = MemBlockDev::new(256);
    device.data[10 * BLOCK_SIZE..11 * BLOCK_SIZE].fill(0x5a);
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");

    let buffer = dev
        .validate_replay(|dev| {
            let mut buffer = vec![0xc3; 2 * BLOCK_SIZE];
            dev.read_blocks(&mut buffer, AbsoluteBN::new(10), 1)?;
            Ok(buffer)
        })
        .expect("an oversized buffer is a valid preview read");
    assert!(buffer[..BLOCK_SIZE].iter().all(|byte| *byte == 0x5a));
    assert!(buffer[BLOCK_SIZE..].iter().all(|byte| *byte == 0xc3));
}

#[test]
fn zeroing_a_long_run_stops_at_its_last_block() {
    let first = 20;
    let count = crate::blockdev::MAX_BUFFERED_WRITE_BLOCKS + 3;
    let mut device = MemBlockDev::new(256);
    device.data[first * BLOCK_SIZE..(first + count + 2) * BLOCK_SIZE].fill(0xff);
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, false);

    dev.zero_metadata_blocks(AbsoluteBN::new(first as u64), count as u32)
        .expect("zero the run");

    let data = dev.into_inner().data;
    assert!(
        data[first * BLOCK_SIZE..(first + count) * BLOCK_SIZE]
            .iter()
            .all(|byte| *byte == 0)
    );
    assert!(
        data[(first + count) * BLOCK_SIZE..(first + count + 2) * BLOCK_SIZE]
            .iter()
            .all(|byte| *byte == 0xff)
    );
}
