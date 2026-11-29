//! Tests that pin the refusals of a restart, a reservation and a reserved
//! start while a handle is open, and the exact credit totals a handle, a
//! reservation and a reserved start may reach without committing or failing.

use super::*;
use crate::error::ErrorContext;

fn journaled() -> Jbd2Dev<MemBlockDev> {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");
    dev
}

fn operation(op: &'static str) -> Option<ErrorContext> {
    Some(ErrorContext::Operation { op })
}

fn running_credits(dev: &Jbd2Dev<MemBlockDev>) -> usize {
    let revoke_records_per_block = dev.journal_revoke_records_per_block().unwrap();
    Jbd2Dev::<MemBlockDev>::running_transaction_credits(
        dev.system.as_ref().unwrap(),
        revoke_records_per_block,
    )
    .unwrap()
}

/// Finds the metadata block count whose buffer credit cost is `target`.
fn metadata_costing(dev: &Jbd2Dev<MemBlockDev>, target: usize) -> usize {
    (1..=target)
        .find(|blocks| {
            dev.transaction_credit_cost(TransactionCredits::from(*blocks))
                .unwrap()
                == target
        })
        .expect("some metadata block count costs exactly the target")
}

#[test]
fn a_handle_that_exactly_fills_the_running_transaction_does_not_commit_it() {
    let mut dev = journaled();
    dev.write_blocks(&vec![0x11; BLOCK_SIZE], AbsoluteBN::new(10), 1, true)
        .expect("queue metadata update");
    let sequence = dev.journal_sequence().unwrap();
    let remaining = dev.journal_transaction_capacity().unwrap() - running_credits(&dev);
    let blocks = metadata_costing(&dev, remaining);

    dev.with_transaction_handle(blocks, |_| Ok(()))
        .expect("the handle fits beside the running updates");

    assert_eq!(dev.journal_sequence(), Some(sequence));
    assert_eq!(
        dev.system
            .as_ref()
            .unwrap()
            .running_transaction
            .updates
            .len(),
        1
    );
}

#[test]
fn a_restart_inside_an_open_handle_is_refused() {
    let mut dev = journaled();
    let error = dev
        .with_transaction_handle(1, |dev| {
            dev.restart_transaction(TransactionCredits::from(1), |_| Ok(()))
        })
        .expect_err("a restart needs the old handle to have ended");
    assert_eq!(
        error.context(),
        operation("jbd2:restart_with_active_handle")
    );
}

#[test]
fn a_reservation_inside_an_open_handle_is_refused() {
    let mut dev = journaled();
    let error = dev
        .with_transaction_handle(1, |dev| {
            dev.with_transaction_reservation(
                TransactionCredits::from(1),
                TransactionCredits::from(1),
                |_| Ok(()),
            )
            .map(|_| ())
        })
        .expect_err("a reservation may not nest in a handle");
    assert_eq!(error.context(), operation("jbd2:nested_reserved_handle"));
    assert!(dev.reserved_handles.is_empty());
}

#[test]
fn a_reserved_start_inside_an_open_handle_is_refused() {
    let mut dev = journaled();
    let ((), reserved) = dev
        .with_transaction_reservation(
            TransactionCredits::from(1),
            TransactionCredits::from(1),
            |_| Ok(()),
        )
        .expect("reserve a handle");
    let error = dev
        .with_transaction_handle(1, |dev| dev.with_reserved_transaction(reserved, |_| Ok(())))
        .expect_err("a reserved start may not nest in a handle");
    assert_eq!(
        error.context(),
        operation("jbd2:start_reserved_with_active_handle")
    );
}

/// Returns the metadata block counts of a handle and of the largest
/// reservation that together cost exactly one full transaction.
fn filling_handle_and_reservation(dev: &Jbd2Dev<MemBlockDev>) -> (usize, usize) {
    let capacity = dev.journal_transaction_capacity().unwrap();
    let reserved = capacity / 2;
    (
        metadata_costing(dev, capacity - reserved),
        metadata_costing(dev, reserved),
    )
}

#[test]
fn a_reservation_may_fill_the_transaction_but_not_pass_it() {
    let mut dev = journaled();
    let (requested, reserved) = filling_handle_and_reservation(&dev);

    let error = dev
        .with_transaction_reservation(
            TransactionCredits::from(requested + 1),
            TransactionCredits::from(reserved),
            |_| Ok(()),
        )
        .expect_err("the handle and reservation pass the transaction capacity");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::NoSpace);
    assert_eq!(error.context(), operation("jbd2:handle_credits"));
    assert!(dev.reserved_handles.is_empty());

    let ((), reserved) = dev
        .with_transaction_reservation(
            TransactionCredits::from(requested),
            TransactionCredits::from(reserved),
            |_| Ok(()),
        )
        .expect("the handle and reservation exactly fill the transaction");
    dev.free_reserved_transaction(reserved).unwrap();
}

#[test]
fn a_reserved_start_may_exactly_fill_the_running_transaction() {
    let mut dev = journaled();
    let (requested, reserved) = filling_handle_and_reservation(&dev);
    let capacity = dev.journal_transaction_capacity().unwrap();
    let ((), reserved) = dev
        .with_transaction_reservation(
            TransactionCredits::from(requested),
            TransactionCredits::from(reserved),
            |dev| {
                let blocks = u32::try_from(requested).unwrap();
                let image = vec![0x11; requested * BLOCK_SIZE];
                dev.write_blocks(&image, AbsoluteBN::new(10), blocks, true)
            },
        )
        .expect("reserve a handle beside the updates");
    let reserved_cost = dev.reserved_buffer_credits().unwrap();
    assert_eq!(running_credits(&dev) + reserved_cost, capacity);

    dev.with_reserved_transaction(reserved, |_| Ok(()))
        .expect("the reserved credits exactly fill the transaction");
}
