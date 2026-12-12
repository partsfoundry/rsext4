//! Gathers the log blocks of one journal commit and writes each physically
//! contiguous run of them in one device write.
//!
//! A commit writes its revoke, descriptor and payload blocks to consecutive
//! journal records, and the journal inode usually maps consecutive records to
//! consecutive device blocks. Writing them one block per call costs a device
//! request each; a run costs one, up to [`MAX_BUFFERED_WRITE_BLOCKS`] blocks.
//! The device sees the same blocks with the same bytes, in the same order, and
//! the commit's flushes stay where they were: the caller writes the pending run
//! before every flush and before every other write the commit makes.

use alloc::vec::Vec;

use crate::{
    blockdev::{FilesystemBlockIo, MAX_BUFFERED_WRITE_BLOCKS},
    bmalloc::AbsoluteBN,
    error::{Ext4Error, Ext4Result},
    jbd2::{JournalMap, jbdstruct::JBD2DEVSYSTEM},
};

/// Log blocks waiting to be written as one run starting at `first`.
pub(crate) struct LogRun {
    first: AbsoluteBN,
    blocks: u32,
    buffer: Vec<u8>,
}

impl LogRun {
    pub(crate) const fn new() -> Self {
        Self {
            first: AbsoluteBN::new(0),
            blocks: 0,
            buffer: Vec::new(),
        }
    }

    /// Queues `data`, one filesystem block, for device block `block`. The
    /// pending run is written first when `block` does not follow it on the
    /// device or the run already holds [`MAX_BUFFERED_WRITE_BLOCKS`] blocks.
    pub(crate) fn push<D: FilesystemBlockIo>(
        &mut self,
        block_dev: &mut D,
        block: AbsoluteBN,
        data: &[u8],
    ) -> Ext4Result<()> {
        if self.blocks != 0 && !self.extends_to(block) {
            self.write(block_dev)?;
        }
        if self.blocks == 0 {
            self.first = block;
        }
        self.buffer
            .try_reserve(data.len())
            .map_err(|_| Ext4Error::no_memory().with_operation("jbd2:log_run"))?;
        self.buffer.extend_from_slice(data);
        self.blocks += 1;
        Ok(())
    }

    /// Whether `block` can join the pending run: it is the next device block
    /// and the run has room for it.
    fn extends_to(&self, block: AbsoluteBN) -> bool {
        (self.blocks as usize) < MAX_BUFFERED_WRITE_BLOCKS
            && self.first.raw().checked_add(u64::from(self.blocks)) == Some(block.raw())
    }

    /// Writes the pending run, if any, in one device write and empties it.
    pub(crate) fn write<D: FilesystemBlockIo>(&mut self, block_dev: &mut D) -> Ext4Result<()> {
        if self.blocks == 0 {
            return Ok(());
        }
        let result = block_dev.write(&self.buffer, self.first, self.blocks);
        self.buffer.clear();
        self.blocks = 0;
        result
    }
}

impl JBD2DEVSYSTEM {
    /// Allocates the next log record as
    /// [`JBD2DEVSYSTEM::set_next_log_block_with_mapping`] does, first writing
    /// the pending run when that allocation writes the journal superblock, so
    /// the superblock reaches the device after the blocks queued before it.
    pub(crate) fn next_log_block_after_run<D: FilesystemBlockIo>(
        &mut self,
        block_dev: &mut D,
        journal_map: &JournalMap,
        run: &mut LogRun,
    ) -> Ext4Result<AbsoluteBN> {
        if self.jbd2_super_block.s_start == 0 {
            run.write(block_dev)?;
        }
        self.set_next_log_block_with_mapping(block_dev, journal_map)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::*;

    const BLOCK: usize = 1024;

    /// Records every device write as (first block, block count, bytes).
    #[derive(Default)]
    struct WriteLog {
        writes: Vec<(u64, u32, Vec<u8>)>,
        refuse: bool,
    }

    impl FilesystemBlockIo for WriteLog {
        fn block_size(&self) -> usize {
            BLOCK
        }

        fn read(&mut self, _buffer: &mut [u8], _block: AbsoluteBN, _count: u32) -> Ext4Result<()> {
            Err(Ext4Error::io())
        }

        fn write(&mut self, buffer: &[u8], block: AbsoluteBN, count: u32) -> Ext4Result<()> {
            if self.refuse {
                return Err(Ext4Error::io());
            }
            assert_eq!(buffer.len(), count as usize * BLOCK);
            self.writes.push((block.raw(), count, buffer.to_vec()));
            Ok(())
        }

        fn write_with_flags(
            &mut self,
            buffer: &[u8],
            block: AbsoluteBN,
            count: u32,
            _flags: crate::io::WriteFlags,
        ) -> Ext4Result<()> {
            self.write(buffer, block, count)
        }

        fn flush(&mut self) -> Ext4Result<()> {
            Ok(())
        }
    }

    fn block(fill: u8) -> Vec<u8> {
        vec![fill; BLOCK]
    }

    #[test]
    fn consecutive_blocks_go_out_in_one_write_in_order() {
        let mut device = WriteLog::default();
        let mut run = LogRun::new();
        for (offset, fill) in [1u8, 2, 3].into_iter().enumerate() {
            run.push(
                &mut device,
                AbsoluteBN::new(40 + offset as u64),
                &block(fill),
            )
            .unwrap();
        }
        assert!(
            device.writes.is_empty(),
            "nothing is written before the run ends"
        );
        run.write(&mut device).unwrap();
        let mut expected = block(1);
        expected.extend(block(2));
        expected.extend(block(3));
        assert_eq!(device.writes, vec![(40, 3, expected)]);
    }

    #[test]
    fn a_gap_on_the_device_ends_the_run() {
        let mut device = WriteLog::default();
        let mut run = LogRun::new();
        run.push(&mut device, AbsoluteBN::new(9), &block(1))
            .unwrap();
        run.push(&mut device, AbsoluteBN::new(2), &block(2))
            .unwrap();
        run.push(&mut device, AbsoluteBN::new(3), &block(3))
            .unwrap();
        run.write(&mut device).unwrap();
        let mut second = block(2);
        second.extend(block(3));
        assert_eq!(device.writes, vec![(9, 1, block(1)), (2, 2, second)]);
    }

    #[test]
    fn a_run_holds_at_most_the_buffered_write_limit() {
        let mut device = WriteLog::default();
        let mut run = LogRun::new();
        let total = MAX_BUFFERED_WRITE_BLOCKS + 1;
        for index in 0..total {
            run.push(
                &mut device,
                AbsoluteBN::new(index as u64),
                &block(index as u8),
            )
            .unwrap();
        }
        run.write(&mut device).unwrap();
        let counts: Vec<(u64, u32)> = device
            .writes
            .iter()
            .map(|(first, count, _)| (*first, *count))
            .collect();
        assert_eq!(
            counts,
            vec![
                (0, MAX_BUFFERED_WRITE_BLOCKS as u32),
                (MAX_BUFFERED_WRITE_BLOCKS as u64, 1)
            ]
        );
        let bytes: Vec<u8> = device
            .writes
            .iter()
            .flat_map(|(_, _, bytes)| bytes.iter().copied())
            .collect();
        let expected: Vec<u8> = (0..total).flat_map(|index| block(index as u8)).collect();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn writing_an_empty_run_writes_nothing() {
        let mut device = WriteLog {
            refuse: true,
            ..WriteLog::default()
        };
        LogRun::new().write(&mut device).unwrap();
    }

    #[test]
    fn a_refused_write_empties_the_run_and_returns_the_error() {
        let mut device = WriteLog {
            refuse: true,
            ..WriteLog::default()
        };
        let mut run = LogRun::new();
        run.push(&mut device, AbsoluteBN::new(5), &block(1))
            .unwrap();
        assert!(run.write(&mut device).is_err());
        device.refuse = false;
        run.push(&mut device, AbsoluteBN::new(7), &block(2))
            .unwrap();
        run.write(&mut device).unwrap();
        assert_eq!(device.writes, vec![(7, 1, block(2))]);
    }
}
