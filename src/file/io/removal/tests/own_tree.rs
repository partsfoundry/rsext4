//! Tests that a truncate and a hole punch refuse an extent that maps a block of
//! the file's own extent tree, and accept one that maps another block.

use super::*;

/// A file of two blocks whose tree is `install_external_tree(data)`, written to
/// disk with the size that covers its one mapped logical block and one more.
fn file_with_tree(f: &mut Fixture, data: AbsoluteBN) {
    install_external_tree(f, data);
    let crafted = f.inode;
    f.fs.modify_inode(&mut f.journal, f.number, |inode| {
        *inode = crafted;
        inode.set_size(2 * BLOCK as u64);
    })
    .unwrap();
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.number).unwrap();
}

/// The refused call changed nothing: the inode keeps its size and its root, and
/// no block was freed.
fn assert_nothing_changed(f: &mut Fixture, before: Ext4Inode) {
    let after = f.fs.get_inode_by_num(&mut f.journal, f.number).unwrap();
    assert_eq!(after.size(), before.size());
    assert_eq!(after.i_block, before.i_block);
    // Every block of the fixture is allocated, and a freed block is held to
    // the next commit, so after one no block can be allocated only if the
    // refused call freed nothing.
    f.fs.sync_filesystem(&mut f.journal).unwrap();
    assert_eq!(
        f.fs.alloc_block(&mut f.journal)
            .map_err(|error| error.kind()),
        Err(crate::Ext4ErrorKind::NoSpace)
    );
}

/// A truncate to zero of a file whose extent maps the leaf that holds it is
/// refused as corrupt, before any block is freed.
#[test]
fn a_truncate_refuses_an_extent_that_maps_its_own_tree_block() {
    let mut f = fixture();
    let leaf = f.spare[0];
    file_with_tree(&mut f, leaf);
    let before = f.inode;
    assert_eq!(
        crate::file::io::truncate_inode(&mut f.journal, &mut f.fs, f.number, 0),
        Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"))
    );
    assert_nothing_changed(&mut f, before);
}

/// A hole punch over the first block of a file whose extent maps the leaf that
/// holds it is refused as corrupt, before any block is freed. The punch stops
/// short of the size of the file.
#[test]
fn a_punch_refuses_an_extent_that_maps_its_own_tree_block() {
    let mut f = fixture();
    let leaf = f.spare[0];
    file_with_tree(&mut f, leaf);
    let before = f.inode;
    assert_eq!(
        crate::file::io::punch_hole_inode(&mut f.journal, &mut f.fs, f.number, 0, BLOCK as u64),
        Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"))
    );
    assert_nothing_changed(&mut f, before);
}

/// The same tree with an extent that maps a block beside the leaf is accepted
/// by a truncate and by a punch, each on its own fixture.
#[test]
fn a_truncate_and_a_punch_accept_an_extent_beside_their_tree_block() {
    let mut f = fixture();
    let data = f.spare[1];
    file_with_tree(&mut f, data);
    crate::file::io::truncate_inode(&mut f.journal, &mut f.fs, f.number, 0).unwrap();

    let mut f = fixture();
    let data = f.spare[1];
    file_with_tree(&mut f, data);
    crate::file::io::punch_hole_inode(&mut f.journal, &mut f.fs, f.number, 0, BLOCK as u64)
        .unwrap();
}

/// Builds the many-leaf tree on a fresh fixture with its last extent mapped to
/// 1999, the index block that holds the leaves, and writes the inode to disk
/// with the size that covers every mapping. Returns the number of mappings.
fn many_leaf_file_mapping_its_index_block(f: &mut Fixture) -> u64 {
    let per_leaf = (BLOCK - Ext4ExtentHeader::disk_size()) / Ext4Extent::disk_size();
    let last = (REMOVAL_PLAN_SEGMENT_LIMIT.div_ceil(per_leaf) + 1) * per_leaf - 1;
    let mappings = install_many_leaf_tree(f, |i| if i == last { 1999 } else { 5000 + i as u64 });
    assert_eq!(mappings, last as u64 + 1);
    let crafted = f.inode;
    f.fs.modify_inode(&mut f.journal, f.number, |inode| {
        *inode = crafted;
        inode.set_size(mappings * BLOCK as u64);
    })
    .unwrap();
    f.inode = f.fs.get_inode_by_num(&mut f.journal, f.number).unwrap();
    mappings
}

/// Panics unless the removal of logical blocks `0..end` of the many-leaf tree
/// is carried out in steps, so a test that means to cover the stepped path
/// fails if that path stops being taken.
fn assert_removal_in_steps(end: impl Fn(u64) -> u64) {
    let mut f = fixture();
    let mappings = install_many_leaf_tree(&mut f, |i| 5000 + i as u64);
    match prepare_extent_mapping_removal(
        &mut f.journal,
        &mut f.fs,
        f.number,
        &f.inode,
        0,
        end(mappings),
    )
    .unwrap()
    {
        ExtentRemoval::InSteps { .. } => {}
        ExtentRemoval::AtOnce(plan) => {
            panic!("{} segments were planned at once", plan.segments.len())
        }
    }
}

/// A truncate to zero of a file too large to plan, whose last extent maps the
/// index block of its tree, is refused as corrupt, before any block is freed.
#[test]
fn a_stepped_truncate_refuses_an_extent_that_maps_its_own_tree_block() {
    assert_removal_in_steps(|mappings| mappings);
    let mut f = fixture();
    many_leaf_file_mapping_its_index_block(&mut f);
    let before = f.inode;
    assert_eq!(
        crate::file::io::truncate_inode(&mut f.journal, &mut f.fs, f.number, 0),
        Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"))
    );
    assert_nothing_changed(&mut f, before);
}

/// A hole punch of every block but the last, which is the extent that maps the
/// index block, is refused as corrupt too: the check covers the whole tree, not
/// only the range removed. The punch stops one block short of the size, so it is
/// not a truncate, and it covers more mappings than a plan holds.
#[test]
fn a_stepped_punch_refuses_an_extent_that_maps_its_own_tree_block() {
    assert_removal_in_steps(|mappings| mappings - 1);
    let mut f = fixture();
    let mappings = many_leaf_file_mapping_its_index_block(&mut f);
    let before = f.inode;
    assert_eq!(
        crate::file::io::punch_hole_inode(
            &mut f.journal,
            &mut f.fs,
            f.number,
            0,
            (mappings - 1) * BLOCK as u64
        ),
        Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"))
    );
    assert_nothing_changed(&mut f, before);
}
