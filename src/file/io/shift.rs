//! Atomic replacement trees for collapse and insert range operations.

use super::{
    allocation::{
        add_allocation_group, add_allocation_groups_for_range, subtract_inode_data_blocks,
    },
    ranges::checked_range_end,
    *,
};
use crate::{bmalloc::BGIndex, endian::DiskFormat, extents_tree::ExtentTreeItem};
use core::ops::ControlFlow;

/// Removes a byte range and shifts all later extent mappings to the left.
pub fn collapse_range_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
) -> Ext4Result<()> {
    let end = checked_range_end(offset, len, "fallocate:collapse_zero_length")?;
    let block_bytes = fs.block_size() as u64;
    let alignment = fs.superblock.checked_cluster_size()?;
    if !offset.is_multiple_of(alignment) || !len.is_multiple_of(alignment) {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:collapse_alignment"));
    }
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    validate_extent_shift_inode(&inode, "fallocate:collapse_not_extent")?;
    if end >= inode.size() {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:collapse_eof"));
    }

    let start_lbn = offset / block_bytes;
    let end_lbn = end / block_bytes;
    let new_size = inode
        .size()
        .checked_sub(len)
        .ok_or_else(Ext4Error::overflow)?;
    rebuild_shifted_extent_mapping(
        device,
        fs,
        inode_num,
        &mut inode,
        ExtentRangeTransform::Collapse {
            start: start_lbn,
            end: end_lbn,
        },
        new_size,
    )
}

/// Inserts a hole and shifts all later extent mappings to the right.
pub fn insert_range_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
) -> Ext4Result<()> {
    checked_range_end(offset, len, "fallocate:insert_zero_length")?;
    let block_bytes = fs.block_size() as u64;
    let alignment = fs.superblock.checked_cluster_size()?;
    if !offset.is_multiple_of(alignment) || !len.is_multiple_of(alignment) {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:insert_alignment"));
    }
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    validate_extent_shift_inode(&inode, "fallocate:insert_not_extent")?;
    if offset >= inode.size() {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:insert_eof"));
    }
    let new_size = inode
        .size()
        .checked_add(len)
        .ok_or_else(Ext4Error::file_too_large)?;
    // As for a write: the file may extend no further than its last extent
    // can map and its `i_blocks` field can count.
    if new_size > maximum_inode_bytes(fs, true)? {
        return Err(
            Ext4Error::file_too_large().with_operation("fallocate:insert_maximum_file_size")
        );
    }

    rebuild_shifted_extent_mapping(
        device,
        fs,
        inode_num,
        &mut inode,
        ExtentRangeTransform::Insert {
            start: offset / block_bytes,
            len: len / block_bytes,
        },
        new_size,
    )
}

fn validate_extent_shift_inode(
    inode: &Ext4Inode,
    unsupported_operation: &'static str,
) -> Ext4Result<()> {
    if !inode.is_file() {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:not_regular"));
    }
    if !inode.uses_extents() {
        return Err(Ext4Error::unsupported().with_operation(unsupported_operation));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ExtentRangeTransform {
    Collapse { start: u64, end: u64 },
    Insert { start: u64, len: u64 },
}

/// The mappings an old extent turns into, and the part of it a collapse
/// releases.
///
/// Kept for the unit tests of the transform, which pin the shape of each
/// slice. The shift itself streams one extent at a time.
#[cfg(test)]
struct TransformedExtents {
    mappings: Vec<Ext4Extent>,
    released_data: Vec<(AbsoluteBN, u32)>,
}

/// What rebuilding the tree of an inode costs, counted without holding it.
struct ShiftedExtentFootprint {
    /// The mappings the rebuilt tree holds.
    mappings: usize,
    /// The data blocks the shift releases.
    released_data_blocks: u64,
    /// The groups that hold a released data block or an old tree node.
    released_groups: Vec<BGIndex>,
    /// The tree nodes the old tree holds.
    old_nodes: usize,
}

fn rebuild_shifted_extent_mapping<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    transform: ExtentRangeTransform,
    new_size: u64,
) -> Ext4Result<()> {
    let footprint = shifted_extent_footprint(device, fs, inode, inode_num, transform)?;
    let credits = shifted_extent_transaction_credits(fs, &footprint)?;
    let original_inode = *inode;
    let rebuilt = fs.with_allocating_transaction(device, credits, 0, |fs, device| {
        rebuild_shifted_extent_mapping_transaction(
            device,
            fs,
            inode_num,
            original_inode,
            transform,
            footprint,
            new_size,
        )
    })?;
    *inode = rebuilt;
    Ok(())
}

/// Counts what the rebuilt tree holds, one node and one extent at a time, so
/// the credit budget is known without holding the whole tree.
fn shifted_extent_footprint<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &Ext4FileSystem,
    inode: &Ext4Inode,
    inode_num: InodeNumber,
    transform: ExtentRangeTransform,
) -> Ext4Result<ShiftedExtentFootprint> {
    let mut inode_copy = *inode;
    let tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let mut footprint = ShiftedExtentFootprint {
        mappings: 0,
        released_data_blocks: 0,
        released_groups: Vec::new(),
        old_nodes: 0,
    };
    let mut slices = Vec::new();
    // Each leaf is checked for order when it is read, but not against the
    // next one. The shift finds extents by lookup, which would skip one that
    // starts inside its predecessor, so the walk that counts them refuses it.
    let mut previous_end = 0u64;
    let _ = tree.walk(device, |item| {
        match item {
            ExtentTreeItem::Node(block) => {
                footprint.old_nodes = footprint
                    .old_nodes
                    .checked_add(1)
                    .ok_or_else(Ext4Error::overflow)?;
                add_allocation_group(fs, &mut footprint.released_groups, block)?;
            }
            ExtentTreeItem::Extent(extent) => {
                if u64::from(extent.ee_block) < previous_end {
                    return Err(Ext4Error::corrupted().with_operation("extent:overlap_or_order"));
                }
                previous_end = u64::from(extent.ee_block) + u64::from(extent.len());
                slices.clear();
                let removed = transform_extent(&mut slices, &extent, transform)?;
                footprint.mappings = footprint
                    .mappings
                    .checked_add(slices.len())
                    .ok_or_else(Ext4Error::overflow)?;
                if let Some((physical_start, count)) = removed {
                    footprint.released_data_blocks = footprint
                        .released_data_blocks
                        .checked_add(u64::from(count))
                        .ok_or_else(Ext4Error::overflow)?;
                    add_allocation_groups_for_range(
                        fs,
                        &mut footprint.released_groups,
                        physical_start,
                        count,
                    )?;
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(footprint)
}

fn rebuild_shifted_extent_mapping_transaction<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    original_inode: Ext4Inode,
    transform: ExtentRangeTransform,
    footprint: ShiftedExtentFootprint,
    new_size: u64,
) -> Ext4Result<Ext4Inode> {
    let released_blocks = footprint
        .released_data_blocks
        .checked_add(u64::try_from(footprint.old_nodes).map_err(|_| Ext4Error::overflow())?)
        .ok_or_else(Ext4Error::overflow)?;

    // Build the replacement while the old tree remains allocated. The outer
    // filesystem transaction owns every fresh node until the new inode root,
    // allocation bitmaps, descriptors, and superblock are published together.
    let mut rebuilt = original_inode;
    rebuilt.write_extend_header();
    let mut old_inode = original_inode;
    stream_shifted_extent_mappings(
        device,
        fs,
        inode_num,
        &mut old_inode,
        &mut rebuilt,
        transform,
    )?;
    rebuilt.i_size_lo = new_size as u32;
    rebuilt.i_size_high = (new_size >> 32) as u32;
    let block_size = fs.block_size() as u32;
    let huge_file_feature = fs
        .superblock
        .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
    subtract_inode_data_blocks(&mut rebuilt, released_blocks, block_size, huge_file_feature)?;

    // The new nodes may lie in groups the old tree did not touch.
    let mut allocation_groups = footprint.released_groups;
    add_tree_node_groups(device, fs, inode_num, &mut rebuilt, &mut allocation_groups)?;

    // Publish the replacement root before returning any old physical block to
    // the allocator. Any later error still rolls the complete transaction back
    // to the original inode, allocator, cache, and device images.
    fs.finalize_inode_update(
        device,
        inode_num,
        &mut rebuilt,
        Ext4InodeMetadataUpdate::write_access(),
    )?;

    release_shifted_extent_mapping(device, fs, inode_num, &mut old_inode, transform)?;
    fs.inodetable_cache.flush(device, inode_num)?;
    fs.flush_block_allocation_groups(device, &allocation_groups)?;
    fs.sync_superblock(device)?;
    Ok(rebuilt)
}

/// Inserts every transformed mapping into `rebuilt`, one extent at a time.
///
/// Each lookup holds one node per level, so neither tree is ever held whole.
fn stream_shifted_extent_mappings<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    old_inode: &mut Ext4Inode,
    rebuilt: &mut Ext4Inode,
    transform: ExtentRangeTransform,
) -> Ext4Result<()> {
    let mut cursor = 0u32;
    let mut slices = Vec::new();
    let mut old_tree = ExtentTree::with_filesystem(old_inode, fs, inode_num);
    while let Some(extent) = old_tree.find_extent_at_or_after(device, cursor)? {
        slices.clear();
        let _ = transform_extent(&mut slices, &extent, transform)?;
        for slice in slices.iter().copied() {
            ExtentTree::with_filesystem(rebuilt, fs, inode_num).insert_extent(fs, slice, device)?;
        }
        let Some(next) = extent.ee_block.checked_add(extent.len()) else {
            break;
        };
        cursor = next;
    }
    Ok(())
}

/// Adds the groups that hold the rebuilt tree's external nodes to `groups`.
fn add_tree_node_groups<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    groups: &mut Vec<BGIndex>,
) -> Ext4Result<()> {
    let tree = ExtentTree::with_filesystem(inode, fs, inode_num);
    let _ = tree.walk(device, |item| {
        if let ExtentTreeItem::Node(block) = item {
            add_allocation_group(fs, groups, block)?;
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(())
}

/// Returns every block the shift releases to the allocator, after the new root
/// is published: the data inside a collapsed range, then the old tree's nodes.
///
/// The old inode still names the old tree, whose blocks stay allocated until
/// this runs, so each pass reads what it frees next, holding one node per
/// level.
fn release_shifted_extent_mapping<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    old_inode: &mut Ext4Inode,
    transform: ExtentRangeTransform,
) -> Ext4Result<()> {
    let mut cursor = 0u32;
    let mut old_tree = ExtentTree::with_filesystem(old_inode, fs, inode_num);
    while let Some(extent) = old_tree.find_extent_at_or_after(device, cursor)? {
        if let Some((physical_start, count)) = removed_extent_part(&extent, transform)? {
            for offset in 0..count {
                let block = physical_start.checked_add(offset)?;
                fs.datablock_cache.invalidate(block);
                fs.free_block(device, block)?;
            }
        }
        let Some(next) = extent.ee_block.checked_add(extent.len()) else {
            break;
        };
        cursor = next;
    }
    drop(old_tree);
    ExtentTree::with_filesystem(old_inode, fs, inode_num).free_external_nodes(fs, device)
}

fn shifted_extent_transaction_credits(
    fs: &Ext4FileSystem,
    footprint: &ShiftedExtentFootprint,
) -> Ext4Result<TransactionCredits> {
    let replacement_nodes = replacement_extent_metadata_blocks(fs, footprint.mappings)?;
    let group_count = usize::try_from(fs.group_count).map_err(|_| Ext4Error::overflow())?;
    let changed_groups = footprint
        .released_groups
        .len()
        .checked_add(replacement_nodes)
        .ok_or_else(Ext4Error::overflow)?
        .min(group_count);
    let changed_group_credits = changed_groups
        .checked_mul(fs.bitmap_cache.change_credits(fs.group_count))
        .ok_or_else(Ext4Error::overflow)?;

    // Every replacement node has one home block, while every old external
    // node is detached through an independent revoke before allocator reuse.
    // Each potentially affected allocation group contributes at most one
    // bitmap, one primary GDT block and one dirty bitmap that a full cache
    // writes out; the inode-table block and primary superblock are fixed.
    let metadata_credits = replacement_nodes
        .checked_add(changed_group_credits)
        .and_then(|credits| credits.checked_add(2))
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        footprint.old_nodes,
    ))
}

fn replacement_extent_metadata_blocks(
    fs: &Ext4FileSystem,
    extent_count: usize,
) -> Ext4Result<usize> {
    const INLINE_ROOT_ENTRIES: usize = 4;
    const FIRST_SPLIT_LEFT_ENTRIES: usize = 2;

    if extent_count <= INLINE_ROOT_ENTRIES {
        return Ok(0);
    }
    let header_size = Ext4ExtentHeader::disk_size();
    let entry_size = core::cmp::max(Ext4Extent::disk_size(), Ext4ExtentIdx::disk_size());
    let node_capacity = fs
        .block_size()
        .checked_sub(header_size)
        .ok_or_else(|| Ext4Error::bad_superblock().with_operation("extent:node_capacity"))?
        / entry_size;
    if node_capacity < INLINE_ROOT_ENTRIES {
        return Err(Ext4Error::bad_superblock().with_operation("extent:node_capacity"));
    }
    let split_occupancy = node_capacity
        .checked_add(1)
        .ok_or_else(Ext4Error::overflow)?
        / 2;

    let mut depth = 1u16;
    let mut level_nodes =
        external_nodes_for_sorted_entries(extent_count, split_occupancy, FIRST_SPLIT_LEFT_ENTRIES)?;
    let mut total_nodes = level_nodes;
    while level_nodes > INLINE_ROOT_ENTRIES {
        depth = depth.checked_add(1).ok_or_else(Ext4Error::overflow)?;
        if depth > ExtentTree::MAX_DEPTH {
            return Err(Ext4Error::file_too_large().with_operation("extent:depth_overflow"));
        }
        level_nodes = external_nodes_for_sorted_entries(
            level_nodes,
            split_occupancy,
            FIRST_SPLIT_LEFT_ENTRIES,
        )?;
        total_nodes = total_nodes
            .checked_add(level_nodes)
            .ok_or_else(Ext4Error::overflow)?;
    }
    Ok(total_nodes)
}

fn external_nodes_for_sorted_entries(
    entries: usize,
    split_occupancy: usize,
    first_split_left_entries: usize,
) -> Ext4Result<usize> {
    let trailing_entries = entries
        .checked_sub(first_split_left_entries)
        .ok_or_else(Ext4Error::overflow)?;
    trailing_entries
        .div_ceil(split_occupancy)
        .checked_add(1)
        .ok_or_else(Ext4Error::overflow)
}

/// Appends the mappings `extent` turns into under `transform`, and returns
/// the part of it a collapse releases.
fn transform_extent(
    output: &mut Vec<Ext4Extent>,
    extent: &Ext4Extent,
    transform: ExtentRangeTransform,
) -> Ext4Result<Option<(AbsoluteBN, u32)>> {
    let mut removed = None;
    let extent_start = u64::from(extent.ee_block);
    let extent_end = extent_start
        .checked_add(u64::from(extent.len()))
        .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
    match transform {
        ExtentRangeTransform::Collapse { start, end } => {
            let shift = end
                .checked_sub(start)
                .ok_or_else(|| Ext4Error::invalid_input().with_operation("extent:collapse"))?;
            if extent_end <= start {
                push_extent_slice(output, extent, extent_start, 0, extent.len())?;
            } else if extent_start >= end {
                push_extent_slice(
                    output,
                    extent,
                    extent_start
                        .checked_sub(shift)
                        .ok_or_else(Ext4Error::overflow)?,
                    0,
                    extent.len(),
                )?;
            } else {
                if extent_start < start {
                    let left_len =
                        u32::try_from(start - extent_start).map_err(|_| Ext4Error::overflow())?;
                    push_extent_slice(output, extent, extent_start, 0, left_len)?;
                }

                let removed_start = core::cmp::max(extent_start, start);
                let removed_end = core::cmp::min(extent_end, end);
                if removed_start < removed_end {
                    let physical_offset = u32::try_from(removed_start - extent_start)
                        .map_err(|_| Ext4Error::overflow())?;
                    let physical_start =
                        AbsoluteBN::new(extent.start_block()).checked_add(physical_offset)?;
                    let count = u32::try_from(removed_end - removed_start)
                        .map_err(|_| Ext4Error::overflow())?;
                    removed = Some((physical_start, count));
                }

                if extent_end > end {
                    let physical_offset =
                        u32::try_from(end - extent_start).map_err(|_| Ext4Error::overflow())?;
                    let right_len =
                        u32::try_from(extent_end - end).map_err(|_| Ext4Error::overflow())?;
                    push_extent_slice(
                        output,
                        extent,
                        end.checked_sub(shift).ok_or_else(Ext4Error::overflow)?,
                        physical_offset,
                        right_len,
                    )?;
                }
            }
        }
        ExtentRangeTransform::Insert { start, len } => {
            if extent_end <= start {
                push_extent_slice(output, extent, extent_start, 0, extent.len())?;
            } else if extent_start >= start {
                push_extent_slice(
                    output,
                    extent,
                    extent_start
                        .checked_add(len)
                        .ok_or_else(Ext4Error::file_too_large)?,
                    0,
                    extent.len(),
                )?;
            } else {
                let left_len =
                    u32::try_from(start - extent_start).map_err(|_| Ext4Error::overflow())?;
                push_extent_slice(output, extent, extent_start, 0, left_len)?;
                let right_len =
                    u32::try_from(extent_end - start).map_err(|_| Ext4Error::overflow())?;
                push_extent_slice(
                    output,
                    extent,
                    start
                        .checked_add(len)
                        .ok_or_else(Ext4Error::file_too_large)?,
                    left_len,
                    right_len,
                )?;
            }
        }
    }
    Ok(removed)
}

/// The part of `extent` a collapse releases, if any.
fn removed_extent_part(
    extent: &Ext4Extent,
    transform: ExtentRangeTransform,
) -> Ext4Result<Option<(AbsoluteBN, u32)>> {
    let mut slices = Vec::new();
    transform_extent(&mut slices, extent, transform)
}

/// Transforms every extent at once, for the unit tests that pin each slice.
#[cfg(test)]
fn transform_extents(
    old_extents: &[Ext4Extent],
    transform: ExtentRangeTransform,
) -> Ext4Result<TransformedExtents> {
    let mut mappings = Vec::new();
    let mut released_data = Vec::new();
    for extent in old_extents {
        if let Some(removed) = transform_extent(&mut mappings, extent, transform)? {
            released_data.push(removed);
        }
    }
    Ok(TransformedExtents {
        mappings,
        released_data,
    })
}

fn push_extent_slice(
    output: &mut Vec<Ext4Extent>,
    original: &Ext4Extent,
    logical_start: u64,
    physical_offset: u32,
    len: u32,
) -> Ext4Result<()> {
    if len == 0 {
        return Ok(());
    }
    let logical_start = u32::try_from(logical_start).map_err(|_| Ext4Error::file_too_large())?;
    let physical_start = AbsoluteBN::new(original.start_block()).checked_add(physical_offset)?;
    let mut extent = *original;
    extent.ee_block = logical_start;
    extent.ee_len = original
        .build_len_like(len)
        .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:range_slice"))?;
    extent.ee_start_lo = physical_start.raw() as u32;
    extent.ee_start_hi = (physical_start.raw() >> 32) as u16;
    output.push(extent);
    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
