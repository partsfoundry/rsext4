//! Deterministic interleavings through the production journal owner.

use alloc::{format, sync::Arc, vec};
use std::sync::Mutex;

use super::*;
use crate::{
    Ext4ErrorKind,
    io::{DeviceCapabilities, DeviceGeometry, SectorId},
};

const BLOCK_BYTES: usize = 4096;
const HOME: AbsoluteBN = AbsoluteBN::new(10);

#[test]
fn sealed_commit_does_not_consume_later_running_updates() {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    let batch = journal.prepare_commit().unwrap();
    let ticket = batch.ticket();
    assert!(!journal.ticket_is_durable(&ticket).unwrap());

    write_image(&mut journal, 0x22);
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(journal.ticket_is_durable(&ticket).unwrap());
    assert!(journal.has_running_updates());
    journal.read_block(HOME).unwrap();
    assert!(journal.buffer().iter().all(|byte| *byte == 0x22));
    let system = journal.system.as_ref().unwrap();
    assert!(
        system.checkpoint_transactions[0].updates[0]
            .1
            .iter()
            .all(|byte| *byte == 0x11)
    );
}

#[test]
fn synchronous_commit_waits_for_sealed_transaction() {
    for background in [false, true] {
        let mut journal = journal();
        if background {
            journal.enable_background_commits().unwrap();
        }
        write_image(&mut journal, 0x31);
        let batch = journal.prepare_commit().unwrap();
        let ticket = batch.ticket();
        assert!(!journal.ticket_is_durable(&ticket).unwrap());

        for error in [
            journal.commit().unwrap_err(),
            journal.commit_for_filesystem_sync().unwrap_err(),
        ] {
            if background {
                assert!(error.requires_journal_progress());
            } else {
                assert_eq!(error.kind(), Ext4ErrorKind::Busy);
            }
            assert!(!journal.ticket_is_durable(&ticket).unwrap());
        }

        let mut receipt = batch.execute();
        journal.finish_commit(&mut receipt).unwrap();
        assert!(journal.ticket_is_durable(&ticket).unwrap());
        journal.commit().unwrap();
        journal.commit_for_filesystem_sync().unwrap();
    }
}

#[test]
fn foreign_receipt_remains_publishable_to_its_origin() {
    let mut origin = journal();
    let mut other = journal();
    write_image(&mut origin, 0x33);
    let batch = origin.prepare_commit().unwrap();
    let ticket = batch.ticket();
    let mut receipt = batch.execute();
    assert_eq!(
        other.finish_commit(&mut receipt).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
    origin.finish_commit(&mut receipt).unwrap();
    assert!(origin.ticket_is_durable(&ticket).unwrap());
    assert_eq!(
        origin.finish_commit(&mut receipt).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
}

#[test]
fn failed_commit_retains_sealed_images_and_original_error() {
    let mut journal = journal();
    write_image(&mut journal, 0x44);
    let batch = journal.prepare_commit().unwrap();
    let ticket = batch.ticket();
    journal.inner._device().storage.lock().unwrap().fail_flush = true;
    let mut receipt = batch.execute();
    let error = journal.finish_commit(&mut receipt).unwrap_err();
    assert_eq!(error, injected_flush_error());
    assert_eq!(journal.ticket_is_durable(&ticket).unwrap_err(), error);
    let sealed = journal
        .system
        .as_ref()
        .unwrap()
        .committing_transaction
        .as_ref()
        .unwrap();
    assert!(sealed.updates[0].1.iter().all(|byte| *byte == 0x44));
    assert!(journal.prepare_commit().is_err());
}

#[test]
fn later_background_sync_reports_the_original_io_failure_without_new_io() {
    let mut journal = journal();
    journal.enable_background_commits().unwrap();
    write_image(&mut journal, 0x45);
    let batch = journal.prepare_commit().unwrap();
    journal.inner._device().storage.lock().unwrap().fail_flush = true;
    let mut receipt = batch.execute();
    assert_eq!(
        journal.finish_commit(&mut receipt),
        Err(injected_flush_error())
    );
    let writes = journal.inner._device().storage.lock().unwrap().writes;
    assert_eq!(journal.prepare_abort().unwrap_err(), injected_flush_error());
    assert_eq!(
        journal.inner._device().storage.lock().unwrap().writes,
        writes
    );
}

#[test]
fn checkpoint_admission_rejects_changes_before_touching_the_device() {
    let mut journal = journal();
    write_image(&mut journal, 0x55);
    let batch = journal.prepare_commit().unwrap();
    journal.begin_checkpoint().unwrap();
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    let checkpoint = journal.prepare_checkpoint().unwrap();
    let before = journal.inner._device().storage.lock().unwrap().writes;
    for metadata in [false, true] {
        assert_eq!(
            journal
                .write_blocks(&vec![0x66; BLOCK_BYTES], HOME, 1, metadata)
                .unwrap_err()
                .kind(),
            Ext4ErrorKind::Busy
        );
    }
    assert_eq!(
        journal.inner._device().storage.lock().unwrap().writes,
        before
    );
    let mut receipt = checkpoint.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(!journal.mutations_paused());
    write_image(&mut journal, 0x77);
}

#[test]
fn checkpoint_seal_closes_admission_only_after_preparation_succeeds() {
    let mut journal = journal();
    write_image(&mut journal, 0x53);
    journal.inner._device().storage.lock().unwrap().fail_fork = true;
    assert_eq!(
        journal.prepare_commit_for_checkpoint().unwrap_err(),
        injected_fork_error()
    );
    assert!(!journal.mutations_paused());
    assert!(journal.has_running_updates());
    journal.commits.ensure_idle().unwrap();

    journal.inner._device().storage.lock().unwrap().fail_fork = false;
    let batch = journal.prepare_commit_for_checkpoint().unwrap();
    assert!(journal.mutations_paused());
    assert!(!journal.has_running_updates());
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    let mut receipt = journal.prepare_checkpoint().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(!journal.mutations_paused());
}

#[test]
fn failed_checkpoint_preparation_keeps_a_retryable_owner() {
    let mut journal = journal();
    write_image(&mut journal, 0x54);
    let mut receipt = journal.prepare_commit_for_checkpoint().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
    journal.inner._device().storage.lock().unwrap().fail_fork = true;
    assert_eq!(
        journal.prepare_checkpoint().unwrap_err(),
        injected_fork_error()
    );
    assert!(journal.mutations_paused());
    assert_eq!(
        journal
            .system
            .as_ref()
            .unwrap()
            .checkpoint_transactions
            .len(),
        1
    );
    journal.commits.ensure_idle().unwrap();
    journal.inner._device().storage.lock().unwrap().fail_fork = false;
    let mut receipt = journal.prepare_checkpoint().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(!journal.mutations_paused());
    write_image(&mut journal, 0x55);
}

#[test]
fn checkpoint_revoke_prevents_old_metadata_from_overwriting_reused_data() {
    let mut journal = journal();
    write_image(&mut journal, 0x88);
    let mut receipt = journal.prepare_commit().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
    journal
        .with_transaction_credits(TransactionCredits::metadata_with_revokes(1, 1), |journal| {
            journal.forget_detached_metadata(HOME)
        })
        .unwrap();
    journal
        .write_blocks(&vec![0x99; BLOCK_BYTES], HOME, 1, false)
        .unwrap();
    let batch = journal.prepare_commit().unwrap();
    journal.begin_checkpoint().unwrap();
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    let mut receipt = journal.prepare_checkpoint().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
    let mut image = vec![0; BLOCK_BYTES];
    journal.read_blocks_uncached(&mut image, HOME, 1).unwrap();
    assert!(image.iter().all(|byte| *byte == 0x99));
}

#[test]
fn data_only_sync_needs_no_new_journal_records() {
    let mut journal = journal();
    loop {
        write_image(&mut journal, 0xaa);
        let mut receipt = journal.prepare_commit().unwrap().execute();
        journal.finish_commit(&mut receipt).unwrap();
        if journal.journal_available_log_records().unwrap()
            < journal.journal_maximum_transaction_records().unwrap()
        {
            break;
        }
    }
    let batch = journal
        .prepare_commit()
        .expect("a device flush requires no journal capacity");
    let ticket = batch.ticket();
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(journal.ticket_is_durable(&ticket).unwrap());
}

#[test]
fn background_restart_can_attach_to_a_fresh_running_transaction() {
    let mut journal = journal();
    journal.enable_background_commits().unwrap();
    journal
        .restart_transaction(TransactionCredits::metadata(1), |journal| {
            journal.write_blocks(&vec![0xab; BLOCK_BYTES], HOME, 1, true)
        })
        .expect("an empty running transaction needs no external commit");
    let error = journal
        .restart_transaction(TransactionCredits::metadata(1), |_| Ok(()))
        .unwrap_err();
    assert!(error.requires_journal_progress());
    let batch = journal.prepare_commit().unwrap();
    journal
        .restart_transaction(TransactionCredits::metadata(1), |journal| {
            journal.write_blocks(&vec![0xcd; BLOCK_BYTES], HOME, 1, true)
        })
        .expect("the new running owner can proceed while the old commit is in flight");
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(journal.has_running_updates());
}

#[test]
fn data_only_detached_owner_prevents_journal_reconfiguration() {
    let mut journal = journal();
    let batch = journal.prepare_commit().unwrap();
    assert_eq!(
        journal.set_journal_use(false).unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );
    assert_eq!(
        journal
            .ensure_journal_state_reinstallable()
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::Busy
    );
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    journal.set_journal_use(false).unwrap();
}

#[test]
fn abort_during_detached_io_is_persisted_only_by_the_receipt_owner() {
    for metadata in [false, true] {
        for before_io in [false, true] {
            let mut journal = journal();
            journal.enable_background_commits().unwrap();
            if metadata {
                write_image(&mut journal, 0x5a);
            }
            let batch = journal.prepare_commit().unwrap();
            let ticket = batch.ticket();
            let cause = Ext4Error::corrupted().with_operation("test:running_abort");
            if before_io {
                let writes = journal.inner._device().storage.lock().unwrap().writes;
                journal.abort_journal(cause);
                assert_eq!(
                    journal.inner._device().storage.lock().unwrap().writes,
                    writes
                );
            }
            let mut receipt = batch.execute();
            if !before_io {
                let writes = journal.inner._device().storage.lock().unwrap().writes;
                journal.abort_journal(cause);
                assert_eq!(
                    journal.inner._device().storage.lock().unwrap().writes,
                    writes
                );
            }
            assert_eq!(journal.finish_commit(&mut receipt), Err(cause));
            assert!(receipt.needs_abort_persistence());
            receipt.persist_abort();
            assert!(!receipt.needs_abort_persistence());
            assert_eq!(journal.finish_commit(&mut receipt), Err(cause));
            assert_eq!(journal.ticket_is_durable(&ticket), Err(cause));
            let storage = journal.inner._device().storage.lock().unwrap();
            let offset = 128 * BLOCK_BYTES + 32;
            assert_ne!(
                u32::from_be_bytes(storage.bytes[offset..offset + 4].try_into().unwrap()),
                0
            );
        }
    }
}

#[test]
fn idle_background_abort_defers_device_io_to_an_owned_batch() {
    let mut journal = journal();
    journal.enable_background_commits().unwrap();
    write_image(&mut journal, 0x21);
    let writes = journal.inner._device().storage.lock().unwrap().writes;
    let cause = Ext4Error::corrupted().with_operation("test:idle_abort");
    journal.abort_journal(cause);
    assert_eq!(
        journal.inner._device().storage.lock().unwrap().writes,
        writes
    );
    let batch = journal
        .prepare_abort()
        .unwrap()
        .expect("aborted mount needs an I/O owner");
    assert_eq!(
        journal.inner._device().storage.lock().unwrap().writes,
        writes
    );
    let mut receipt = batch.execute();
    assert_eq!(journal.finish_commit(&mut receipt), Err(cause));
    assert!(!receipt.needs_abort_persistence());
    assert_eq!(journal.prepare_abort().unwrap_err(), cause);
    assert!(
        journal.has_running_updates(),
        "failed dirty metadata stays owned"
    );
}

const OTHER: AbsoluteBN = AbsoluteBN::new(11);

fn home_bytes(journal: &Jbd2Dev<SharedDevice>, block: AbsoluteBN) -> Vec<u8> {
    let storage = journal.inner._device().storage.lock().unwrap();
    let start = block.as_usize().unwrap() * BLOCK_BYTES;
    storage.bytes[start..start + BLOCK_BYTES].to_vec()
}

#[test]
fn tickets_count_up_from_one() {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    let first = journal.prepare_commit().unwrap();
    assert_eq!(first.ticket().generation(), 1);
    let mut receipt = first.execute();
    journal.finish_commit(&mut receipt).unwrap();

    write_image(&mut journal, 0x12);
    let second = journal.prepare_commit().unwrap();
    assert_eq!(second.ticket().generation(), 2);
    let mut receipt = second.execute();
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn the_owners_describe_themselves_when_printed() {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    let batch = journal.prepare_commit().unwrap();
    let text = format!("{batch:?}");
    assert!(text.contains("PreparedCommit"), "{text}");
    assert!(text.contains("journaled: true"), "{text}");

    let mut receipt = batch.execute();
    let text = format!("{receipt:?}");
    assert!(text.contains("CommitReceipt"), "{text}");
    assert!(text.contains("result: Ok"), "{text}");
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn a_sealed_commit_reserves_log_records_until_it_is_published() {
    let mut journal = journal();
    let idle = journal.journal_available_log_records().unwrap();
    write_image(&mut journal, 0x11);
    let batch = journal.prepare_commit().unwrap();
    assert!(journal.commits.reserved_records() > 0);
    assert!(journal.journal_available_log_records().unwrap() < idle);

    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert_eq!(journal.commits.reserved_records(), 0);
}

#[test]
fn only_the_journal_that_issued_an_identity_owns_it() {
    let one = journal();
    let other = journal();
    assert!(one.owns_read_mount(&one.read_mount_identity()));
    assert!(!one.owns_read_mount(&other.read_mount_identity()));
}

#[test]
fn each_kind_of_active_edit_blocks_detaching_on_its_own() {
    let mut journal = journal();
    journal.ensure_detach_ready().unwrap();

    journal
        .with_transaction_credits(TransactionCredits::metadata(1), |journal| {
            assert_eq!(
                journal.ensure_detach_ready().unwrap_err().kind(),
                Ext4ErrorKind::Busy
            );
            Ok(())
        })
        .unwrap();

    let ((), reserved) = journal
        .with_transaction_reservation(
            TransactionCredits::metadata(1),
            TransactionCredits::metadata(1),
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(
        journal.ensure_detach_ready().unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );
    journal
        .with_reserved_transaction(reserved, |_| Ok(()))
        .unwrap();
    journal.ensure_detach_ready().unwrap();

    journal.read_block(HOME).unwrap();
    journal.buffer_mut()[0] = 1;
    assert_eq!(
        journal.ensure_detach_ready().unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );
}

#[test]
fn a_checkpoint_needs_a_request_and_a_sealed_journal() {
    let mut journal = journal();
    // Nothing is running and nothing asked for a checkpoint.
    assert_eq!(
        journal.prepare_checkpoint().unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );

    write_image(&mut journal, 0x11);
    assert_eq!(
        journal.begin_checkpoint().unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );
    journal.commit().unwrap();
    journal.begin_checkpoint().unwrap();
    let mut receipt = journal.prepare_checkpoint().unwrap().execute();
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn progress_is_requested_only_after_a_commit_waits_in_background() {
    let mut journal = journal();
    journal.enable_background_commits().unwrap();
    assert!(!journal.background_progress_requested());
    write_image(&mut journal, 0x11);
    let batch = journal.prepare_commit().unwrap();
    assert!(journal.commit().unwrap_err().requires_journal_progress());
    assert!(journal.background_progress_requested());
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn forgetting_unpublished_metadata_drops_only_that_block() {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    journal
        .write_blocks(&vec![0x22; BLOCK_BYTES], OTHER, 1, true)
        .unwrap();

    journal.forget_unpublished_metadata(OTHER);

    let queued = &journal.system.as_ref().unwrap().running_transaction.updates;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, HOME);
}

#[test]
fn forgetting_detached_metadata_closes_each_kind_of_pending_state() {
    // Queued updates are committed and written home.
    let mut journal = fresh_journal();
    write_image(&mut journal, 0x11);
    journal.forget_detached_metadata(OTHER).unwrap();
    assert!(
        journal
            .system
            .as_ref()
            .unwrap()
            .checkpoint_transactions
            .is_empty()
    );
    assert_eq!(home_bytes(&journal, HOME), vec![0x11; BLOCK_BYTES]);

    // A committed transaction that was not yet written home is written.
    let mut journal = journal_with_pending_checkpoint();
    assert!(
        !journal
            .system
            .as_ref()
            .unwrap()
            .checkpoint_transactions
            .is_empty()
    );
    journal.forget_detached_metadata(OTHER).unwrap();
    assert!(
        journal
            .system
            .as_ref()
            .unwrap()
            .checkpoint_transactions
            .is_empty()
    );

    // A revoke alone is a pending change that is committed first.
    let mut journal = fresh_journal();
    journal
        .with_transaction_credits(TransactionCredits::metadata_with_revokes(0, 1), |journal| {
            journal.forget_detached_metadata(HOME)
        })
        .unwrap();
    let sequence = journal.journal_sequence();
    journal.forget_detached_metadata(OTHER).unwrap();
    assert_ne!(journal.journal_sequence(), sequence);

    // An idle journal needs no boundary.
    let mut journal = fresh_journal();
    let sequence = journal.journal_sequence();
    journal.forget_detached_metadata(OTHER).unwrap();
    assert_eq!(journal.journal_sequence(), sequence);
}

#[test]
fn forgetting_detached_metadata_waits_for_a_sealed_commit() {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    let batch = journal.prepare_commit().unwrap();
    assert_eq!(
        journal.forget_detached_metadata(OTHER).unwrap_err().kind(),
        Ext4ErrorKind::Busy
    );
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn writing_one_block_keeps_the_revoke_of_another() {
    for in_handle in [false, true] {
        let mut journal = fresh_journal();
        journal
            .with_transaction_credits(TransactionCredits::metadata_with_revokes(0, 1), |journal| {
                journal.forget_detached_metadata(HOME)
            })
            .unwrap();
        let revoked = |journal: &Jbd2Dev<SharedDevice>| {
            journal
                .system
                .as_ref()
                .unwrap()
                .running_transaction
                .revoked_blocks
                .clone()
        };
        assert_eq!(revoked(&journal), [HOME]);

        let image = vec![0x44; BLOCK_BYTES];
        if in_handle {
            journal
                .with_transaction_credits(TransactionCredits::metadata(2), |journal| {
                    journal.write_blocks(&image, OTHER, 1, true)?;
                    assert_eq!(revoked(journal), [HOME]);
                    journal.write_blocks(&image, HOME, 1, true)?;
                    assert!(revoked(journal).is_empty());
                    Ok(())
                })
                .unwrap();
        } else {
            journal.write_blocks(&image, OTHER, 1, true).unwrap();
            assert_eq!(revoked(&journal), [HOME]);
            journal.write_blocks(&image, HOME, 1, true).unwrap();
            assert!(revoked(&journal).is_empty());
        }
    }
}

fn fresh_journal() -> Jbd2Dev<SharedDevice> {
    journal()
}

fn journal_with_pending_checkpoint() -> Jbd2Dev<SharedDevice> {
    let mut journal = journal();
    write_image(&mut journal, 0x11);
    journal.commit().unwrap();
    journal
}

fn write_image(journal: &mut Jbd2Dev<SharedDevice>, value: u8) {
    journal
        .write_blocks(&vec![value; BLOCK_BYTES], HOME, 1, true)
        .unwrap();
}

pub(super) fn journal() -> Jbd2Dev<SharedDevice> {
    let device = SharedDevice {
        storage: Arc::new(Mutex::new(Storage {
            bytes: vec![0; 256 * BLOCK_BYTES],
            writes: 0,
            fail_flush: false,
            fail_fork: false,
        })),
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    journal
        .set_journal_superblock(
            JournalSuperBlock {
                s_maxlen: 64,
                s_first: 1,
                s_feature_incompat: JBD2_FEATURE_INCOMPAT_REVOKE,
                ..JournalSuperBlock::default()
            },
            AbsoluteBN::new(128),
        )
        .unwrap();
    journal
}

fn injected_flush_error() -> Ext4Error {
    Ext4Error::io().with_operation("test:detached_flush_failure")
}

fn injected_fork_error() -> Ext4Error {
    Ext4Error::no_memory().with_operation("test:detached_fork_failure")
}

struct Storage {
    bytes: Vec<u8>,
    writes: usize,
    fail_flush: bool,
    fail_fork: bool,
}

#[derive(Clone)]
pub(super) struct SharedDevice {
    storage: Arc<Mutex<Storage>>,
}

impl Clock for SharedDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1, 0))
    }
}

impl ForkBlockIo for SharedDevice {
    fn fork_io(&self) -> Ext4Result<Self> {
        if self.storage.lock().unwrap().fail_fork {
            Err(injected_fork_error())
        } else {
            Ok(self.clone())
        }
    }
}

impl BlockIo for SharedDevice {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(512, (256 * BLOCK_BYTES / 512) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        assert_eq!(buffer.len(), count as usize * 512);
        let start = sector.as_usize()? * 512;
        let mut storage = self.storage.lock().unwrap();
        storage.bytes[start..start + buffer.len()].copy_from_slice(buffer);
        storage.writes += 1;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        assert_eq!(buffer.len(), count as usize * 512);
        let start = sector.as_usize()? * 512;
        buffer.copy_from_slice(&self.storage.lock().unwrap().bytes[start..start + buffer.len()]);
        Ok(())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        if self.storage.lock().unwrap().fail_flush {
            Err(injected_flush_error())
        } else {
            Ok(())
        }
    }
}
