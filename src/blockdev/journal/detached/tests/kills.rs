use alloc::vec;

use super::super::super::detached_tests::journal;
use super::super::*;
use crate::Ext4ErrorKind;

const HOME: AbsoluteBN = AbsoluteBN::new(10);

fn write_image<B: BlockIo>(journal: &mut Jbd2Dev<B>, value: u8) {
    journal
        .write_blocks(&vec![value; 4096], HOME, 1, true)
        .unwrap();
}

fn busy<T: core::fmt::Debug>(result: Ext4Result<T>) -> bool {
    result.unwrap_err().kind() == Ext4ErrorKind::Busy
}

#[test]
fn each_commit_ticket_carries_the_next_generation() {
    let mut journal = journal();
    for generation in [1, 2] {
        write_image(&mut journal, generation as u8);
        let batch = journal.prepare_commit().unwrap();
        assert_eq!(batch.ticket().generation(), generation);
        let mut receipt = batch.execute();
        journal.finish_commit(&mut receipt).unwrap();
    }
}

#[test]
fn a_prepared_commit_and_its_receipt_name_themselves_when_debug_printed() {
    let mut journal = journal();
    write_image(&mut journal, 1);
    let batch = journal.prepare_commit().unwrap();
    assert!(alloc::format!("{batch:?}").starts_with("PreparedCommit"));
    let receipt = batch.execute();
    assert!(alloc::format!("{receipt:?}").starts_with("CommitReceipt"));
}

#[test]
fn a_pending_commit_reserves_the_records_of_a_full_transaction() {
    let mut journal = journal();
    assert_eq!(journal.commits.reserved_records(), 0);
    write_image(&mut journal, 1);
    let available = journal.journal_available_log_records().unwrap();
    let maximum = journal.journal_maximum_transaction_records().unwrap();

    let batch = journal.prepare_commit().unwrap();

    assert_eq!(journal.commits.reserved_records(), maximum);
    assert_eq!(
        journal.journal_available_log_records().unwrap(),
        available - maximum
    );
    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
}

#[test]
fn a_mount_owns_only_its_own_read_identity() {
    let mount = journal();
    let other = journal();
    assert!(mount.owns_read_mount(&mount.read_mount_identity()));
    assert!(!mount.owns_read_mount(&other.read_mount_identity()));
}

#[test]
fn a_checkpoint_needs_a_request_and_no_running_updates() {
    let mut journal = journal();
    assert!(busy(journal.prepare_checkpoint()));

    write_image(&mut journal, 1);
    assert!(busy(journal.begin_checkpoint()));
    journal.commits.checkpoint_requested = true;
    assert!(busy(journal.prepare_checkpoint()));
}

#[test]
fn each_kind_of_active_edit_alone_blocks_detaching() {
    let mut journal = journal();
    journal
        .with_transaction_handle(1, |journal| {
            assert!(busy(journal.ensure_detach_ready()));
            Ok(())
        })
        .unwrap();

    let (_, reserved) = journal
        .with_transaction_reservation(
            TransactionCredits::from(1),
            TransactionCredits::from(1),
            |_| Ok(()),
        )
        .unwrap();
    assert!(busy(journal.ensure_detach_ready()));
    journal.free_reserved_transaction(reserved).unwrap();
    journal.ensure_detach_ready().unwrap();

    journal.journal_use = false;
    journal
        .with_transaction_handle(1, |journal| {
            assert!(busy(journal.ensure_detach_ready()));
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_blocked_commit_requests_background_progress_until_its_receipt_is_published() {
    let mut journal = journal();
    journal.enable_background_commits().unwrap();
    assert!(!journal.background_progress_requested());
    write_image(&mut journal, 1);
    let batch = journal.prepare_commit().unwrap();

    assert!(journal.commit().unwrap_err().requires_journal_progress());
    assert!(journal.background_progress_requested());

    let mut receipt = batch.execute();
    journal.finish_commit(&mut receipt).unwrap();
    assert!(!journal.background_progress_requested());
}

#[test]
fn a_checkpoint_is_needed_once_fewer_than_two_full_transactions_fit() {
    let mut journal = journal();
    let maximum = journal.journal_maximum_transaction_records().unwrap();
    let available = journal.journal_available_log_records().unwrap();
    assert!(available > 2 * maximum);
    assert!(!journal.checkpoint_needed().unwrap());

    let system = journal.system.as_mut().unwrap();
    system.used_log_records = available - 2 * maximum;
    assert!(!journal.checkpoint_needed().unwrap());

    journal.system.as_mut().unwrap().used_log_records += 1;
    assert!(journal.checkpoint_needed().unwrap());
}

#[test]
fn a_receipt_from_another_mount_is_refused_even_at_the_same_generation() {
    let mut origin = journal();
    let mut other = journal();
    write_image(&mut origin, 1);
    write_image(&mut other, 1);
    let mut receipt = origin.prepare_commit().unwrap().execute();
    let other_batch = other.prepare_commit().unwrap();

    assert_eq!(
        other.finish_commit(&mut receipt).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
    origin.finish_commit(&mut receipt).unwrap();
    let mut other_receipt = other_batch.execute();
    other.finish_commit(&mut other_receipt).unwrap();
}

#[test]
fn an_old_receipt_is_refused_by_a_later_commit_of_the_same_work() {
    let mut journal = journal();
    write_image(&mut journal, 1);
    let mut first = journal.prepare_commit().unwrap().execute();
    journal.finish_commit(&mut first).unwrap();
    write_image(&mut journal, 2);
    let second = journal.prepare_commit().unwrap();

    assert_eq!(
        journal.finish_commit(&mut first).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
    let mut second = second.execute();
    journal.finish_commit(&mut second).unwrap();
}

#[test]
fn a_receipt_that_still_holds_a_committing_transaction_is_refused() {
    let mut journal = journal();
    write_image(&mut journal, 1);
    let batch = journal.prepare_commit().unwrap();
    let committing = batch
        .journal
        .as_ref()
        .unwrap()
        .committing_transaction
        .clone();
    assert!(committing.is_some());
    let mut receipt = batch.execute();
    receipt.journal.as_mut().unwrap().committing_transaction = committing;

    assert_eq!(
        journal.finish_commit(&mut receipt).unwrap_err().kind(),
        Ext4ErrorKind::Corrupted
    );
}
