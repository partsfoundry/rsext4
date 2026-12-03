//! Tests that a rewrite takes exactly the blocks its split needs, and takes
//! none and changes nothing when there are too few.

use super::*;
use crate::extents_tree::split::{ExtentRewrite, MiddleExtent};

/// Allocates the whole filesystem, then frees `free` blocks of it.
fn leave_free(fs: &mut Ext4FileSystem, dev: &mut Jbd2Dev<MemBlockDev>, free: usize) {
    let mut taken = Vec::new();
    while let Ok(block) = fs.alloc_block(dev) {
        taken.push(block);
    }
    for block in taken.iter().take(free) {
        fs.free_block(dev, *block).unwrap();
    }
    assert_eq!(fs.superblock.free_blocks_count(), free as u64);
}

/// The inode, and every node below it.
fn tree_bytes(tree: &ExtentTree<'_>, dev: &mut Jbd2Dev<MemBlockDev>) -> (Vec<u32>, Vec<Vec<u8>>) {
    let blocks = tree.external_node_blocks(dev).unwrap();
    let nodes = blocks
        .into_iter()
        .map(|block| {
            dev.read_block(block).unwrap();
            dev.buffer().to_vec()
        })
        .collect();
    (tree.inode.i_block.to_vec(), nodes)
}

/// Any of the three rewrites of two blocks in the middle of the target extent.
fn rewrite(
    tree: &mut ExtentTree<'_>,
    fs: &mut Ext4FileSystem,
    dev: &mut Jbd2Dev<MemBlockDev>,
    kind: usize,
) -> Ext4Result<()> {
    match kind {
        0 => tree.prepare_unwritten_write(fs, dev, TARGET + 1, 2),
        1 => tree.prepare_initialized_zero(fs, dev, TARGET + 1, 2),
        _ => tree.remove_extent(fs, Ext4Extent::new(TARGET + 1, 0, 2), dev),
    }
}

#[test]
fn a_rewrite_without_enough_blocks_changes_nothing() {
    for kind in 0..3 {
        for free in 0..3 {
            let (mut dev, mut fs) = setup_fs();
            let mut inode = new_extent_inode();
            inode.i_blocks_lo = 800;
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            store_full_two_level_tree(&mut fs, &mut dev, &mut tree, kind == 0);
            leave_free(&mut fs, &mut dev, free);
            let before = tree_bytes(&tree, &mut dev);

            let error = rewrite(&mut tree, &mut fs, &mut dev, kind).unwrap_err();

            assert_eq!(error.kind(), crate::Ext4ErrorKind::NoSpace);
            assert_eq!(fs.superblock.free_blocks_count(), free as u64);
            assert_eq!(tree_bytes(&tree, &mut dev), before);
            assert_eq!(tree.inode.i_blocks_lo, 800);
        }
    }
}

#[test]
fn a_hole_in_a_full_leaf_under_a_full_root_grows_the_tree_and_frees_its_blocks() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    inode.i_blocks_lo = 800;
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    store_full_two_level_tree(&mut fs, &mut dev, &mut tree, false);
    leave_free(&mut fs, &mut dev, 3);
    let physical = DATA_BASE + u64::from(TARGET);

    rewrite(&mut tree, &mut fs, &mut dev, 2).unwrap();

    assert_eq!(root_depth(&tree), 2);
    // Three tree blocks came and two data blocks went.
    assert_eq!(fs.superblock.free_blocks_count(), 2);
    assert_eq!(tree.inode.i_blocks_lo, 808);
    assert_eq!(
        extent_at(&mut tree, &mut dev, TARGET),
        (TARGET, 1, physical, false)
    );
    assert!(tree.find_extent(&mut dev, TARGET + 1).unwrap().is_none());
    assert!(tree.find_extent(&mut dev, TARGET + 2).unwrap().is_none());
    assert_eq!(
        extent_at(&mut tree, &mut dev, TARGET + 3),
        (TARGET + 3, 1, physical + 3, false)
    );
    let freed = [fs.alloc_block(&mut dev), fs.alloc_block(&mut dev)].map(|block| block.unwrap());
    assert_eq!(freed.map(|block| block.raw()), [physical + 1, physical + 2]);
}

#[test]
fn a_hole_keeps_the_rest_of_an_unwritten_extent_unwritten() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    inode.i_blocks_lo = 800;
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    store_full_two_level_tree(&mut fs, &mut dev, &mut tree, true);
    leave_free(&mut fs, &mut dev, 3);
    rewrite(&mut tree, &mut fs, &mut dev, 2).unwrap();
    assert!(extent_at(&mut tree, &mut dev, TARGET).3);
    assert!(extent_at(&mut tree, &mut dev, TARGET + 3).3);
}

#[test]
fn the_block_count_follows_the_full_nodes_above_the_leaf() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    store_full_two_level_tree(&mut fs, &mut dev, &mut tree, false);
    let mut count = |tree: &ExtentTree<'_>, start, len, middle| {
        let root = tree.load_root_from_inode().unwrap();
        tree.rewrite_block_count(
            &mut dev,
            &root,
            &ExtentRewrite {
                start,
                len,
                expected_unwritten: None,
                middle,
            },
        )
    };
    // The whole path is full.
    assert_eq!(count(&tree, TARGET + 1, 2, MiddleExtent::Hole), Ok(3));
    // One end of the extent leaves as many entries, or one more.
    assert_eq!(count(&tree, TARGET, 2, MiddleExtent::Hole), Ok(0));
    assert_eq!(count(&tree, TARGET, 2, MiddleExtent::Unwritten), Ok(3));
    // The other leaves have room.
    assert_eq!(count(&tree, 1, 2, MiddleExtent::Hole), Ok(0));

    // A root with room takes the split of its leaf.
    let ExtentNode::Index { header, entries } = tree.load_root_from_inode().unwrap() else {
        panic!("expected an index root");
    };
    let entries = entries[1..].to_vec();
    let root = ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_entries: 3,
            ..header
        },
        entries,
    };
    tree.store_root_to_inode(&root).unwrap();
    assert_eq!(count(&tree, TARGET + 1, 2, MiddleExtent::Hole), Ok(1));
}

#[test]
fn the_block_count_stops_at_the_lowest_index_node_with_room() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    store_full_two_level_tree(&mut fs, &mut dev, &mut tree, false);
    let ExtentNode::Index { entries, .. } = tree.load_root_from_inode().unwrap() else {
        panic!("expected an index root");
    };
    // A full index block whose last child is the full leaf, under a root with
    // room. Only the nodes on the path to the leaf are read.
    let max = tree.calc_block_eh_max();
    let leaf = entries[3];
    let full: Vec<Ext4ExtentIdx> = (0..u32::from(max))
        .map(|slot| Ext4ExtentIdx {
            ei_block: leaf.ei_block - (u32::from(max) - 1 - slot),
            ..leaf
        })
        .collect();
    let block = fs.alloc_block(&mut dev).unwrap();
    let node = ExtentNode::Index {
        header: header(full.len(), max, 1),
        entries: full,
    };
    tree.write_node_to_block(&mut dev, block, &node).unwrap();
    let root = ExtentNode::Index {
        header: header(1, 4, 2),
        entries: vec![Ext4ExtentIdx {
            ei_block: leaf.ei_block - (u32::from(max) - 1),
            ei_leaf_lo: block.raw() as u32,
            ei_leaf_hi: (block.raw() >> 32) as u16,
            ei_unused: 0,
        }],
    };

    let rewrite = ExtentRewrite {
        start: TARGET + 1,
        len: 2,
        expected_unwritten: None,
        middle: MiddleExtent::Hole,
    };
    // The leaf and the index block split; the root takes the new key.
    assert_eq!(tree.rewrite_block_count(&mut dev, &root, &rewrite), Ok(2));
}

#[test]
fn a_hole_splits_a_full_root_only_when_both_ends_of_the_extent_stay() {
    let (mut dev, _) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let entries = (0..4)
        .map(|slot| build_extent_with_state(slot * 20, 4000, 10, false, "test").unwrap())
        .collect();
    store_leaf_root(&mut tree, entries);

    assert_eq!(tree.hole_splits_node(&mut dev, 1, 9), Ok(true));
    assert_eq!(tree.hole_splits_node(&mut dev, 1, 10), Ok(false));
    assert_eq!(tree.hole_splits_node(&mut dev, 0, 9), Ok(false));
}
