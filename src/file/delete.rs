use alloc::collections::BTreeSet;
use core::ops::ControlFlow;

use super::{
    xattr::{external_store_revoke_records, read_external_store, release_external_store},
    *,
};
use crate::{
    entries::{decode_directory_record_length, encode_directory_record_length},
    extents_tree::ExtentTreeItem,
    hashtree::Ext4InodeHashTreeExt,
};

// Linux uses EXT4_DATA_TRANS_BLOCKS for both unlink and rmdir. Extent
// filesystems without writable quota support reserve 20 + 6 - 2 blocks.
const UNLINK_TRANSACTION_CREDITS: usize = 24;

// ext4_evict_inode starts with ext4_blocks_for_truncate() plus six final
// cleanup credits, subtracting the three bitmap/group/inode credits already
// counted by truncate. Quota is not implemented yet, so the base is 24 + 3.
const REAP_BASE_TRANSACTION_CREDITS: usize = 27;
const REAP_MAX_TRANSACTION_DATA: u64 = 64;
// Once a restarted truncate has removed every mapping, final reap can touch
// at most the target and predecessor inode-table blocks, the inode bitmap,
// one group-descriptor block, and the superblock. Loading the inode bitmap
// into a full cache may also write out one dirty bitmap.
const EMPTY_REAP_TRANSACTION_CREDITS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DentryReplacement {
    pub inode: InodeNumber,
    pub file_type: u8,
}

/// Result of removing one non-directory name from a parent directory.
///
/// A zero `remaining_links` value means the inode is still allocated on the
/// ext4 orphan chain and must be reaped only after the VFS has released its
/// final live inode reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct UnlinkOutcome {
    /// Inode whose directory entry was removed.
    pub inode: InodeNumber,
    /// Hard-link count remaining after removal; zero means the inode must be
    /// reaped once its final live reference is dropped.
    pub remaining_links: u16,
}

impl UnlinkOutcome {
    /// Returns whether the removed inode has no remaining links and requires
    /// deferred reaping.
    pub const fn requires_reap(self) -> bool {
        self.remaining_links == 0
    }
}

fn ensure_inode_free_is_supported(fs: &Ext4FileSystem, inode: &Ext4Inode) -> Ext4Result<()> {
    if crate::indirect::has_legacy_indirect_mapping(fs, inode) {
        return Err(Ext4Error::unsupported().with_operation("indirect:free"));
    }
    Ok(())
}

pub(crate) fn preflight_inode_free<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
) -> Ext4Result<()> {
    if !inode.uses_extents() {
        crate::indirect::collect_legacy_inode_ownership(fs, block_dev, inode_num, inode)?;
    }
    Ok(())
}

fn truncate_legacy_indirect_mapping_before_free<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<()> {
    if crate::indirect::has_legacy_indirect_mapping(fs, inode) {
        crate::file::truncate_inode_for_reap(block_dev, fs, inode_num)?;
        *inode = fs.get_inode_by_num(block_dev, inode_num)?;
    }
    Ok(())
}

/// A run of `len` blocks from `start`, one extent or one tree node.
///
/// A reap keeps runs rather than single blocks: a keep-size preallocation of
/// a terabyte is a few thousand extents but some 2^28 blocks of 4 KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BlockRun {
    start: u64,
    len: u32,
}

impl BlockRun {
    /// A run whose blocks all have block numbers, or none for an empty one.
    fn new(start: AbsoluteBN, len: u32) -> Ext4Result<Option<Self>> {
        if len == 0 {
            return Ok(None);
        }
        start
            .raw()
            .checked_add(u64::from(len))
            .ok_or_else(Ext4Error::overflow)?;
        Ok(Some(Self {
            start: start.raw(),
            len,
        }))
    }

    /// One past the last block; `new` checked that it fits.
    fn end(self) -> u64 {
        self.start + u64::from(self.len)
    }

    fn last(self) -> AbsoluteBN {
        AbsoluteBN::new(self.end() - 1)
    }

    fn blocks(self) -> impl Iterator<Item = AbsoluteBN> {
        (self.start..self.end()).map(AbsoluteBN::new)
    }
}

fn single_block_runs(blocks: Vec<AbsoluteBN>) -> Ext4Result<Vec<BlockRun>> {
    let mut runs = Vec::with_capacity(blocks.len());
    for block in blocks {
        runs.extend(BlockRun::new(block, 1)?);
    }
    Ok(runs)
}

/// Refuses `runs`, sorted by start, when two of them share a block.
///
/// Extents of a corrupt image may map one block more than once, and a reap
/// that freed such a block would free it twice. The reap refuses the inode
/// before it changes anything, as the legacy walk refuses a block it meets
/// twice, rather than guess which mapping owns the block.
fn refuse_overlapping_runs(runs: &[BlockRun]) -> Ext4Result<()> {
    let mut covered_end = 0;
    for run in runs {
        if run.start < covered_end {
            return Err(Ext4Error::corrupted().with_operation("inode:owned_block_overlap"));
        }
        covered_end = covered_end.max(run.end());
    }
    Ok(())
}

/// Whether a run of `first` shares a block with a run of `second`, both
/// sorted by start.
fn runs_overlap(first: &[BlockRun], second: &[BlockRun]) -> bool {
    let (mut i, mut j) = (0, 0);
    while let (Some(a), Some(b)) = (first.get(i), second.get(j)) {
        if a.end() <= b.start {
            i += 1;
        } else if b.end() <= a.start {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

struct InodeOwnedBlocks {
    data: Vec<BlockRun>,
    metadata: Vec<BlockRun>,
}

impl InodeOwnedBlocks {
    fn revoke_records(&self) -> Ext4Result<usize> {
        self.metadata.iter().try_fold(0usize, |total, run| {
            usize::try_from(run.len)
                .ok()
                .and_then(|len| total.checked_add(len))
                .ok_or_else(Ext4Error::overflow)
        })
    }

    /// The number of block groups the blocks lie in.
    fn group_count(&self, fs: &Ext4FileSystem) -> Ext4Result<usize> {
        let mut groups = BTreeSet::new();
        for run in self.data.iter().chain(&self.metadata) {
            let first = fs
                .block_allocator
                .global_to_group(AbsoluteBN::new(run.start))?
                .0
                .raw();
            let last = fs.block_allocator.global_to_group(run.last())?.0.raw();
            groups.extend(first..=last);
        }
        Ok(groups.len())
    }
}

/// The most runs a reap gathers to plan its transaction, at 16 bytes each.
///
/// A regular file with more loses its mappings first, one bounded transaction
/// at a time, as one too large for a single transaction does. A keep-size
/// preallocation of a terabyte on 4 KiB blocks is some 8192 extents, so a
/// plan of every run would grow with the reservation.
const REAP_RUN_LIMIT: usize = 1024;

/// The blocks an inode owns, as runs, or none for a regular extent file whose
/// runs pass [`REAP_RUN_LIMIT`]. The walk stops there, so a reap never holds
/// more of the tree than the limit and one node per level.
///
/// The runs of every extent count, written or unwritten: an unwritten extent
/// maps no data yet and may lie past the file size, but the inode still owns
/// it. A directory or symbolic link has no limit: neither can be
/// preallocated, so its size bounds its runs, and its blocks are metadata the
/// reap revokes in one transaction, which no batched removal does.
fn inode_owned_blocks<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<Option<InodeOwnedBlocks>> {
    ensure_inode_free_is_supported(fs, inode)?;
    let (mut mapped_runs, mut metadata) = if inode.uses_extents() {
        let limit = if inode.is_file() {
            REAP_RUN_LIMIT
        } else {
            usize::MAX
        };
        let mut mapped = Vec::new();
        let mut nodes = Vec::new();
        let walk = ExtentTree::with_filesystem(inode, fs, inode_num).walk(block_dev, |item| {
            match item {
                ExtentTreeItem::Node(block) => nodes.extend(BlockRun::new(block, 1)?),
                ExtentTreeItem::Extent(extent) => mapped.extend(BlockRun::new(
                    AbsoluteBN::new(extent.start_block()),
                    extent.len(),
                )?),
            }
            Ok(if mapped.len().saturating_add(nodes.len()) > limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        if walk.is_break() {
            return Ok(None);
        }
        (mapped, nodes)
    } else {
        (
            single_block_runs(
                crate::indirect::collect_legacy_inode_ownership(fs, block_dev, inode_num, inode)?
                    .into_data_blocks(),
            )?,
            Vec::new(),
        )
    };

    // Linux applies EXT4_FREE_BLOCKS_METADATA | EXT4_FREE_BLOCKS_FORGET to
    // directory and non-inline symlink mappings. Their payload blocks carry
    // filesystem structure and must be revoked just like external extent
    // nodes before allocator reuse.
    let mut data = if inode.is_dir() || inode.is_symlink() {
        metadata.append(&mut mapped_runs);
        Vec::new()
    } else {
        mapped_runs
    };
    data.sort_unstable();
    refuse_overlapping_runs(&data)?;
    metadata.sort_unstable();
    refuse_overlapping_runs(&metadata)?;
    if runs_overlap(&data, &metadata) {
        return Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"));
    }
    Ok(Some(InodeOwnedBlocks { data, metadata }))
}

/// Whether `run` holds a block of `sorted`, which is in order.
fn overlaps_a_sorted_node(run: BlockRun, sorted: &[AbsoluteBN]) -> bool {
    let index = sorted.partition_point(|node| node.raw() < run.start);
    sorted.get(index).is_some_and(|node| node.raw() < run.end())
}

/// Refuses a removal of extent mappings (a stepped reap, a truncate or a punch)
/// whose extent maps a block that is also one of its extent-tree nodes.
///
/// The planned path runs this check over the runs it gathers. A file too large
/// to plan loses its mappings in steps instead, and its tree may hold any
/// number of nodes, so the check holds no more than [`REAP_RUN_LIMIT`] of them
/// at once: one walk gathers the next nodes in tree order, and a second checks
/// every extent against them, before any block is freed. The memory it
/// holds stays fixed however large the file is; a tree of more nodes than the
/// limit costs two more walks for each further [`REAP_RUN_LIMIT`] nodes.
pub(crate) fn refuse_extent_own_tree_overlap<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
) -> Ext4Result<()> {
    refuse_extent_own_tree_overlap_in_chunks(fs, block_dev, inode_num, inode, REAP_RUN_LIMIT)
}

/// [`refuse_extent_own_tree_overlap`], holding at most `chunk` nodes at once.
pub(crate) fn refuse_extent_own_tree_overlap_in_chunks<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    chunk: usize,
) -> Ext4Result<()> {
    let mut passed = 0;
    loop {
        let (nodes, more) = tree_nodes_after(fs, block_dev, inode_num, inode, passed, chunk)?;
        if nodes.is_empty() {
            return Ok(());
        }
        let mut inode_copy = *inode;
        let walk = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num).walk(
            block_dev,
            |item| {
                if let ExtentTreeItem::Extent(extent) = item
                    && let Some(run) =
                        BlockRun::new(AbsoluteBN::new(extent.start_block()), extent.len())?
                    && overlaps_a_sorted_node(run, &nodes)
                {
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
        if walk.is_break() {
            return Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"));
        }
        if !more {
            return Ok(());
        }
        passed += chunk;
    }
}

/// The external tree nodes that follow the first `passed` in walk order, at
/// most `chunk` of them, sorted, and whether the walk stopped before its end.
pub(crate) fn tree_nodes_after<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    passed: usize,
    chunk: usize,
) -> Ext4Result<(Vec<AbsoluteBN>, bool)> {
    let mut seen = 0;
    let mut nodes = Vec::new();
    let mut inode_copy = *inode;
    let walk =
        ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num).walk(block_dev, |item| {
            if let ExtentTreeItem::Node(block) = item {
                if seen >= passed {
                    nodes.push(block);
                }
                seen += 1;
                if nodes.len() == chunk {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
    nodes.sort_unstable();
    Ok((nodes, walk.is_break()))
}

fn release_inode_owned_blocks<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    owned: InodeOwnedBlocks,
) -> Ext4Result<()> {
    for block in owned.data.into_iter().flat_map(BlockRun::blocks) {
        fs.datablock_cache.invalidate(block);
        fs.free_block(block_dev, block)?;
    }
    for block in owned.metadata.into_iter().flat_map(BlockRun::blocks) {
        block_dev.forget_detached_metadata(block)?;
        fs.datablock_cache.invalidate(block);
        fs.free_block(block_dev, block)?;
    }
    Ok(())
}

fn reap_transaction_credits(
    fs: &Ext4FileSystem,
    inode: &Ext4Inode,
    has_external_xattr: bool,
    revoke_records: usize,
    group_count: usize,
) -> Ext4Result<TransactionCredits> {
    let block_size = u32::try_from(fs.superblock.block_size())
        .map_err(|_| Ext4Error::corrupted().with_operation("orphan:reap_block_size"))?;
    let sectors_per_block = u64::from(block_size / 512);
    if sectors_per_block == 0 {
        return Err(Ext4Error::corrupted().with_operation("orphan:reap_block_size"));
    }
    let huge_file = fs
        .superblock
        .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
    let owned_blocks = inode.blocks_count(block_size, huge_file);
    if has_external_xattr && owned_blocks < sectors_per_block {
        return Err(Ext4Error::corrupted().with_operation("xattr:i_blocks"));
    }
    if owned_blocks == 0 {
        return Ok(TransactionCredits::metadata_with_revokes(
            EMPTY_REAP_TRANSACTION_CREDITS,
            revoke_records,
        ));
    }
    let data_credits = owned_blocks
        .div_ceil(sectors_per_block)
        .clamp(2, REAP_MAX_TRANSACTION_DATA);
    // Each group's block bitmap and descriptor change in this transaction.
    // Loading the bitmaps may also write out ones that were dirty before, as
    // far as the cache has no room. `group_count` leaves out the group of an
    // external xattr block: the base has room for its bitmap and descriptor,
    // and for the dirty bitmaps that loading it and the inode bitmap can
    // write out.
    let cache = fs.bitmap_cache.stats();
    let evicted = (cache.total_entries.saturating_add(group_count))
        .saturating_sub(cache.max_entries)
        .min(cache.dirty_entries);
    let group_credits = group_count
        .checked_mul(2)
        .and_then(|credits| credits.checked_add(evicted))
        .ok_or_else(Ext4Error::overflow)?;
    let metadata_credits = REAP_BASE_TRANSACTION_CREDITS
        .checked_add(
            usize::try_from(data_credits)
                .map_err(|_| Ext4Error::overflow())?
                .max(group_credits),
        )
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        revoke_records,
    ))
}

fn owned_reap_credits(
    fs: &Ext4FileSystem,
    inode: &Ext4Inode,
    has_external_xattr: bool,
    xattr_revoke_records: usize,
    owned_blocks: &InodeOwnedBlocks,
) -> Ext4Result<TransactionCredits> {
    let revoke_records = xattr_revoke_records
        .checked_add(owned_blocks.revoke_records()?)
        .ok_or_else(Ext4Error::overflow)?;
    let group_count = owned_blocks.group_count(fs)?;
    reap_transaction_credits(fs, inode, has_external_xattr, revoke_records, group_count)
}

fn flush_reap_metadata<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    counters_before: &[GroupCounters],
    orphan_predecessor: Option<InodeNumber>,
) -> Ext4Result<()> {
    fs.flush_changed_group_metadata(block_dev, counters_before)?;
    if let Some(predecessor) = orphan_predecessor {
        fs.inodetable_cache.flush(block_dev, predecessor)?;
    }
    fs.sync_superblock(block_dev)
}

/// The runs a reap frees and the credits its transaction needs, or none when
/// the runs pass [`REAP_RUN_LIMIT`]. `xattr` says whether an external
/// attribute block goes too, and how many revoke records it needs.
fn reap_plan<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    (has_xattr, xattr_revokes): (bool, usize),
) -> Ext4Result<Option<(InodeOwnedBlocks, TransactionCredits)>> {
    let Some(owned) = inode_owned_blocks(fs, block_dev, inode_num, inode)? else {
        return Ok(None);
    };
    let credits = owned_reap_credits(fs, inode, has_xattr, xattr_revokes, &owned)?;
    Ok(Some((owned, credits)))
}

/// Reclaims a zero-link inode after the VFS has dropped its final reference.
pub fn reap_unlinked_inode<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    if !fs.inode_is_allocated_checked(block_dev, inode_num)? {
        return Err(Ext4Error::not_found().with_operation("orphan:reap_unallocated"));
    }
    let mut inode = fs.get_inode_by_num(block_dev, inode_num)?;
    let was_directory = inode.is_dir();
    if inode.i_links_count != 0 {
        return Err(Ext4Error::invalid_input().with_operation("orphan:reap_linked"));
    }
    if !fs.orphan_contains(block_dev, inode_num)? {
        return Err(Ext4Error::not_found().with_operation("orphan:reap_not_listed"));
    }
    preflight_inode_free(fs, block_dev, inode_num, &inode)?;
    // Legacy indirect trees may require their own bounded transaction. The
    // zero-link inode remains durably orphaned across this boundary, so a
    // crash after mapping removal simply resumes the final reap on mount.
    truncate_legacy_indirect_mapping_before_free(fs, block_dev, inode_num, &mut inode)?;
    let external_xattr = read_external_store(block_dev, fs, &inode)?;
    let xattr_revokes = external_store_revoke_records(external_xattr.as_ref());
    let has_xattr = external_xattr.is_some();
    let reap = (has_xattr, xattr_revokes);
    let mut plan = reap_plan(fs, block_dev, inode_num, &mut inode, reap)?;
    // A file with more runs than a plan holds, or in more groups than one
    // transaction can hold, loses its mappings first, in as many
    // transactions as that takes. It stays orphaned, as a legacy inode does
    // above, so a power loss between two of them resumes the reap at mount.
    let fits = match (&plan, block_dev.transaction_credit_limit()?) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some((_, credits)), Some(limit)) => block_dev.transaction_credit_cost(*credits)? <= limit,
    };
    if !fits && inode.is_file() && inode.uses_extents() {
        crate::file::truncate_inode_for_reap(block_dev, fs, inode_num)?;
        inode = fs.get_inode_by_num(block_dev, inode_num)?;
        plan = reap_plan(fs, block_dev, inode_num, &mut inode, reap)?;
    }
    let (owned_blocks, credits) =
        plan.ok_or_else(|| Ext4Error::corrupted().with_operation("orphan:reap_mapping_remains"))?;
    let counters_before = fs.group_counter_snapshot();

    fs.with_metadata_transaction(block_dev, credits, |fs, block_dev| {
        if let Some(external_xattr) = external_xattr {
            release_external_store(block_dev, fs, external_xattr)?;
            inode.set_file_acl(0)?;
        }
        release_inode_owned_blocks(fs, block_dev, owned_blocks)?;

        // Keep i_dtime intact while the inode is on the orphan chain: it is
        // the next-inode pointer, not a wall-clock deletion time.
        inode.i_block = [0; 15];
        inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
        inode.i_blocks_lo = 0;
        inode.l_i_blocks_high = 0;
        inode.i_size_lo = 0;
        inode.i_size_high = 0;
        fs.finalize_inode_update(
            block_dev,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::link_count_change(),
        )?;

        let orphan_predecessor = fs.remove_orphan(block_dev, inode_num)?;
        fs.apply_inode_dtime(block_dev, inode_num, Ext4DtimeUpdate::SetNow)?;
        fs.free_inode(block_dev, inode_num)?;
        if was_directory {
            let (group, _) = fs.inode_allocator.global_to_group(inode_num)?;
            let descriptor = fs
                .get_group_desc_mut(group)
                .ok_or_else(Ext4Error::corrupted)?;
            let used = descriptor.used_dirs_count().saturating_sub(1);
            descriptor.bg_used_dirs_count_lo = (used & 0xffff) as u16;
            descriptor.bg_used_dirs_count_hi = (used >> 16) as u16;
        }
        flush_reap_metadata(fs, block_dev, &counters_before, orphan_predecessor)
    })
}

/// Effect on the named slot, independent from later orphan cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveEffect {
    /// No directory entry was removed from the slot.
    Unchanged,
    /// The selected name was removed; the outcome records the inode and its
    /// remaining link count.
    Removed(UnlinkOutcome),
    /// Editing began, but a journal abort makes rollback unprovable, so the
    /// slot state is unknown.
    Indeterminate,
}

impl NamespaceOutcome<RemoveEffect> {
    pub(crate) fn into_unlink_result(self) -> Ext4Result<UnlinkOutcome> {
        self.completion?;
        match self.effect {
            RemoveEffect::Removed(outcome) => Ok(outcome),
            _ => Err(Ext4Error::corrupted().with_operation("unlink:missing_effect")),
        }
    }
}

pub(crate) fn unlink_inode_at_with_effect<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
) -> NamespaceOutcome<RemoveEffect> {
    NamespaceOutcome::from_atomic_attempt(
        device,
        RemoveEffect::Unchanged,
        RemoveEffect::Indeterminate,
        |device, editing| {
            unlink_inode_at(fs, device, parent, name, editing).map(RemoveEffect::Removed)
        },
    )
}

pub(crate) fn unlink_empty_directory_at_with_effect<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
) -> NamespaceOutcome<RemoveEffect> {
    NamespaceOutcome::from_atomic_attempt(
        device,
        RemoveEffect::Unchanged,
        RemoveEffect::Indeterminate,
        |device, editing| {
            unlink_empty_directory_at(fs, device, parent, name, editing).map(RemoveEffect::Removed)
        },
    )
}

/// Removes one raw name below an already resolved parent directory.
fn unlink_inode_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
    editing: &mut bool,
) -> Ext4Result<UnlinkOutcome> {
    if name.is_reserved() {
        return Err(Ext4Error::invalid_input().with_operation("unlink:reserved_name"));
    }
    let parent_inode = fs.get_inode_by_num(block_dev, parent)?;
    let entry = find_named_entry_in_parent(fs, block_dev, parent, &parent_inode, name.as_bytes())?;
    let target_inode = fs.get_inode_by_num(block_dev, entry.ino)?;
    if target_inode.is_dir() {
        return Err(Ext4Error::is_dir());
    }

    let new_links = target_inode.decremented_links_count()?;
    if new_links == 0 {
        preflight_inode_free(fs, block_dev, entry.ino, &target_inode)?;
    }
    fs.with_metadata_transaction(block_dev, UNLINK_TRANSACTION_CREDITS, |fs, block_dev| {
        *editing = true;
        remove_named_entry_at(fs, block_dev, parent, &parent_inode, entry, name.as_bytes())?;
        fs.touch_parent_dir_for_entry_change(block_dev, parent)?;
        fs.set_inode_links_count(block_dev, entry.ino, new_links)?;
        if new_links == 0 {
            fs.add_orphan(block_dev, entry.ino)?;
        }
        fs.inodetable_cache.flush(block_dev, parent)?;
        fs.inodetable_cache.flush(block_dev, entry.ino)?;
        if new_links == 0 {
            fs.sync_superblock(block_dev)?;
        }
        Ok(())
    })?;
    Ok(UnlinkOutcome {
        inode: entry.ino,
        remaining_links: new_links,
    })
}

/// Removes an empty directory name while retaining its zero-link inode on the
/// orphan chain until the embedding VFS releases its final live reference.
fn unlink_empty_directory_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
    editing: &mut bool,
) -> Ext4Result<UnlinkOutcome> {
    if name.is_reserved() {
        return Err(Ext4Error::invalid_input().with_operation("rmdir:reserved_name"));
    }
    let parent_inode = fs.get_inode_by_num(block_dev, parent)?;
    if !parent_inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }
    let entry = find_named_entry_in_parent(fs, block_dev, parent, &parent_inode, name.as_bytes())?;
    let target_inode = fs.get_inode_by_num(block_dev, entry.ino)?;
    if !target_inode.is_dir() {
        return Err(Ext4Error::not_dir().with_operation("rmdir:target"));
    }
    let mut target_for_scan = target_inode;
    if !is_dir_empty(fs, block_dev, entry.ino, &mut target_for_scan)? {
        return Err(Ext4Error::not_empty());
    }
    preflight_inode_free(fs, block_dev, entry.ino, &target_inode)?;
    let parent_new_links = parent_inode.links_count_after_removing_directories(1)?;

    fs.with_metadata_transaction(block_dev, UNLINK_TRANSACTION_CREDITS, |fs, block_dev| {
        *editing = true;
        remove_named_entry_at(fs, block_dev, parent, &parent_inode, entry, name.as_bytes())?;
        let mut unlinked_target = target_inode;
        unlinked_target.i_links_count = 0;
        unlinked_target.i_size_lo = 0;
        unlinked_target.i_size_high = 0;
        fs.finalize_inode_update(
            block_dev,
            entry.ino,
            &mut unlinked_target,
            Ext4InodeMetadataUpdate::link_count_change(),
        )?;
        fs.add_orphan(block_dev, entry.ino)?;
        fs.set_inode_links_count(block_dev, parent, parent_new_links)?;
        fs.touch_parent_dir_for_entry_change(block_dev, parent)?;
        fs.inodetable_cache.flush(block_dev, entry.ino)?;
        fs.inodetable_cache.flush(block_dev, parent)?;
        fs.sync_superblock(block_dev)?;
        Ok(())
    })?;
    Ok(UnlinkOutcome {
        inode: entry.ino,
        remaining_links: 0,
    })
}

/// Remove a non-directory link from its parent directory.
pub fn unlink<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    link_path: &str,
) -> Ext4Result<UnlinkOutcome> {
    // Resolve the parent directory and target entry before mutating link
    // counts or directory contents.
    let norm_path = normalize_path(link_path);
    let (parent_path, child_name) = if let Some(pos) = norm_path.rfind('/') {
        let parent = if pos == 0 {
            "/".to_string()
        } else {
            norm_path[..pos].to_string()
        };
        let child = norm_path[pos + 1..].to_string();
        (parent, child)
    } else {
        ("/".to_string(), norm_path)
    };

    let (parent_ino, _) = match get_inode_with_num(fs, block_dev, &parent_path)? {
        Some(v) => v,
        None => return Err(Ext4Error::not_found()),
    };
    unlink_inode_at_with_effect(
        fs,
        block_dev,
        parent_ino,
        FileName::new(child_name.as_bytes())?,
    )
    .into_unlink_result()
}

fn remove_dentry_in_dir_block(
    superblock: &Ext4Superblock,
    parent_ino_num: InodeNumber,
    parent_inode: &Ext4Inode,
    data: &mut [u8],
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<bool> {
    let block_bytes = data.len();
    let entries_end = if crate::crc32c::ext4_superblock_has_metadata_csum(superblock) {
        block_bytes
            .checked_sub(usize::from(Ext4DirEntryTail::TAIL_LEN))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:delete_block_size"))?
    } else {
        block_bytes
    };
    let mut offset = 0usize;
    let mut previous = None;

    while offset < entries_end {
        let header = data
            .get(offset..offset + 8)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:delete_header"))?;
        let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let record_len =
            decode_directory_record_length(u16::from_le_bytes([header[4], header[5]]), block_bytes);
        let name_len = usize::from(header[6]);
        let record_end = offset.checked_add(record_len).ok_or_else(|| {
            Ext4Error::corrupted().with_operation("directory:delete_record_overflow")
        })?;
        let name_end = offset
            .checked_add(8)
            .and_then(|start| start.checked_add(name_len))
            .ok_or_else(Ext4Error::overflow)?;
        if record_len < 8
            || !record_len.is_multiple_of(4)
            || record_end > entries_end
            || name_end > record_end
        {
            return Err(Ext4Error::corrupted().with_operation("directory:delete_record"));
        }

        if offset == entry.offset {
            if inode != entry.ino.raw() || &data[offset + 8..name_end] != name_bytes {
                return Ok(false);
            }
            if let Some(previous_offset) = previous {
                let previous_raw_len =
                    u16::from_le_bytes([data[previous_offset + 4], data[previous_offset + 5]]);
                let previous_len = decode_directory_record_length(previous_raw_len, block_bytes);
                let merged_len = previous_len
                    .checked_add(record_len)
                    .ok_or_else(Ext4Error::overflow)?;
                let encoded =
                    encode_directory_record_length(merged_len, block_bytes).ok_or_else(|| {
                        Ext4Error::corrupted().with_operation("directory:delete_merged_rec_len")
                    })?;
                data[previous_offset + 4..previous_offset + 6]
                    .copy_from_slice(&encoded.to_le_bytes());
                data[offset..record_end].fill(0);
            } else {
                data[offset..offset + 4].fill(0);
                data[offset + 6..record_end].fill(0);
            }
            update_ext4_dirblock_csum32(
                superblock,
                parent_ino_num.raw(),
                parent_inode.i_generation,
                data,
            );
            return Ok(true);
        }
        if offset > entry.offset {
            return Ok(false);
        }
        previous = Some(offset);
        offset = record_end;
    }

    if offset != entries_end {
        return Err(Ext4Error::corrupted().with_operation("directory:delete_coverage"));
    }
    Ok(false)
}

fn try_remove_dentry_in_block<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino_num: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<bool> {
    let superblock = &fs.superblock;
    let mut remove_result = Ok(false);
    fs.datablock_cache
        .modify_metadata(block_dev, entry.phys, |data| {
            remove_result = remove_dentry_in_dir_block(
                superblock,
                parent_ino_num,
                parent_inode,
                data,
                entry,
                name_bytes,
            );
        })?;
    let removed = remove_result?;
    if removed {
        fs.datablock_cache.flush_metadata(block_dev, entry.phys)?;
    }
    Ok(removed)
}

/// Finds a child name in `parent_inode` with one directory scan (htree or linear).
pub(crate) fn find_named_entry_in_parent<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    name_bytes: &[u8],
) -> Ext4Result<ParentDirEntry> {
    let mut reader = MountedDirectoryRead::new(fs, block_dev, parent_ino, *parent_inode);
    find_named_entry(&mut reader, name_bytes)
}

/// Removes a dentry on a block returned by [`find_named_entry_in_parent`].
pub(crate) fn remove_named_entry_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<()> {
    if try_remove_dentry_in_block(fs, block_dev, parent_ino, parent_inode, entry, name_bytes)? {
        Ok(())
    } else {
        Err(Ext4Error::not_found())
    }
}

/// Replaces the inode and file type of an existing, precisely located dentry.
pub(crate) fn replace_named_entry_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
    replacement: DentryReplacement,
) -> Ext4Result<()> {
    let superblock = &fs.superblock;
    let mut replaced = false;
    fs.datablock_cache
        .modify_metadata(block_dev, entry.phys, |data| {
            let offset = entry.offset;
            let Some(header) = data.get(offset..offset + 8) else {
                return;
            };
            let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            let record_len = decode_directory_record_length(
                u16::from_le_bytes([header[4], header[5]]),
                data.len(),
            );
            let name_len = usize::from(header[6]);
            let Some(record_end) = offset.checked_add(record_len) else {
                return;
            };
            let Some(name_end) = offset.checked_add(8 + name_len) else {
                return;
            };
            if record_len < 8
                || record_end > data.len()
                || name_end > record_end
                || inode != entry.ino.raw()
                || &data[offset + 8..name_end] != name_bytes
            {
                return;
            }

            data[offset..offset + 4].copy_from_slice(&replacement.inode.raw().to_le_bytes());
            data[offset + 7] = replacement.file_type;
            if parent_inode.is_htree_indexed() && (name_bytes == b"." || name_bytes == b"..") {
                // Dot entries live in the index root, whose checksum is not
                // the ordinary leaf dirent-tail checksum.
                if !crate::checksum::update_ext4_dx_checksum(
                    superblock,
                    parent_ino.raw(),
                    parent_inode.i_generation,
                    data,
                ) {
                    data[offset..offset + 4].copy_from_slice(&entry.ino.raw().to_le_bytes());
                    data[offset + 7] = entry.file_type;
                    return;
                }
            } else {
                update_ext4_dirblock_csum32(
                    superblock,
                    parent_ino.raw(),
                    parent_inode.i_generation,
                    data,
                );
            }
            replaced = true;
        })?;
    if replaced {
        fs.datablock_cache.flush_metadata(block_dev, entry.phys)?;
        Ok(())
    } else {
        Err(Ext4Error::corrupted().with_operation("directory:stale_entry_location"))
    }
}

/// Removes a directory tree.
///
/// Each name is removed, and each inode released, in a handle of its own, so
/// power loss leaves a tree from which some names are gone. An inode with no
/// name is on the orphan chain until it is released.
pub fn delete_dir<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    path: &str,
) -> Ext4Result<()> {
    let path = normalize_path(path);
    if path == "/" {
        return Err(Ext4Error::busy());
    }
    let (inode_num, inode) =
        get_file_inode(fs, block_dev, &path)?.ok_or_else(Ext4Error::not_found)?;
    if !inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }
    let (parent_path, name) = path.rsplit_once('/').unwrap_or(("", &path));
    if FileName::new(name.as_bytes())?.is_reserved() {
        return Err(Ext4Error::invalid_input());
    }
    let parent_path = if parent_path.is_empty() {
        "/"
    } else {
        parent_path
    };
    let (parent, _) =
        get_inode_with_num(fs, block_dev, parent_path)?.ok_or_else(Ext4Error::corrupted)?;
    remove_tree(
        fs,
        block_dev,
        TreeDirectory {
            parent,
            name: name.as_bytes().to_vec(),
            inode_num,
            emptied: false,
        },
    )
}

/// A directory that a tree removal still has to empty or to remove.
struct TreeDirectory {
    parent: InodeNumber,
    name: Vec<u8>,
    inode_num: InodeNumber,
    emptied: bool,
}

/// Removes a tree in post-order, with an explicit stack so that a deep tree
/// does not rely on recursion.
fn remove_tree<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    top: TreeDirectory,
) -> Ext4Result<()> {
    let mut seen = BTreeSet::from([top.parent, top.inode_num]);
    let mut stack = alloc::vec![top];
    while let Some(mut directory) = stack.pop() {
        if directory.emptied {
            let name = FileName::new(&directory.name)?;
            let removed =
                unlink_empty_directory_at_with_effect(fs, block_dev, directory.parent, name)
                    .into_unlink_result()?;
            reap_unlinked_inode(fs, block_dev, removed.inode)?;
            continue;
        }

        let children = remove_files_of_directory(fs, block_dev, directory.inode_num)?;
        let parent = directory.inode_num;
        directory.emptied = true;
        stack.push(directory);
        for (inode_num, name) in children.into_iter().rev() {
            // A second name for a directory would lead the walk in a circle.
            if !seen.insert(inode_num) {
                return Err(Ext4Error::corrupted().with_operation("delete_dir:directory_cycle"));
            }
            stack.push(TreeDirectory {
                parent,
                name,
                inode_num,
                emptied: false,
            });
        }
    }
    Ok(())
}

/// Removes every name of a directory that is not a directory itself, and
/// returns the inodes and the names of the directories.
fn remove_files_of_directory<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    directory: InodeNumber,
) -> Ext4Result<Vec<(InodeNumber, Vec<u8>)>> {
    let mut children = Vec::new();
    for (child, name) in named_entries(fs, block_dev, directory)? {
        if fs.get_inode_by_num(block_dev, child)?.is_dir() {
            children.push((child, name));
            continue;
        }
        let removed = unlink_inode_at_with_effect(fs, block_dev, directory, FileName::new(&name)?)
            .into_unlink_result()?;
        if removed.requires_reap() {
            reap_unlinked_inode(fs, block_dev, removed.inode)?;
        }
    }
    Ok(children)
}

/// The entries of a directory besides `.` and `..`.
fn named_entries<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    directory: InodeNumber,
) -> Ext4Result<Vec<(InodeNumber, Vec<u8>)>> {
    let mut inode = fs.get_inode_by_num(block_dev, directory)?;
    let mut walk = MappedBlockWalk::new(&fs.superblock, &inode)?;
    let mut entries = Vec::new();
    while let Some(run) = walk.next_run_in(fs, block_dev, directory, &mut inode)? {
        for offset in 0..run.len {
            let block = run.physical_start.checked_add(offset)?;
            let cached = fs.datablock_cache.get_or_load(block_dev, block)?;
            for (entry, _) in DirEntryIterator::new(&cached.data) {
                if entry.is_dot() || entry.is_dotdot() {
                    continue;
                }
                let child = InodeNumber::new(entry.inode).map_err(|_| Ext4Error::corrupted())?;
                entries.push((child, entry.name.to_vec()));
            }
        }
    }
    Ok(entries)
}

/// Check whether a directory inode is empty (contains only `.` and `..`).
///
/// Returns `Ok(true)` if the directory has no real children, `Ok(false)` otherwise.
fn checked_directory_record(
    data: &[u8],
    offset: usize,
    inode_count: u32,
) -> Ext4Result<(u32, &[u8], usize)> {
    const HEADER_LEN: usize = 8;
    const MIN_RECORD_LEN: usize = 12;

    let header = data
        .get(offset..offset + HEADER_LEN)
        .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:record_header"))?;
    let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let record_len =
        decode_directory_record_length(u16::from_le_bytes([header[4], header[5]]), data.len());
    let name_len = usize::from(header[6]);
    let minimum_len = HEADER_LEN
        .checked_add(name_len)
        .and_then(|length| length.checked_add(3))
        .map(|length| length & !3)
        .ok_or_else(Ext4Error::overflow)?;
    let record_end = offset
        .checked_add(record_len)
        .ok_or_else(Ext4Error::overflow)?;
    let name_end = offset
        .checked_add(HEADER_LEN)
        .and_then(|start| start.checked_add(name_len))
        .ok_or_else(Ext4Error::overflow)?;
    let last_valid_start = data.len().saturating_sub(MIN_RECORD_LEN);
    if record_len < HEADER_LEN
        || !record_len.is_multiple_of(4)
        || record_len < minimum_len
        || record_end > data.len()
        || (record_end > last_valid_start && record_end != data.len())
        || name_end > record_end
        || inode > inode_count
    {
        return Err(Ext4Error::corrupted().with_operation("directory:record"));
    }
    Ok((inode, &data[offset + HEADER_LEN..name_end], record_end))
}

/// Returns whether a directory contains only `.` and `..` entries.
///
/// Validates directory-block checksums and the leading `.` and `..`
/// records. Returns false on the first other live entry, and errors when
/// `inode_num` is not a directory or its metadata is corrupted.
pub fn is_dir_empty<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<bool> {
    const DOT_RECORD_LEN: u64 = 12;
    const DOTDOT_RECORD_LEN: u64 = 12;

    if !inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }
    let directory_size = fs.inode_size(inode);
    if directory_size < DOT_RECORD_LEN + DOTDOT_RECORD_LEN {
        return Err(Ext4Error::corrupted().with_operation("directory:empty_size"));
    }

    // Each run is looked up when the scan reaches it, so the scan never holds
    // the directory's whole block map.
    let mut walk = MappedBlockWalk::new(&fs.superblock, inode)?;
    let superblock = fs.superblock;
    let inode_count = superblock.s_inodes_count;
    let generation = inode.i_generation;
    let indexed = inode.is_htree_indexed();
    let mut first_block_entries = 0usize;
    let mut first_run = true;

    while let Some(run) = walk.next_run_in(fs, block_dev, inode_num, inode)? {
        if first_run && run.logical_start != 0 {
            return Err(Ext4Error::corrupted().with_operation("directory:first_block_hole"));
        }
        first_run = false;
        for block in 0..run.len {
            let logical = run.logical_start + block;
            let phys = run.physical_start.checked_add(block)?;
            let cached = fs.datablock_cache.get_or_load(block_dev, phys)?;
            let block = DirectoryBlock {
                data: &cached.data,
                logical,
                directory: inode_num,
                generation,
                indexed,
            };
            if !block.holds_no_entry(&superblock, inode_count, &mut first_block_entries)? {
                return Ok(false);
            }
        }
    }
    if first_run {
        return Err(Ext4Error::corrupted().with_operation("directory:first_block_hole"));
    }
    if first_block_entries != 2 {
        return Err(Ext4Error::corrupted().with_operation("directory:dot_entries"));
    }
    Ok(true)
}

/// One block of a directory that [`is_dir_empty`] checks.
struct DirectoryBlock<'a> {
    data: &'a [u8],
    logical: u32,
    directory: InodeNumber,
    generation: u32,
    indexed: bool,
}

impl DirectoryBlock<'_> {
    /// Whether the block holds no entry besides `.` and `..`, after its
    /// checksum and records are checked. `first_block_entries` counts the
    /// `.` and `..` records found in logical block 0.
    fn holds_no_entry(
        &self,
        superblock: &Ext4Superblock,
        inode_count: u32,
        first_block_entries: &mut usize,
    ) -> Ext4Result<bool> {
        let data = self.data;
        let logical = self.logical;
        let inode_num = self.directory;
        let generation = self.generation;
        let dx_checksum = if self.indexed {
            crate::checksum::verify_ext4_dx_checksum(superblock, inode_num.raw(), generation, data)
        } else {
            None
        };
        let checksum_ok = dx_checksum.unwrap_or_else(|| {
            let has_required_tail = !crate::crc32c::ext4_superblock_has_metadata_csum(superblock)
                || data.get(data.len().saturating_sub(5)) == Some(&Ext4DirEntryTail::RESERVED_FT);
            has_required_tail
                && crate::checksum::verify_ext4_dirblock_checksum(
                    superblock,
                    inode_num.raw(),
                    generation,
                    data,
                )
        });
        if !checksum_ok {
            return Err(Ext4Error::checksum().with_operation("directory:block"));
        };

        let mut offset = 0usize;
        while offset < data.len() {
            let (entry_inode, name, next_offset) =
                checked_directory_record(data, offset, inode_count)?;
            if logical == 0 && *first_block_entries == 0 {
                if entry_inode != inode_num.raw() || name != b"." {
                    return Err(Ext4Error::corrupted().with_operation("directory:dot"));
                }
                *first_block_entries += 1;
            } else if logical == 0 && *first_block_entries == 1 {
                if entry_inode == 0 || name != b".." {
                    return Err(Ext4Error::corrupted().with_operation("directory:dotdot"));
                }
                *first_block_entries += 1;
            } else if entry_inode != 0 {
                return Ok(false);
            }
            offset = next_offset;
        }
        Ok(true)
    }
}

/// Remove a non-directory inode from its parent directory.
pub fn delete_file<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    path: &str,
) -> Ext4Result<()> {
    let outcome = unlink(fs, block_dev, path)?;
    if outcome.requires_reap() {
        reap_unlinked_inode(fs, block_dev, outcome.inode)?;
    }
    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    mod kills;
    #[cfg(feature = "USE_MULTILEVEL_CACHE")]
    mod xattr_group;

    use super::*;
    use crate::entries::{Ext4DirEntry2, decode_directory_record_length};

    fn write_directory_record(
        block: &mut [u8],
        offset: usize,
        inode: u32,
        record_len: u16,
        file_type: u8,
        name: &[u8],
    ) {
        block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
        block[offset + 4..offset + 6].copy_from_slice(&record_len.to_le_bytes());
        block[offset + 6] = name.len() as u8;
        block[offset + 7] = file_type;
        block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
    }

    #[test]
    fn delete_merges_the_previous_record_and_wipes_the_removed_record() {
        let mut block = alloc::vec![0xa5; 4096];
        write_directory_record(
            &mut block,
            0,
            11,
            16,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"before",
        );
        write_directory_record(
            &mut block,
            16,
            12,
            16,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"target",
        );
        write_directory_record(
            &mut block,
            32,
            13,
            4064,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"after",
        );
        let superblock = Ext4Superblock {
            s_feature_ro_compat: 0,
            ..Default::default()
        };
        let parent_ino = InodeNumber::new(2).expect("valid parent inode");
        let parent_inode = Ext4Inode {
            i_generation: 7,
            ..Default::default()
        };
        let entry = ParentDirEntry {
            ino: InodeNumber::new(12).expect("valid target inode"),
            phys: AbsoluteBN::new(1),
            offset: 16,
            file_type: Ext4DirEntry2::EXT4_FT_REG_FILE,
        };

        assert!(
            remove_dentry_in_dir_block(
                &superblock,
                parent_ino,
                &parent_inode,
                &mut block,
                entry,
                b"target",
            )
            .expect("delete target record")
        );
        assert_eq!(
            decode_directory_record_length(u16::from_le_bytes([block[4], block[5]]), block.len()),
            32
        );
        assert_eq!(&block[16..32], &[0; 16]);
        assert_eq!(u32::from_le_bytes(block[32..36].try_into().unwrap()), 13);
    }

    #[test]
    fn delete_first_record_preserves_compact_record_length() {
        let mut block = alloc::vec![0xa5; 65_536];
        write_directory_record(
            &mut block,
            0,
            12,
            0,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"target",
        );
        let superblock = Ext4Superblock {
            s_feature_ro_compat: 0,
            ..Default::default()
        };
        let parent_ino = InodeNumber::new(2).expect("valid parent inode");
        let parent_inode = Ext4Inode::default();
        let entry = ParentDirEntry {
            ino: InodeNumber::new(12).expect("valid target inode"),
            phys: AbsoluteBN::new(1),
            offset: 0,
            file_type: Ext4DirEntry2::EXT4_FT_REG_FILE,
        };

        assert!(
            remove_dentry_in_dir_block(
                &superblock,
                parent_ino,
                &parent_inode,
                &mut block,
                entry,
                b"target",
            )
            .expect("delete first target record")
        );
        assert_eq!(u32::from_le_bytes(block[..4].try_into().unwrap()), 0);
        assert_eq!(u16::from_le_bytes(block[4..6].try_into().unwrap()), 0);
        assert!(block[6..].iter().all(|byte| *byte == 0));
    }
}
