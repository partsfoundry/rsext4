//! Portable file-to-device extent inspection.

use alloc::vec::Vec;
use core::ops::ControlFlow;

use crate::{
    BlockIo, Ext4FileSystem, Jbd2Dev,
    bmalloc::InodeNumber,
    disknode::Ext4Inode,
    error::{Ext4Error, Ext4Result},
    extents_tree::{ExtentTree, ExtentTreeItem},
    indirect::visit_legacy_inode_blocks_with_reader,
    superblock::Ext4Superblock,
};

const MAX_LFS_FILESIZE: u64 = i64::MAX as u64;
const DIRECT_BLOCKS: u64 = 12;

/// Allocation state of one mapped file extent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentState {
    /// Extent blocks contain initialized file data.
    Initialized,
    /// Extent blocks are allocated but unwritten and read as zeroes.
    Unwritten,
    /// Metadata resides directly in the inode body rather than in a block.
    Inline,
}

/// On-disk mapping namespace selected for an extent query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentTarget {
    /// File data mappings.
    Data,
    /// External extended-attribute block mappings.
    ExtendedAttributes,
}

/// One byte-addressed file-to-device mapping returned for inspection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileExtent {
    /// Logical byte offset of the mapping within the file.
    pub logical_start: u64,
    /// Physical byte offset of the mapping on the device.
    pub physical_start: u64,
    /// Length of the mapping in bytes.
    pub length: u64,
    /// Allocation state of the mapped range.
    pub state: FileExtentState,
    /// Legacy indirect mappings are merged from adjacent block pointers.
    pub merged: bool,
}

/// Bounded result of one file extent query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileExtentMap {
    /// Materialized extent records, limited by the requested extent limit.
    pub extents: Vec<FileExtent>,
    /// Number of mappings reported by this query. In count-only mode this may
    /// exceed `extents.len()` because no extent records are materialized.
    pub mapped_extents: usize,
    /// Whether the result reached the final mapping in the requested range.
    pub complete: bool,
}

/// Inspects allocated inode mappings in a byte range without exposing disk structs.
///
/// The range may reach past the end of the file, where preallocation or an
/// unfinished shrink can hold blocks: a mapping there is reported like any other.
pub fn inspect_inode_extents<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    filesystem: &mut Ext4FileSystem,
    inode_number: InodeNumber,
    start: u64,
    length: u64,
    target: FileExtentTarget,
    extent_limit: usize,
) -> Ext4Result<FileExtentMap> {
    if length == 0 {
        return Err(Ext4Error::invalid_input().with_operation("inode:extent_query_length"));
    }
    let mut inode = filesystem.get_inode_by_num(device, inode_number)?;
    if !inode.is_file() && !inode.is_dir() {
        return Err(Ext4Error::unsupported().with_operation("inode:extent_query_type"));
    }

    let block_size = filesystem.block_size() as u64;
    let maximum_file_bytes = maximum_inode_bytes(filesystem, inode.uses_extents())?;
    if start > maximum_file_bytes {
        return Err(Ext4Error::file_too_large().with_operation("inode:extent_query_start"));
    }
    if target == FileExtentTarget::ExtendedAttributes {
        return super::xattr_extent::inspect_xattr_extent(
            device,
            filesystem,
            inode_number,
            &inode,
            start,
            length,
            extent_limit,
        );
    }
    let end = start.saturating_add(length).min(maximum_file_bytes);
    if start >= end {
        return Ok(FileExtentMap {
            extents: Vec::new(),
            mapped_extents: 0,
            complete: true,
        });
    }

    let query = ExtentQuery {
        start,
        end,
        block_size,
    };
    let mut mappings = ExtentCollector::new(extent_limit);
    if inode.uses_extents() {
        collect_extent_mappings(
            device,
            filesystem,
            inode_number,
            &mut inode,
            query,
            &mut mappings,
        )?;
    } else {
        collect_legacy_mappings(
            device,
            filesystem,
            inode_number,
            &mut inode,
            query,
            &mut mappings,
        )?;
    }

    Ok(mappings.finish())
}

/// The byte range a query asks about.
#[derive(Clone, Copy)]
struct ExtentQuery {
    start: u64,
    end: u64,
    block_size: u64,
}

impl ExtentQuery {
    /// The logical blocks the query's bytes touch: from the block holding its
    /// first byte to the one past the block holding its last.
    fn blocks(&self) -> core::ops::Range<u64> {
        self.start / self.block_size..self.end.div_ceil(self.block_size)
    }
}

/// Adds the extents that overlap the query, one at a time, stopping at the
/// first that starts past its end.
fn collect_extent_mappings<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    filesystem: &mut Ext4FileSystem,
    inode_number: InodeNumber,
    inode: &mut Ext4Inode,
    query: ExtentQuery,
    mappings: &mut ExtentCollector,
) -> Ext4Result<()> {
    let tree = ExtentTree::with_filesystem(inode, filesystem, inode_number);
    let _ = tree.walk(device, |item| {
        let ExtentTreeItem::Extent(extent) = item else {
            return Ok(ControlFlow::Continue(()));
        };
        let logical_start = u64::from(extent.ee_block)
            .checked_mul(query.block_size)
            .ok_or_else(Ext4Error::overflow)?;
        // A walk is in logical order, so nothing after this extent lies in
        // the range, and the walk can stop.
        if logical_start >= query.end {
            return Ok(ControlFlow::Break(()));
        }
        let extent_length = u64::from(extent.len())
            .checked_mul(query.block_size)
            .ok_or_else(Ext4Error::overflow)?;
        let physical_start = extent
            .start_block()
            .checked_mul(query.block_size)
            .ok_or_else(Ext4Error::overflow)?;
        mappings.push(
            query.start,
            query.end,
            FileExtent {
                logical_start,
                physical_start,
                length: extent_length,
                state: if extent.is_unwritten() {
                    FileExtentState::Unwritten
                } else {
                    FileExtentState::Initialized
                },
                merged: false,
            },
        )?;
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(())
}

/// Adds the legacy blocks that overlap the query, walking only the pointer
/// blocks that exist and reach it, so a long range over a small or sparse
/// file costs what the file maps, not the length of the range.
fn collect_legacy_mappings<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    filesystem: &mut Ext4FileSystem,
    inode_number: InodeNumber,
    inode: &mut Ext4Inode,
    query: ExtentQuery,
    mappings: &mut ExtentCollector,
) -> Ext4Result<()> {
    visit_legacy_inode_blocks_with_reader(
        crate::ext4::BlockMapContext::from_filesystem(filesystem),
        device,
        inode_number,
        inode,
        query.blocks(),
        &mut |logical_block, physical_block| {
            let logical_start = u64::from(logical_block)
                .checked_mul(query.block_size)
                .ok_or_else(Ext4Error::overflow)?;
            let physical_start = physical_block
                .raw()
                .checked_mul(query.block_size)
                .ok_or_else(Ext4Error::overflow)?;
            mappings.push(
                query.start,
                query.end,
                FileExtent {
                    logical_start,
                    physical_start,
                    length: query.block_size,
                    state: FileExtentState::Initialized,
                    merged: true,
                },
            )
        },
    )
}

/// Gathers the mappings a query returns, in logical order.
///
/// At most `extent_limit` records are held. The rest are merged into the last
/// record or counted without one, so the memory a query holds follows what it
/// returns rather than how many extents the file has.
struct ExtentCollector {
    mappings: Vec<FileExtent>,
    extent_limit: usize,
    /// The mappings the query reports, after merging adjacent ones.
    mapping_count: usize,
    /// The last mapping reported, held apart from `mappings` when the limit
    /// is reached, since a later mapping may continue it.
    last: Option<FileExtent>,
    /// Whether `last` is also the last record of `mappings`.
    last_is_stored: bool,
}

impl ExtentCollector {
    fn new(extent_limit: usize) -> Self {
        Self {
            mappings: Vec::new(),
            extent_limit,
            mapping_count: 0,
            last: None,
            last_is_stored: false,
        }
    }

    /// Records one mapping if it overlaps the query, merging it into the
    /// previous one where they are adjacent and alike.
    fn push(&mut self, query_start: u64, query_end: u64, mapping: FileExtent) -> Ext4Result<()> {
        let mapping_end = mapping
            .logical_start
            .checked_add(mapping.length)
            .ok_or_else(Ext4Error::overflow)?;
        if mapping.logical_start >= query_end || mapping_end <= query_start {
            return Ok(());
        }
        if let Some(last) = self.last.as_mut()
            && mapping_continues(last, &mapping)?
        {
            last.length = last
                .length
                .checked_add(mapping.length)
                .ok_or_else(Ext4Error::overflow)?;
            if self.last_is_stored
                && let Some(stored) = self.mappings.last_mut()
            {
                stored.length = last.length;
            }
            return Ok(());
        }
        self.mapping_count = self
            .mapping_count
            .checked_add(1)
            .ok_or_else(Ext4Error::overflow)?;
        let stored = self.mappings.len() < self.extent_limit;
        if stored {
            self.mappings.push(mapping);
        }
        self.last = Some(mapping);
        self.last_is_stored = stored;
        Ok(())
    }

    fn finish(self) -> FileExtentMap {
        FileExtentMap {
            mapped_extents: if self.extent_limit == 0 {
                self.mapping_count
            } else {
                self.mappings.len()
            },
            complete: self.extent_limit == 0 || self.mapping_count <= self.extent_limit,
            extents: self.mappings,
        }
    }
}

pub(super) fn finish_extent_map(
    mut mappings: Vec<FileExtent>,
    extent_limit: usize,
) -> Ext4Result<FileExtentMap> {
    let total = mappings.len();
    if extent_limit == 0 {
        mappings.clear();
    } else if mappings.len() > extent_limit {
        mappings.truncate(extent_limit);
    }
    Ok(FileExtentMap {
        mapped_extents: if extent_limit == 0 {
            total
        } else {
            mappings.len()
        },
        complete: extent_limit == 0 || total <= extent_limit,
        extents: mappings,
    })
}

/// The largest size a file of this kind may reach, as Linux computes it in
/// `ext4_max_size` for extent files and `ext4_max_bitmap_size` for legacy ones.
///
/// Without the `huge_file` read-only feature, `i_blocks` counts the 512-byte
/// sectors a file holds in 32 bits; with it, in 48 bits, and in filesystem
/// blocks once the inode sets `EXT4_HUGE_FILE_FL` (the ext4 format
/// documentation: `i_blocks_lo` of the inode, and bit 0x8 of
/// `s_feature_ro_compat`). The legacy limit counts the indirect blocks too.
/// The extent limit counts data blocks only, as Linux does, so the extent tree
/// blocks of a dense file can still take `i_blocks` past what it holds;
/// `Ext4Inode::set_blocks_count` refuses that count as `FileTooLarge`.
pub(super) fn maximum_inode_bytes(
    filesystem: &Ext4FileSystem,
    uses_extents: bool,
) -> Ext4Result<u64> {
    let block_size = filesystem.block_size() as u64;
    if block_size < 512 || !block_size.is_power_of_two() {
        return Err(Ext4Error::bad_superblock().with_operation("inode:maximum_file_block_size"));
    }
    let block_bits = block_size.trailing_zeros();
    let sector_shift = block_bits.checked_sub(9).ok_or_else(Ext4Error::overflow)?;
    let has_huge_files = filesystem
        .superblock
        .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);

    if uses_extents {
        let extent_limit = u64::from(u32::MAX)
            .checked_shl(block_bits)
            .ok_or_else(Ext4Error::overflow)?;
        let accounting_limit = if has_huge_files {
            MAX_LFS_FILESIZE
        } else {
            u64::from(u32::MAX)
                .checked_shr(sector_shift)
                .and_then(|blocks| blocks.checked_shl(block_bits))
                .ok_or_else(Ext4Error::overflow)?
        };
        return Ok(extent_limit.min(accounting_limit));
    }

    let pointers_per_block = block_size
        .checked_div(core::mem::size_of::<u32>() as u64)
        .filter(|pointers| *pointers != 0)
        .ok_or_else(|| Ext4Error::bad_superblock().with_operation("inode:maximum_file_pointers"))?;
    maximum_legacy_bytes(block_bits, sector_shift, pointers_per_block, has_huge_files)
}

fn maximum_legacy_bytes(
    block_bits: u32,
    sector_shift: u32,
    pointers_per_block: u64,
    has_huge_files: bool,
) -> Ext4Result<u64> {
    let upper_limit = if has_huge_files {
        (1_u64 << 48) - 1
    } else {
        u64::from(u32::MAX)
            .checked_shr(sector_shift)
            .ok_or_else(Ext4Error::overflow)?
    };
    let double = pointers_per_block
        .checked_mul(pointers_per_block)
        .ok_or_else(Ext4Error::overflow)?;
    let triple = double
        .checked_mul(pointers_per_block)
        .ok_or_else(Ext4Error::overflow)?;
    let tree_data_blocks = DIRECT_BLOCKS
        .checked_add(pointers_per_block)
        .and_then(|blocks| blocks.checked_add(double))
        .and_then(|blocks| blocks.checked_add(triple))
        .ok_or_else(Ext4Error::overflow)?;
    let full_tree_metadata = 3_u64
        .checked_add(
            pointers_per_block
                .checked_mul(2)
                .ok_or_else(Ext4Error::overflow)?,
        )
        .and_then(|blocks| blocks.checked_add(double))
        .ok_or_else(Ext4Error::overflow)?;

    let data_blocks = if tree_data_blocks
        .checked_add(full_tree_metadata)
        .ok_or_else(Ext4Error::overflow)?
        <= upper_limit
    {
        tree_data_blocks
    } else {
        let mut remaining = upper_limit
            .checked_sub(DIRECT_BLOCKS)
            .and_then(|blocks| blocks.checked_sub(pointers_per_block))
            .ok_or_else(Ext4Error::overflow)?;
        let mut metadata_blocks = 1_u64;
        if remaining < double {
            metadata_blocks = metadata_blocks
                .checked_add(1)
                .and_then(|blocks| {
                    divide_round_up(remaining, pointers_per_block)
                        .and_then(|indirect| blocks.checked_add(indirect))
                })
                .ok_or_else(Ext4Error::overflow)?;
        } else {
            metadata_blocks = metadata_blocks
                .checked_add(1)
                .and_then(|blocks| blocks.checked_add(pointers_per_block))
                .ok_or_else(Ext4Error::overflow)?;
            remaining = remaining
                .checked_sub(double)
                .ok_or_else(Ext4Error::overflow)?;
            metadata_blocks = metadata_blocks
                .checked_add(1)
                .and_then(|blocks| {
                    divide_round_up(remaining, pointers_per_block)
                        .and_then(|indirect| blocks.checked_add(indirect))
                })
                .and_then(|blocks| {
                    divide_round_up(remaining, double)
                        .and_then(|double_indirect| blocks.checked_add(double_indirect))
                })
                .ok_or_else(Ext4Error::overflow)?;
        }
        upper_limit
            .checked_sub(metadata_blocks)
            .ok_or_else(Ext4Error::overflow)?
    };

    Ok(data_blocks
        .checked_shl(block_bits)
        .ok_or_else(Ext4Error::overflow)?
        .min(MAX_LFS_FILESIZE))
}

fn divide_round_up(value: u64, divisor: u64) -> Option<u64> {
    value
        .checked_add(divisor.checked_sub(1)?)
        .map(|adjusted| adjusted / divisor)
}

pub(super) fn push_overlapping_extent(
    output: &mut Vec<FileExtent>,
    query_start: u64,
    query_end: u64,
    mapping: FileExtent,
) -> Ext4Result<()> {
    let mapping_end = mapping
        .logical_start
        .checked_add(mapping.length)
        .ok_or_else(Ext4Error::overflow)?;
    if mapping.logical_start >= query_end || mapping_end <= query_start {
        return Ok(());
    }

    if let Some(previous) = output.last_mut()
        && mapping_continues(previous, &mapping)?
    {
        previous.length = previous
            .length
            .checked_add(mapping.length)
            .ok_or_else(Ext4Error::overflow)?;
        return Ok(());
    }
    output.push(mapping);
    Ok(())
}

/// Whether `mapping` begins where `previous` ends, at the same physical block
/// and in the same state, so the two are one mapping of the file.
fn mapping_continues(previous: &FileExtent, mapping: &FileExtent) -> Ext4Result<bool> {
    let previous_logical_end = previous
        .logical_start
        .checked_add(previous.length)
        .ok_or_else(Ext4Error::overflow)?;
    let previous_physical_end = previous
        .physical_start
        .checked_add(previous.length)
        .ok_or_else(Ext4Error::overflow)?;
    Ok(previous_logical_end == mapping.logical_start
        && previous_physical_end == mapping.physical_start
        && previous.state == mapping.state
        && previous.merged == mapping.merged)
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
