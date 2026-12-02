//! Tests that pin each owner that blocks a journal reinstall on its own, the
//! direct handle that blocks a commit, and when a log space check asks the
//! background owner for progress.

use alloc::sync::Arc;

use super::*;
use crate::{
    error::ErrorContext,
    jbd2::jbdstruct::{Jbd2CheckpointTransaction, Jbd2CommittingTransaction},
};

fn installed_journal() -> Jbd2Dev<MemBlockDev> {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install a small journal");
    dev
}

fn system(dev: &mut Jbd2Dev<MemBlockDev>) -> &mut JBD2DEVSYSTEM {
    dev.system.as_mut().expect("the journal state is installed")
}

fn empty_update_list() -> Arc<[Jbd2Update]> {
    Arc::from(Vec::new())
}

fn empty_revoke_list() -> Arc<[AbsoluteBN]> {
    Arc::from(Vec::new())
}

fn no_credits() -> TransactionCredits {
    TransactionCredits {
        metadata_blocks: 0,
        revoke_records: 0,
    }
}

/// An edit that leaves one owner or pending piece of journal state.
type LeavePending = fn(&mut Jbd2Dev<MemBlockDev>);

/// Each edit leaves exactly one owner or pending piece of journal state.
fn single_pending_owners() -> [(&'static str, LeavePending); 8] {
    [
        ("a running update", |dev| {
            system(dev).running_transaction.updates.push(Jbd2Update(
                AbsoluteBN::new(10),
                vec![0; BLOCK_SIZE].into_boxed_slice(),
            ));
        }),
        ("a running revoke", |dev| {
            system(dev)
                .running_transaction
                .revoked_blocks
                .push(AbsoluteBN::new(10));
        }),
        ("a committing transaction", |dev| {
            system(dev).committing_transaction = Some(Jbd2CommittingTransaction {
                sequence: 1,
                log_start: 1,
                phase: Jbd2CommitPhase::Flush,
                updates: empty_update_list(),
                revoked_blocks: empty_revoke_list(),
                freed_blocks: FreedBlocks::default(),
            });
        }),
        ("a checkpoint transaction", |dev| {
            system(dev)
                .checkpoint_transactions
                .push(Jbd2CheckpointTransaction {
                    sequence: 1,
                    log_start: 1,
                    log_records: 0,
                    updates: empty_update_list(),
                    revoked_blocks: empty_revoke_list(),
                });
        }),
        ("used log records", |dev| {
            system(dev).used_log_records = 1;
        }),
        ("an active handle", |dev| {
            dev.active_handle = Some(ActiveJournalHandle {
                metadata_credits: 0,
                revoke_credits_requested: 0,
                revoke_credits_remaining: 0,
                transaction_credits_at_start: 0,
                touched_metadata_blocks: Vec::new(),
                queue_snapshot: Vec::new(),
                revoke_snapshot: Vec::new(),
                freed_snapshot: FreedBlocks::default(),
            });
        }),
        ("an active direct handle", |dev| {
            dev.active_direct_handle = Some(ActiveDirectHandle {
                credits: 0,
                before_images: Vec::new(),
            });
        }),
        ("a reserved handle", |dev| {
            dev.reserved_handles.push(JournalReservation {
                id: ReservedJournalHandleId(1),
                credits: no_credits(),
                buffer_credits: 0,
            });
        }),
    ]
}

#[test]
fn each_pending_owner_on_its_own_blocks_a_journal_reinstall() {
    installed_journal()
        .ensure_journal_state_reinstallable()
        .expect("an idle journal can be reinstalled");

    for (owner, leave_pending) in single_pending_owners() {
        let mut dev = installed_journal();
        leave_pending(&mut dev);
        let error = dev.ensure_journal_state_reinstallable().expect_err(owner);
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation {
                op: "jbd2:reinstall_with_pending_owner"
            }),
            "{owner}"
        );
    }
}

#[test]
fn an_active_direct_handle_on_its_own_blocks_a_commit() {
    let mut dev = installed_journal();
    dev.active_direct_handle = Some(ActiveDirectHandle {
        credits: 0,
        before_images: Vec::new(),
    });

    let error = dev
        .commit_pending_transaction()
        .expect_err("a commit waits for the direct handle to end");
    assert_eq!(
        error.context(),
        Some(ErrorContext::Operation {
            op: "jbd2:commit_with_active_handle"
        })
    );
}

#[test]
fn log_space_asks_for_background_progress_only_when_records_are_short() {
    let mut dev = installed_journal();
    let available = dev
        .journal_available_log_records()
        .expect("count the free log records");
    dev.enable_background_commits()
        .expect("start a background session");

    dev.checkpoint_until_log_records(available)
        .expect("exactly enough free records needs no progress");
    assert!(!dev.background_progress_requested());

    let error = dev
        .checkpoint_until_log_records(available + 1)
        .expect_err("one record short asks the background owner first");
    assert!(error.requires_journal_progress());
    assert!(dev.background_progress_requested());
}
