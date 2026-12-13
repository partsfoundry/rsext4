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
/// The durable tree is read completely before any data or metadata mutation. An
/// extent that maps a block of the file's own extent tree is refused as corrupt
/// first, with `inode:owned_block_kind_overlap`, whichever path the removal
/// then takes. The walk keeps one node per level, counts the external nodes it
/// meets, and holds at most [`REMOVAL_PLAN_SEGMENT_LIMIT`] segments, so memory
/// does not grow with the file. A range that needs more mappings than a plan
/// holds, or a plan that exceeds the device's transaction credit limit, is
/// removed in bounded steps instead. The credit budget of a plan covers every
/// existing extent node, every block allocation group that may change, the
/// inode-table block, and superblock. A range inside one extent of a full node
/// takes the budget of a split instead.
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
    crate::file::delete::refuse_extent_own_tree_overlap(fs, device, inode_num, inode)?;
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
        &mut StepBudget {
            credit_limit,
            node_groups: NodeGroups::default(),
        },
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
/// intent. A step holds as many segments as its credits allow, so only the one
/// segment it always holds has to be shown to fit: extent depth can only stay
/// equal or decrease as removal collapses the tree. A step that splits a node
/// can add a level, but only the first step of a range inside one extent
/// splits, and every later step removes the head of what is left of that
/// extent, which releases no node.
fn steps_for_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
) -> Ext4Result<ExtentRemoval> {
    // A device with no journal sets no credit limit; each step then holds at
    // most `STEP_SEGMENT_LIMIT` segments, so memory stays bounded all the same.
    let credit_limit = device.transaction_credit_limit()?.unwrap_or(usize::MAX);
    let _ = prepare_extent_mapping_removal_chunk(
        device,
        fs,
        inode_num,
        inode,
        full_start,
        full_end,
        &mut StepBudget {
            credit_limit,
            node_groups: NodeGroups::default(),
        },
    )?;
    Ok(ExtentRemoval::InSteps { credit_limit })
}

struct ExtentRemovalChunk {
    plan: ExtentRemovalPlan,
    next_logical: u64,
}

/// The most segments one step of a removal plans. The credits of a step whose
/// segments share few block groups stop it well before this, so the count is
/// what bounds the memory a step holds however many extents the file has.
const STEP_SEGMENT_LIMIT: usize = 64;

/// The node count a removal keeps across its steps.
///
/// A step that splits no node only shrinks the tree, so the block groups that
/// hold its external nodes before such a step hold every group the step after
/// it can touch. The count is therefore taken at the first step that needs it
/// and reused until a step splits a node: a split can add a node, and a level,
/// in a group the count never saw, so the step after it counts again. A reap of
/// many extents walks the tree a fixed number of times, not once per step.
#[derive(Default)]
struct NodeGroups {
    counted: Option<usize>,
}

impl NodeGroups {
    /// The number of block groups that hold the tree's external nodes, counted
    /// no further than `limit`, and counted only once.
    fn count<B: BlockIo>(
        &mut self,
        fs: &Ext4FileSystem,
        device: &mut Jbd2Dev<B>,
        tree: &ExtentTree<'_>,
        limit: usize,
    ) -> Ext4Result<usize> {
        if let Some(counted) = self.counted {
            return Ok(counted);
        }
        let mut groups: Vec<BGIndex> = Vec::new();
        if limit > 0 {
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
        }
        self.counted = Some(groups.len());
        Ok(groups.len())
    }
}

/// The most external nodes one segment's removal can release: one per tree
/// level, plus one when the root is left with a single child and folds into
/// the inode. Each lies in a block group of its own at most, so the count also
/// bounds the groups a step may dirty beyond the ones that hold its data.
fn released_node_bound(depth: u16) -> usize {
    if depth == 0 {
        0
    } else {
        usize::from(depth) + 1
    }
}

/// What one step of a removal may spend: its journal credits and the count of
/// the tree's node groups that its credits charge for.
struct StepBudget {
    credit_limit: usize,
    node_groups: NodeGroups,
}

/// Plans one step of a removal: every segment that fits the step's credits,
/// taken in order from `cursor` and no further than `full_end`.
///
/// A step commits on its own, so a removal of a file with more extents than one
/// plan holds takes as few steps as its credits allow, not one per extent. It
/// plans at most [`STEP_SEGMENT_LIMIT`] segments, which bounds the memory it
/// holds however many extents the file has.
fn prepare_extent_mapping_removal_chunk<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    cursor: u64,
    full_end: u64,
    budget: &mut StepBudget,
) -> Ext4Result<Option<ExtentRemovalChunk>> {
    let mut inode_copy = *inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let depth = tree.load_root_from_inode()?.header().eh_depth;
    let mut segments = Vec::new();
    let mut data_groups: Vec<BGIndex> = Vec::new();
    let mut credits = TransactionCredits::metadata(0);
    let mut splits = false;
    let mut next_logical = cursor;
    while next_logical < full_end && segments.len() < STEP_SEGMENT_LIMIT {
        // A step needs the first segment the cursor has not passed, and no
        // other: a search holds one node per level, where a list of every
        // extent grows with the file and is read again at every step.
        let Some(planned) = plan_removal_segment(device, fs, &mut tree, next_logical, full_end)?
        else {
            break;
        };
        // A split is planned alone: it charges the step for the tree blocks a
        // split takes, and the charge covers one split.
        if planned.splits && !segments.is_empty() {
            break;
        }
        let counted = budget.node_groups.count(
            fs,
            device,
            &tree,
            STEP_SEGMENT_LIMIT.saturating_mul(released_node_bound(depth)),
        )?;
        let mut candidate_groups = data_groups.clone();
        add_data_group(fs, &mut candidate_groups, &planned.segment)?;
        let candidate_credits = if planned.splits {
            extent_removal_split_credits(fs, depth, candidate_groups.len())?
        } else {
            extent_removal_chunk_credits(fs, depth, segments.len() + 1, &candidate_groups, counted)?
        };
        if device.transaction_credit_cost(candidate_credits)? > budget.credit_limit {
            if segments.is_empty() {
                return Err(Ext4Error::no_space().with_operation("extent:restart_credits"));
            }
            break;
        }
        credits = candidate_credits;
        data_groups = candidate_groups;
        segments.push(planned.segment);
        splits = planned.splits;
        // A segment that leaves the cursor where it was, and one that splits,
        // each end the step.
        let advanced = planned.next_logical > next_logical;
        next_logical = planned.next_logical;
        if !advanced || splits {
            break;
        }
    }
    if segments.is_empty() {
        return Ok(None);
    }
    if splits {
        // The split may add nodes in groups the count never saw, so the next
        // step counts the tree this one leaves.
        budget.node_groups = NodeGroups::default();
    }
    Ok(Some(ExtentRemovalChunk {
        plan: ExtentRemovalPlan {
            segments,
            credits,
            splits,
        },
        next_logical,
    }))
}

/// The next piece of a removal from one cursor, and where it leaves the
/// removal.
struct PlannedSegment {
    segment: ExtentRemovalSegment,
    next_logical: u64,
    /// Whether removing the piece splits an extent, which costs new tree
    /// blocks.
    splits: bool,
}

/// Plans the next piece of a removal from `cursor`, no further than `full_end`.
///
/// The piece covers the blocks of one extent that lie in one block group. When
/// the cursor is inside an extent and the range reaches the extent's end, the
/// piece is the extent's last blocks instead, so the blocks that stay form one
/// extent and no node splits.
fn plan_removal_segment<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    tree: &mut ExtentTree<'_>,
    cursor: u64,
    full_end: u64,
) -> Ext4Result<Option<PlannedSegment>> {
    let Ok(cursor_block) = u32::try_from(cursor) else {
        return Ok(None);
    };
    let Some(extent) = tree.find_extent_at_or_after(device, cursor_block)? else {
        return Ok(None);
    };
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
    let start = if removal_start > extent_start && removal_end == extent_end {
        tail_segment_start(fs, &extent, extent_start, removal_start, removal_end)?
    } else {
        removal_start
    };
    let end = segment_end(fs, &extent, extent_start, start, removal_end)?;
    let splits = removal_is_inside_extent(extent_start, extent_end, start, end)
        && tree.hole_splits_node(device, start, end)?;
    Ok(Some(PlannedSegment {
        segment: extent_segment(&extent, extent_start, start, end)?,
        next_logical: if start > removal_start {
            removal_start
        } else {
            end
        },
        splits,
    }))
}

/// The end of a segment that starts at logical block `start` of `extent`: the
/// first block-group boundary, or the longest extent the on-disk format holds,
/// whichever comes first, and no further than `limit`.
fn segment_end(
    fs: &Ext4FileSystem,
    extent: &Ext4Extent,
    extent_start: u64,
    start: u64,
    limit: u64,
) -> Ext4Result<u64> {
    let physical_start = extent_block(extent, extent_start, start)?;
    let (_, relative_start) = fs.block_allocator.global_to_group(physical_start)?;
    let group_remaining = fs
        .superblock
        .s_blocks_per_group
        .checked_sub(relative_start.raw())
        .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:block_group"))?;
    let capacity = core::cmp::min(u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN), group_remaining);
    let end = limit.min(
        start
            .checked_add(u64::from(capacity))
            .ok_or_else(Ext4Error::file_too_large)?,
    );
    if end <= start {
        return Err(Ext4Error::corrupted().with_operation("extent:restart_without_progress"));
    }
    Ok(end)
}

/// The physical block that `extent` maps logical block `logical` to.
fn extent_block(extent: &Ext4Extent, extent_start: u64, logical: u64) -> Ext4Result<AbsoluteBN> {
    let offset = u32::try_from(logical - extent_start).map_err(|_| Ext4Error::overflow())?;
    AbsoluteBN::new(extent.start_block()).checked_add(offset)
}

/// The removal segment of `extent` between logical blocks `start` and `end`.
fn extent_segment(
    extent: &Ext4Extent,
    extent_start: u64,
    start: u64,
    end: u64,
) -> Ext4Result<ExtentRemovalSegment> {
    let len = u32::try_from(end - start).map_err(|_| Ext4Error::overflow())?;
    Ok(ExtentRemovalSegment {
        logical_start: u32::try_from(start).map_err(|_| Ext4Error::file_too_large())?,
        physical_start: extent_block(extent, extent_start, start)?,
        len: u16::try_from(len).map_err(|_| Ext4Error::overflow())?,
    })
}

/// Notes the block group that holds `segment`'s data, once.
fn add_data_group(
    fs: &Ext4FileSystem,
    groups: &mut Vec<BGIndex>,
    segment: &ExtentRemovalSegment,
) -> Ext4Result<()> {
    let added = extent_allocation_groups(
        fs,
        &[(segment.physical_start, u32::from(segment.len))],
        &[],
        &[],
    )?;
    for group in added {
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    Ok(())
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

fn extent_removal_chunk_credits(
    fs: &Ext4FileSystem,
    depth: u16,
    segments: usize,
    data_groups: &[BGIndex],
    node_groups: usize,
) -> Ext4Result<TransactionCredits> {
    // One removal of a segment can dirty one extent node per tree level and
    // detach at most one node per level. When the root is left with a single
    // child, that child is folded into the inode and detached as well, so an
    // external tree can release one node more than its depth. A detached node
    // is either already one of the touched extent nodes or consumes its
    // reserved credit as a revoke, so no additional term is required for the
    // nodes themselves.
    let released_nodes = released_node_bound(depth);
    // Every released data or metadata block can dirty one block bitmap and
    // one group descriptor, and can write another bitmap out of a full cache.
    // The released nodes lie in the groups that hold the tree's nodes, and a
    // step releases at most one per segment and tree level, so that count
    // bounds the groups they add. The count of the groups the tree really
    // occupies is kept across the steps that split nothing, which only shrink
    // the tree, so it is paid for once and again only after a split.
    // The inode-table block and superblock consume the final two credits.
    let released_groups = released_nodes
        .checked_mul(segments)
        .ok_or_else(Ext4Error::overflow)?;
    let allocation_groups = data_groups
        .len()
        .checked_add(node_groups.min(released_groups))
        .ok_or_else(Ext4Error::overflow)?;
    let metadata_credits = segments
        .checked_mul(usize::from(depth))
        .and_then(|nodes| {
            allocation_groups
                .checked_mul(fs.bitmap_cache.change_credits(fs.group_count))
                .and_then(|groups| nodes.checked_add(groups))
        })
        .and_then(|credits| credits.checked_add(2))
        .ok_or_else(Ext4Error::overflow)?;
    let revoke_records = segments
        .checked_mul(released_nodes)
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        revoke_records,
    ))
}

/// Removes every mapping of an orphaned regular file, one bounded step at a
/// time, for its final reap.
///
/// A step removes the blocks of as many extents as its credits allow, each
/// lying in one block group and at most 32768, and commits on its own. The
/// inode stays on the orphan list throughout, so after a power loss between two
/// steps, recovery at mount finds what is left mapped and resumes the reap.
/// Before anything changes, every node of the tree is read and checked, and an
/// extent that shares a block with one of the tree's nodes is refused; each
/// step then searches for the extent it removes. The overlap check holds a
/// fixed number of nodes at a time and no step holds a list of the tree or of
/// its extents, so memory does not grow with the file, and neither does the
/// work a step spends on the tree.
pub(super) fn remove_every_extent_mapping_for_reap<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_end: u64,
) -> Ext4Result<()> {
    // The reap does not go through `prepare_extent_mapping_removal`, which runs
    // this check for a truncate and a punch, so it runs the check itself before
    // a step frees a block. Its first walk over the extents reads and checks
    // every node unless it refuses first.
    crate::file::delete::refuse_extent_own_tree_overlap(fs, device, inode_num, inode)?;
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
    let mut budget = StepBudget {
        credit_limit,
        node_groups: NodeGroups::default(),
    };
    while cursor < full_end {
        let Some(chunk) = prepare_extent_mapping_removal_chunk(
            device,
            fs,
            inode_num,
            inode,
            cursor,
            full_end,
            &mut budget,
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
