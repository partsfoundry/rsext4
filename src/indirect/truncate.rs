//! Legacy direct/indirect truncate planning and publication.

use alloc::vec::Vec;
use core::mem::size_of;

use super::{
    DIRECT_BLOCKS, DOUBLE_INDIRECT_SLOT, LegacyBlockReader, SINGLE_INDIRECT_SLOT,
    TRIPLE_INDIRECT_SLOT, is_fast_symlink,
};
use crate::{
    BlockIo, Ext4FileSystem, Jbd2Dev,
    bitmap::bitmap_utils::test_bit,
    blockdev::TransactionCredits,
    bmalloc::{AbsoluteBN, BGIndex, InodeNumber},
    cache::bitmap::CacheKey,
    disknode::Ext4Inode,
    endian::{read_u32_le, write_u32_le},
    error::{Ext4Error, Ext4Result},
};

#[derive(Debug)]
struct LegacyPointerBlockEdit {
    block: AbsoluteBN,
    previous: Vec<u32>,
    updated: Vec<u32>,
}

/// A fully validated set of legacy mapping changes for one truncate operation.
///
/// Planning never mutates allocation or inode state. This separation lets the
/// caller publish the new inode image before returning blocks to the allocator,
/// and it leaves an explicit rollback point for pointer-block write failures.
pub(crate) struct LegacyTruncatePlan {
    updated_inode_pointers: [u32; 15],
    pointer_edits: Vec<LegacyPointerBlockEdit>,
    data_blocks_to_free: Vec<AbsoluteBN>,
    metadata_blocks_to_free: Vec<AbsoluteBN>,
    remaining_allocated_blocks: u64,
}

pub(crate) struct LegacyTransactionFootprint {
    pub(crate) allocation_groups: Vec<BGIndex>,
    pub(crate) credits: TransactionCredits,
}

/// The most removals one step plans before its credits are checked.
///
/// A step that fits the journal may plan more; this cap is what bounds what a
/// step holds when the journal is large or the file has more blocks than one
/// transaction can hold, so memory does not grow with the file.
pub(crate) const LEGACY_STEP_EDIT_LIMIT: usize = 64;

/// One step of a legacy removal: a suffix of the requested range.
pub(crate) struct LegacyStepPlan {
    pub(crate) plan: LegacyTruncatePlan,
    /// The first logical block this step did not remove; the next step ends
    /// here. Equal to the range start when the step removed everything.
    pub(crate) next_logical: u64,
    /// Whether this step reached the start of the requested range.
    pub(crate) complete: bool,
}

impl LegacyTruncatePlan {
    fn empty(inode: &Ext4Inode, allocated_blocks: u64) -> Self {
        Self {
            updated_inode_pointers: inode.i_block,
            pointer_edits: Vec::new(),
            data_blocks_to_free: Vec::new(),
            metadata_blocks_to_free: Vec::new(),
            remaining_allocated_blocks: allocated_blocks,
        }
    }

    pub(crate) fn has_removals(&self) -> bool {
        !self.pointer_edits.is_empty()
            || !self.data_blocks_to_free.is_empty()
            || !self.metadata_blocks_to_free.is_empty()
    }

    pub(crate) fn remaining_allocated_blocks(&self) -> u64 {
        self.remaining_allocated_blocks
    }

    #[cfg(test)]
    pub(crate) fn freed_blocks(&self) -> usize {
        self.data_blocks_to_free.len() + self.metadata_blocks_to_free.len()
    }

    pub(crate) fn apply_pointer_edits<B: BlockIo>(
        &self,
        device: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        for (applied, edit) in self.pointer_edits.iter().enumerate() {
            if let Err(operation_error) = write_checked_pointer_block(
                device,
                edit.block,
                &edit.previous,
                &edit.updated,
                "indirect:truncate_pointer_changed",
            ) {
                let rollback = restore_pointer_edits(device, &self.pointer_edits[..applied]);
                return Err(match rollback {
                    Ok(()) => operation_error,
                    Err(rollback_error) => {
                        rollback_error.with_operation("rollback:indirect_truncate_pointer")
                    }
                });
            }
        }
        Ok(())
    }

    pub(crate) fn apply_inode_mapping(
        &self,
        inode: &mut Ext4Inode,
        block_size: u32,
        huge_file_feature: bool,
    ) -> Ext4Result<()> {
        let sectors = self
            .remaining_allocated_blocks
            .checked_mul(u64::from(block_size / 512))
            .ok_or_else(Ext4Error::overflow)?;
        inode.set_blocks_count(sectors, block_size, huge_file_feature)?;
        inode.i_block = self.updated_inode_pointers;
        Ok(())
    }

    /// Refuses a plan that would free a block twice, or free a block the
    /// block bitmap already shows free.
    ///
    /// Both mean the tree maps one physical block more than once: twice in
    /// this step, or once here and once in a step that already freed it. A
    /// removal walks the tree without a set of every block, so this is where
    /// such a duplicate inside the range is caught, before the step changes
    /// anything. A duplicate whose other mapping lies outside the range is not
    /// seen. The plan holds at most one step's blocks, so the check's memory
    /// is bounded by the step.
    pub(crate) fn refuse_blocks_freed_twice<B: BlockIo>(
        &self,
        filesystem: &mut Ext4FileSystem,
        device: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        let mut blocks: Vec<AbsoluteBN> = self
            .data_blocks_to_free
            .iter()
            .chain(&self.metadata_blocks_to_free)
            .copied()
            .collect();
        blocks.sort_unstable();
        if blocks.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(duplicate_physical_block());
        }
        for block in blocks {
            let (group, block_in_group) = filesystem.block_allocator.global_to_group(block)?;
            let desc = filesystem
                .get_group_desc(group)
                .ok_or_else(Ext4Error::corrupted)?;
            if desc.is_block_bitmap_uninit() {
                return Err(duplicate_physical_block());
            }
            let bitmap_block = AbsoluteBN::new(desc.block_bitmap());
            let bitmap = filesystem.bitmap_cache.read_without_writeback(
                device,
                CacheKey::new_block(group),
                bitmap_block,
            )?;
            if !test_bit(&bitmap, block_in_group.raw()).ok_or_else(Ext4Error::corrupted)? {
                return Err(duplicate_physical_block());
            }
        }
        Ok(())
    }

    pub(crate) fn free_removed_blocks<B: BlockIo>(
        &self,
        filesystem: &mut Ext4FileSystem,
        device: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        for &block in &self.data_blocks_to_free {
            filesystem.datablock_cache.invalidate(block);
            filesystem.free_block(device, block)?;
        }
        for &block in &self.metadata_blocks_to_free {
            device.forget_detached_metadata(block)?;
            filesystem.datablock_cache.invalidate(block);
            filesystem.free_block(device, block)?;
        }
        Ok(())
    }

    pub(crate) fn allocation_groups(
        &self,
        filesystem: &Ext4FileSystem,
    ) -> Ext4Result<Vec<BGIndex>> {
        let mut groups = Vec::new();
        for &block in self
            .data_blocks_to_free
            .iter()
            .chain(&self.metadata_blocks_to_free)
        {
            let (group, _) = filesystem.block_allocator.global_to_group(block)?;
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        groups.sort_unstable();
        Ok(groups)
    }

    pub(crate) fn transaction_footprint(
        &self,
        filesystem: &Ext4FileSystem,
    ) -> Ext4Result<LegacyTransactionFootprint> {
        let allocation_groups = self.allocation_groups(filesystem)?;
        let metadata_credits = self
            .pointer_edits
            .len()
            .checked_add(
                allocation_groups
                    .len()
                    .checked_mul(
                        filesystem
                            .bitmap_cache
                            .change_credits(filesystem.group_count),
                    )
                    .ok_or_else(Ext4Error::overflow)?,
            )
            .and_then(|credits| credits.checked_add(2))
            .ok_or_else(Ext4Error::overflow)?;
        Ok(LegacyTransactionFootprint {
            allocation_groups,
            credits: TransactionCredits::metadata_with_revokes(
                metadata_credits,
                self.metadata_blocks_to_free.len(),
            ),
        })
    }
}

/// Validates the complete legacy tree and plans removal of every mapping at or
/// beyond `first_free_logical`, including mappings hidden beyond `i_size`.
#[cfg(test)]
pub(crate) fn plan_legacy_inode_truncate<B: BlockIo>(
    filesystem: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    inode_number: InodeNumber,
    inode: &Ext4Inode,
    first_free_logical: u64,
) -> Ext4Result<LegacyTruncatePlan> {
    plan_legacy_inode_range_removal(
        filesystem,
        device,
        inode_number,
        inode,
        first_free_logical,
        u64::MAX,
    )
}

/// Validates the complete legacy tree and plans removal of mappings inside
/// the finite half-open logical range `start..end`.
#[cfg(test)]
pub(crate) fn plan_legacy_inode_range_removal<B: BlockIo>(
    filesystem: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    inode_number: InodeNumber,
    inode: &Ext4Inode,
    start: u64,
    end: u64,
) -> Ext4Result<LegacyTruncatePlan> {
    if inode.uses_extents() || is_fast_symlink(filesystem, inode) {
        return Err(Ext4Error::unsupported().with_operation("indirect:truncate_format"));
    }
    let count = super::count_legacy_inode_blocks(filesystem, device, inode_number, inode)?;
    let allocated = count.allocated_blocks()?;
    plan_legacy_inode_range_removal_with_count(
        filesystem,
        device,
        inode_number,
        inode,
        start..end,
        allocated,
    )
}

/// Plans a removal inside `start..end`, given the inode's block count.
///
/// The caller has already walked and counted the tree; this keeps a multi-step
/// removal from walking the whole inode at every step.
pub(crate) fn plan_legacy_inode_range_removal_with_count<B: BlockIo>(
    filesystem: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    inode_number: InodeNumber,
    inode: &Ext4Inode,
    range: core::ops::Range<u64>,
    allocated_blocks: u64,
) -> Ext4Result<LegacyTruncatePlan> {
    let step = plan_legacy_inode_range_removal_step(
        filesystem,
        device,
        inode_number,
        inode,
        range,
        usize::MAX,
        allocated_blocks,
    )?;
    Ok(step.plan)
}

/// Plans one step of a legacy removal: the highest mappings of `range` that
/// fit `edit_limit` removals, or the whole range when it does.
///
/// The walk descends only into the branches that hold a block of the range, so
/// a step neither lists the file's mappings nor re-reads the tree above the
/// cursor. `edit_limit` bounds what the step holds; a step that does not fit
/// the journal is retried with a smaller limit by its caller.
pub(crate) fn plan_legacy_inode_range_removal_step<B: BlockIo>(
    filesystem: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    inode_number: InodeNumber,
    inode: &Ext4Inode,
    range: core::ops::Range<u64>,
    edit_limit: usize,
    allocated_blocks: u64,
) -> Ext4Result<LegacyStepPlan> {
    if inode.uses_extents() || is_fast_symlink(filesystem, inode) {
        return Err(Ext4Error::unsupported().with_operation("indirect:truncate_format"));
    }
    let removal = LogicalRemovalRange::new(range.start, range.end)?;
    if range.start == range.end {
        return Ok(LegacyStepPlan {
            plan: LegacyTruncatePlan::empty(inode, allocated_blocks),
            next_logical: range.start,
            complete: true,
        });
    }

    let mut plan = LegacyTruncatePlan::empty(inode, 0);
    let (stopped, next_logical) = {
        let mut planner = LegacyTruncatePlanner::new(
            filesystem,
            device,
            inode_number,
            removal,
            &mut plan,
            edit_limit,
        )?;
        planner.plan_suffix()?;
        (planner.budget.stopped, planner.budget.next_logical)
    };
    let freed = blocks_to_free(&plan)?;
    plan.remaining_allocated_blocks = allocated_blocks
        .checked_sub(freed)
        .ok_or_else(|| Ext4Error::corrupted().with_operation("indirect:truncate_accounting"))?;
    Ok(LegacyStepPlan {
        plan,
        next_logical,
        complete: !stopped && next_logical <= range.start,
    })
}

/// Whether the inode maps a block, or keeps an empty pointer block, at or
/// beyond `first_logical`. Reads only the pointer blocks whose range reaches
/// past it.
pub(crate) fn legacy_inode_maps_past<B: BlockIo>(
    filesystem: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    inode_number: InodeNumber,
    inode: &Ext4Inode,
    first_logical: u64,
) -> Ext4Result<bool> {
    if inode.uses_extents() {
        return Err(Ext4Error::unsupported().with_operation("indirect:truncate_format"));
    }
    let mut reader = LegacyBlockReader::new(filesystem, device, inode_number)?;
    reader.has_pointer_in_range(inode, first_logical, u64::MAX)
}

fn duplicate_physical_block() -> Ext4Error {
    Ext4Error::corrupted().with_operation("indirect:duplicate_physical_block")
}

fn blocks_to_free(plan: &LegacyTruncatePlan) -> Ext4Result<u64> {
    let data = u64::try_from(plan.data_blocks_to_free.len()).map_err(|_| Ext4Error::overflow())?;
    let metadata =
        u64::try_from(plan.metadata_blocks_to_free.len()).map_err(|_| Ext4Error::overflow())?;
    data.checked_add(metadata).ok_or_else(Ext4Error::overflow)
}

#[derive(Clone, Copy)]
struct LogicalRemovalRange {
    start: u64,
    end: u64,
}

impl LogicalRemovalRange {
    fn new(start: u64, end: u64) -> Ext4Result<Self> {
        if start > end {
            return Err(Ext4Error::invalid_input().with_operation("indirect:removal_range"));
        }
        Ok(Self { start, end })
    }

    const fn intersects(self, start: u64, end: u64) -> bool {
        self.start < end && start < self.end
    }
}

#[derive(Clone, Copy)]
struct LegacyIndirectRoot {
    slot: usize,
    depth: usize,
    logical_base: u64,
    stride: u64,
}

/// What one step may plan: its removals, and where it stopped.
struct LegacyStepBudget {
    edit_limit: usize,
    edits: usize,
    stopped: bool,
    next_logical: u64,
}

impl LegacyStepBudget {
    fn new(edit_limit: usize, start: u64) -> Self {
        Self {
            edit_limit,
            edits: 0,
            stopped: false,
            next_logical: start,
        }
    }

    fn full(&self) -> bool {
        self.edits >= self.edit_limit
    }

    /// Records that the block at `logical` was not planned, unless a lower
    /// block already stopped the step.
    fn stop_at(&mut self, logical: u64) {
        if !self.stopped {
            self.stopped = true;
            self.next_logical = logical;
        }
    }

    fn spend(&mut self) -> Ext4Result<()> {
        self.edits = self.edits.checked_add(1).ok_or_else(Ext4Error::overflow)?;
        Ok(())
    }
}

struct LegacyTruncatePlanner<'fs, 'dev, 'plan, B: BlockIo> {
    reader: LegacyBlockReader<'fs, 'dev, Jbd2Dev<B>>,
    removal: LogicalRemovalRange,
    plan: &'plan mut LegacyTruncatePlan,
    budget: LegacyStepBudget,
}

impl<'fs, 'dev, 'plan, B: BlockIo> LegacyTruncatePlanner<'fs, 'dev, 'plan, B> {
    fn new(
        filesystem: &'fs Ext4FileSystem,
        device: &'dev mut Jbd2Dev<B>,
        inode_number: InodeNumber,
        removal: LogicalRemovalRange,
        plan: &'plan mut LegacyTruncatePlan,
        edit_limit: usize,
    ) -> Ext4Result<Self> {
        Ok(Self {
            reader: LegacyBlockReader::new(filesystem, device, inode_number)?,
            removal,
            plan,
            budget: LegacyStepBudget::new(edit_limit, removal.start),
        })
    }

    /// Plans the highest mappings of the range first, down to the start or
    /// until the step's edit limit stops it.
    fn plan_suffix(&mut self) -> Ext4Result<()> {
        let pointers = self.reader.pointers_per_block;
        let double_capacity = pointers
            .checked_mul(pointers)
            .ok_or_else(Ext4Error::overflow)?;
        for root in [
            LegacyIndirectRoot {
                slot: TRIPLE_INDIRECT_SLOT,
                depth: 3,
                logical_base: DIRECT_BLOCKS as u64 + pointers + double_capacity,
                stride: double_capacity,
            },
            LegacyIndirectRoot {
                slot: DOUBLE_INDIRECT_SLOT,
                depth: 2,
                logical_base: DIRECT_BLOCKS as u64 + pointers,
                stride: pointers,
            },
            LegacyIndirectRoot {
                slot: SINGLE_INDIRECT_SLOT,
                depth: 1,
                logical_base: DIRECT_BLOCKS as u64,
                stride: 1,
            },
        ] {
            if self.budget.stopped {
                break;
            }
            self.plan_indirect_root(root)?;
        }
        if !self.budget.stopped {
            self.plan_direct_blocks()?;
        }
        Ok(())
    }

    fn plan_indirect_root(&mut self, root: LegacyIndirectRoot) -> Ext4Result<()> {
        let pointer = self.plan.updated_inode_pointers[root.slot];
        if pointer == 0 {
            return Ok(());
        }
        let logical_end = root
            .logical_base
            .checked_add(
                root.stride
                    .checked_mul(self.reader.pointers_per_block)
                    .ok_or_else(Ext4Error::overflow)?,
            )
            .ok_or_else(Ext4Error::overflow)?;
        if !self.removal.intersects(root.logical_base, logical_end) {
            return Ok(());
        }

        let root_block = AbsoluteBN::from(pointer);
        if self.plan_truncate_subtree(root_block, root.depth, root.logical_base, root.stride)? {
            // An empty block is always freed in the step that emptied it, so
            // no later step finds a pointer to a block this one released.
            self.budget.spend()?;
            self.plan.metadata_blocks_to_free.push(root_block);
            self.plan.updated_inode_pointers[root.slot] = 0;
        }
        Ok(())
    }

    fn plan_direct_blocks(&mut self) -> Ext4Result<()> {
        for slot in (0..DIRECT_BLOCKS).rev() {
            let logical = slot as u64;
            if logical >= self.removal.end {
                continue;
            }
            if logical < self.removal.start {
                break;
            }
            let pointer = self.plan.updated_inode_pointers[slot];
            if pointer == 0 {
                continue;
            }
            if self.budget.full() && logical + 1 < self.removal.end {
                self.budget.stop_at(logical + 1);
                return Ok(());
            }
            self.budget.spend()?;
            self.plan
                .data_blocks_to_free
                .push(AbsoluteBN::from(pointer));
            self.plan.updated_inode_pointers[slot] = 0;
        }
        Ok(())
    }

    fn plan_truncate_subtree(
        &mut self,
        metadata: AbsoluteBN,
        depth: usize,
        logical_base: u64,
        stride: u64,
    ) -> Ext4Result<bool> {
        self.reader.enter_metadata_block(metadata)?;
        let previous = self.reader.read_pointer_block(metadata)?;
        let mut updated = previous.clone();
        let next_stride = if depth > 1 {
            Some(
                stride
                    .checked_div(self.reader.pointers_per_block)
                    .ok_or_else(Ext4Error::overflow)?,
            )
        } else {
            None
        };

        for index in (0..updated.len()).rev() {
            let logical = logical_base
                .checked_add(
                    u64::try_from(index)
                        .map_err(|_| Ext4Error::overflow())?
                        .checked_mul(stride)
                        .ok_or_else(Ext4Error::overflow)?,
                )
                .ok_or_else(Ext4Error::overflow)?;
            if logical >= self.removal.end {
                continue;
            }
            let child_end = logical
                .checked_add(stride)
                .ok_or_else(Ext4Error::overflow)?;
            if child_end <= self.removal.start {
                break;
            }
            let pointer = updated[index];
            if pointer == 0 {
                continue;
            }
            if depth == 1 {
                if self.budget.full() && logical + 1 < self.removal.end {
                    self.budget.stop_at(logical + 1);
                    break;
                }
                self.budget.spend()?;
                self.plan
                    .data_blocks_to_free
                    .push(AbsoluteBN::from(pointer));
                updated[index] = 0;
                continue;
            }
            // None of this child was planned, so the next step has to reach
            // its last block, not only its first: below depth 1 a child covers
            // `stride` logical blocks.
            let child_resume = child_end.min(self.removal.end);
            if self.budget.full() && logical + 1 < self.removal.end {
                self.budget.stop_at(child_resume);
                break;
            }

            let child_empty = self.plan_truncate_subtree(
                AbsoluteBN::from(pointer),
                depth - 1,
                logical,
                next_stride.ok_or_else(Ext4Error::overflow)?,
            )?;
            if child_empty {
                self.budget.spend()?;
                self.plan
                    .metadata_blocks_to_free
                    .push(AbsoluteBN::from(pointer));
                updated[index] = 0;
            }
            if self.budget.stopped {
                break;
            }
        }
        self.reader.metadata_path.pop();

        let empty = updated.iter().all(|&pointer| pointer == 0);
        if empty {
            // An empty block is freed even when the step is over its limit:
            // leaving it would keep an allocated block with no mapping, and
            // the parent has to drop the pointer in the same step.
            self.budget.spend()?;
            return Ok(true);
        }
        if updated != previous {
            self.plan.pointer_edits.push(LegacyPointerBlockEdit {
                block: metadata,
                previous,
                updated,
            });
            self.budget.spend()?;
        }
        Ok(false)
    }
}

fn write_checked_pointer_block<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    block: AbsoluteBN,
    expected: &[u32],
    replacement: &[u32],
    changed_operation: &'static str,
) -> Ext4Result<()> {
    device.read_block(block)?;
    let current: Vec<u32> = device
        .buffer()
        .as_chunks::<{ size_of::<u32>() }>()
        .0
        .iter()
        .map(|bytes| read_u32_le(bytes))
        .collect();
    if current != expected {
        return Err(Ext4Error::corrupted().with_operation(changed_operation));
    }
    device.update_block(block, true, |buffer| {
        for (bytes, &pointer) in buffer
            .as_chunks_mut::<{ size_of::<u32>() }>()
            .0
            .iter_mut()
            .zip(replacement)
        {
            write_u32_le(pointer, bytes);
        }
        Ok(())
    })
}

fn restore_pointer_edits<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    edits: &[LegacyPointerBlockEdit],
) -> Ext4Result<()> {
    for edit in edits.iter().rev() {
        write_checked_pointer_block(
            device,
            edit.block,
            &edit.updated,
            &edit.previous,
            "indirect:restore_truncate_pointer_changed",
        )?;
    }
    Ok(())
}
