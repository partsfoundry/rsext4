use super::*;

/// Split information bubbled upward during recursive insertion.
pub(super) struct SplitInfo {
    /// First logical block covered by the new right-hand node.
    pub(super) start_block: u32,
    /// Physical block storing the new right-hand node.
    pub(super) phy_block: AbsoluteBN,
}

/// What a rewrite leaves in its range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MiddleExtent {
    /// An unwritten extent over the same blocks.
    Unwritten,
    /// A hole. The caller releases the blocks once the tree is stored.
    Hole,
}

/// A change of `start..start + len`, a range inside one extent.
pub(super) struct ExtentRewrite {
    pub(super) start: u32,
    pub(super) len: u32,
    /// The state the extent must have, when the change depends on it.
    pub(super) expected_unwritten: Option<bool>,
    pub(super) middle: MiddleExtent,
}

impl ExtentRewrite {
    /// The position of the extent in its leaf, and what replaces it.
    pub(super) fn replacement(
        &self,
        entries: &[Ext4Extent],
    ) -> Ext4Result<(usize, Vec<Ext4Extent>)> {
        let start = self.start;
        let position = entries
            .iter()
            .position(|extent| {
                extent.ee_block <= start && start < extent.ee_block.saturating_add(extent.len())
            })
            .ok_or_else(|| Ext4Error::invalid_input().with_operation("extent:unwritten_missing"))?;
        let original = entries[position];
        if self
            .expected_unwritten
            .is_some_and(|expected| original.is_unwritten() != expected)
        {
            return Err(Ext4Error::invalid_input().with_operation("extent:rewrite_state"));
        }
        let original_end = original
            .ee_block
            .checked_add(original.len())
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
        let write_end = start
            .checked_add(self.len)
            .ok_or_else(Ext4Error::file_too_large)?;
        if write_end > original_end {
            return Err(Ext4Error::invalid_input().with_operation("extent:unwritten_crossing"));
        }

        let mut replacement = Vec::with_capacity(3);
        let left_len = start - original.ee_block;
        if left_len != 0 {
            replacement.push(build_extent_with_state(
                original.ee_block,
                original.start_block(),
                left_len,
                original.is_unwritten(),
                "extent:rewrite_left",
            )?);
        }
        let middle_physical = original
            .start_block()
            .checked_add(u64::from(left_len))
            .ok_or_else(Ext4Error::overflow)?;
        if self.middle == MiddleExtent::Unwritten {
            replacement.push(build_extent_with_state(
                start,
                middle_physical,
                self.len,
                true,
                "extent:rewrite_middle",
            )?);
        }
        let right_len = original_end - write_end;
        if right_len != 0 {
            let right_physical = middle_physical
                .checked_add(u64::from(self.len))
                .ok_or_else(Ext4Error::overflow)?;
            replacement.push(build_extent_with_state(
                write_end,
                right_physical,
                right_len,
                original.is_unwritten(),
                "extent:rewrite_right",
            )?);
        }
        Ok((position, replacement))
    }
}

impl<'a> ExtentTree<'a> {
    /// The blocks a rewrite adds to the tree: one for each node on its path
    /// that overflows, and one more when the root does.
    pub(super) fn rewrite_block_count<B: BlockIo>(
        &self,
        block_dev: &mut Jbd2Dev<B>,
        root: &ExtentNode,
        rewrite: &ExtentRewrite,
    ) -> Ext4Result<u32> {
        // The consecutive full nodes above the current one.
        let mut full_parents = 0;
        let mut full_to_root = true;
        let mut child;
        let mut node = root;
        while let ExtentNode::Index { header, entries } = node {
            if entries.len() < usize::from(header.eh_max) {
                full_parents = 0;
                full_to_root = false;
            } else {
                full_parents += 1;
            }
            let position = entries
                .partition_point(|index| index.ei_block <= rewrite.start)
                .saturating_sub(1);
            let index = entries
                .get(position)
                .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:empty_index"))?;
            child = self.read_child_node(block_dev, index, header.eh_depth - 1)?;
            node = &child;
        }
        let ExtentNode::Leaf { header, entries } = node else {
            return Ok(0);
        };
        let (_, replacement) = rewrite.replacement(entries)?;
        if entries.len() - 1 + replacement.len() <= usize::from(header.eh_max) {
            return Ok(0);
        }
        if !full_to_root {
            return Ok(1 + full_parents);
        }
        if root.header().eh_depth >= Self::MAX_DEPTH {
            return Err(Ext4Error::corrupted().with_operation("extent:depth_overflow"));
        }
        Ok(2 + full_parents)
    }

    /// Whether the tree has no room for the extent that a hole inside one
    /// extent adds, so that the hole takes new tree blocks.
    pub(crate) fn hole_splits_node<B: BlockIo>(
        &self,
        block_dev: &mut Jbd2Dev<B>,
        start: u64,
        end: u64,
    ) -> Ext4Result<bool> {
        let rewrite = ExtentRewrite {
            start: u32::try_from(start).map_err(|_| Ext4Error::file_too_large())?,
            len: u32::try_from(end - start).map_err(|_| Ext4Error::overflow())?,
            expected_unwritten: None,
            middle: MiddleExtent::Hole,
        };
        let root = self.load_root_from_inode()?;
        Ok(self.rewrite_block_count(block_dev, &root, &rewrite)? != 0)
    }

    /// Allocates the blocks of a split, or none of them.
    pub(super) fn allocate_split_blocks<B: BlockIo>(
        &self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        count: u32,
    ) -> Ext4Result<Vec<AbsoluteBN>> {
        self.can_add_inode_sectors_for_blocks(fs, u64::from(count))?;
        let mut blocks = Vec::new();
        for _ in 0..count {
            match fs.alloc_block(block_dev) {
                Ok(block) => blocks.push(block),
                Err(error) => {
                    for block in blocks {
                        fs.free_block(block_dev, block)?;
                    }
                    return Err(error);
                }
            }
        }
        // The caller takes them from the end.
        blocks.reverse();
        Ok(blocks)
    }

    /// Takes one allocated block for a new node and charges it to the inode.
    pub(super) fn take_split_block(
        &mut self,
        fs: &Ext4FileSystem,
        new_blocks: &mut Vec<AbsoluteBN>,
    ) -> Ext4Result<AbsoluteBN> {
        let block = new_blocks
            .pop()
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:split_blocks"))?;
        self.add_inode_sectors_for_block(fs)?;
        Ok(block)
    }

    /// Returns the maximum number of entries that fit in one metadata block.
    pub(super) fn calc_block_eh_max(&self) -> u16 {
        let hdr_size = Ext4ExtentHeader::disk_size();
        let entry_size = Ext4Extent::disk_size(); // Index and extent entries are both 12 bytes.
        (self.block_size.saturating_sub(hdr_size) / entry_size) as u16
    }

    /// Returns the first logical block covered by a node.
    pub(super) fn get_node_start_block(node: &ExtentNode) -> u32 {
        match node {
            ExtentNode::Leaf { entries, .. } => {
                if entries.is_empty() {
                    0
                } else {
                    entries[0].ee_block
                }
            }
            ExtentNode::Index { entries, .. } => {
                if entries.is_empty() {
                    0
                } else {
                    entries[0].ei_block
                }
            }
        }
    }
}

pub(super) fn build_extent_with_state(
    logical: u32,
    physical: u64,
    len: u32,
    unwritten: bool,
    operation: &'static str,
) -> Ext4Result<Ext4Extent> {
    let extent = if unwritten {
        Ext4Extent::new_unwritten(logical, physical, len)
    } else {
        u16::try_from(len)
            .ok()
            .map(|len| Ext4Extent::new(logical, physical, len))
    };
    extent.ok_or_else(|| Ext4Error::corrupted().with_operation(operation))
}
