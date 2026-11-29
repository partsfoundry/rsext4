//! Tests that pin which queued updates and revokes a metadata write or a
//! forget keeps, when forgetting detached metadata first closes the open
//! transaction, how bulk reads treat an oversized buffer or a switched-off
//! journal, and how far zeroing a long region reaches.

use super::*;

const FIRST: AbsoluteBN = AbsoluteBN::new(10);
const SECOND: AbsoluteBN = AbsoluteBN::new(11);
const THIRD: AbsoluteBN = AbsoluteBN::new(12);

fn journaled() -> Jbd2Dev<MemBlockDev> {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, MemBlockDev::new(256), true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");
    dev
}

fn queue(dev: &mut Jbd2Dev<MemBlockDev>, block: AbsoluteBN, value: u8) {
    dev.write_blocks(&vec![value; BLOCK_SIZE], block, 1, true)
        .expect("queue metadata update");
}

fn queued_blocks(dev: &Jbd2Dev<MemBlockDev>) -> Vec<AbsoluteBN> {
    let system = dev.system.as_ref().expect("journal state");
    system
        .running_transaction
        .updates
        .iter()
        .map(|update| update.0)
        .collect()
}

fn revoked_blocks(dev: &Jbd2Dev<MemBlockDev>) -> Vec<AbsoluteBN> {
    let system = dev.system.as_ref().expect("journal state");
    system.running_transaction.revoked_blocks.clone()
}

#[test]
fn forgetting_unpublished_metadata_drops_only_its_own_update() {
    let mut dev = journaled();
    queue(&mut dev, FIRST, 0x11);
    queue(&mut dev, SECOND, 0x22);

    dev.forget_unpublished_metadata(FIRST);

    assert_eq!(queued_blocks(&dev), vec![SECOND]);
    dev.read_block(FIRST).expect("read forgotten block");
    assert_eq!(dev.buffer()[0], 0);
    dev.read_block(SECOND).expect("read kept block");
    assert_eq!(dev.buffer()[0], 0x22);
}

#[test]
fn writing_metadata_keeps_the_revokes_of_other_blocks() {
    let mut dev = journaled();
    dev.forget_detached_metadata(SECOND)
        .expect("revoke detached metadata");
    assert_eq!(revoked_blocks(&dev), vec![SECOND]);

    queue(&mut dev, FIRST, 0x11);

    assert_eq!(revoked_blocks(&dev), vec![SECOND]);
    assert_eq!(queued_blocks(&dev), vec![FIRST]);
}

#[test]
fn forgetting_detached_metadata_first_commits_queued_updates() {
    let mut dev = journaled();
    queue(&mut dev, FIRST, 0x11);
    let sequence = dev.journal_sequence().unwrap();

    dev.forget_detached_metadata(SECOND)
        .expect("revoke detached metadata");

    assert_eq!(dev.journal_sequence(), Some(sequence.wrapping_add(1)));
    assert!(queued_blocks(&dev).is_empty());
    assert_eq!(revoked_blocks(&dev), vec![SECOND]);
}

#[test]
fn forgetting_detached_metadata_first_commits_earlier_revokes() {
    let mut dev = journaled();
    dev.forget_detached_metadata(SECOND)
        .expect("revoke the first detached block");
    let sequence = dev.journal_sequence().unwrap();

    dev.forget_detached_metadata(THIRD)
        .expect("revoke the second detached block");

    assert_eq!(dev.journal_sequence(), Some(sequence.wrapping_add(1)));
    assert_eq!(revoked_blocks(&dev), vec![THIRD]);
}

#[test]
fn forgetting_detached_metadata_first_checkpoints_committed_transactions() {
    let mut dev = journaled();
    queue(&mut dev, FIRST, 0x11);
    dev.commit().expect("commit running transaction");
    assert_eq!(
        dev.system.as_ref().unwrap().checkpoint_transactions.len(),
        1
    );

    dev.forget_detached_metadata(SECOND)
        .expect("revoke detached metadata");

    assert!(
        dev.system
            .as_ref()
            .unwrap()
            .checkpoint_transactions
            .is_empty()
    );
    assert_eq!(revoked_blocks(&dev), vec![SECOND]);
}

#[test]
fn a_preview_bulk_read_leaves_the_tail_of_an_oversized_buffer_alone() {
    let mut device = MemBlockDev::new(256);
    device.data[FIRST.as_usize().unwrap() * BLOCK_SIZE] = 0x5a;
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    dev.set_journal_superblock(small_journal_superblock(), AbsoluteBN::new(128))
        .expect("install small journal");

    let output = dev
        .validate_replay(|dev| {
            let mut output = vec![0xee; 2 * BLOCK_SIZE];
            dev.read_blocks(&mut output, FIRST, 1)?;
            Ok(output)
        })
        .expect("read through the replay preview");

    assert_eq!(output[0], 0x5a);
    assert!(output[BLOCK_SIZE..].iter().all(|byte| *byte == 0xee));
}

#[test]
fn a_bulk_read_with_the_journal_off_reads_the_home_block() {
    let mut dev = journaled();
    queue(&mut dev, FIRST, 0x11);
    dev.journal_use = false;

    let mut output = vec![0xee; BLOCK_SIZE];
    dev.read_blocks(&mut output, FIRST, 1)
        .expect("read the home block");

    assert!(output.iter().all(|byte| *byte == 0));
}

#[test]
fn zeroing_a_long_region_stops_at_its_last_block() {
    let blocks = MAX_BUFFERED_WRITE_BLOCKS as u32 + 4;
    let mut device = MemBlockDev::new(256);
    let start = FIRST.as_usize().unwrap() * BLOCK_SIZE;
    device.data[start..start + 2 * blocks as usize * BLOCK_SIZE].fill(0xff);
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, false);

    dev.zero_metadata_blocks(FIRST, blocks)
        .expect("zero the region");

    let mut region = vec![0xee; 2 * blocks as usize * BLOCK_SIZE];
    dev.read_blocks(&mut region, FIRST, 2 * blocks)
        .expect("read the region and what follows");
    let (zeroed, after) = region.split_at(blocks as usize * BLOCK_SIZE);
    assert!(zeroed.iter().all(|byte| *byte == 0));
    assert!(after.iter().all(|byte| *byte == 0xff));
}

#[test]
fn a_journaled_bulk_read_leaves_the_tail_of_an_oversized_buffer_alone() {
    let mut dev = journaled();
    queue(&mut dev, FIRST, 0x11);

    let mut output = vec![0xee; 2 * BLOCK_SIZE];
    dev.read_blocks(&mut output, FIRST, 1)
        .expect("read the pending update");

    assert!(output[..BLOCK_SIZE].iter().all(|byte| *byte == 0x11));
    assert!(output[BLOCK_SIZE..].iter().all(|byte| *byte == 0xee));
}

#[test]
fn forgetting_detached_metadata_with_the_journal_off_records_no_revoke() {
    let mut dev = journaled();
    dev.set_journal_use(false)
        .expect("switch the idle journal off");

    dev.forget_detached_metadata(SECOND)
        .expect("forget detached metadata without a journal");

    assert!(revoked_blocks(&dev).is_empty());
}
