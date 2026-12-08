//! The bound on committed block images held for checkpoint.

use alloc::vec;

use super::super::super::detached_tests::journal;
use super::super::*;

const HOME: AbsoluteBN = AbsoluteBN::new(10);
const BLOCK_BYTES: usize = 4096;

/// A journal holding one committed block image, bounded just below it.
fn journal_past_the_bound() -> Jbd2Dev<impl ForkBlockIo> {
    let mut journal = journal();
    journal
        .write_blocks(&vec![1; BLOCK_BYTES], HOME, 1, true)
        .unwrap();
    journal.commit().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), BLOCK_BYTES);
    journal.set_pending_checkpoint_bytes_maximum(BLOCK_BYTES - 1);
    journal
}

#[test]
fn a_fresh_journal_starts_at_the_default_bound() {
    assert_eq!(
        journal().pending_checkpoint_bytes_maximum(),
        crate::config::DEFAULT_PENDING_CHECKPOINT_BYTES_MAXIMUM
    );
}

#[test]
fn a_quiet_synchronous_journal_checkpoints_past_the_bound() {
    let mut journal = journal_past_the_bound();
    assert!(journal.checkpoint_needed().unwrap());
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), 0);
    assert!(!journal.checkpoint_needed().unwrap());
}

#[test]
fn images_exactly_at_the_bound_are_kept() {
    let mut journal = journal_past_the_bound();
    journal.set_pending_checkpoint_bytes_maximum(BLOCK_BYTES);
    assert!(!journal.checkpoint_needed().unwrap());
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), BLOCK_BYTES);
}

#[test]
fn a_journal_not_in_use_is_never_past_the_bound() {
    let mut journal = journal_past_the_bound();
    journal.journal_use = false;
    assert!(!journal.pending_checkpoint_bytes_exceeded());
    assert!(!journal.checkpoint_needed().unwrap());
}

#[test]
fn a_detached_commit_in_flight_defers_the_checkpoint() {
    let mut journal = journal_past_the_bound();
    journal.set_pending_checkpoint_bytes_maximum(usize::MAX);
    journal
        .write_blocks(&vec![2; BLOCK_BYTES], HOME, 1, true)
        .unwrap();
    let batch = journal.prepare_commit().unwrap();
    journal.set_pending_checkpoint_bytes_maximum(BLOCK_BYTES - 1);
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), BLOCK_BYTES);

    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), 0);
}

#[test]
fn an_unpublished_block_edit_defers_the_checkpoint() {
    let mut journal = journal_past_the_bound();
    journal.read_block(HOME).unwrap();
    journal.buffer_mut()[0] = 3;
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), BLOCK_BYTES);

    journal.inner.discard_held();
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert_eq!(journal.pending_checkpoint_bytes(), 0);
}

#[test]
fn background_mode_requests_progress_past_the_bound_until_the_checkpoint() {
    let mut journal = journal_past_the_bound();
    journal.enable_background_commits().unwrap();
    assert!(
        journal
            .reserve_maximum_transaction_log_space()
            .unwrap_err()
            .requires_journal_progress()
    );
    assert!(journal.background_progress_requested());
    assert!(journal.checkpoint_needed().unwrap());
    assert_eq!(journal.pending_checkpoint_bytes(), BLOCK_BYTES);

    // The embedder's answer: seal progress for checkpoint, then checkpoint.
    let mut progress = journal.prepare_commit_for_checkpoint().unwrap().execute();
    journal.finish_commit(&mut progress).unwrap();
    let mut checkpoint = journal.prepare_checkpoint().unwrap().execute();
    journal.finish_commit(&mut checkpoint).unwrap();

    assert_eq!(journal.pending_checkpoint_bytes(), 0);
    assert!(!journal.background_progress_requested());
    assert!(!journal.checkpoint_needed().unwrap());
    journal.reserve_maximum_transaction_log_space().unwrap();
}

#[test]
fn background_mode_under_the_bound_requests_nothing() {
    let mut journal = journal_past_the_bound();
    journal.set_pending_checkpoint_bytes_maximum(BLOCK_BYTES);
    journal.enable_background_commits().unwrap();
    journal.reserve_maximum_transaction_log_space().unwrap();
    assert!(!journal.background_progress_requested());
}
