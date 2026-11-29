//! Tests that pin the length limits of a prepared range and the halves an
//! index split leaves.

use super::*;

fn child_entry_counts(tree: &ExtentTree<'_>, dev: &mut Jbd2Dev<MemBlockDev>) -> Vec<usize> {
    let ExtentNode::Index { entries, .. } = tree.load_root_from_inode().unwrap() else {
        panic!("expected an index root");
    };
    entries
        .iter()
        .map(|index| {
            let block = (u64::from(index.ei_leaf_hi) << 32) | u64::from(index.ei_leaf_lo);
            dev.read_block(AbsoluteBN::new(block)).unwrap();
            match ExtentTree::parse_node_from_bytes(dev.buffer()).unwrap() {
                ExtentNode::Index { entries, .. } => entries.len(),
                ExtentNode::Leaf { .. } => panic!("expected an index child"),
            }
        })
        .collect()
}

#[test]
fn an_unwritten_write_may_span_the_longest_unwritten_extent() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let longest = u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN);
    let length_error = Ext4Error::invalid_input().with_operation("extent:unwritten_length");

    let at_limit = tree.prepare_unwritten_write(&mut fs, &mut dev, 0, longest);
    assert_eq!(
        at_limit,
        Err(Ext4Error::invalid_input().with_operation("extent:unwritten_missing"))
    );
    let past_limit = tree.prepare_unwritten_write(&mut fs, &mut dev, 0, longest + 1);
    assert_eq!(past_limit, Err(length_error));
}

#[test]
fn a_zeroed_range_may_span_the_longest_unwritten_extent() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    let longest = u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN);
    let length_error = Ext4Error::invalid_input().with_operation("extent:zero_length");

    let at_limit = tree.prepare_initialized_zero(&mut fs, &mut dev, 0, longest);
    assert!(at_limit.is_err());
    assert_ne!(at_limit, Err(length_error));
    let past_limit = tree.prepare_initialized_zero(&mut fs, &mut dev, 0, longest + 1);
    assert_eq!(past_limit, Err(length_error));
}

#[test]
fn a_full_root_index_splits_into_halves() {
    let (mut dev, mut fs) = setup_fs();
    let mut inode = new_extent_inode();
    let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
    store_full_two_level_tree(&mut fs, &mut dev, &mut tree, true);

    tree.prepare_unwritten_write(&mut fs, &mut dev, TARGET + 1, 2)
        .unwrap();

    // The leaf split gives the root five children, which split two and three.
    assert_eq!(root_depth(&tree), 2);
    assert_eq!(child_entry_counts(&tree, &mut dev), vec![2, 3]);
}
