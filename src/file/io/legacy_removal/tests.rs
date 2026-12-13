//! Tests for legacy mapping removal on a file mapped only by direct pointers.
//!
//! Every direct mapping costs no pointer edit and no revoke, so a chunk costs
//! exactly two credits per allocation group it frees blocks in, plus two.
//! The fixture maps logical blocks 0-1 in group 1, 2-3 and 5-6 in group 2, and
//! 7 in group 3; logical block 4 is a hole.

use alloc::vec::Vec;
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    jbd2::jbdstruct::{JBD2_BLOCKTYPE_SUPERBLOCK_V1, JournalSuperBlock},
    mkfs_with_options,
};

const BLOCK: usize = 1024;
const BLOCKS: usize = 30000;
/// Two credits for the inode and superblock, two per allocation group.
const ONE_GROUP: usize = 4;

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK as u32, (self.bytes.len() / BLOCK) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for MemoryDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

struct Fixture {
    journal: Jbd2Dev<MemoryDevice>,
    fs: Ext4FileSystem,
    inode_num: InodeNumber,
    inode: Ext4Inode,
}

/// Allocates `count` blocks, all from `group`, after filling the groups before it.
fn blocks_in_group(
    fs: &mut Ext4FileSystem,
    journal: &mut Jbd2Dev<MemoryDevice>,
    group: u32,
    count: u32,
) -> Vec<AbsoluteBN> {
    for earlier in 0..group as usize {
        let free = fs.group_descs[earlier].free_blocks_count();
        if free > 0 {
            fs.alloc_blocks(journal, free).expect("fill earlier group");
        }
    }
    let blocks = fs.alloc_blocks(journal, count).expect("allocate");
    for block in &blocks {
        let (found, _) = fs.block_allocator.global_to_group(*block).unwrap();
        assert_eq!(found.raw(), group);
    }
    blocks
}

fn fixture() -> Fixture {
    fixture_with_journal(true)
}

fn fixture_with_journal(journal_use: bool) -> Fixture {
    let mut journal = Jbd2Dev::initial_jbd2dev(
        0,
        MemoryDevice {
            bytes: alloc::vec![0; BLOCKS * BLOCK],
        },
        journal_use,
    );
    journal
        .set_filesystem_block_size(BLOCK)
        .expect("block size");
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut journal).expect("mount");
    crate::file::mkfile(&mut journal, &mut fs, "/legacy", None, None).expect("mkfile");
    let (inode_num, _) = crate::dir::get_inode_with_num(&mut fs, &mut journal, "/legacy")
        .expect("lookup")
        .expect("created");

    let layout: [(u32, &[u32]); 3] = [(1, &[0, 1]), (2, &[2, 3, 5, 6]), (3, &[7])];
    let mut pointers = [0u32; 15];
    let mut mapped = 0u32;
    for (group, logicals) in layout {
        let blocks = blocks_in_group(&mut fs, &mut journal, group, logicals.len() as u32);
        for (&logical, block) in logicals.iter().zip(blocks) {
            pointers[logical as usize] = block.to_u32().unwrap();
            mapped += 1;
        }
    }
    fs.modify_inode(&mut journal, inode_num, |inode| {
        inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
        inode.i_block = pointers;
        inode.i_size_lo = 8 * BLOCK as u32;
        inode.i_size_high = 0;
        inode.i_blocks_lo = mapped * (BLOCK / 512) as u32;
    })
    .expect("publish legacy inode");
    let inode = fs.get_inode_by_num(&mut journal, inode_num).expect("inode");
    fs.sync_filesystem(&mut journal).expect("sync");
    let mut fixture = Fixture {
        journal,
        fs,
        inode_num,
        inode,
    };
    assert_eq!(fixture.mapped(), [0, 1, 2, 3, 5, 6, 7]);
    fixture
}

impl Fixture {
    fn mapped(&mut self) -> Vec<u32> {
        crate::indirect::resolve_all_legacy_inode_blocks(
            &self.fs,
            &mut self.journal,
            self.inode_num,
            &self.inode,
        )
        .expect("resolve")
        .into_keys()
        .collect()
    }

    fn allocated(&mut self) -> u64 {
        crate::indirect::count_legacy_inode_blocks(
            &self.fs,
            &mut self.journal,
            self.inode_num,
            &self.inode,
        )
        .expect("count")
        .allocated_blocks()
        .expect("allocated blocks")
    }

    /// Replaces the journal with one whose transactions hold `credits`, as the
    /// resize tests do, so a removal must take several steps.
    fn install_journal(&mut self, maxlen: u32, credits: usize) {
        self.fs
            .sync_filesystem(&mut self.journal)
            .expect("sync before journal install");
        self.journal.flush().expect("flush before journal install");
        let start = self.fs.journal_sb_block_start.expect("journal");
        let mut journal = JournalSuperBlock::default();
        journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
        journal.s_blocksize = BLOCK as u32;
        journal.s_maxlen = maxlen;
        journal.s_first = 1;
        journal.s_sequence = 1;
        self.journal
            .set_journal_superblock(journal, start)
            .expect("install journal");
        assert_eq!(
            self.journal.transaction_credit_limit().unwrap(),
            Some(credits),
            "journal capacity"
        );
    }

    fn mapping_chunk(&mut self, start: u64, end: u64, limit: usize) -> Ext4Result<Option<Chunk>> {
        let allocated = self.allocated();
        prepare_legacy_mapping_removal_chunk(
            &mut self.journal,
            &mut self.fs,
            self.inode_num,
            &self.inode,
            start..end,
            LegacyStepLimits {
                credit_limit: limit,
                allocated_blocks: allocated,
            },
        )
        .map(|chunk| chunk.map(Chunk::from))
    }
}

/// What a chunk exposes: where the cursor moves next and which groups it frees in.
#[derive(Debug, PartialEq)]
struct Chunk {
    next_end: u64,
    groups: Vec<u32>,
}

impl From<LegacyMappingChunk> for Chunk {
    fn from(chunk: LegacyMappingChunk) -> Self {
        Self {
            next_end: chunk.next_end,
            groups: chunk
                .transaction
                .footprint
                .allocation_groups
                .iter()
                .map(|group| group.raw())
                .collect(),
        }
    }
}

fn chunk(next_end: u64, groups: &[u32]) -> Option<Chunk> {
    Some(Chunk {
        next_end,
        groups: groups.to_vec(),
    })
}

fn operation(error: Ext4Error) -> &'static str {
    match error.context() {
        Some(crate::error::ErrorContext::Operation { op }) => op,
        _ => panic!("the error names its operation"),
    }
}

/// Runs `work` on its own thread so a chunk loop that never ends fails the
/// test instead of hanging it.
fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("the chunk loop must finish")
}

#[test]
fn a_mapping_chunk_plans_the_whole_range_when_it_fits() {
    let mut f = fixture();
    let free = usize::MAX;
    assert_eq!(f.mapping_chunk(0, 8, free).unwrap(), chunk(0, &[1, 2, 3]));
    // The hole at 4 costs nothing; the range reaches group 1.
    assert_eq!(f.mapping_chunk(0, 5, free).unwrap(), chunk(0, &[1, 2]));
    assert_eq!(f.mapping_chunk(6, 7, free).unwrap(), chunk(6, &[2]));
    assert_eq!(f.mapping_chunk(5, 7, free).unwrap(), chunk(5, &[2]));
    // Nothing is mapped in the hole or past the end.
    assert!(f.mapping_chunk(4, 5, free).unwrap().is_none());
    assert!(f.mapping_chunk(8, 12, free).unwrap().is_none());
}

#[test]
fn a_mapping_chunk_shrinks_until_one_group_fits() {
    let mut f = fixture();
    let chunk = f.mapping_chunk(0, 7, ONE_GROUP).unwrap().unwrap();
    assert!(chunk.next_end < 7, "a step must make progress");
    assert_eq!(chunk.groups, [2], "one group's removal fits");

    let error = f.mapping_chunk(0, 7, ONE_GROUP - 1).unwrap_err();
    assert_eq!(operation(error), "indirect:restart_credits");
}

#[test]
fn a_mapping_chunk_frees_an_empty_pointer_block() {
    let mut f = fixture();
    let root = f.fs.alloc_block(&mut f.journal).unwrap();
    f.journal.read_block(root).unwrap();
    f.journal.buffer_mut().fill(0);
    f.journal.write_block(root, true).unwrap();
    f.inode.i_block[12] = root.to_u32().unwrap();
    let chunk = f.mapping_chunk(12, 13, usize::MAX).unwrap().unwrap();
    assert_eq!(chunk.next_end, 12);
    assert!(!chunk.groups.is_empty(), "the empty root is freed");
}

#[test]
fn a_direct_write_volume_takes_the_whole_plan() {
    let mut f = fixture_with_journal(false);
    assert!(
        f.journal.transaction_credit_limit().unwrap().is_none(),
        "the fixture writes without a journal"
    );
    let prepared =
        prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 0..8).unwrap();
    assert!(matches!(prepared, PreparedLegacyRemoval::Whole(_)));
}

#[test]
fn an_extent_inode_is_not_given_a_legacy_removal() {
    let mut f = fixture();
    let mut inode = f.inode;
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    let error = match prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &inode, 0..8) {
        Ok(_) => panic!("an extent inode has no legacy removal"),
        Err(error) => error,
    };
    assert_eq!(operation(error), "indirect:truncate_format");
}

#[test]
fn an_empty_range_whose_inode_credit_does_not_fit_takes_the_whole_plan() {
    let mut f = fixture();
    f.install_journal(9, 1);
    // Logical 4 is a hole, so the range holds no removal; the empty plan still
    // needs the inode and superblock, which this journal cannot hold.
    let prepared =
        prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 4..5).unwrap();
    assert!(matches!(prepared, PreparedLegacyRemoval::Whole(_)));
}

#[test]
fn a_whole_removal_is_chosen_when_it_fits_the_journal() {
    let mut f = fixture();
    let prepared =
        prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 0..8).unwrap();
    assert!(matches!(prepared, PreparedLegacyRemoval::Whole(_)));
}

#[test]
fn a_stepped_removal_is_chosen_when_the_whole_does_not_fit() {
    let mut f = fixture();
    f.install_journal(21, 5);
    let prepared =
        prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 0..8).unwrap();
    match prepared {
        PreparedLegacyRemoval::Stepped(limits) => assert_eq!(limits.credit_limit, 5),
        PreparedLegacyRemoval::Whole(_) => panic!("the whole range does not fit five credits"),
    }
}

#[test]
fn an_undersized_journal_refuses_the_first_step() {
    let mut f = fixture();
    f.install_journal(15, 3);
    let error = match prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 0..8)
    {
        Ok(_) => panic!("one group's removal does not fit three credits"),
        Err(error) => error,
    };
    assert_eq!(operation(error), "indirect:restart_credits");
}

#[test]
fn punching_restarts_when_the_whole_range_does_not_fit() {
    let mut f = fixture();
    f.install_journal(21, 5);
    punch_legacy_blocks(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        f.inode,
        0,
        8 * BLOCK as u64,
    )
    .expect("punch");
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.inode_num).unwrap();
    assert!(f.mapped().is_empty());
}

#[test]
fn removal_with_restarts_clears_the_range_in_chunks() {
    let mut f = bounded(|| {
        let mut f = fixture();
        let mut inode = f.inode;
        let allocated = f.allocated();
        remove_legacy_mapping_with_restarts(
            &mut f.journal,
            &mut f.fs,
            f.inode_num,
            &mut inode,
            1..7,
            LegacyStepLimits {
                credit_limit: ONE_GROUP,
                allocated_blocks: allocated,
            },
        )
        .expect("remove");
        f.inode = inode;
        f
    });
    assert_eq!(f.mapped(), [0, 7]);
}

#[test]
fn punching_removes_only_whole_blocks_inside_the_range() {
    let mut f = fixture();
    let inode = f.inode;
    // Bytes from the middle of block 1 to the middle of block 6.
    punch_legacy_blocks(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        inode,
        BLOCK as u64 + 10,
        6 * BLOCK as u64 + 10,
    )
    .expect("punch");
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.inode_num).unwrap();
    assert_eq!(f.mapped(), [0, 1, 6, 7]);
}

#[test]
fn a_committed_removal_publishes_a_size_past_four_gibibytes() {
    let mut f = fixture();
    let plan = crate::indirect::plan_legacy_inode_range_removal(
        &f.fs,
        &mut f.journal,
        f.inode_num,
        &f.inode,
        7,
        8,
    )
    .unwrap();
    let transaction = build_legacy_mapping_transaction(&f.fs, plan).unwrap();
    let size = (5u64 << 32) | 0x1234;
    let mut inode = f.inode;
    commit_legacy_mapping_removal(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        &mut inode,
        Ext4InodeMetadataUpdate::default(),
        Some(size),
        MetadataTransactionStep {
            start: MetadataTransactionStart::Join,
            payload: transaction,
        },
    )
    .expect("commit");
    assert_eq!(inode.i_size_lo, 0x1234);
    assert_eq!(inode.i_size_high, 5);
}

#[test]
fn a_removal_can_write_a_dirty_bitmap_out_of_a_full_cache() {
    let mut f = fixture();
    f.fs.bitmap_cache = crate::cache::bitmap::BitmapCache::new(1);
    f.fs.alloc_inode(&mut f.journal).unwrap();
    let error = f.mapping_chunk(0, 8, ONE_GROUP).unwrap_err();
    assert_eq!(operation(error), "indirect:restart_credits");
    assert_eq!(
        f.mapping_chunk(0, 8, ONE_GROUP + 1).unwrap(),
        chunk(7, &[3])
    );
    let block = BLOCK as u64;
    punch_legacy_blocks(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        f.inode,
        7 * block,
        8 * block,
    )
    .expect("punch");
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.inode_num).unwrap();
    assert_eq!(f.mapped(), [0, 1, 2, 3, 5, 6]);
}

#[test]
fn a_large_indirect_removal_plans_a_bounded_step() {
    let mut f = fixture();
    let mut inode = f.inode;
    // A full single-indirect leaf: 256 data blocks on top of the fixture's
    // direct ones, enough that one step cannot hold the whole removal.
    for logical in 0..256u32 {
        crate::indirect::allocate_legacy_inode_block(
            &mut f.fs,
            &mut f.journal,
            f.inode_num,
            &mut inode,
            logical,
        )
        .expect("allocate");
    }
    f.fs.modify_inode(&mut f.journal, f.inode_num, |stored| *stored = inode)
        .expect("publish inode");
    f.inode = inode;

    let mut remaining = f.allocated();
    let mut cursor_end = 256u64;
    let mut steps = 0;
    while cursor_end > 0 {
        let chunk = prepare_legacy_mapping_removal_chunk(
            &mut f.journal,
            &mut f.fs,
            f.inode_num,
            &f.inode,
            0..cursor_end,
            LegacyStepLimits {
                credit_limit: 64,
                allocated_blocks: remaining,
            },
        )
        .expect("plan a step")
        .expect("a step must fit");
        assert!(
            chunk.transaction.plan.freed_blocks() <= crate::indirect::LEGACY_STEP_EDIT_LIMIT + 3,
            "one step holds a bounded number of blocks"
        );
        remaining = chunk.transaction.plan.remaining_allocated_blocks();
        let next_end = chunk.next_end;
        commit_legacy_mapping_removal(
            &mut f.journal,
            &mut f.fs,
            f.inode_num,
            &mut f.inode,
            Ext4InodeMetadataUpdate::default(),
            None,
            MetadataTransactionStep {
                start: MetadataTransactionStart::Restart,
                payload: chunk.transaction,
            },
        )
        .expect("commit a step");
        cursor_end = next_end;
        steps += 1;
    }
    assert!(steps > 1, "the removal takes several steps");
    assert_eq!(remaining, 0);
    assert!(f.mapped().is_empty());
}

impl Fixture {
    /// Maps each of `logicals` through the indirect tree, allocating the
    /// pointer blocks it needs, and publishes the inode.
    fn map_legacy(&mut self, logicals: impl IntoIterator<Item = u32>) {
        let mut inode = self.inode;
        for logical in logicals {
            crate::indirect::allocate_legacy_inode_block(
                &mut self.fs,
                &mut self.journal,
                self.inode_num,
                &mut inode,
                logical,
            )
            .expect("allocate");
        }
        self.fs
            .modify_inode(&mut self.journal, self.inode_num, |stored| *stored = inode)
            .expect("publish inode");
        self.inode = inode;
    }

    /// Removes `range` in steps of at most `edit_limit` edits, committing each
    /// step before planning the next, and returns how many steps it took.
    fn remove_in_steps(&mut self, range: core::ops::Range<u64>, edit_limit: usize) -> usize {
        let mut remaining = self.allocated();
        let mut cursor_end = range.end;
        let mut steps = 0;
        while cursor_end > range.start {
            assert!(steps < 1000, "the removal must make progress");
            let step = crate::indirect::plan_legacy_inode_range_removal_step(
                &self.fs,
                &mut self.journal,
                self.inode_num,
                &self.inode,
                range.start..cursor_end,
                edit_limit,
                remaining,
            )
            .expect("plan a step");
            let next_end = if step.complete {
                range.start
            } else {
                step.next_logical
            };
            assert!(next_end < cursor_end, "a step must move the cursor down");
            remaining = step.plan.remaining_allocated_blocks();
            let transaction = build_legacy_mapping_transaction(&self.fs, step.plan).unwrap();
            commit_legacy_mapping_removal(
                &mut self.journal,
                &mut self.fs,
                self.inode_num,
                &mut self.inode,
                Ext4InodeMetadataUpdate::default(),
                None,
                MetadataTransactionStep {
                    start: MetadataTransactionStart::Restart,
                    payload: transaction,
                },
            )
            .expect("commit a step");
            cursor_end = next_end;
            steps += 1;
        }
        assert_eq!(remaining, self.allocated(), "the count follows the tree");
        steps
    }
}

/// With 1 KiB blocks the double-indirect range starts at logical 268 and each
/// of its leaves covers 256 blocks.
const DOUBLE_INDIRECT_START: u32 = 12 + 256;
/// The triple-indirect range starts after 256 double-indirect leaves, and each
/// of its double-indirect children covers 65,536 blocks.
const TRIPLE_INDIRECT_START: u32 = DOUBLE_INDIRECT_START + 256 * 256;

/// A step whose budget runs out just as it reaches a double-indirect leaf must
/// resume at that leaf's last block. Leaf 1 holds 62 blocks, so it and its own
/// free take the 64 edits of one step; the step then stops at leaf 0, whose
/// blocks at 268 and 273 are both in the range.
#[test]
fn a_step_stopped_at_a_double_indirect_leaf_resumes_after_the_whole_leaf() {
    let mut f = fixture();
    let leaf_one = DOUBLE_INDIRECT_START + 256;
    f.map_legacy(
        [DOUBLE_INDIRECT_START, DOUBLE_INDIRECT_START + 5]
            .into_iter()
            .chain(leaf_one..leaf_one + 62),
    );
    let allocated = f.allocated();
    let mut inode = f.inode;
    remove_legacy_mapping_with_restarts(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        &mut inode,
        u64::from(DOUBLE_INDIRECT_START)..u64::from(leaf_one + 256),
        LegacyStepLimits {
            credit_limit: usize::MAX,
            allocated_blocks: allocated,
        },
    )
    .expect("remove");
    f.inode = inode;
    assert_eq!(f.mapped(), [0, 1, 2, 3, 5, 6, 7]);
    assert_eq!(
        f.inode.i_block[13], 0,
        "the empty double-indirect root is freed"
    );
}

/// Every edit limit stops some step at a different point of a double-indirect
/// tree, at a data block, a leaf or the root, and each must leave nothing of
/// the range mapped.
#[test]
fn every_step_boundary_in_a_double_indirect_tree_removes_the_whole_range() {
    let leaf_one = DOUBLE_INDIRECT_START + 256;
    for edit_limit in 1..=8 {
        let mut f = fixture();
        f.map_legacy([
            DOUBLE_INDIRECT_START,
            DOUBLE_INDIRECT_START + 5,
            leaf_one,
            leaf_one + 1,
            leaf_one + 7,
        ]);
        f.remove_in_steps(
            u64::from(DOUBLE_INDIRECT_START)..u64::from(leaf_one + 256),
            edit_limit,
        );
        assert_eq!(
            f.mapped(),
            [0, 1, 2, 3, 5, 6, 7],
            "edit limit {edit_limit} left blocks of the range mapped"
        );
    }
}

/// The same at depth 3: a step that stops as it reaches the first
/// double-indirect child of the triple-indirect root must resume at that
/// child's last block, 65,536 blocks above its first.
#[test]
fn every_step_boundary_in_a_triple_indirect_tree_removes_the_whole_range() {
    let child_one = TRIPLE_INDIRECT_START + 256 * 256;
    for edit_limit in 1..=10 {
        let mut f = fixture();
        f.map_legacy([
            TRIPLE_INDIRECT_START,
            TRIPLE_INDIRECT_START + 6,
            TRIPLE_INDIRECT_START + 300,
            child_one,
            child_one + 1,
        ]);
        f.remove_in_steps(
            u64::from(TRIPLE_INDIRECT_START)..u64::from(child_one) + 256 * 256,
            edit_limit,
        );
        assert_eq!(
            f.mapped(),
            [0, 1, 2, 3, 5, 6, 7],
            "edit limit {edit_limit} left blocks of the range mapped"
        );
        assert_eq!(
            f.inode.i_block[14], 0,
            "the empty triple-indirect root is freed"
        );
    }
}

/// A step that stops at a pointer-block child reports that child's end as the
/// next step's end, not its first block plus one.
#[test]
fn a_step_stopped_at_a_pointer_block_child_resumes_at_its_end() {
    let mut f = fixture();
    let leaf_one = DOUBLE_INDIRECT_START + 256;
    f.map_legacy([DOUBLE_INDIRECT_START, DOUBLE_INDIRECT_START + 5, leaf_one]);
    let allocated = f.allocated();
    // Leaf 1's one block and the leaf's own free fill the step.
    let step = crate::indirect::plan_legacy_inode_range_removal_step(
        &f.fs,
        &mut f.journal,
        f.inode_num,
        &f.inode,
        u64::from(DOUBLE_INDIRECT_START)..u64::from(leaf_one + 256),
        2,
        allocated,
    )
    .unwrap();
    assert!(!step.complete);
    assert_eq!(step.next_logical, u64::from(leaf_one));
}

/// A removal of more than `LEGACY_STEP_EDIT_LIMIT` edits is stepped even when
/// its credits fit one transaction: data blocks in one group cost no credits
/// of their own, so only the edit limit bounds the plan.
#[test]
fn a_removal_past_the_edit_limit_is_stepped_though_its_credits_fit() {
    let mut f = fixture();
    f.map_legacy(12..112);
    let credit_limit = f.journal.transaction_credit_limit().unwrap().unwrap();
    let whole = crate::indirect::plan_legacy_inode_range_removal(
        &f.fs,
        &mut f.journal,
        f.inode_num,
        &f.inode,
        12,
        268,
    )
    .unwrap();
    assert!(whole.freed_blocks() > crate::indirect::LEGACY_STEP_EDIT_LIMIT);
    let whole = build_legacy_mapping_transaction(&f.fs, whole).unwrap();
    assert!(
        f.journal
            .transaction_credit_cost(whole.footprint.credits)
            .unwrap()
            <= credit_limit,
        "the whole removal fits one transaction"
    );

    let prepared =
        prepare_legacy_removal(&mut f.journal, &mut f.fs, f.inode_num, &f.inode, 12..268).unwrap();
    assert!(matches!(prepared, PreparedLegacyRemoval::Stepped(_)));
    assert!(f.remove_in_steps(12..268, crate::indirect::LEGACY_STEP_EDIT_LIMIT) > 1);
    assert_eq!(f.mapped(), [0, 1, 2, 3, 5, 6, 7]);
}

impl Fixture {
    /// Points single-indirect entry `to` at the physical block of entry
    /// `from`, so the tree maps one physical block twice.
    fn duplicate_single_indirect_entry(&mut self, from: usize, to: usize) {
        let leaf = AbsoluteBN::from(self.inode.i_block[12]);
        self.journal.read_block(leaf).unwrap();
        let buffer = self.journal.buffer_mut();
        let mut pointer = [0u8; 4];
        pointer.copy_from_slice(&buffer[from * 4..from * 4 + 4]);
        buffer[to * 4..to * 4 + 4].copy_from_slice(&pointer);
        self.journal.write_block(leaf, true).unwrap();
    }

    fn remove_with_restarts(&mut self, range: core::ops::Range<u64>) -> Ext4Result<()> {
        let allocated = self.allocated();
        let mut inode = self.inode;
        let result = remove_legacy_mapping_with_restarts(
            &mut self.journal,
            &mut self.fs,
            self.inode_num,
            &mut inode,
            range,
            LegacyStepLimits {
                credit_limit: usize::MAX,
                allocated_blocks: allocated,
            },
        );
        self.inode = inode;
        result
    }
}

/// A step that would free one physical block twice is refused before it
/// changes anything.
#[test]
fn a_block_mapped_twice_in_one_step_is_refused() {
    let mut f = fixture();
    f.map_legacy(12..20);
    f.duplicate_single_indirect_entry(1, 3);
    let before = f.mapped();
    let error = f.remove_with_restarts(12..20).unwrap_err();
    assert_eq!(operation(error), "indirect:duplicate_physical_block");
    assert_eq!(f.mapped(), before, "the refused step changed nothing");
}

/// A physical block mapped at both ends of a stepped removal is freed by the
/// first step that reaches it, and the step that reaches the other mapping
/// finds it free in the bitmap and is refused.
#[test]
fn a_block_mapped_twice_across_steps_is_refused() {
    let mut f = fixture();
    f.map_legacy(12..112);
    f.duplicate_single_indirect_entry(99, 0);
    let error = f.remove_with_restarts(12..112).unwrap_err();
    assert_eq!(operation(error), "indirect:duplicate_physical_block");
    assert!(
        f.mapped().contains(&12),
        "the step holding the second mapping changed nothing"
    );
}

/// A step that does not fit the credits is retried with half its edit limit,
/// not with the smallest limit. The whole range of the fixture needs eight
/// credits; six let a first step of six edits fail, and the retry with three
/// takes the blocks at 7, 6 and 5. A retry of one edit would take block 7 alone.
#[test]
fn a_step_that_does_not_fit_is_retried_with_half_its_edit_limit() {
    let mut f = fixture();
    assert_eq!(f.mapping_chunk(0, 8, 6).unwrap(), chunk(4, &[2, 3]));
}

/// A range with no blocks is done before the inode is read, so even an inode
/// that uses extents is not refused for it.
#[test]
fn an_empty_range_is_removed_without_reading_the_inode_format() {
    let mut f = fixture();
    let mut inode = f.inode;
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    let allocated = f.allocated();
    remove_legacy_mapping_with_restarts(
        &mut f.journal,
        &mut f.fs,
        f.inode_num,
        &mut inode,
        3..3,
        LegacyStepLimits {
            credit_limit: usize::MAX,
            allocated_blocks: allocated,
        },
    )
    .expect("an empty range removes nothing");
}

/// A step plans only a legacy inode: one that uses extents holds no pointers,
/// and a fast symlink keeps its target in the words a pointer would use.
#[test]
fn a_step_refuses_an_extent_inode_and_a_fast_symlink() {
    let mut f = fixture();
    let mut extent = f.inode;
    extent.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    let mut symlink = f.inode;
    symlink.i_mode = Ext4Inode::S_IFLNK;
    symlink.i_size_lo = 8;
    symlink.i_blocks_lo = 0;
    for inode in [extent, symlink] {
        let result = crate::indirect::plan_legacy_inode_range_removal_step(
            &f.fs,
            &mut f.journal,
            f.inode_num,
            &inode,
            0..8,
            64,
            0,
        );
        match result {
            Ok(_) => panic!("the inode has no legacy mapping to remove"),
            Err(error) => assert_eq!(operation(error), "indirect:truncate_format"),
        }
    }
}

/// A step always plans the highest block of its range, so it makes progress
/// even when it may make no edit at all. The highest block is a direct block,
/// a block of a single-indirect leaf, and a block of a double-indirect leaf in
/// turn; each is the only block of its range.
#[test]
fn a_step_with_no_edit_budget_still_plans_the_top_block_of_its_range() {
    let double = u64::from(DOUBLE_INDIRECT_START);
    // (blocks mapped on top of the fixture's, range, blocks the step frees)
    let cases: [(&[u32], core::ops::Range<u64>, usize); 3] = [
        (&[], 7..8, 1),
        // The data block and the single-indirect root it empties.
        (&[12], 12..13, 2),
        // The data block, its leaf and the double-indirect root.
        (&[DOUBLE_INDIRECT_START], double..double + 1, 3),
    ];
    for (mapped, range, freed) in cases {
        let mut f = fixture();
        f.map_legacy(mapped.iter().copied());
        let allocated = f.allocated();
        let step = crate::indirect::plan_legacy_inode_range_removal_step(
            &f.fs,
            &mut f.journal,
            f.inode_num,
            &f.inode,
            range.clone(),
            0,
            allocated,
        )
        .expect("plan a step");
        assert!(step.complete, "range {range:?} is not complete");
        assert_eq!(step.plan.freed_blocks(), freed, "range {range:?}");
    }
}
