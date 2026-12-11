//! The journal inode's device blocks, kept as the runs they occupy.
//!
//! JBD2 addresses a log block by its logical position: replay, commit and
//! checkpoint translate that position to a device block on every read and
//! write. Holding one entry per journal block costs memory in proportion to
//! the journal's size, which the image chooses, so this map holds the runs
//! instead. A journal formatted by `mke2fs` is one contiguous run; a journal
//! fragmented into more than [`MAX_JOURNAL_EXTENTS`] runs is refused as
//! corrupt rather than mapped.

use alloc::vec::Vec;

use crate::{
    bmalloc::AbsoluteBN,
    config::MAX_JOURNAL_EXTENTS,
    error::{Ext4Error, Ext4Result},
    extents_tree::ExtentRun,
};

/// The device blocks of a journal inode, ordered by logical block.
///
/// The runs are contiguous in logical order and together cover logical blocks
/// `0..len()`. A map holding no runs means the journal has no explicit
/// mapping: its logical block `n` is the device block `n` blocks past the
/// journal's start, as [`Jbd2Dev::set_journal_superblock`] installs it.
///
/// [`Jbd2Dev::set_journal_superblock`]: crate::blockdev::Jbd2Dev::set_journal_superblock
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct JournalMap {
    runs: Vec<ExtentRun>,
    blocks: usize,
}

impl JournalMap {
    /// A journal with no explicit block mapping, addressed from its start.
    pub(crate) fn empty() -> Self {
        Self {
            runs: Vec::new(),
            blocks: 0,
        }
    }

    /// Whether the journal has no explicit mapping.
    pub(crate) fn is_empty(&self) -> bool {
        self.blocks == 0
    }

    /// The number of logical blocks the journal inode maps.
    pub(crate) fn len(&self) -> usize {
        self.blocks
    }

    /// The device block of the journal's first logical block.
    pub(crate) fn first_block(&self) -> Option<AbsoluteBN> {
        self.runs.first().map(|run| run.physical_start)
    }

    /// The runs of the mapping, in logical order.
    pub(crate) fn runs(&self) -> &[ExtentRun] {
        &self.runs
    }

    /// Returns the device block of `logical`, or [`Self::empty`]'s implicit
    /// mapping from `start_block` when the journal has no explicit runs.
    pub(crate) fn physical(&self, start_block: AbsoluteBN, logical: u32) -> Ext4Result<AbsoluteBN> {
        if self.runs.is_empty() {
            return start_block.checked_add(logical);
        }
        let after = self
            .runs
            .partition_point(|run| run.logical_start <= logical);
        let run = after
            .checked_sub(1)
            .and_then(|index| self.runs.get(index))
            .ok_or_else(Ext4Error::corrupted)?;
        let offset = logical
            .checked_sub(run.logical_start)
            .ok_or_else(Ext4Error::corrupted)?;
        if offset >= run.len {
            return Err(Ext4Error::corrupted().with_operation("journal:logical_range"));
        }
        run.physical_start.checked_add(offset)
    }

    /// Copies the mapping, failing instead of aborting when memory runs out.
    pub(crate) fn try_clone(&self) -> Ext4Result<Self> {
        let mut runs = Vec::new();
        runs.try_reserve_exact(self.runs.len())
            .map_err(|_| Ext4Error::no_memory().with_operation("journal:map"))?;
        runs.extend_from_slice(&self.runs);
        Ok(Self {
            runs,
            blocks: self.blocks,
        })
    }

    /// A contiguous mapping, for tests that install a journal without a
    /// mounted extent tree.
    #[cfg(test)]
    pub(crate) fn contiguous(start: AbsoluteBN, blocks: u32) -> Self {
        Self {
            runs: alloc::vec![ExtentRun {
                logical_start: 0,
                physical_start: start,
                len: blocks,
            }],
            blocks: blocks as usize,
        }
    }
}

/// Builds a [`JournalMap`] from an inode walk, refusing a hole, a device block
/// named twice, and more runs than [`MAX_JOURNAL_EXTENTS`].
pub(crate) struct JournalMapBuilder {
    runs: Vec<ExtentRun>,
    blocks: u64,
}

impl JournalMapBuilder {
    pub(crate) fn new() -> Self {
        Self {
            runs: Vec::new(),
            blocks: 0,
        }
    }

    /// Adds the next run of the journal's blocks.
    ///
    /// A run that continues the previous one on the device is folded into it,
    /// so a block-mapped journal's one-block runs cost one entry per physically
    /// contiguous sequence. The check against every earlier run keeps a block
    /// from being named twice, as replay must never alias two logical blocks
    /// onto one device block.
    pub(crate) fn push_run(&mut self, run: ExtentRun) -> Ext4Result<()> {
        if run.len == 0 {
            return Err(Ext4Error::corrupted().with_operation("journal:empty_run"));
        }
        if u64::from(run.logical_start) != self.blocks {
            return Err(Ext4Error::corrupted().with_operation("journal:hole"));
        }
        let start = run.physical_start.raw();
        let end = start
            .checked_add(u64::from(run.len))
            .ok_or_else(Ext4Error::overflow)?;
        for existing in &self.runs {
            let existing_end = existing
                .physical_start
                .raw()
                .checked_add(u64::from(existing.len))
                .ok_or_else(Ext4Error::overflow)?;
            if start < existing_end && existing.physical_start.raw() < end {
                return Err(Ext4Error::corrupted().with_operation("journal:duplicate_block"));
            }
        }
        self.blocks = self
            .blocks
            .checked_add(u64::from(run.len))
            .ok_or_else(Ext4Error::overflow)?;
        if let Some(last) = self.runs.last_mut() {
            let last_end = last
                .physical_start
                .raw()
                .checked_add(u64::from(last.len))
                .ok_or_else(Ext4Error::overflow)?;
            if let Some(merged) = last.len.checked_add(run.len)
                && last_end == start
            {
                last.len = merged;
                return Ok(());
            }
        }
        if self.runs.len() >= MAX_JOURNAL_EXTENTS {
            return Err(Ext4Error::corrupted().with_operation("journal:extents"));
        }
        self.runs
            .try_reserve(1)
            .map_err(|_| Ext4Error::no_memory().with_operation("journal:map"))?;
        self.runs.push(run);
        Ok(())
    }

    /// Finishes the mapping, which covers every block pushed.
    pub(crate) fn finish(self) -> Ext4Result<JournalMap> {
        Ok(JournalMap {
            runs: self.runs,
            blocks: usize::try_from(self.blocks).map_err(|_| Ext4Error::overflow())?,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    fn run(logical_start: u32, physical_start: u64, len: u32) -> ExtentRun {
        ExtentRun {
            logical_start,
            physical_start: AbsoluteBN::new(physical_start),
            len,
        }
    }

    fn operation(error: &Ext4Error) -> Option<&'static str> {
        match error.context() {
            Some(crate::error::ErrorContext::Operation { op }) => Some(op),
            _ => None,
        }
    }

    fn map(runs: &[ExtentRun]) -> Ext4Result<JournalMap> {
        let mut builder = JournalMapBuilder::new();
        for &run in runs {
            builder.push_run(run)?;
        }
        builder.finish()
    }

    #[test]
    fn translation_crosses_run_boundaries() {
        let map = map(&[run(0, 40, 4), run(4, 100, 2), run(6, 7, 3)]).unwrap();
        assert!(!map.is_empty());
        assert_eq!(map.len(), 9);
        assert_eq!(map.runs(), &[run(0, 40, 4), run(4, 100, 2), run(6, 7, 3)]);
        let start = AbsoluteBN::new(999);
        for (logical, physical) in [(0, 40), (3, 43), (4, 100), (5, 101), (6, 7), (8, 9)] {
            assert_eq!(
                map.physical(start, logical).unwrap(),
                AbsoluteBN::new(physical),
                "logical block {logical}"
            );
        }
        assert!(map.physical(start, 9).is_err());
    }

    #[test]
    fn a_run_continuing_the_last_physically_is_folded_in() {
        let map = map(&[run(0, 40, 4), run(4, 44, 3), run(7, 100, 1)]).unwrap();
        assert_eq!(map.runs(), &[run(0, 40, 7), run(7, 100, 1)]);
        assert_eq!(map.len(), 8);
        assert_eq!(
            map.physical(AbsoluteBN::new(0), 6).unwrap(),
            AbsoluteBN::new(46)
        );
    }

    #[test]
    fn a_block_mapped_journal_folds_its_single_block_runs() {
        let runs: Vec<ExtentRun> = (0..500)
            .map(|logical| run(logical, 1000 + u64::from(logical), 1))
            .collect();
        let map = map(&runs).unwrap();
        assert_eq!(map.runs(), &[run(0, 1000, 500)]);
        assert_eq!(map.len(), 500);
    }

    #[test]
    fn physically_adjacent_runs_are_not_a_duplicate() {
        let map = map(&[run(0, 60, 4), run(4, 56, 4)]).unwrap();
        assert_eq!(map.runs(), &[run(0, 60, 4), run(4, 56, 4)]);
        assert_eq!(
            map.physical(AbsoluteBN::new(0), 7).unwrap(),
            AbsoluteBN::new(59)
        );
    }

    #[test]
    fn a_zero_length_run_is_refused() {
        let error = map(&[run(0, 40, 0)]).unwrap_err();
        assert_eq!(
            operation(&error),
            Some("journal:empty_run"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_physical_end_that_overflows_is_refused() {
        let error = map(&[run(0, u64::MAX, 2)]).unwrap_err();
        assert_eq!(error.kind(), crate::Ext4ErrorKind::Overflow);
    }

    #[test]
    fn a_hole_is_refused() {
        let error = map(&[run(0, 40, 4), run(5, 100, 1)]).unwrap_err();
        assert_eq!(
            operation(&error),
            Some("journal:hole"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_device_block_named_twice_is_refused() {
        let error = map(&[run(0, 40, 4), run(4, 43, 2)]).unwrap_err();
        assert_eq!(
            operation(&error),
            Some("journal:duplicate_block"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_run_past_the_run_bound_is_refused() {
        let mut builder = JournalMapBuilder::new();
        for index in 0..MAX_JOURNAL_EXTENTS {
            let offset = index as u64 * 2;
            builder
                .push_run(run(index as u32, 100 + offset, 1))
                .unwrap();
        }
        let error = builder
            .push_run(run(MAX_JOURNAL_EXTENTS as u32, 200_000, 1))
            .unwrap_err();
        assert_eq!(
            operation(&error),
            Some("journal:extents"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_contiguous_map_addresses_from_its_first_run() {
        let map = JournalMap::contiguous(AbsoluteBN::new(40), 4);
        assert_eq!(map.len(), 4);
        assert_eq!(map.first_block(), Some(AbsoluteBN::new(40)));
        assert_eq!(map.runs(), &[run(0, 40, 4)]);
        assert_eq!(
            map.physical(AbsoluteBN::new(999), 3).unwrap(),
            AbsoluteBN::new(43)
        );
        assert!(map.physical(AbsoluteBN::new(999), 4).is_err());
    }

    #[test]
    fn an_empty_map_addresses_from_the_journal_start() {
        let map = JournalMap::empty();
        assert!(map.is_empty());
        assert_eq!(map.len(), 0);
        assert_eq!(map.first_block(), None);
        assert_eq!(
            map.physical(AbsoluteBN::new(40), 3).unwrap(),
            AbsoluteBN::new(43)
        );
    }
}
