//! Journal credits for adding a directory entry and for a create's payload.

use super::*;
use crate::endian::DiskFormat;
use crate::file::io::preallocate::group_descriptor_blocks;

/// The blocks that one metadata change can allocate and write.
#[derive(Clone, Copy)]
struct BlockBounds {
    allocated: usize,
    written: usize,
}

impl BlockBounds {
    const fn plus(self, other: Self) -> Self {
        Self {
            allocated: self.allocated.saturating_add(other.allocated),
            written: self.written.saturating_add(other.written),
        }
    }
}

/// Blocks for one entry more in `parent`.
///
/// An htree insertion can split the leaf and each index block on its path or
/// add a level above them, so it appends one block per level below the root
/// and writes each of them, its left sibling and the root. The extent tree of
/// the directory maps each appended block: a full path splits in the first of
/// them, which adds one block per external level and two for a full root, and
/// the others go into nodes that the first one wrote.
fn directory_insertion(fs: &Ext4FileSystem, parent: &Ext4Inode) -> BlockBounds {
    let appended = if fs
        .superblock
        .has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_LARGEDIR)
    {
        3
    } else {
        2
    };
    // The depth is the high half of the second word of the extent root.
    let extent_depth = if parent.i_flags & Ext4Inode::EXT4_EXTENTS_FL != 0 {
        ((parent.i_block[1] >> 16) as usize).min(5)
    } else {
        0
    };
    BlockBounds {
        allocated: appended + extent_depth + 2,
        written: (2 * appended + 1) + (2 * extent_depth + 2),
    }
}

/// Blocks for `blocks` blocks of initial data that each need an extent.
///
/// The data itself is not journaled. Extents are appended one by one and a
/// full node splits in halves, so each node but the last of a level and the
/// first one, which takes the few records of the inode's root, is at least
/// half full. A tree has at most five levels below its root.
fn initial_data(fs: &Ext4FileSystem, blocks: usize) -> BlockBounds {
    const ROOT_RECORDS: usize = 4;
    let record_bytes = fs
        .block_size()
        .saturating_sub(Ext4ExtentHeader::disk_size());
    let half_node = (record_bytes / Ext4Extent::disk_size() / 2).max(1);
    let mut nodes = 0usize;
    let mut records = blocks;
    for _ in 0..5 {
        if records <= ROOT_RECORDS || !fs.superblock.has_extents() {
            break;
        }
        records = records.div_ceil(half_node).saturating_add(1);
        nodes = nodes.saturating_add(records);
    }
    BlockBounds {
        allocated: blocks.saturating_add(nodes),
        written: nodes,
    }
}

/// Credits for the bounds and for the bitmaps, descriptors and inodes.
///
/// Each allocation can lie in a group of its own, with a bitmap and a
/// descriptor block, and loading its bitmap can write another dirty bitmap out
/// of a full cache. A new inode adds the same for its group. Two inode-table
/// blocks and the superblock are the last three.
fn transaction_credits(
    fs: &Ext4FileSystem,
    bounds: BlockBounds,
    new_inode: bool,
) -> Ext4Result<usize> {
    let groups = usize::try_from(fs.group_count).map_err(|_| Ext4Error::overflow())?;
    let bitmaps = bounds.allocated.min(groups) + usize::from(new_inode);
    let descriptors = bitmaps.min(group_descriptor_blocks(fs)?);
    bounds
        .written
        .checked_add(2 * bitmaps + descriptors + 3)
        .ok_or_else(Ext4Error::overflow)
}

/// Credits for a create whose initial data takes `data_blocks` blocks.
pub(super) fn create_credits(
    fs: &Ext4FileSystem,
    parent: &Ext4Inode,
    data_blocks: usize,
) -> Ext4Result<usize> {
    let bounds = directory_insertion(fs, parent).plus(initial_data(fs, data_blocks));
    transaction_credits(fs, bounds, true).map(|credits| credits.max(CREATE_TRANSACTION_CREDITS))
}

/// Credits for a new directory, whose one block is journaled.
pub(crate) fn mkdir_credits(
    fs: &Ext4FileSystem,
    parent: &Ext4Inode,
    minimum: usize,
) -> Ext4Result<usize> {
    let bounds = directory_insertion(fs, parent).plus(BlockBounds {
        allocated: 1,
        written: 1,
    });
    transaction_credits(fs, bounds, true).map(|credits| credits.max(minimum))
}

/// Credits for a name of an inode that exists.
pub(crate) fn link_credits(
    fs: &Ext4FileSystem,
    parent: &Ext4Inode,
    minimum: usize,
) -> Ext4Result<usize> {
    transaction_credits(fs, directory_insertion(fs, parent), false)
        .map(|credits| credits.max(minimum))
}

/// Credits for the first name of an inode on the orphan list. One more
/// inode-table block holds its predecessor on that list.
pub(super) fn publication_credits(fs: &Ext4FileSystem, parent: &Ext4Inode) -> Ext4Result<usize> {
    link_credits(fs, parent, 0).map(|credits| credits + 1)
}

/// Lowers a bound to what one transaction of the journal holds, but not below
/// `minimum`. A change that cannot be divided still fits a small journal in
/// all but its worst case.
pub(crate) fn credits_within_journal<B: BlockIo>(
    device: &Jbd2Dev<B>,
    credits: usize,
    minimum: usize,
) -> Ext4Result<usize> {
    Ok(match device.transaction_credit_limit()? {
        Some(limit) => credits.min(limit.max(minimum)),
        None => credits,
    })
}
