//! The journal inode's device blocks, looked up on demand.
//!
//! JBD2 addresses a log block by its logical position: replay, commit and
//! checkpoint translate that position to a device block on every read and
//! write. Holding one entry per journal block costs memory in proportion to
//! the journal's size, which the image chooses, and holding one entry per run
//! does too, since a block-mapped journal, as `mke2fs -t ext3` formats it, has
//! an indirect block among its data blocks after every `block_size / 4` of
//! them. So this map keeps the journal inode itself and translates a logical
//! block through the inode's extent tree or indirect blocks when it is asked,
//! as Linux's `jbd2_journal_bmap` does through `bmap`. It remembers the last
//! run it found, and the journal is written and replayed in order, so a
//! lookup reads the tree about once per run.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    blockdev::{FilesystemBlockIo, MetadataBlockRead},
    bmalloc::{AbsoluteBN, InodeNumber},
    disknode::Ext4Inode,
    error::{Ext4Error, Ext4Result},
    ext4::{BlockMapContext, SystemZoneMap},
    extents_tree::ExtentRun,
    indirect::resolve_legacy_run_with_reader,
    loopfile::MappedBlockWalk,
    superblock::Ext4Superblock,
};

/// The device blocks of a journal inode, by logical block.
///
/// A map from [`Self::empty`] has no explicit mapping: the journal's logical
/// block `n` is the device block `n` blocks past the journal's start, as
/// [`Jbd2Dev::set_journal_superblock`] installs it. A map from
/// [`Self::from_inode`] covers logical blocks `0..len()` of the journal inode,
/// which the mount has walked once and found without a hole.
///
/// [`Jbd2Dev::set_journal_superblock`]: crate::blockdev::Jbd2Dev::set_journal_superblock
#[derive(Debug)]
pub(crate) struct JournalMap {
    layout: Layout,
    blocks: usize,
    cache: RunCache,
}

#[derive(Clone, Debug)]
enum Layout {
    /// Addressed from the journal's start.
    Implicit,
    /// The journal inode, looked up through its block map. Boxed: the
    /// superblock and inode it carries make it far larger than the others.
    Inode(alloc::boxed::Box<JournalInode>),
    /// Runs given whole, for tests that install a journal without an inode.
    #[cfg(test)]
    Runs(alloc::vec::Vec<ExtentRun>),
}

/// What a lookup needs of the mounted filesystem: its superblock for the
/// block size, the checksum seed and the device bounds, and the inode.
#[derive(Clone, Debug)]
struct JournalInode {
    superblock: Ext4Superblock,
    /// Empty: the mount checked the journal's blocks against the system zones
    /// when it walked them, and a lookup only repeats the walk.
    zones: SystemZoneMap,
    number: InodeNumber,
    inode: Ext4Inode,
    first: AbsoluteBN,
}

impl JournalMap {
    /// A journal with no explicit block mapping, addressed from its start.
    pub(crate) fn empty() -> Self {
        Self::with_layout(Layout::Implicit, 0)
    }

    /// The journal inode `inode`, numbered `number`, whose first `blocks`
    /// logical blocks the caller has walked and found mapped without a hole,
    /// the first at `first`.
    pub(crate) fn from_inode(
        superblock: &Ext4Superblock,
        number: InodeNumber,
        inode: &Ext4Inode,
        blocks: usize,
        first: AbsoluteBN,
    ) -> Self {
        Self::with_layout(
            Layout::Inode(alloc::boxed::Box::new(JournalInode {
                superblock: *superblock,
                zones: SystemZoneMap::default(),
                number,
                inode: *inode,
                first,
            })),
            blocks,
        )
    }

    fn with_layout(layout: Layout, blocks: usize) -> Self {
        Self {
            layout,
            blocks,
            cache: RunCache::default(),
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
        match &self.layout {
            Layout::Implicit => None,
            Layout::Inode(journal) => Some(journal.first),
            #[cfg(test)]
            Layout::Runs(runs) => runs.first().map(|run| run.physical_start),
        }
    }

    /// The journal inode's number, if the map has one.
    pub(crate) fn inode_number(&self) -> Option<InodeNumber> {
        match &self.layout {
            Layout::Inode(journal) => Some(journal.number),
            _ => None,
        }
    }

    /// Returns the device block of `logical`, reading the journal inode's
    /// block map from `device` when the last run found does not hold it, or
    /// [`Self::empty`]'s implicit mapping from `start_block`.
    pub(crate) fn physical<D: FilesystemBlockIo>(
        &self,
        device: &mut D,
        start_block: AbsoluteBN,
        logical: u32,
    ) -> Ext4Result<AbsoluteBN> {
        if let Layout::Implicit = self.layout {
            return start_block.checked_add(logical);
        }
        let run = self.run_at(device, logical)?;
        run.physical_start.checked_add(logical - run.logical_start)
    }

    /// The run of physically contiguous blocks that holds `logical`.
    pub(crate) fn run_at<D: FilesystemBlockIo>(
        &self,
        device: &mut D,
        logical: u32,
    ) -> Ext4Result<ExtentRun> {
        if logical as usize >= self.blocks {
            return Err(Ext4Error::corrupted().with_operation("journal:logical_range"));
        }
        if let Some(run) = self.cache.get(logical) {
            return Ok(run);
        }
        let run = match &self.layout {
            Layout::Implicit => {
                return Err(Ext4Error::corrupted().with_operation("journal:logical_range"));
            }
            Layout::Inode(journal) => journal.run_at(device, logical, self.blocks as u64)?,
            #[cfg(test)]
            Layout::Runs(runs) => {
                let after = runs.partition_point(|run| run.logical_start <= logical);
                let run = after
                    .checked_sub(1)
                    .and_then(|index| runs.get(index))
                    .ok_or_else(Ext4Error::corrupted)?;
                if logical - run.logical_start >= run.len {
                    return Err(Ext4Error::corrupted().with_operation("journal:logical_range"));
                }
                *run
            }
        };
        self.cache.set(run);
        Ok(run)
    }

    /// Whether this map sends each block of `run` to the device block `run`
    /// names, as it must when `run` comes from a later walk of the same
    /// journal, such as the one after replay.
    pub(crate) fn agrees_with<D: FilesystemBlockIo>(
        &self,
        device: &mut D,
        run: ExtentRun,
    ) -> Ext4Result<bool> {
        let end = u64::from(run.logical_start) + u64::from(run.len);
        let mut logical = run.logical_start;
        while u64::from(logical) < end {
            if logical as usize >= self.blocks {
                return Ok(false);
            }
            let mine = self.run_at(device, logical)?;
            let offset = logical - run.logical_start;
            let expected = run.physical_start.checked_add(offset)?;
            if mine
                .physical_start
                .checked_add(logical - mine.logical_start)?
                != expected
            {
                return Ok(false);
            }
            logical = mine.logical_start + mine.len;
        }
        Ok(true)
    }

    /// A map of the given runs, for tests that install a journal without a
    /// mounted inode. The runs must follow each other with no hole.
    #[cfg(test)]
    pub(crate) fn from_runs(runs: &[ExtentRun]) -> Self {
        let blocks = runs.iter().map(|run| run.len as usize).sum();
        Self::with_layout(Layout::Runs(runs.to_vec()), blocks)
    }

    /// A contiguous mapping, for tests that install a journal without a
    /// mounted inode.
    #[cfg(test)]
    pub(crate) fn contiguous(start: AbsoluteBN, blocks: u32) -> Self {
        Self::from_runs(&[ExtentRun {
            logical_start: 0,
            physical_start: start,
            len: blocks,
        }])
    }
}

impl Clone for JournalMap {
    fn clone(&self) -> Self {
        Self {
            layout: self.layout.clone(),
            blocks: self.blocks,
            cache: self.cache.clone(),
        }
    }
}

impl JournalInode {
    /// The run that starts at `logical` and ends before `blocks`, from the
    /// inode's extent tree or indirect blocks on `device`.
    fn run_at<D: FilesystemBlockIo>(
        &self,
        device: &mut D,
        logical: u32,
        blocks: u64,
    ) -> Ext4Result<ExtentRun> {
        let context = BlockMapContext {
            superblock: &self.superblock,
            system_zones: &self.zones,
        };
        let mut reader = DeviceBlocks::new(device, self.superblock.block_size() as usize)?;
        let mut inode = self.inode;
        let run =
            if inode.uses_extents() {
                MappedBlockWalk::starting_at(&self.superblock, &inode, u64::from(logical))?
                    .next_run(context, &mut reader, self.number, &mut inode)?
            } else {
                resolve_legacy_run_with_reader(
                    context,
                    &mut reader,
                    self.number,
                    &inode,
                    logical,
                    blocks,
                )?
            };
        let run = run
            .filter(|run| run.logical_start == logical)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("journal:hole"))?;
        let room = blocks - u64::from(logical);
        Ok(ExtentRun {
            len: run.len.min(u32::try_from(room).unwrap_or(u32::MAX)),
            ..run
        })
    }
}

/// The last run a lookup found.
///
/// A lookup runs while its caller holds the device it reads exclusively, so
/// two lookups never race; the cache is atomic only so that the map, and the
/// device that owns it, stay shareable between threads.
#[derive(Debug, Default)]
struct RunCache {
    /// The run's first logical block in the high half and its length in the
    /// low half; a length of zero is no run.
    span: AtomicU64,
    physical: AtomicU64,
}

impl RunCache {
    fn get(&self, logical: u32) -> Option<ExtentRun> {
        let span = self.span.load(Ordering::Acquire);
        let physical = self.physical.load(Ordering::Acquire);
        if self.span.load(Ordering::Acquire) != span {
            return None;
        }
        let run = ExtentRun {
            logical_start: (span >> 32) as u32,
            physical_start: AbsoluteBN::new(physical),
            len: span as u32,
        };
        let offset = logical.checked_sub(run.logical_start)?;
        (offset < run.len).then_some(run)
    }

    fn set(&self, run: ExtentRun) {
        self.span.store(0, Ordering::Release);
        self.physical
            .store(run.physical_start.raw(), Ordering::Release);
        self.span.store(
            (u64::from(run.logical_start) << 32) | u64::from(run.len),
            Ordering::Release,
        );
    }
}

impl Clone for RunCache {
    fn clone(&self) -> Self {
        Self {
            span: AtomicU64::new(self.span.load(Ordering::Acquire)),
            physical: AtomicU64::new(self.physical.load(Ordering::Acquire)),
        }
    }
}

/// Reads the journal inode's tree blocks straight from the device, one block
/// at a time, for a lookup.
struct DeviceBlocks<'d, D> {
    device: &'d mut D,
    buffer: alloc::vec::Vec<u8>,
}

impl<'d, D: FilesystemBlockIo> DeviceBlocks<'d, D> {
    fn new(device: &'d mut D, block_size: usize) -> Ext4Result<Self> {
        let mut buffer = alloc::vec::Vec::new();
        buffer
            .try_reserve_exact(block_size)
            .map_err(|_| Ext4Error::no_memory().with_operation("journal:map"))?;
        buffer.resize(block_size, 0);
        Ok(Self { device, buffer })
    }
}

impl<D: FilesystemBlockIo> MetadataBlockRead for DeviceBlocks<'_, D> {
    fn total_blocks(&self) -> u64 {
        // The superblock's count bounds every block the walk follows.
        u64::MAX
    }

    fn with_block<T>(
        &mut self,
        block: AbsoluteBN,
        inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        self.device.read(&mut self.buffer, block, 1)?;
        inspect(&self.buffer)
    }
}

#[cfg(test)]
mod tests;
