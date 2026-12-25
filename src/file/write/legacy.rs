//! Legacy indirect writes, in handles that each leave a complete file.

use core::ops::Range;

use super::*;

/// The inode-table block and the superblock.
const FIXED_CREDITS: usize = 2;
/// The bitmap and the descriptor of a group, and another dirty bitmap that
/// loading this one can write out of a full cache.
const CREDITS_PER_GROUP: usize = 3;

/// Writes through the legacy block map.
///
/// The write is a sequence of steps, each of which fits one handle and leaves
/// the file complete up to its size: a step allocates its missing blocks,
/// writes their bytes to the device before the handle can commit, and grows
/// the size to cover them. A step that fails before it writes a mapped block
/// in place changes no metadata; a step that attempts such a write applies the
/// write metadata first, so a failure from there leaves the set-ID bits cleared
/// and the times advanced once for that step. The steps before it stay, so the
/// file keeps a valid beginning of the write and the caller may repeat it. A
/// write that fits one handle is one step.
pub(super) fn write_legacy_inode_data<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    write: WriteSlice<'_>,
) -> Ext4Result<()> {
    let block_bytes = fs.block_size() as u64;
    let start = write.offset / block_bytes;
    let end = (write.end - 1) / block_bytes + 1;
    // Each block adds at most its pointer blocks on three levels.
    fs.release_freed_blocks_for(device, 0, (end - start).saturating_mul(4))?;

    let mut lbn = start;
    while lbn < end {
        let step = fitting_step(device, fs, lbn..end)?;
        lbn = step.end;
        write_step(device, fs, inode_num, &write, step)?;
    }
    Ok(())
}

/// A beginning of `range` that a transaction of the journal can hold, halved
/// until it fits, or its first block.
fn fitting_step<B: BlockIo>(
    device: &Jbd2Dev<B>,
    fs: &Ext4FileSystem,
    range: Range<u64>,
) -> Ext4Result<Range<u64>> {
    let mut step = range;
    if let Some(limit) = device.transaction_credit_limit()? {
        while step.end - step.start > 1
            && device.transaction_credit_cost(step_credits(fs, &step)?.into())? > limit
        {
            step.end = step.start + (step.end - step.start) / 2;
        }
    }
    Ok(step)
}

/// An upper bound of the metadata blocks that a step over `range` changes.
fn step_credits(fs: &Ext4FileSystem, range: &Range<u64>) -> Ext4Result<usize> {
    let pointer_blocks = crate::indirect::pointer_blocks_of_range(fs.block_size(), range)?;
    let allocations = (range.end - range.start).saturating_add(pointer_blocks);
    let groups = u64::from(fs.group_count).min(allocations);
    let groups = usize::try_from(groups).map_err(|_| Ext4Error::overflow())?;
    usize::try_from(pointer_blocks)
        .ok()
        .and_then(|blocks| blocks.checked_add(groups.checked_mul(CREDITS_PER_GROUP)?))
        .and_then(|credits| credits.checked_add(FIXED_CREDITS))
        .ok_or_else(Ext4Error::overflow)
}

fn write_step<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    write: &WriteSlice<'_>,
    range: Range<u64>,
) -> Ext4Result<()> {
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    let step_end = range.end.saturating_mul(fs.block_size() as u64);
    let size = inode.size().max(write.end.min(step_end));

    // Bytes of mapped blocks need no handle: no metadata depends on them, and
    // a handle that fails would restore the cache to older bytes.
    let mut write_metadata_applied = false;
    let mut missing = Vec::new();
    for lbn in range.clone() {
        let logical = u32::try_from(lbn).map_err(|_| Ext4Error::file_too_large())?;
        match resolve_inode_block(fs, device, inode_num, &mut inode, logical)? {
            Some(physical) => {
                if !write_metadata_applied {
                    inode = apply_write_metadata(device, fs, inode_num)?;
                    write_metadata_applied = true;
                }
                write_inode_block_data(device, fs, physical, lbn, write, false)?;
            }
            None => missing.push(logical),
        }
    }
    if missing.is_empty() {
        return set_size(
            device,
            fs,
            inode_num,
            &mut inode,
            size,
            write_metadata_applied,
        );
    }

    let credits = step_credits(fs, &range)?;
    let counters_before = fs.group_counter_snapshot();
    fs.with_metadata_transaction(device, credits, |fs, device| {
        let mut run = NewRun::default();
        for logical in missing {
            let physical = crate::indirect::allocate_legacy_inode_block(
                fs, device, inode_num, &mut inode, logical,
            )?;
            if !run.extend(u64::from(logical), physical) {
                run.write(device, fs, write)?;
                run = NewRun::new(u64::from(logical), physical);
            }
        }
        run.write(device, fs, write)?;
        set_size(
            device,
            fs,
            inode_num,
            &mut inode,
            size,
            write_metadata_applied,
        )?;
        fs.flush_split_metadata(device, inode_num, &counters_before)
    })
}

fn set_size<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    size: u64,
    write_metadata_applied: bool,
) -> Ext4Result<()> {
    inode.i_size_lo = size as u32;
    inode.i_size_high = (size >> 32) as u32;
    let update = if write_metadata_applied {
        Ext4InodeMetadataUpdate::preserve_write_metadata()
    } else {
        Ext4InodeMetadataUpdate::write_access()
    };
    fs.finalize_inode_update(device, inode_num, inode, update)
}

/// New blocks that are contiguous in the file and on the device.
#[derive(Default)]
struct NewRun {
    lbn: u64,
    physical: Option<AbsoluteBN>,
    count: u32,
}

impl NewRun {
    fn new(lbn: u64, physical: AbsoluteBN) -> Self {
        Self {
            lbn,
            physical: Some(physical),
            count: 1,
        }
    }

    /// Adds the next block, or returns `false` when it does not follow.
    fn extend(&mut self, lbn: u64, physical: AbsoluteBN) -> bool {
        let follows = self.lbn + u64::from(self.count) == lbn
            && self
                .physical
                .is_some_and(|start| start.raw() + u64::from(self.count) == physical.raw());
        if follows {
            self.count += 1;
        }
        follows
    }

    /// Writes the bytes to the device, with zeros around a partial block.
    fn write<B: BlockIo>(
        &self,
        device: &mut Jbd2Dev<B>,
        fs: &mut Ext4FileSystem,
        write: &WriteSlice<'_>,
    ) -> Ext4Result<()> {
        let Some(physical) = self.physical else {
            return Ok(());
        };
        let block_bytes = fs.block_size() as u64;
        let mut lbn = self.lbn;
        let mut end = lbn + u64::from(self.count);
        if write.offset > lbn * block_bytes {
            self.write_partial_block(device, fs, write, lbn)?;
            lbn += 1;
        }
        if end > lbn && write.end < end * block_bytes {
            end -= 1;
            self.write_partial_block(device, fs, write, end)?;
        }
        if end == lbn {
            return Ok(());
        }
        write_full_block_run(
            device,
            fs,
            physical.checked_add((lbn - self.lbn) as u32)?,
            lbn,
            write.offset,
            write.data,
            (end - lbn) as u32,
        )
    }

    fn write_partial_block<B: BlockIo>(
        &self,
        device: &mut Jbd2Dev<B>,
        fs: &mut Ext4FileSystem,
        write: &WriteSlice<'_>,
        lbn: u64,
    ) -> Ext4Result<()> {
        let Some(start) = self.physical else {
            return Ok(());
        };
        let block_size = fs.block_size();
        let block_start = lbn * block_size as u64;
        let from = write.offset.max(block_start);
        let to = write.end.min(block_start + block_size as u64);
        let mut block = alloc::vec![0; block_size];
        let target = (from - block_start) as usize..(to - block_start) as usize;
        let source = (from - write.offset) as usize..(to - write.offset) as usize;
        block[target].copy_from_slice(&write.data[source]);
        fs.datablock_cache.write_run(
            device,
            start.checked_add((lbn - self.lbn) as u32)?,
            1,
            &block,
        )
    }
}
