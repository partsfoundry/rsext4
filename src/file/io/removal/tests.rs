//! Tests for the steps a removal takes when one extent spans two block groups,
//! as it can in a filesystem with flexible groups.

use alloc::vec::Vec;

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    endian::DiskFormat, mkfs_with_options,
};

mod own_tree;

const BLOCK: usize = 1024;
const BLOCKS: usize = 30000;
const FIRST: u32 = 100;
const LENGTH: u16 = 1000;
/// The blocks of the extent before the group boundary.
const BEFORE_BOUNDARY: u32 = 385;
const BOUNDARY: u64 = (FIRST + BEFORE_BOUNDARY) as u64;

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
    number: InodeNumber,
    inode: Ext4Inode,
    /// The physical block that the long extent's first logical block maps.
    long_start: u64,
    /// Allocated blocks that no file holds.
    spare: [AbsoluteBN; 2],
}

/// The segments of a step, as their logical block, physical block and length,
/// whether the step splits, and where the next step looks.
type Step = (Vec<(u32, u64, u16)>, bool, u64);

fn fixture() -> Fixture {
    fixture_with_extents(1)
}

/// A file whose root has no room for one more extent.
fn full_fixture() -> Fixture {
    fixture_with_extents(4)
}

/// One long extent across the group boundary, and one-block extents far past
/// it.
fn fixture_with_extents(count: u16) -> Fixture {
    let mut journal = Jbd2Dev::initial_jbd2dev(
        0,
        MemoryDevice {
            bytes: alloc::vec![0; BLOCKS * BLOCK],
        },
        true,
    );
    journal.set_filesystem_block_size(BLOCK).unwrap();
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .unwrap();
    let mut fs = Ext4FileSystem::mount(&mut journal).unwrap();
    // Without flexible groups the metadata of group 2 lies inside the extent,
    // so this fixture leaves it unguarded.
    fs.set_block_validity(&mut journal, false).unwrap();
    crate::file::mkfile(&mut journal, &mut fs, "/file", None, None).unwrap();
    let (number, _) = crate::dir::get_inode_with_num(&mut fs, &mut journal, "/file")
        .unwrap()
        .unwrap();
    let spare = [(); 2].map(|()| fs.alloc_block(&mut journal).unwrap());
    while fs.alloc_block(&mut journal).is_ok() {}
    fs.sync_filesystem(&mut journal).unwrap();
    let boundary = u64::from(fs.superblock.s_first_data_block)
        + 2 * u64::from(fs.superblock.s_blocks_per_group);
    let mut inode = fs.get_inode_by_num(&mut journal, number).unwrap();
    inode.i_blocks_lo = u32::from(LENGTH) * (BLOCK / 512) as u32;
    let mut entries = alloc::vec![Ext4Extent::new(
        FIRST,
        boundary - u64::from(BEFORE_BOUNDARY),
        LENGTH
    )];
    entries.extend(
        (1..count)
            .map(|index| Ext4Extent::new(10000 + 2 * u32::from(index), 2 * u64::from(index), 1)),
    );
    ExtentTree::with_filesystem(&mut inode, &fs, number)
        .store_root_to_inode(&ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: count,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries,
        })
        .unwrap();
    Fixture {
        journal,
        fs,
        number,
        inode,
        long_start: boundary - u64::from(BEFORE_BOUNDARY),
        spare,
    }
}

impl Fixture {
    fn step(&mut self, start: u64, end: u64) -> Ext4Result<Option<Step>> {
        self.step_within(start, end, 1000)
    }

    fn step_within(&mut self, start: u64, end: u64, limit: usize) -> Ext4Result<Option<Step>> {
        let chunk = prepare_extent_mapping_removal_chunk(
            &mut self.journal,
            &mut self.fs,
            self.number,
            &self.inode,
            start,
            end,
            &mut StepBudget {
                credit_limit: limit,
                node_groups: NodeGroups::default(),
            },
        )?;
        Ok(chunk.map(|chunk| {
            let segments = chunk
                .plan
                .segments
                .iter()
                .map(|segment| {
                    (
                        segment.logical_start,
                        segment.physical_start.raw(),
                        segment.len,
                    )
                })
                .collect();
            (segments, chunk.plan.splits, chunk.next_logical)
        }))
    }

    /// The plan of a range these fixtures remove in one transaction.
    fn plan(&mut self, start: u64, end: u64) -> ExtentRemovalPlan {
        match prepare_extent_mapping_removal(
            &mut self.journal,
            &mut self.fs,
            self.number,
            &self.inode,
            start,
            end,
        )
        .unwrap()
        {
            ExtentRemoval::AtOnce(plan) => plan,
            ExtentRemoval::InSteps { .. } => panic!("the range was planned in steps"),
        }
    }
}

#[test]
fn a_removal_to_the_end_of_an_extent_takes_the_last_group_first() {
    let mut f = fixture();
    let start = f.long_start;
    let end = u64::from(FIRST) + u64::from(LENGTH);
    for limit in [end, end + 5000] {
        assert_eq!(
            f.step(200, limit),
            Ok(Some((
                alloc::vec![(BOUNDARY as u32, start + 385, 615)],
                false,
                200
            )))
        );
    }
    // A start past the boundary is one step.
    assert_eq!(
        f.step(600, end),
        Ok(Some((alloc::vec![(600, start + 500, 500)], false, end)))
    );
    assert_eq!(
        f.step(BOUNDARY, end),
        Ok(Some((
            alloc::vec![(BOUNDARY as u32, start + 385, 615)],
            false,
            end
        )))
    );
}

#[test]
fn a_removal_from_the_start_of_an_extent_takes_the_first_group_first() {
    let mut f = fixture();
    let start = f.long_start;
    for from in [0, u64::from(FIRST)] {
        assert_eq!(
            f.step(from, 5000),
            Ok(Some((
                alloc::vec![(FIRST, start, 385), (BOUNDARY as u32, start + 385, 615)],
                false,
                1100
            )))
        );
        assert_eq!(
            f.step(from, 700),
            Ok(Some((
                alloc::vec![(FIRST, start, 385), (BOUNDARY as u32, start + 385, 215)],
                false,
                700
            )))
        );
    }
}

#[test]
fn only_the_step_inside_an_extent_splits_a_full_node() {
    let mut f = full_fixture();
    let start = f.long_start;
    assert_eq!(
        f.step(200, 700),
        Ok(Some((alloc::vec![(200, start + 100, 285)], true, BOUNDARY)))
    );
    let end = u64::from(FIRST) + u64::from(LENGTH);
    assert_eq!(
        f.step(200, end - 1),
        Ok(Some((alloc::vec![(200, start + 100, 285)], true, BOUNDARY)))
    );
    assert_eq!(
        f.step(200, 300),
        Ok(Some((alloc::vec![(200, start + 100, 100)], true, 300)))
    );
    assert_eq!(f.step(end, end + 1), Ok(None));
}

#[test]
fn a_splitting_step_is_charged_for_the_split() {
    let mut f = full_fixture();
    let credits = extent_removal_split_credits(&f.fs, 0, 1).unwrap();
    let split = extent_split_transaction_credits(&f.fs, 0).unwrap();
    assert_eq!(credits, TransactionCredits::metadata(split + 2));
    let cost = f.journal.transaction_credit_cost(credits).unwrap();
    assert!(f.step_within(200, 300, cost).unwrap().is_some());
    assert_eq!(
        f.step_within(200, 300, cost - 1),
        Err(Ext4Error::no_space().with_operation("extent:restart_credits"))
    );
    // The end of the extent needs no more than before.
    assert!(f.step_within(700, 1100, cost - 1).unwrap().is_some());
}

#[test]
fn a_step_inside_an_extent_with_room_is_charged_as_any_other() {
    let mut f = fixture();
    let start = f.long_start;
    assert_eq!(
        f.step(200, 300),
        Ok(Some((alloc::vec![(200, start + 100, 100)], false, 300)))
    );
    let credits = TransactionCredits::metadata(4);
    let cost = f.journal.transaction_credit_cost(credits).unwrap();
    assert!(f.step_within(200, 300, cost).unwrap().is_some());
    let plan = f.plan(200, 300);
    assert!(!plan.splits);
    assert_eq!(plan.credits, credits);
}

#[test]
fn a_full_bitmap_cache_adds_a_credit_for_each_group() {
    let mut f = fixture();
    let split = extent_split_transaction_credits(&f.fs, 0).unwrap();
    let groups = f.fs.group_count as usize;
    // The cache holds the two bitmaps of each group, or all but one of them.
    for (bitmaps, each) in [(2 * groups, 2), (2 * groups - 1, 3)] {
        f.fs.bitmap_cache = crate::cache::BitmapCache::new(bitmaps);
        assert_eq!(
            extent_removal_split_credits(&f.fs, 0, 1),
            Ok(TransactionCredits::metadata(split + each))
        );
        let plan = f.plan(700, 1100);
        assert_eq!(plan.credits, TransactionCredits::metadata(each + 2));
        let (group, _) =
            f.fs.block_allocator
                .global_to_group(AbsoluteBN::new(1000))
                .unwrap();
        assert_eq!(
            extent_removal_chunk_credits(&f.fs, 0, 1, &[group], 0),
            Ok(TransactionCredits::metadata(each + 2))
        );
    }
}

#[test]
fn a_range_inside_an_extent_is_planned_with_both_of_its_groups() {
    let mut f = full_fixture();
    let inside = f.plan(200, 700);
    let (head, tail) = (f.plan(100, 700), f.plan(200, 1100));
    assert!(inside.splits && !head.splits && !tail.splits);
    let split = extent_split_transaction_credits(&f.fs, 0).unwrap();
    assert_eq!(inside.credits, TransactionCredits::metadata(split + 4));
}

/// The extents that stay after a removal in steps, and the sectors charged.
fn removed(start: u64, end: u64) -> (Vec<(u32, u32)>, u32) {
    removed_from(fixture(), start, end)
}

fn removed_from(mut f: Fixture, start: u64, end: u64) -> (Vec<(u32, u32)>, u32) {
    remove_extent_mapping_with_restarts(
        &mut f.journal,
        &mut f.fs,
        f.number,
        &mut f.inode,
        start,
        end,
        1000,
    )
    .unwrap();
    f.journal.commit().unwrap();
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.number).unwrap();
    let sectors = f.inode.i_blocks_lo;
    let extents = ExtentTree::with_filesystem(&mut f.inode, &f.fs, f.number)
        .all_extents(&mut f.journal)
        .unwrap();
    let shapes = extents
        .iter()
        .map(|extent| (extent.ee_block, extent.len()))
        .collect();
    (shapes, sectors)
}

#[test]
fn a_removal_in_steps_leaves_what_lies_outside_its_range() {
    assert_eq!(removed(200, 1100), (alloc::vec![(100, 100)], 200));
    assert_eq!(removed(200, 5000), (alloc::vec![(100, 100)], 200));
    assert_eq!(removed(0, 700), (alloc::vec![(700, 400)], 800));
    assert_eq!(
        removed(200, 700),
        (alloc::vec![(100, 100), (700, 400)], 1000)
    );
    assert_eq!(removed(0, 5000), (Vec::new(), 0));
}

#[test]
fn a_removal_in_steps_splits_a_full_root() {
    let mut f = full_fixture();
    for block in f.spare {
        f.fs.free_block(&mut f.journal, block).unwrap();
    }
    f.fs.sync_filesystem(&mut f.journal).unwrap();
    let (shapes, sectors) = removed_from(f, 200, 700);
    assert_eq!(
        shapes,
        [(100, 100), (700, 400), (10002, 1), (10004, 1), (10006, 1)]
    );
    // The fixture charges the blocks of the long extent, and the split adds
    // one leaf for each half of the old root.
    assert_eq!(sectors, (100 + 400 + 2) * 2);
}

#[test]
fn a_removal_that_splits_nothing_leaves_held_blocks_to_the_next_commit() {
    let mut f = fixture();
    // Every free block is one that the first removal holds.
    for (start, end, held) in [(700, 1100, 400), (600, 700, 500)] {
        let plan = f.plan(start, end);
        commit_extent_mapping_removal(
            &mut f.journal,
            &mut f.fs,
            f.number,
            &mut f.inode,
            Ext4InodeMetadataUpdate::default(),
            None,
            MetadataTransactionStep {
                start: MetadataTransactionStart::Join,
                payload: plan,
            },
        )
        .unwrap();
        assert_eq!(f.journal.held_freed_block_count(), held);
    }
}

/// A range that needs more segments than one plan holds makes no plan, so the
/// removal takes bounded steps instead.
#[test]
fn a_range_of_more_segments_than_a_plan_holds_makes_no_plan() {
    let mut f = full_fixture();
    // The long extent, then the three one-block extents past the group
    // boundary, are four segments.
    let plan = |f: &mut Fixture, limit| {
        bounded_extent_mapping_removal_plan(
            &mut f.journal,
            &mut f.fs,
            f.number,
            &f.inode,
            0,
            12000,
            limit,
        )
        .unwrap()
    };
    assert!(plan(&mut f, 3).is_none());
    let plan = plan(&mut f, 4).expect("four segments fit a plan of four");
    assert_eq!(plan.segments.len(), 4);
}

/// Gives the file a tree of more mappings than a plan holds: an index block at
/// 1999 over leaves at `2000 + first`, where extent `i`, counted from 0 over all
/// leaves, maps the physical block `data(i)`. Returns the number of logical
/// blocks mapped.
fn install_many_leaf_tree(f: &mut Fixture, data: impl Fn(usize) -> u64) -> u64 {
    let per_leaf = (BLOCK - Ext4ExtentHeader::disk_size()) / Ext4Extent::disk_size();
    let leaf_count = REMOVAL_PLAN_SEGMENT_LIMIT.div_ceil(per_leaf) + 1;
    let mut inode = f.inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode, &f.fs, f.number);
    let mut leaves = Vec::new();
    for leaf in 0..leaf_count {
        let first = leaf * per_leaf;
        let entries = (0..per_leaf)
            .map(|index| Ext4Extent::new((first + index) as u32, data(first + index), 1))
            .collect();
        let block = AbsoluteBN::new(2000 + first as u64);
        tree.write_node_to_block(
            &mut f.journal,
            block,
            &ExtentNode::Leaf {
                header: Ext4ExtentHeader {
                    eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                    eh_entries: per_leaf as u16,
                    eh_max: per_leaf as u16,
                    eh_depth: 0,
                    eh_generation: 0,
                },
                entries,
            },
        )
        .unwrap();
        leaves.push((first, block));
    }
    tree.store_root_to_inode(&ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: 2,
            eh_generation: 0,
        },
        entries: alloc::vec![Ext4ExtentIdx {
            ei_block: 0,
            ei_leaf_lo: 1999,
            ei_leaf_hi: 0,
            ei_unused: 0,
        }],
    })
    .unwrap();
    // The root is inline and holds at most four entries, so the leaves hang
    // from one index block of the first external level.
    tree.write_node_to_block(
        &mut f.journal,
        AbsoluteBN::new(1999),
        &ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: leaf_count as u16,
                eh_max: ((BLOCK - Ext4ExtentHeader::disk_size()) / Ext4ExtentIdx::disk_size())
                    as u16,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: leaves
                .iter()
                .map(|(first, block)| Ext4ExtentIdx {
                    ei_block: *first as u32,
                    ei_leaf_lo: block.raw() as u32,
                    ei_leaf_hi: (block.raw() >> 32) as u16,
                    ei_unused: 0,
                })
                .collect(),
        },
    )
    .unwrap();
    f.inode = inode;
    (leaf_count * per_leaf) as u64
}

/// A file whose mappings outnumber a plan holds is removed in steps even when
/// the whole range would fit one transaction.
#[test]
fn a_range_of_more_mappings_than_a_plan_holds_is_removed_in_steps() {
    let mut f = fixture();
    let mappings = install_many_leaf_tree(&mut f, |i| 5000 + i as u64);
    assert!(mappings > REMOVAL_PLAN_SEGMENT_LIMIT as u64);
    match prepare_extent_mapping_removal(&mut f.journal, &mut f.fs, f.number, &f.inode, 0, mappings)
        .unwrap()
    {
        ExtentRemoval::InSteps { .. } => {}
        ExtentRemoval::AtOnce(plan) => {
            panic!("{} segments were planned at once", plan.segments.len())
        }
    }
}

/// A file whose inline root indexes one external leaf, and whose leaf maps
/// `data` as its first block. The leaf itself lies in `spare[0]`.
fn install_external_tree(f: &mut Fixture, data: AbsoluteBN) {
    let leaf = f.spare[0];
    install_external_leaves(f, &[(leaf, data)]);
}

/// A file whose inline root indexes one external leaf for each pair, in order,
/// and whose leaf maps one block, the pair's second, at the pair's index.
fn install_external_leaves(f: &mut Fixture, leaves: &[(AbsoluteBN, AbsoluteBN)]) {
    let Fixture {
        journal,
        fs,
        number,
        inode,
        ..
    } = f;
    let mut root = *inode;
    let mut tree = ExtentTree::with_filesystem(&mut root, fs, *number);
    for (index, (leaf, data)) in leaves.iter().enumerate() {
        tree.write_node_to_block(
            journal,
            *leaf,
            &ExtentNode::Leaf {
                header: Ext4ExtentHeader {
                    eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                    eh_entries: 1,
                    eh_max: 4,
                    eh_depth: 0,
                    eh_generation: 0,
                },
                entries: alloc::vec![Ext4Extent::new(index as u32, data.raw(), 1)],
            },
        )
        .unwrap();
    }
    tree.store_root_to_inode(&ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: leaves.len() as u16,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: leaves
            .iter()
            .enumerate()
            .map(|(index, (leaf, _))| Ext4ExtentIdx {
                ei_block: index as u32,
                ei_leaf_lo: leaf.raw() as u32,
                ei_leaf_hi: (leaf.raw() >> 32) as u16,
                ei_unused: 0,
            })
            .collect(),
    })
    .unwrap();
    *inode = root;
}

#[test]
fn a_stepped_reap_refuses_an_extent_that_maps_its_own_tree_block() {
    let mut f = fixture();
    let leaf = f.spare[0];
    install_external_tree(&mut f, leaf);
    assert_eq!(
        remove_every_extent_mapping_for_reap(&mut f.journal, &mut f.fs, f.number, &mut f.inode, 4),
        Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"))
    );
    // Every block of the fixture is allocated, and a freed block is held to
    // the next commit, so after one no block can be allocated only if the
    // refused reap freed nothing.
    f.fs.sync_filesystem(&mut f.journal).unwrap();
    assert_eq!(
        f.fs.alloc_block(&mut f.journal)
            .map_err(|error| error.kind()),
        Err(crate::Ext4ErrorKind::NoSpace)
    );
}

#[test]
fn a_stepped_reap_accepts_an_extent_beside_its_tree_block() {
    let mut f = fixture();
    let data = f.spare[1];
    install_external_tree(&mut f, data);
    assert_eq!(
        crate::file::delete::refuse_extent_own_tree_overlap(
            &f.fs,
            &mut f.journal,
            f.number,
            &f.inode,
        ),
        Ok(())
    );
    remove_every_extent_mapping_for_reap(&mut f.journal, &mut f.fs, f.number, &mut f.inode, 4)
        .unwrap();
}

/// The overlap check holds a fixed number of tree nodes at a time, and checks
/// every extent against each group of them, so an extent early in the tree
/// that maps a node late in it is still refused.
#[test]
fn the_overlap_check_holds_a_bounded_number_of_nodes() {
    use crate::file::delete::{refuse_extent_own_tree_overlap_in_chunks, tree_nodes_after};
    let mut f = fixture();
    let [first, second] = f.spare;
    // A block of the fixture's long extent, which is neither leaf.
    let data = AbsoluteBN::new(
        u64::from(f.fs.superblock.s_first_data_block)
            + 2 * u64::from(f.fs.superblock.s_blocks_per_group),
    );
    // The first leaf's extent maps the second leaf.
    install_external_leaves(&mut f, &[(first, second), (second, data)]);
    let mut nodes =
        |passed| tree_nodes_after(&f.fs, &mut f.journal, f.number, &f.inode, passed, 1).unwrap();
    assert_eq!(nodes(0), (alloc::vec![first], true));
    assert_eq!(nodes(1), (alloc::vec![second], true));
    assert_eq!(nodes(2), (Vec::new(), false));
    for chunk in [1, 2, 1024] {
        assert_eq!(
            refuse_extent_own_tree_overlap_in_chunks(
                &f.fs,
                &mut f.journal,
                f.number,
                &f.inode,
                chunk
            ),
            Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap")),
            "{chunk} nodes at a time"
        );
    }
    install_external_leaves(&mut f, &[(first, data), (second, data)]);
    assert_eq!(
        refuse_extent_own_tree_overlap_in_chunks(&f.fs, &mut f.journal, f.number, &f.inode, 1),
        Ok(())
    );
}

/// A tree's nodes are charged at the groups counted for it, up to one group
/// per node a step can release, so a step's credits do not depend on how many
/// nodes the tree has and never charge more than the tree can hold.
#[test]
fn a_step_charges_the_tree_groups_up_to_what_it_can_release() {
    let f = fixture();
    let each = f.fs.bitmap_cache.change_credits(f.fs.group_count);
    let (group, _) =
        f.fs.block_allocator
            .global_to_group(AbsoluteBN::new(1000))
            .unwrap();
    // One depth-1 segment may release two nodes, in at most two groups.
    assert_eq!(
        extent_removal_chunk_credits(&f.fs, 1, 1, &[group], 2),
        Ok(TransactionCredits::metadata_with_revokes(
            1 + 3 * each + 2,
            2
        ))
    );
    // A tree whose nodes lie in one group is charged for one.
    assert_eq!(
        extent_removal_chunk_credits(&f.fs, 1, 1, &[group], 1),
        Ok(TransactionCredits::metadata_with_revokes(
            1 + 2 * each + 2,
            2
        ))
    );
    // A depth-0 tree releases no node, however many groups it was counted in.
    assert_eq!(
        extent_removal_chunk_credits(&f.fs, 0, 1, &[group], 3),
        Ok(TransactionCredits::metadata(each + 2))
    );
    // Two segments write a node per level for each, and may release two nodes
    // each, in up to twice the groups a single one can.
    assert_eq!(
        extent_removal_chunk_credits(&f.fs, 1, 2, &[group], 4),
        Ok(TransactionCredits::metadata_with_revokes(
            2 + 5 * each + 2,
            4
        ))
    );
    // The bound cuts a tree that occupies more groups than two segments can
    // release into.
    assert_eq!(
        extent_removal_chunk_credits(&f.fs, 1, 2, &[group], 9),
        Ok(TransactionCredits::metadata_with_revokes(
            2 + 5 * each + 2,
            4
        ))
    );
}

/// A step holds every extent that fits its credits, so a fragmented file is
/// reaped in far fewer transactions than it has extents.
#[test]
fn a_step_holds_as_many_extents_as_its_credits_allow() {
    let mut f = full_fixture();
    // Three one-block extents past the long one, in one step.
    assert_eq!(
        f.step(10002, 10008),
        Ok(Some((
            alloc::vec![(10002, 2, 1), (10004, 4, 1), (10006, 6, 1)],
            false,
            10007
        )))
    );
    // One group's removal takes four credits, and the extents share it.
    assert!(f.step_within(10002, 10008, 4).unwrap().is_some());
    assert_eq!(
        f.step_within(10002, 10008, 3),
        Err(Ext4Error::no_space().with_operation("extent:restart_credits"))
    );
}

/// A removal counts the groups that hold the tree's nodes once, at its first
/// step, and keeps the count: the walk a reap of many extents pays is paid
/// once rather than once per extent.
#[test]
fn a_removal_counts_the_tree_groups_once() {
    let mut f = fixture();
    // Two leaves in two block groups: one on each side of the boundary.
    let boundary = u64::from(f.fs.superblock.s_first_data_block)
        + 2 * u64::from(f.fs.superblock.s_blocks_per_group);
    let leaves = [boundary - 1, boundary].map(AbsoluteBN::new);
    let groups = leaves.map(|leaf| f.fs.block_allocator.global_to_group(leaf).unwrap().0);
    assert_ne!(groups[0], groups[1]);
    let mut inode = f.inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode, &f.fs, f.number);
    for (index, leaf) in leaves.into_iter().enumerate() {
        let logical = 10 * index as u32;
        tree.write_node_to_block(
            &mut f.journal,
            leaf,
            &ExtentNode::Leaf {
                header: Ext4ExtentHeader {
                    eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                    eh_entries: 1,
                    eh_max: 4,
                    eh_depth: 0,
                    eh_generation: 0,
                },
                entries: alloc::vec![Ext4Extent::new(logical, 20_000 + 2 * index as u64, 1)],
            },
        )
        .unwrap();
    }
    tree.store_root_to_inode(&ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 2,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: leaves
            .into_iter()
            .enumerate()
            .map(|(index, leaf)| Ext4ExtentIdx {
                ei_block: 10 * index as u32,
                ei_leaf_lo: leaf.raw() as u32,
                ei_leaf_hi: (leaf.raw() >> 32) as u16,
                ei_unused: 0,
            })
            .collect(),
    })
    .unwrap();

    // A limit of zero releases no node, so nothing is counted; below the two
    // groups the tree occupies, the walk stops at the limit.
    let mut none = NodeGroups::default();
    assert_eq!(none.count(&f.fs, &mut f.journal, &tree, 0), Ok(0));
    let mut one = NodeGroups::default();
    assert_eq!(one.count(&f.fs, &mut f.journal, &tree, 1), Ok(1));
    let mut both = NodeGroups::default();
    assert_eq!(both.count(&f.fs, &mut f.journal, &tree, 64), Ok(2));
    // A second step would fail to read either leaf, so the count it answers
    // with is the one it kept.
    for leaf in leaves {
        f.journal.read_block(leaf).unwrap();
        f.journal.buffer_mut().fill(0);
        f.journal.write_block(leaf, false).unwrap();
    }
    assert_eq!(both.count(&f.fs, &mut f.journal, &tree, 64), Ok(2));
}

/// A step plans no more segments than its count limit, however cheap they are,
/// so the memory it holds does not grow with the file.
#[test]
fn a_step_plans_no_more_segments_than_its_count_limit() {
    let mut f = fixture();
    let leaf = f.spare[0];
    // More one-block extents than one step plans, in one leaf, all in the
    // first block group.
    let count = u16::try_from(STEP_SEGMENT_LIMIT + 1).unwrap();
    let entries = (0..count)
        .map(|index| Ext4Extent::new(1000 + 2 * u32::from(index), 20000 + 2 * u64::from(index), 1))
        .collect();
    let node = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: count,
            eh_max: count,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries,
    };
    {
        let mut inode = f.inode;
        let mut tree = ExtentTree::with_filesystem(&mut inode, &f.fs, f.number);
        tree.write_node_to_block(&mut f.journal, leaf, &node)
            .unwrap();
        tree.store_root_to_inode(&ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: alloc::vec![Ext4ExtentIdx {
                ei_block: 1000,
                ei_leaf_lo: leaf.raw() as u32,
                ei_leaf_hi: (leaf.raw() >> 32) as u16,
                ei_unused: 0,
            }],
        })
        .unwrap();
        f.inode = inode;
    }
    let end = 1000 + 2 * u64::from(count);
    let Ok(Some((segments, false, next))) = f.step_within(1000, end, 1000) else {
        panic!("a step that does not split");
    };
    assert_eq!(segments.len(), STEP_SEGMENT_LIMIT);
    assert_eq!(next, 1000 + 2 * (STEP_SEGMENT_LIMIT as u64 - 1) + 1);
}

/// A step that splits a node can add a node in a group the kept count never
/// saw, so the step after it counts the tree again rather than charging the
/// count taken before the split.
#[test]
fn the_step_after_a_split_counts_the_tree_again() {
    let mut f = full_fixture();
    for block in f.spare {
        f.fs.free_block(&mut f.journal, block).unwrap();
    }
    f.fs.sync_filesystem(&mut f.journal).unwrap();
    let mut budget = StepBudget {
        credit_limit: 1000,
        node_groups: NodeGroups::default(),
    };
    let chunk = |f: &mut Fixture, start, budget: &mut StepBudget| {
        prepare_extent_mapping_removal_chunk(
            &mut f.journal,
            &mut f.fs,
            f.number,
            &f.inode,
            start,
            700,
            budget,
        )
        .unwrap()
        .unwrap()
    };
    // The inline root is full, so the first step splits it into two leaves.
    let first = chunk(&mut f, 200, &mut budget);
    assert!(first.plan.splits);
    assert_eq!(first.next_logical, BOUNDARY);
    commit_extent_mapping_removal(
        &mut f.journal,
        &mut f.fs,
        f.number,
        &mut f.inode,
        Ext4InodeMetadataUpdate::default(),
        None,
        MetadataTransactionStep {
            start: MetadataTransactionStart::Join,
            payload: first.plan,
        },
    )
    .unwrap();
    let second = chunk(&mut f, BOUNDARY, &mut budget);
    let fresh = chunk(
        &mut f,
        BOUNDARY,
        &mut StepBudget {
            credit_limit: 1000,
            node_groups: NodeGroups::default(),
        },
    );
    assert_eq!(second.plan.credits, fresh.plan.credits);
    // The count taken before the split saw no external node, and charging it
    // would leave out the groups of the leaves the split made.
    let (group, _) =
        f.fs.block_allocator
            .global_to_group(AbsoluteBN::new(f.long_start + 385))
            .unwrap();
    assert_ne!(
        second.plan.credits,
        extent_removal_chunk_credits(&f.fs, 1, 1, &[group], 0).unwrap()
    );
}
