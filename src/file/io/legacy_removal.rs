//! Indirect-file mapping removal and its bounded transaction footprint.

use super::{
    transaction::{
        MetadataTransactionStart, MetadataTransactionStep, finalize_restarted_inode_update,
    },
    zero::zero_partial_mapped_blocks,
    *,
};

pub(super) struct LegacyMappingTransaction {
    plan: crate::indirect::LegacyTruncatePlan,
    footprint: crate::indirect::LegacyTransactionFootprint,
}

struct LegacyMappingChunk {
    transaction: LegacyMappingTransaction,
    next_end: u64,
}

/// The journal credits and the inode's remaining block count one removal step
/// may spend.
#[derive(Clone, Copy)]
pub(super) struct LegacyStepLimits {
    pub(super) credit_limit: usize,
    pub(super) allocated_blocks: u64,
}

/// What a legacy removal will take: one transaction, or steps of a size the
/// journal allows.
pub(super) enum PreparedLegacyRemoval {
    Whole(LegacyMappingTransaction),
    Stepped(LegacyStepLimits),
}

pub(super) fn build_legacy_mapping_transaction(
    fs: &Ext4FileSystem,
    plan: crate::indirect::LegacyTruncatePlan,
) -> Ext4Result<LegacyMappingTransaction> {
    let footprint = plan.transaction_footprint(fs)?;
    Ok(LegacyMappingTransaction { plan, footprint })
}

/// Validates the whole tree and decides whether the removal fits one
/// transaction.
///
/// The count pass reads every pointer of the inode, including hidden siblings,
/// and holds only a count. The plan is built whole only when the range needs
/// at most [`LEGACY_STEP_EDIT_LIMIT`](crate::indirect::LEGACY_STEP_EDIT_LIMIT)
/// edits and those fit the journal's credits; otherwise the caller removes it
/// in steps, each planned and checked against the journal on its own. A
/// removal of more edits than that is stepped even when its credits would fit
/// one transaction, because the edit limit is what bounds the plan's memory,
/// so a punch that large is not atomic: a crash between steps leaves part of
/// the hole punched. Linux restarts its handle in an indirect truncate too.
pub(super) fn prepare_legacy_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    range: core::ops::Range<u64>,
) -> Ext4Result<PreparedLegacyRemoval> {
    if inode.uses_extents() {
        return Err(Ext4Error::unsupported().with_operation("indirect:truncate_format"));
    }
    let count = crate::indirect::count_legacy_inode_blocks(fs, device, inode_num, inode)?;
    let allocated_blocks = count.allocated_blocks()?;

    // Direct-write mode has no journal boundary to split at, so it keeps the
    // whole-operation transaction, as the extent path does.
    let Some(credit_limit) = device.transaction_credit_limit()? else {
        let plan = crate::indirect::plan_legacy_inode_range_removal_with_count(
            fs,
            device,
            inode_num,
            inode,
            range,
            allocated_blocks,
        )?;
        return Ok(PreparedLegacyRemoval::Whole(
            build_legacy_mapping_transaction(fs, plan)?,
        ));
    };

    let step = crate::indirect::plan_legacy_inode_range_removal_step(
        fs,
        device,
        inode_num,
        inode,
        range.clone(),
        crate::indirect::LEGACY_STEP_EDIT_LIMIT,
        allocated_blocks,
    )?;
    if step.complete {
        let transaction = build_legacy_mapping_transaction(fs, step.plan)?;
        if device.transaction_credit_cost(transaction.footprint.credits)? <= credit_limit {
            return Ok(PreparedLegacyRemoval::Whole(transaction));
        }
    }

    // Nothing may be published or zeroed before the first step is shown to
    // fit: an undersized journal refuses the removal while the file is still
    // untouched.
    let limits = LegacyStepLimits {
        credit_limit,
        allocated_blocks,
    };
    if prepare_legacy_mapping_removal_chunk(device, fs, inode_num, inode, range.clone(), limits)?
        .is_none()
    {
        let plan = crate::indirect::plan_legacy_inode_range_removal_with_count(
            fs,
            device,
            inode_num,
            inode,
            range,
            allocated_blocks,
        )?;
        return Ok(PreparedLegacyRemoval::Whole(
            build_legacy_mapping_transaction(fs, plan)?,
        ));
    }
    Ok(PreparedLegacyRemoval::Stepped(limits))
}

fn prepare_legacy_mapping_removal_chunk<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    range: core::ops::Range<u64>,
    limits: LegacyStepLimits,
) -> Ext4Result<Option<LegacyMappingChunk>> {
    let mut edit_limit = crate::indirect::LEGACY_STEP_EDIT_LIMIT.min(limits.credit_limit.max(1));
    loop {
        let step = crate::indirect::plan_legacy_inode_range_removal_step(
            fs,
            device,
            inode_num,
            inode,
            range.clone(),
            edit_limit,
            limits.allocated_blocks,
        )?;
        if !step.plan.has_removals() {
            return Ok(None);
        }
        let transaction = build_legacy_mapping_transaction(fs, step.plan)?;
        if device.transaction_credit_cost(transaction.footprint.credits)? <= limits.credit_limit {
            if step.next_logical >= range.end {
                return Err(
                    Ext4Error::corrupted().with_operation("indirect:restart_without_progress")
                );
            }
            return Ok(Some(LegacyMappingChunk {
                transaction,
                next_end: step.next_logical,
            }));
        }
        if edit_limit == 1 {
            return Err(Ext4Error::no_space().with_operation("indirect:restart_credits"));
        }
        edit_limit = (edit_limit / 2).max(1);
    }
}

pub(super) fn remove_legacy_mapping_with_restarts<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    range: core::ops::Range<u64>,
    limits: LegacyStepLimits,
) -> Ext4Result<()> {
    let mut cursor_end = range.end;
    let mut allocated_blocks = limits.allocated_blocks;
    let mut transaction_start = MetadataTransactionStart::Join;
    while cursor_end > range.start {
        let Some(chunk) = prepare_legacy_mapping_removal_chunk(
            device,
            fs,
            inode_num,
            inode,
            range.start..cursor_end,
            LegacyStepLimits {
                credit_limit: limits.credit_limit,
                allocated_blocks,
            },
        )?
        else {
            return Ok(());
        };
        allocated_blocks = chunk.transaction.plan.remaining_allocated_blocks();
        commit_legacy_mapping_removal(
            device,
            fs,
            inode_num,
            inode,
            Ext4InodeMetadataUpdate::default(),
            None,
            MetadataTransactionStep {
                start: transaction_start,
                payload: chunk.transaction,
            },
        )?;
        transaction_start = MetadataTransactionStart::Restart;
        cursor_end = chunk.next_end;
    }
    Ok(())
}

pub(super) fn commit_legacy_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    metadata_update: Ext4InodeMetadataUpdate,
    new_size: Option<u64>,
    transaction: MetadataTransactionStep<LegacyMappingTransaction>,
) -> Ext4Result<()> {
    let MetadataTransactionStep {
        start: transaction_start,
        payload: transaction,
    } = transaction;
    let LegacyMappingTransaction { plan, footprint } = transaction;
    let original_inode = *inode;
    let operation = |fs: &mut Ext4FileSystem, device: &mut Jbd2Dev<B>| {
        plan.refuse_blocks_freed_twice(fs, device)?;
        let mut updated = original_inode;
        let block_size = fs.block_size() as u32;
        let huge_file_feature = fs
            .superblock
            .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
        plan.apply_inode_mapping(&mut updated, block_size, huge_file_feature)?;
        if let Some(size) = new_size {
            updated.i_size_lo = size as u32;
            updated.i_size_high = (size >> 32) as u32;
        }
        plan.apply_pointer_edits(device)?;
        fs.finalize_inode_update(device, inode_num, &mut updated, metadata_update)?;
        fs.inodetable_cache.flush(device, inode_num)?;
        plan.free_removed_blocks(fs, device)?;
        fs.flush_block_allocation_groups(device, &footprint.allocation_groups)?;
        fs.sync_superblock(device)?;
        Ok(updated)
    };
    let updated = match transaction_start {
        MetadataTransactionStart::Join => {
            fs.with_metadata_transaction(device, footprint.credits, operation)
        }
        MetadataTransactionStart::Restart => {
            fs.restart_metadata_transaction(device, footprint.credits, operation)
        }
    }?;
    *inode = updated;
    Ok(())
}

pub(super) fn punch_legacy_blocks<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    mut inode: Ext4Inode,
    offset: u64,
    end: u64,
) -> Ext4Result<()> {
    let block_bytes = fs.block_size() as u64;
    let full_start = offset.div_ceil(block_bytes);
    let full_end = end / block_bytes;
    let prepared = prepare_legacy_removal(device, fs, inode_num, &inode, full_start..full_end)?;
    let stepped = match &prepared {
        PreparedLegacyRemoval::Stepped(limits) => Some(*limits),
        PreparedLegacyRemoval::Whole(_) => None,
    };
    zero_partial_mapped_blocks(device, fs, inode_num, &mut inode, offset, end)?;
    if let Some(limits) = stepped {
        remove_legacy_mapping_with_restarts(
            device,
            fs,
            inode_num,
            &mut inode,
            full_start..full_end,
            limits,
        )?;
        finalize_restarted_inode_update(
            device,
            fs,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::write_access(),
        )
    } else {
        let PreparedLegacyRemoval::Whole(transaction) = prepared else {
            return Err(Ext4Error::corrupted().with_operation("indirect:removal_mode"));
        };
        commit_legacy_mapping_removal(
            device,
            fs,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::write_access(),
            None,
            MetadataTransactionStep {
                start: MetadataTransactionStart::Join,
                payload: transaction,
            },
        )
    }
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
