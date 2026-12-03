//! Creates whose initial data needs more than one transaction.
//!
//! The file exists for its owner in one step, as in a single transaction: its
//! inode starts with no link on the orphan list, the data is written into it,
//! and the last transaction adds the entry and takes it off the list. A mount
//! after a crash finds it whole, or finds an orphan and frees it, its blocks
//! included.
//!
//! The classic orphan list of the ext4 disk format holds the inodes that
//! recovery must free. FreeBSD and OpenBSD ext2fs order a create the other way
//! round to the same end: the inode reaches the disk before its entry, and
//! fsck frees an inode that no entry names.

use super::*;
use crate::file::{io::preallocate::preallocation_transaction_credits, reap_unlinked_inode};

/// Blocks of initial data that one step writes. The step maps them with
/// bounded transactions and marks them written in one.
const STEP_BLOCKS: usize = 64;

/// Whether a create goes in stages: one transaction cannot hold its bound and
/// the journal holds the transactions of each stage. With background commits a
/// stage could stop for a commit that only the caller can make, and a retry
/// starts over, so the create stays in one transaction.
pub(super) fn takes_several_transactions<B: BlockIo>(
    device: &Jbd2Dev<B>,
    fs: &Ext4FileSystem,
    mode: u16,
    bound: usize,
) -> Ext4Result<bool> {
    let Some(limit) = device.transaction_credit_limit()? else {
        return Ok(false);
    };
    Ok(bound > limit
        && !device.has_background_commits()
        && mode & Ext4Inode::S_IFMT == Ext4Inode::S_IFREG
        && fs.superblock.has_extents()
        && preallocation_transaction_credits(fs)? <= limit)
}

/// Creates a regular file with its initial data in several transactions.
pub(super) fn create_file_in_stages<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    request: CreateEntryRequest<'_>,
    data: &[u8],
    file_type: u8,
) -> Ext4Result<Ext4Inode> {
    let number = create_orphan(device, fs, request, file_type)?;
    let published = write_initial_data(device, fs, number, data)
        .and_then(|()| publish_orphan(device, fs, request, number, data.len(), file_type));
    match published {
        Ok(inode) => Ok(inode),
        // Where the inode cannot be freed now it stays on the orphan list for
        // the next mount to free.
        Err(error) => Err(error_after_cleanup(
            error,
            reap_unlinked_inode(fs, device, number),
        )),
    }
}

fn create_orphan<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    request: CreateEntryRequest<'_>,
    file_type: u8,
) -> Ext4Result<InodeNumber> {
    let counters_before = fs.group_counter_snapshot();
    fs.with_metadata_transaction(device, CREATE_TRANSACTION_CREDITS, |fs, device| {
        let created = create_inode_at_inner(
            device,
            fs,
            request,
            CreateInodePayload::Empty,
            file_type,
            Publication::Orphan,
        )?;
        fs.inodetable_cache.flush(device, created.number)?;
        fs.flush_changed_group_metadata(device, &counters_before)?;
        fs.sync_superblock(device)?;
        Ok(created.number)
    })
}

/// Writes whole blocks, the last one filled up with zeros. A whole block goes
/// to the device before the transaction that marks its extent written; a part
/// of one would stay in the cache past that transaction.
fn write_initial_data<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    number: InodeNumber,
    data: &[u8],
) -> Ext4Result<()> {
    let block_size = fs.block_size();
    let mut offset = 0u64;
    for step in data.chunks(block_size.saturating_mul(STEP_BLOCKS)) {
        let whole = step.len().next_multiple_of(block_size);
        if whole == step.len() {
            write_inode_data(device, fs, number, offset, step)?;
        } else {
            let mut filled = step.to_vec();
            filled.resize(whole, 0);
            write_inode_data(device, fs, number, offset, &filled)?;
        }
        offset += step.len() as u64;
    }
    Ok(())
}

fn publish_orphan<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    request: CreateEntryRequest<'_>,
    number: InodeNumber,
    size: usize,
    file_type: u8,
) -> Ext4Result<Ext4Inode> {
    let mut parent = fs.get_inode_by_num(device, request.parent)?;
    let bound = credits::publication_credits(fs, &parent)?;
    let credits = credits::credits_within_journal(device, bound, CREATE_TRANSACTION_CREDITS)?;
    let counters_before = fs.group_counter_snapshot();
    fs.with_allocating_transaction(device, credits, 0, |fs, device| {
        insert_dir_entry_raw(
            fs,
            device,
            request.parent,
            &mut parent,
            number,
            request.name,
            file_type,
        )?;
        let predecessor = fs.remove_orphan(device, number)?;
        fs.modify_inode(device, number, |inode| {
            inode.i_links_count = 1;
            inode.set_size(size as u64);
        })?;
        for inode in [Some(number), Some(request.parent), predecessor]
            .into_iter()
            .flatten()
        {
            fs.inodetable_cache.flush(device, inode)?;
        }
        fs.flush_changed_group_metadata(device, &counters_before)?;
        fs.sync_superblock(device)?;
        fs.get_inode_by_num(device, number)
    })
}
