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
