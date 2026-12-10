//! Path walking and inode block-resolution helpers.

use alloc::{collections::BTreeMap, vec::Vec};

use crate::{
    blockdev::*,
    bmalloc::{AbsoluteBN, InodeNumber},
    disknode::*,
    error::*,
    ext4::*,
    extents_tree::*,
    hashtree::*,
    indirect::{
        resolve_legacy_inode_block_with_reader, resolve_legacy_inode_blocks_with_reader,
        validate_legacy_block_count,
    },
    superblock::Ext4Superblock,
};

/// Resolves a logical block number to an absolute physical block number.
pub fn resolve_inode_block<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    logical_block: u32,
) -> Ext4Result<Option<AbsoluteBN>> {
    resolve_inode_block_with_reader(
        BlockMapContext::from_filesystem(fs),
        block_dev,
        inode_num,
        inode,
        logical_block,
    )
}

pub(crate) fn resolve_inode_block_with_reader<R: MetadataBlockRead>(
    context: BlockMapContext<'_>,
    reader: &mut R,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    logical_block: u32,
) -> Ext4Result<Option<AbsoluteBN>> {
    if inode.uses_extents() {
        let mut tree = ExtentTree::with_context(inode, context, inode_num);
        match tree.map_block_with_reader(reader, logical_block)? {
            ExtentBlockMapping::Hole | ExtentBlockMapping::Unwritten(_) => Ok(None),
            ExtentBlockMapping::Initialized(physical) => Ok(Some(physical)),
        }
    } else {
        resolve_legacy_inode_block_with_reader(context, reader, inode_num, inode, logical_block)
    }
}

/// Builds a logical-block to physical-block map of every initialized block of
/// an inode.
///
/// The map holds one entry for each mapped block that the inode's size can
/// hold, sorted by logical block number. Blocks mapped past the size are left
/// out, and a tree that maps more blocks than the device holds is refused as
/// corrupt. The map costs memory in proportion to the size of the file, which
/// the image chooses: to read a file or a directory without holding it, look
/// each block up with [`resolve_inode_block`] as it is reached.
pub fn resolve_inode_blocks<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<BTreeMap<u32, AbsoluteBN>> {
    resolve_inode_blocks_with_reader(
        BlockMapContext::from_filesystem(fs),
        block_dev,
        inode_num,
        inode,
    )
}

pub(crate) fn resolve_inode_blocks_with_reader<R: MetadataBlockRead>(
    context: BlockMapContext<'_>,
    reader: &mut R,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<BTreeMap<u32, AbsoluteBN>> {
    if !inode.uses_extents() {
        return resolve_legacy_inode_blocks_with_reader(context, reader, inode_num, inode);
    }

    let device_blocks = reader.total_blocks();
    let mut walk = MappedBlockWalk::new(context.superblock, inode)?;
    let mut out = BTreeMap::new();
    let mut claimed = 0u64;
    while let Some(run) = walk.next_run(context, reader, inode_num, inode)? {
        claimed = claimed.saturating_add(u64::from(run.len));
        if claimed > device_blocks {
            return Err(Ext4Error::corrupted().with_operation("extent:mapped_blocks"));
        }
        for offset in 0..run.len {
            let lbn = run
                .logical_start
                .checked_add(offset)
                .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
            let phys = run.physical_start.checked_add(offset)?;
            if out.insert(lbn, phys).is_some() {
                return Err(Ext4Error::corrupted().with_operation("extent:duplicate_mapping"));
            }
        }
    }
    Ok(out)
}

/// The initialized blocks of an inode, in ascending logical order, each run
/// looked up in the extent tree or the indirect blocks when the walk reaches
/// it.
///
/// A walk holds the next logical block to look up and nothing else, so what a
/// reader of a file or a directory holds does not grow with the size of the
/// file or the number of its blocks. FreeBSD's `ext2_bmap` maps one block per
/// request in the same way, through `ext4_ext_find_extent` for an extent inode
/// and the indirect blocks otherwise. Only the blocks that the inode's size
/// holds are walked; blocks mapped past it, and unwritten extents, are not
/// returned.
pub(crate) struct MappedBlockWalk {
    /// The next logical block to look up.
    next: u64,
    /// One past the last logical block the size holds.
    end: u64,
    /// Whether a run has been returned or skipped, after which an extent that
    /// starts before `next` overlaps one already walked.
    resumed: bool,
}

impl MappedBlockWalk {
    /// A walk of every block of `inode`, from logical block 0.
    pub(crate) fn new(superblock: &Ext4Superblock, inode: &Ext4Inode) -> Ext4Result<Self> {
        Self::starting_at(superblock, inode, 0)
    }

    /// A walk of the blocks of `inode` from logical block `first`; a run that
    /// covers `first` is returned from `first` on.
    pub(crate) fn starting_at(
        superblock: &Ext4Superblock,
        inode: &Ext4Inode,
        first: u64,
    ) -> Ext4Result<Self> {
        let block_size = superblock.block_size() as usize;
        let size_blocks = inode
            .size_in_filesystem(
                superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_LARGEDIR),
            )
            .div_ceil(block_size as u64);
        if !inode.uses_extents() {
            validate_legacy_block_count(block_size, size_blocks)
                .map_err(|error| error.with_operation("indirect:file_size"))?;
        }
        Ok(Self {
            next: first,
            end: size_blocks.min(u64::from(u32::MAX) + 1),
            resumed: false,
        })
    }

    /// Like [`Self::next_run`], for a mounted filesystem.
    pub(crate) fn next_run_in<B: BlockIo>(
        &mut self,
        fs: &Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        inode_num: InodeNumber,
        inode: &mut Ext4Inode,
    ) -> Ext4Result<Option<ExtentRun>> {
        self.next_run(
            BlockMapContext::from_filesystem(fs),
            block_dev,
            inode_num,
            inode,
        )
    }

    /// The next run of initialized blocks, or `None` past the last block the
    /// size holds.
    pub(crate) fn next_run<R: MetadataBlockRead>(
        &mut self,
        context: BlockMapContext<'_>,
        reader: &mut R,
        inode_num: InodeNumber,
        inode: &mut Ext4Inode,
    ) -> Ext4Result<Option<ExtentRun>> {
        if inode.uses_extents() {
            self.next_extent_run(context, reader, inode_num, inode)
        } else {
            self.next_legacy_block(context, reader, inode_num, inode)
        }
    }

    fn next_extent_run<R: MetadataBlockRead>(
        &mut self,
        context: BlockMapContext<'_>,
        reader: &mut R,
        inode_num: InodeNumber,
        inode: &mut Ext4Inode,
    ) -> Ext4Result<Option<ExtentRun>> {
        while self.next < self.end {
            // `end` is at most 2^32, so `next` is a logical block number here.
            let start = self.next as u32;
            let mut tree = ExtentTree::with_context(inode, context, inode_num);
            let Some(extent) = tree.find_extent_at_or_after(reader, start)? else {
                self.next = self.end;
                break;
            };
            if self.resumed && extent.ee_block < start {
                return Err(Ext4Error::corrupted().with_operation("extent:duplicate_mapping"));
            }
            self.resumed = true;
            let first = u64::from(extent.ee_block.max(start));
            // The tree's walk refuses an extent whose end overflows.
            let extent_end = u64::from(extent.ee_block) + u64::from(extent.len());
            if first >= self.end {
                self.next = self.end;
                break;
            }
            let last = extent_end.min(self.end);
            self.next = last;
            if extent.is_unwritten() {
                continue;
            }
            let offset = extent.ee_block.max(start) - extent.ee_block;
            let physical = AbsoluteBN::new(extent.start_block()).checked_add(offset)?;
            return Ok(Some(ExtentRun {
                logical_start: first as u32,
                physical_start: physical,
                len: (last - first) as u32,
            }));
        }
        Ok(None)
    }

    fn next_legacy_block<R: MetadataBlockRead>(
        &mut self,
        context: BlockMapContext<'_>,
        reader: &mut R,
        inode_num: InodeNumber,
        inode: &mut Ext4Inode,
    ) -> Ext4Result<Option<ExtentRun>> {
        self.next_run_by_block(|logical| {
            resolve_legacy_inode_block_with_reader(context, reader, inode_num, inode, logical)
        })
    }

    /// The next initialized block, found by asking `map_block` for each
    /// logical block in turn, as a run of one block.
    pub(crate) fn next_run_by_block(
        &mut self,
        mut map_block: impl FnMut(u32) -> Ext4Result<Option<AbsoluteBN>>,
    ) -> Ext4Result<Option<ExtentRun>> {
        while self.next < self.end {
            // `end` is at most 2^32, so `next` is a logical block number here.
            let logical = self.next as u32;
            self.next += 1;
            if let Some(physical) = map_block(logical)? {
                return Ok(Some(ExtentRun {
                    logical_start: logical,
                    physical_start: physical,
                    len: 1,
                }));
            }
        }
        Ok(None)
    }
}

/// Resolves a path to its inode number and inode contents.
///
/// The path walk tries hash-tree lookup first for each component and falls back
/// to a linear directory scan when the indexed lookup cannot answer the query.
pub fn get_file_inode<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    path: &str,
) -> Ext4Result<Option<(InodeNumber, Ext4Inode)>> {
    if path.is_empty() || path == "/" {
        let inode = fs.get_root(block_dev)?;
        return Ok(Some((fs.root_inode, inode)));
    }

    let components = path.split('/').filter(|s| !s.is_empty());

    let root = (fs.root_inode, fs.get_root(block_dev)?);
    let mut current = root;
    let mut ancestors = Vec::from([root]);

    // Keep the inode number and contents in one path-stack element: pairing
    // either value with a different directory would make block mapping and
    // metadata checksums use different inode identities.
    for name in components {
        if !current.1.is_dir() {
            return Ok(None);
        }

        if name == "." {
            continue;
        }
        if name == ".." {
            if ancestors.len() > 1 {
                ancestors.pop();
                current = *ancestors.last().ok_or_else(Ext4Error::corrupted)?;
            }
            continue;
        }

        let target = name.as_bytes();
        let inode_num = match lookup_directory_entry(fs, block_dev, current.0, &current.1, target) {
            Ok(result) => result.inode,
            Err(HashTreeError::EntryNotFound) => return Ok(None),
            Err(error) => return Err(error.into_ext4("htree:path_lookup")),
        };

        // Refresh the current inode after each successful component resolution.
        current = (inode_num, fs.get_inode_by_num(block_dev, inode_num)?);
        ancestors.push(current);
    }

    Ok(Some(current))
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
