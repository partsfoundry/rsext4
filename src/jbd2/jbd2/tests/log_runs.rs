//! Tests that a commit's log blocks reach the device in ring order, with the
//! bytes each record holds, whether they go out in one write or several.

use super::*;

/// One thing the device saw: a block written, or a flush.
#[derive(Debug, Eq, PartialEq)]
enum Event {
    Block(u64, Vec<u8>),
    Flush,
}

/// Records every block written, one event per block in device order, and
/// every flush, and counts the write calls that carried them.
struct EventIo {
    blocks: Vec<u8>,
    events: Vec<Event>,
    write_calls: usize,
}

impl EventIo {
    fn new() -> Self {
        Self {
            blocks: vec![0; 1024 * BLOCK_SIZE],
            events: Vec::new(),
            write_calls: 0,
        }
    }

    /// The write calls made before the first flush.
    fn writes_before_flush(&self) -> Vec<u64> {
        self.events
            .iter()
            .take_while(|event| **event != Event::Flush)
            .map(|event| match event {
                Event::Block(block, _) => *block,
                Event::Flush => unreachable!(),
            })
            .collect()
    }
}

impl FilesystemBlockIo for EventIo {
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn read(&mut self, buffer: &mut [u8], block: AbsoluteBN, _count: u32) -> Ext4Result<()> {
        let start = block.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(&self.blocks[start..start + buffer.len()]);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], block: AbsoluteBN, count: u32) -> Ext4Result<()> {
        assert_eq!(buffer.len(), count as usize * BLOCK_SIZE);
        self.write_calls += 1;
        for (offset, bytes) in buffer.chunks(BLOCK_SIZE).enumerate() {
            self.events
                .push(Event::Block(block.raw() + offset as u64, bytes.to_vec()));
        }
        let start = block.as_usize()? * BLOCK_SIZE;
        self.blocks[start..start + buffer.len()].copy_from_slice(buffer);
        Ok(())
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
        self.events.push(Event::Flush);
        Ok(())
    }
}

/// A transaction of `updates` payload blocks, each filled with its own byte,
/// and one revoked block, ready to commit from relative record `head`.
fn committing(updates: usize, head: u32) -> JBD2DEVSYSTEM {
    let mut system = transaction_system(Jbd2RunningTransactionPhase::Running);
    system.head = head;
    system.running_transaction.updates = (0..updates)
        .map(|index| {
            Jbd2Update(
                AbsoluteBN::new(HOME_BLOCK + index as u64),
                vec![0x10 + index as u8; BLOCK_SIZE].into_boxed_slice(),
            )
        })
        .collect();
    system.running_transaction.revoked_blocks = vec![AbsoluteBN::new(900)];
    assert!(system.start_committing_transaction().unwrap());
    system
}

fn commit(system: &mut JBD2DEVSYSTEM, io: &mut EventIo, mapping: &JournalMap) {
    let time = Jbd2CommitTimestamp::try_from(Ext4Timestamp { sec: 9, nsec: 0 }).unwrap();
    system
        .write_committing_transaction(io, mapping, time)
        .expect("commit");
}

/// Checks the events against the records a commit of `committing(updates, _)`
/// writes: the revoke record, the descriptor naming every home block in
/// order, each payload with its own bytes, the flush, then the commit block,
/// at the device blocks `blocks` in that order.
fn assert_records(system: &JBD2DEVSYSTEM, io: &EventIo, updates: usize, blocks: &[u64]) {
    assert_eq!(blocks.len(), updates + 3);
    let records: Vec<(u64, &[u8])> = io
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Block(block, bytes) => Some((*block, bytes.as_slice())),
            Event::Flush => None,
        })
        .collect();
    let written: Vec<u64> = records.iter().map(|(block, _)| *block).collect();
    assert_eq!(written, blocks, "every record lands at its ring position");
    let flush = io
        .events
        .iter()
        .position(|event| *event == Event::Flush)
        .expect("the commit flushes");
    assert_eq!(flush, updates + 2, "the flush follows every log block");

    let revoke = system.parse_revoke_blocks(records[0].1).unwrap();
    assert_eq!(revoke.blocks, vec![AbsoluteBN::new(900)]);
    let ReplayDescriptor::Tagged { tags, .. } = system.parse_replay_tags(records[1].1).unwrap()
    else {
        panic!("the descriptor carries tags");
    };
    let homes: Vec<AbsoluteBN> = tags.iter().map(|tag| tag.block).collect();
    let expected: Vec<AbsoluteBN> = (0..updates)
        .map(|index| AbsoluteBN::new(HOME_BLOCK + index as u64))
        .collect();
    assert_eq!(homes, expected);
    for index in 0..updates {
        assert!(
            records[2 + index]
                .1
                .iter()
                .all(|byte| *byte == 0x10 + index as u8),
            "payload {index} holds its update's bytes"
        );
    }
    let commit = JournalHeaderS::from_disk_bytes(&records[updates + 2].1[..12]);
    assert_eq!(commit.h_blocktype, JBD2_BLOCKTYPE_COMMIT);
}

#[test]
fn contiguous_log_blocks_go_out_in_one_write_before_the_flush() {
    let mut system = committing(5, 1);
    let mut io = EventIo::new();
    commit(&mut system, &mut io, &JournalMap::empty());
    let blocks: Vec<u64> = (1..=8).map(|rel| JOURNAL_START + rel).collect();
    assert_records(&system, &io, 5, &blocks);
    assert_eq!(io.writes_before_flush().len(), 7);
    // The revoke, the descriptor and five payloads in one write, then the
    // commit block.
    assert_eq!(io.write_calls, 2);
}

#[test]
fn a_ring_that_wraps_splits_the_run_and_keeps_the_record_order() {
    // The last relative record is 15 and the first is 1, so the run breaks
    // after record 15.
    let mut system = committing(4, 13);
    let mut io = EventIo::new();
    commit(&mut system, &mut io, &JournalMap::empty());
    let blocks: Vec<u64> = [13, 14, 15, 1, 2, 3, 4]
        .iter()
        .map(|rel| JOURNAL_START + rel)
        .collect();
    assert_records(&system, &io, 4, &blocks);
    assert_eq!(io.write_calls, 3);
}

#[test]
fn a_mapping_that_is_not_contiguous_splits_the_run_where_the_device_blocks_jump() {
    // Relative records 0 to 3 at device blocks 200 to 203, then 4 onward at 500.
    let mut builder = crate::jbd2::JournalMapBuilder::new();
    builder
        .push_run(crate::extents_tree::ExtentRun {
            logical_start: 0,
            physical_start: AbsoluteBN::new(200),
            len: 4,
        })
        .unwrap();
    builder
        .push_run(crate::extents_tree::ExtentRun {
            logical_start: 4,
            physical_start: AbsoluteBN::new(500),
            len: 12,
        })
        .unwrap();
    let mapping = builder.finish().unwrap();
    let mut system = committing(3, 1);
    let mut io = EventIo::new();
    commit(&mut system, &mut io, &mapping);
    assert_records(&system, &io, 3, &[201, 202, 203, 500, 501, 502]);
    assert_eq!(io.write_calls, 3);
}

#[test]
fn a_superblock_write_waits_for_the_blocks_queued_before_it() {
    let mut system = transaction_system(Jbd2RunningTransactionPhase::Running);
    system.jbd2_super_block.s_start = 0;
    system.head = 4;
    let mut io = EventIo::new();
    let mut run = LogRun::new();
    run.push(&mut io, AbsoluteBN::new(300), &[7; BLOCK_SIZE])
        .unwrap();
    let block = system
        .next_log_block_after_run(&mut io, &JournalMap::empty(), &mut run)
        .unwrap();
    assert_eq!(block, AbsoluteBN::new(JOURNAL_START + 4));
    let written: Vec<u64> = io.writes_before_flush();
    assert_eq!(written, vec![300, JOURNAL_START]);
}
