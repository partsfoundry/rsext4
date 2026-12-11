//! Validated extent-removal plans and bounded journal restarts.

use core::ops::ControlFlow;

use super::{
    allocation::{add_allocation_group, add_allocation_groups_for_range, extent_allocation_groups},
    transaction::{MetadataTransactionStart, MetadataTransactionStep},
    *,
};
use crate::{bmalloc::BGIndex, extents_tree::ExtentTreeItem};

#[derive(Clone, Copy)]
struct ExtentRemovalSegment {
    logical_start: u32,
    physical_start: AbsoluteBN,
    len: u16,
}

pub(super) struct ExtentRemovalPlan {
    segments: Vec<ExtentRemovalSegment>,
    credits: TransactionCredits,
    /// Whether the removal allocates tree blocks.
    splits: bool,
}

/// Whether a removal ends inside one extent on both sides, and so leaves one
/// extent more than it found.
fn removal_is_inside_extent(extent_start: u64, extent_end: u64, start: u64, end: u64) -> bool {
    extent_start < start && end < extent_end
}

/// Journal credits for a removal that splits a node.
///
/// The split takes the credits of any other split of the tree. Each group that
/// holds removed data adds its own.
fn extent_removal_split_credits(
    fs: &Ext4FileSystem,
    depth: u16,
    data_groups: usize,
) -> Ext4Result<TransactionCredits> {
    data_groups
        .checked_mul(fs.bitmap_cache.change_credits(fs.group_count))
        .and_then(|credits| credits.checked_add(extent_split_transaction_credits(fs, depth).ok()?))
        .map(TransactionCredits::metadata)
        .ok_or_else(Ext4Error::overflow)
}

/// How a range of extent mappings is removed.
pub(super) enum ExtentRemoval {
    /// Every mapping in the range, in one transaction.
    AtOnce(ExtentRemovalPlan),
    /// One bounded step per transaction, with the credit limit of each step.
    InSteps { credit_limit: usize },
}

/// The most segments one removal plan holds.
///
/// A range that needs more is removed in steps sized to the transaction
/// credits, so a plan never holds more entries than this, however fragmented
/// the file is.
pub(super) const REMOVAL_PLAN_SEGMENT_LIMIT: usize = 1024;

/// Validates a range and decides how its removal is carried out.
///
/// The durable tree is read completely before any data or metadata mutation.
/// The walk keeps one node per level, counts the external nodes it meets, and
/// holds at most [`REMOVAL_PLAN_SEGMENT_LIMIT`] segments, so memory does not
/// grow with the file. A range that needs more mappings than a plan holds, or
/// a plan that exceeds the device's transaction credit limit, is removed in
/// bounded steps instead. The credit budget of a plan covers every existing
/// extent node, every block allocation group that may change, the inode-table
/// block, and superblock. A range inside one extent of a full node takes the
/// budget of a split instead.
pub(super) fn prepare_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
) -> Ext4Result<ExtentRemoval> {
    if full_start >= full_end {
        return Err(Ext4Error::invalid_input().with_operation("extent:remove_range"));
    }
    let Some(plan) = bounded_extent_mapping_removal_plan(
        device,
        fs,
        inode_num,
        inode,
        full_start,
        full_end,
        REMOVAL_PLAN_SEGMENT_LIMIT,
    )?
    else {
        return steps_for_extent_mapping_removal(
            device, fs, inode_num, inode, full_start, full_end,
        );
    };
    let Some(credit_limit) = device.transaction_credit_limit()? else {
        return Ok(ExtentRemoval::AtOnce(plan));
    };
    if device.transaction_credit_cost(plan.credits)? <= credit_limit {
        return Ok(ExtentRemoval::AtOnce(plan));
    }
    let _ = prepare_extent_mapping_removal_chunk(
        device,
        fs,
        inode_num,
        inode,
        full_start,
        full_end,
        credit_limit,
    )?;
    Ok(ExtentRemoval::InSteps { credit_limit })
}

/// Plans one transaction for a range, or `None` when it needs more than
/// `segment_limit` segments.
fn bounded_extent_mapping_removal_plan<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
    segment_limit: usize,
) -> Ext4Result<Option<ExtentRemovalPlan>> {
    let mut inode_copy = *inode;
    let tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let depth = tree.load_root_from_inode()?.header().eh_depth;
    let mut parts = RemovalPlanParts {
        segments: Vec::new(),
        // The groups the removal touches, and the groups its data alone
        // touches. Both are bounded by the group count of the filesystem.
        allocation_groups: Vec::new(),
        data_groups: Vec::new(),
    };
    let mut external_nodes = 0usize;
    let mut inside_extent = false;
    let mut over_limit = false;
    let _ = tree.walk(device, |item| {
        match item {
            ExtentTreeItem::Node(block) => {
                external_nodes = external_nodes
                    .checked_add(1)
                    .ok_or_else(Ext4Error::overflow)?;
                add_allocation_group(fs, &mut parts.allocation_groups, block)?;
            }
            ExtentTreeItem::Extent(extent) => {
                if over_limit {
                    return Ok(ControlFlow::Continue(()));
                }
                let extent_start = u64::from(extent.ee_block);
                if extent_start >= full_end {
                    return Ok(ControlFlow::Continue(()));
                }
                let extent_end = extent_start
                    .checked_add(u64::from(extent.len()))
                    .ok_or_else(|| {
                        Ext4Error::corrupted().with_operation("extent:logical_overflow")
                    })?;
                if extent_end <= full_start {
                    return Ok(ControlFlow::Continue(()));
                }
                if removal_is_inside_extent(extent_start, extent_end, full_start, full_end) {
                    inside_extent = true;
                }
                over_limit = append_extent_removal_segments(
                    fs,
                    &extent,
                    full_start,
                    full_end,
                    segment_limit,
                    &mut parts,
                )?;
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if over_limit {
        return Ok(None);
    }
    let splits = if inside_extent {
        tree.hole_splits_node(device, full_start, full_end)?
    } else {
        false
    };

    let RemovalPlanParts {
        segments,
        allocation_groups,
        data_groups,
    } = parts;
    let credits = if segments.is_empty() {
        TransactionCredits::metadata(1)
    } else if splits {
        extent_removal_split_credits(fs, depth, data_groups.len())?
    } else {
        let metadata_credits = external_nodes
            .checked_add(
                allocation_groups
                    .len()
                    .checked_mul(fs.bitmap_cache.change_credits(fs.group_count))
                    .ok_or_else(Ext4Error::overflow)?,
            )
            .and_then(|credits| credits.checked_add(2))
            .ok_or_else(Ext4Error::overflow)?;
        TransactionCredits::metadata_with_revokes(metadata_credits, external_nodes)
    };
    Ok(Some(ExtentRemovalPlan {
        segments,
        credits,
        splits,
    }))
}

/// The segments and allocation groups a removal plan gathers.
struct RemovalPlanParts {
    segments: Vec<ExtentRemovalSegment>,
    allocation_groups: Vec<BGIndex>,
    data_groups: Vec<BGIndex>,
}

/// Adds the segments of one extent that lie in the range, and returns whether
/// they take the plan past its limit.
fn append_extent_removal_segments(
    fs: &Ext4FileSystem,
    extent: &Ext4Extent,
    full_start: u64,
    full_end: u64,
    segment_limit: usize,
    parts: &mut RemovalPlanParts,
) -> Ext4Result<bool> {
    let extent_start = u64::from(extent.ee_block);
    let extent_end = extent_start
        .checked_add(u64::from(extent.len()))
        .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
    let mut segment_start = core::cmp::max(full_start, extent_start);
    let removal_end = core::cmp::min(extent_end, full_end);
    while segment_start < removal_end {
        let segment_end = removal_end.min(
            segment_start
                .checked_add(u64::from(Ext4Extent::EXT_UNINIT_MAX_LEN))
                .ok_or_else(Ext4Error::file_too_large)?,
        );
        let segment_len =
            u32::try_from(segment_end - segment_start).map_err(|_| Ext4Error::overflow())?;
        let physical_start = AbsoluteBN::new(extent.start_block()).checked_add(
            u32::try_from(segment_start - extent_start).map_err(|_| Ext4Error::overflow())?,
        )?;
        parts.segments.push(ExtentRemovalSegment {
            logical_start: u32::try_from(segment_start).map_err(|_| Ext4Error::file_too_large())?,
            physical_start,
            len: u16::try_from(segment_len).map_err(|_| Ext4Error::overflow())?,
        });
        add_allocation_groups_for_range(
            fs,
            &mut parts.allocation_groups,
            physical_start,
            segment_len,
        )?;
        add_allocation_groups_for_range(fs, &mut parts.data_groups, physical_start, segment_len)?;
        if parts.segments.len() > segment_limit {
            return Ok(true);
        }
        segment_start = segment_end;
    }
    Ok(false)
}

/// Chooses the credit limit of a range removed in steps and validates that its
/// first step fits before zeroing a partial block or publishing truncate
/// intent. Later steps cannot require more: each covers one allocation group
/// and extent depth can only stay equal or decrease as removal collapses the
/// tree. A step that splits a node can add a level, but only the first step of
/// a range inside one extent splits, and the credits it takes cover any later
/// step of the tree it leaves.
fn steps_for_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
) -> Ext4Result<ExtentRemoval> {
    // A device with no journal sets no credit limit; each step then covers one
    // extent and one block group, so memory stays bounded all the same.
    let credit_limit = device.transaction_credit_limit()?.unwrap_or(usize::MAX);
    let _ = prepare_extent_mapping_removal_chunk(
        device,
        fs,
        inode_num,
        inode,
        full_start,
        full_end,
        credit_limit,
    )?;
    Ok(ExtentRemoval::InSteps { credit_limit })
}

struct ExtentRemovalChunk {
    plan: ExtentRemovalPlan,
    next_logical: u64,
}

fn prepare_extent_mapping_removal_chunk<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    cursor: u64,
    full_end: u64,
    credit_limit: usize,
) -> Ext4Result<Option<ExtentRemovalChunk>> {
    let mut inode_copy = *inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let depth = tree.load_root_from_inode()?.header().eh_depth;
    // A step needs the first extent the cursor has not passed, and no other:
    // a search holds one node per level, where a list of every extent grows
    // with the file and is read again at every step.
    let Ok(cursor_block) = u32::try_from(cursor) else {
        return Ok(None);
    };
    if let Some(extent) = tree.find_extent_at_or_after(device, cursor_block)? {
        let extent_start = u64::from(extent.ee_block);
        if extent_start >= full_end {
            return Ok(None);
        }
        let extent_end = extent_start
            .checked_add(u64::from(extent.len()))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;

        let removal_start = core::cmp::max(cursor, extent_start);
        let removal_end = core::cmp::min(extent_end, full_end);
        // A removal of the rest of an extent takes its last blocks first: what
        // stays is one extent, which needs no new tree block.
        let segment_start = if removal_start > extent_start && removal_end == extent_end {
            tail_segment_start(fs, &extent, extent_start, removal_start, removal_end)?
        } else {
            removal_start
        };
        let physical_start = AbsoluteBN::new(extent.start_block()).checked_add(
            u32::try_from(segment_start - extent_start).map_err(|_| Ext4Error::overflow())?,
        )?;
        let (_, relative_start) = fs.block_allocator.global_to_group(physical_start)?;
        let group_remaining = fs
            .superblock
            .s_blocks_per_group
            .checked_sub(relative_start.raw())
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:block_group"))?;
        let segment_capacity =
            core::cmp::min(u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN), group_remaining);
        let segment_limit = segment_start
            .checked_add(u64::from(segment_capacity))
            .ok_or_else(Ext4Error::file_too_large)?;
        let segment_end = removal_end.min(segment_limit);
        if segment_end <= segment_start {
            return Err(Ext4Error::corrupted().with_operation("extent:restart_without_progress"));
        }
        let segment_len =
            u32::try_from(segment_end - segment_start).map_err(|_| Ext4Error::overflow())?;
        let splits = removal_is_inside_extent(extent_start, extent_end, segment_start, segment_end)
            && tree.hole_splits_node(device, segment_start, segment_end)?;
        let credits = if splits {
            extent_removal_split_credits(fs, depth, 1)?
        } else {
            extent_removal_chunk_credits(
                fs,
                device,
                &tree,
                usize::from(depth),
                physical_start,
                segment_len,
            )?
        };
        if device.transaction_credit_cost(credits)? > credit_limit {
            return Err(Ext4Error::no_space().with_operation("extent:restart_credits"));
        }
        return Ok(Some(ExtentRemovalChunk {
            plan: ExtentRemovalPlan {
                segments: alloc::vec![ExtentRemovalSegment {
                    logical_start: u32::try_from(segment_start)
                        .map_err(|_| Ext4Error::file_too_large())?,
                    physical_start,
                    len: u16::try_from(segment_len).map_err(|_| Ext4Error::overflow())?,
                }],
                credits,
                splits,
            },
            next_logical: if segment_start > removal_start {
                removal_start
            } else {
                segment_end
            },
        }));
    }
    Ok(None)
}

/// The first block of the last step of a removal up to the end of an extent:
/// the step stays in the block group of the last block.
fn tail_segment_start(
    fs: &Ext4FileSystem,
    extent: &Ext4Extent,
    extent_start: u64,
    removal_start: u64,
    removal_end: u64,
) -> Ext4Result<u64> {
    let last = AbsoluteBN::new(extent.start_block()).checked_add(
        u32::try_from(removal_end - 1 - extent_start).map_err(|_| Ext4Error::overflow())?,
    )?;
    let (_, relative_last) = fs.block_allocator.global_to_group(last)?;
    let capacity =
        (u64::from(relative_last.raw()) + 1).min(u64::from(Ext4Extent::EXT_UNINIT_MAX_LEN));
    Ok(removal_start.max(removal_end.saturating_sub(capacity)))
}

fn extent_removal_chunk_credits<B: BlockIo>(
    fs: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    tree: &ExtentTree<'_>,
    depth: usize,
    physical_start: AbsoluteBN,
    len: u32,
) -> Ext4Result<TransactionCredits> {
    // One removal step can dirty one extent node per tree level and detach at
    // most one node per level. When the step leaves the root with a single
    // child, that child is folded into the inode and detached as well, so an
    // external tree can release one node more than its depth. A detached node
    // is either already one of the touched extent nodes or consumes its
    // reserved credit as a revoke, so no additional per-level term is required
    // for the nodes themselves.
    let released_nodes = if depth == 0 {
        0
    } else {
        depth.checked_add(1).ok_or_else(Ext4Error::overflow)?
    };
    // Every released data or metadata block can dirty one block bitmap and
    // one group descriptor, and can write another bitmap out of a full cache.
    // A step's data lies in one group. Its released nodes lie in the groups
    // that hold the tree's nodes, and there are at most `released_nodes` of
    // them, so the smaller count bounds the groups they add. Neither count depends on where the step's data lies, and removal
    // without a split only shrinks the tree, so no later step needs more than
    // the first. The inode-table block and superblock consume the final two
    // credits.
    let data_groups = extent_allocation_groups(fs, &[(physical_start, len)], &[], &[])?.len();
    let node_groups = external_node_groups_up_to(fs, device, tree, released_nodes)?;
    let allocation_groups = data_groups
        .checked_add(node_groups)
        .ok_or_else(Ext4Error::overflow)?;
    let metadata_credits = depth
        .checked_add(
            allocation_groups
                .checked_mul(fs.bitmap_cache.change_credits(fs.group_count))
                .ok_or_else(Ext4Error::overflow)?,
        )
        .and_then(|credits| credits.checked_add(2))
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        released_nodes,
    ))
}

/// How many block groups hold the tree's external nodes, counted no further
/// than `limit`. The walk stops there, so it holds at most `limit` groups and
/// one node per level, however large the tree.
fn external_node_groups_up_to<B: BlockIo>(
    fs: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    tree: &ExtentTree<'_>,
    limit: usize,
) -> Ext4Result<usize> {
    let mut groups = Vec::new();
    if limit == 0 {
        return Ok(0);
    }
    // A break means only that the count reached the limit.
    let _ = tree.walk(device, |item| {
        if let ExtentTreeItem::Node(block) = item {
            let (group, _) = fs.block_allocator.global_to_group(block)?;
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        Ok(if groups.len() >= limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    Ok(groups.len())
}

/// Removes every mapping of an orphaned regular file, one bounded step at a
/// time, for its final reap.
///
/// A step removes the blocks of one extent that lie in one block group, at
/// most 32768, and commits on its own. The inode stays on the orphan list
/// throughout, so after a power loss between two steps, recovery at mount
/// finds what is left mapped and resumes the reap. One walk checks every node
/// of the tree before anything changes, and each step searches for the extent
/// it removes, so no list of the tree is ever held: memory does not grow
/// with the file.
pub(super) fn remove_every_extent_mapping_for_reap<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_end: u64,
) -> Ext4Result<()> {
    let mut inode_copy = *inode;
    // The visitor never breaks, so the walk reads and checks every node.
    let _ = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num)
        .walk(device, |_| Ok(ControlFlow::Continue(())))?;
    let credit_limit = device.transaction_credit_limit()?.unwrap_or(usize::MAX);
    remove_extent_mapping_with_restarts(device, fs, inode_num, inode, 0, full_end, credit_limit)
}

pub(super) fn remove_extent_mapping_with_restarts<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_start: u64,
    full_end: u64,
    credit_limit: usize,
) -> Ext4Result<()> {
    let mut cursor = full_start;
    let mut transaction_start = MetadataTransactionStart::Join;
    while cursor < full_end {
        let Some(chunk) = prepare_extent_mapping_removal_chunk(
            device,
            fs,
            inode_num,
            inode,
            cursor,
            full_end,
            credit_limit,
        )?
        else {
            break;
        };
        commit_extent_mapping_removal(
            device,
            fs,
            inode_num,
            inode,
            Ext4InodeMetadataUpdate::default(),
            None,
            MetadataTransactionStep {
                start: transaction_start,
                payload: chunk.plan,
            },
        )?;
        transaction_start = MetadataTransactionStart::Restart;
        cursor = chunk.next_logical;
    }
    Ok(())
}

pub(super) fn commit_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    metadata_update: Ext4InodeMetadataUpdate,
    new_size: Option<u64>,
    transaction: MetadataTransactionStep<ExtentRemovalPlan>,
) -> Ext4Result<()> {
    let MetadataTransactionStep {
        start: transaction_start,
        payload: plan,
    } = transaction;
    let ExtentRemovalPlan {
        segments,
        credits,
        splits,
    } = plan;
    let original_inode = *inode;
    let counters_before = fs.group_counter_snapshot();
    let operation = |fs: &mut Ext4FileSystem, device: &mut Jbd2Dev<B>| {
        let mut updated = original_inode;
        for segment in &segments {
            ExtentTree::with_filesystem(&mut updated, fs, inode_num).remove_extent(
                fs,
                Ext4Extent::new(segment.logical_start, 0, segment.len),
                device,
            )?;
        }
        if let Some(size) = new_size {
            updated.i_size_lo = size as u32;
            updated.i_size_high = (size >> 32) as u32;
        }
        fs.finalize_inode_update(device, inode_num, &mut updated, metadata_update)?;
        fs.inodetable_cache.flush(device, inode_num)?;
        if !segments.is_empty() {
            fs.flush_changed_group_metadata(device, &counters_before)?;
            fs.sync_superblock(device)?;
        }
        for segment in &segments {
            for offset in 0..u32::from(segment.len) {
                fs.datablock_cache
                    .invalidate(segment.physical_start.checked_add(offset)?);
            }
        }
        Ok(updated)
    };
    let updated = match transaction_start {
        // Only the first step of a range splits, and it joins.
        MetadataTransactionStart::Join if splits => {
            fs.with_allocating_transaction(device, credits, 0, operation)
        }
        MetadataTransactionStart::Join => fs.with_metadata_transaction(device, credits, operation),
        MetadataTransactionStart::Restart => {
            fs.restart_metadata_transaction(device, credits, operation)
        }
    }?;
    *inode = updated;
    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
