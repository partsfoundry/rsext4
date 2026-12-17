//! The orphan walk inside handles of exact credits, with a bitmap cache full
//! of dirty bitmaps of earlier operations.

use super::*;
use crate::bmalloc::{AbsoluteBN, BGIndex};
use crate::cache::bitmap::{BitmapCache, CacheKey};

/// A filesystem whose orphan list is `/b` in group 2 and then `/a` in group 1,
/// both empty, with `/file` and the directory `/dir` left in group 0. The
/// bitmap cache holds two bitmaps, both dirty and neither an inode bitmap.
struct Numbers {
    a: InodeNumber,
    b: InodeNumber,
    file: InodeNumber,
}

fn walk() -> (Mount, Numbers) {
    let mut m = mount();
    let file = m.file("/file", false);
    m.file("/source", false);
    crate::dir::mkdir(&mut m.dev, &mut m.fs, "/dir").expect("mkdir");
    let mut orphans = Vec::new();
    for (group, path) in ["/a", "/b"].into_iter().enumerate() {
        let free = m.fs.group_descs[group].free_inodes_count();
        m.fs.alloc_inodes(&mut m.dev, free).expect("fill the group");
        let number = m.file(path, false);
        let actual = m.fs.inode_allocator.global_to_group(number).unwrap().0;
        assert_eq!(actual.raw() as usize, group + 1);
        orphans.push(number);
    }
    for path in ["/a", "/b"] {
        let outcome = crate::file::unlink(&mut m.fs, &mut m.dev, path).expect("unlink");
        assert!(outcome.requires_reap());
    }
    m.fs.sync_filesystem(&mut m.dev).expect("sync");
    m.dev.commit().expect("commit");

    m.fs.bitmap_cache = BitmapCache::new(2);
    for group in 0..2 {
        let block = AbsoluteBN::new(m.fs.group_descs[group as usize].block_bitmap());
        let key = CacheKey::new_block(BGIndex::new(group));
        m.fs.bitmap_cache
            .modify(&mut m.dev, key, block, |_| {})
            .expect("dirty a bitmap");
    }
    assert_eq!(m.fs.bitmap_cache.stats().dirty_entries, 2);
    let numbers = Numbers {
        a: orphans[0],
        b: orphans[1],
        file,
    };
    (m, numbers)
}

/// Runs `operation` in a handle of `credits` and returns its result with the
/// number of dirty bitmaps the cache then holds.
fn run(
    credits: usize,
    operation: impl Fn(&mut Ext4FileSystem, &mut Jbd2Dev<MemoryDevice>, &Numbers) -> Ext4Result<()>,
) -> (Ext4Result<()>, usize) {
    let (mut m, numbers) = walk();
    let result =
        m.fs.with_metadata_transaction(&mut m.dev, credits, |fs, dev| operation(fs, dev, &numbers));
    (result, m.fs.bitmap_cache.stats().dirty_entries)
}

/// Asserts that `operation` needs a handle of exactly `credits`.
fn needs(
    credits: usize,
    operation: impl Fn(&mut Ext4FileSystem, &mut Jbd2Dev<MemoryDevice>, &Numbers) -> Ext4Result<()>,
) {
    let (result, _) = run(credits, &operation);
    result.unwrap_or_else(|error| panic!("{credits} credits are too few: {error:?}"));
    let (result, _) = run(credits - 1, &operation);
    let error = result.expect_err("one credit fewer must be too few");
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
}

#[test]
fn a_walk_of_the_list_writes_no_bitmap_out() {
    let (result, dirty) = run(1, |fs, dev, n| {
        assert!(fs.orphan_contains(dev, n.a)?);
        assert!(!fs.orphan_contains(dev, n.file)?);
        fs.validate_orphan_chain(dev)
    });
    result.expect("a walk changes nothing");
    assert_eq!(dirty, 2);
}

#[test]
fn a_shrink_publishes_its_size_in_two_credits() {
    needs(2, |fs, dev, n| {
        fs.add_orphan(dev, n.file)?;
        fs.inodetable_cache.flush(dev, n.file)?;
        fs.sync_superblock(dev)
    });
    let (mut m, n) = walk();
    let mut inode = m.inode(n.file);
    let purpose = TruncatePurpose::UserResize;
    assert!(
        publish_truncate_before_zeroing(
            &mut m.dev, &mut m.fs, n.file, &mut inode, 1, purpose, false
        )
        .expect("publish")
    );
    assert!(m.orphaned(n.file));
}

#[test]
fn a_finished_shrink_leaves_the_list_in_three_credits() {
    needs(3, |fs, dev, n| {
        fs.modify_inode(dev, n.a, |inode| inode.i_links_count = 1)?;
        finish_orphaned_truncate(dev, fs, n.a)
    });
    let (mut m, n) = walk();
    m.fs.modify_inode(&mut m.dev, n.a, |inode| inode.i_links_count = 1)
        .expect("link");
    finish_orphaned_truncate(&mut m.dev, &mut m.fs, n.a).expect("finish");
    assert!(!m.orphaned(n.a));
}

/// The inode, its predecessor, the superblock, the descriptor, the inode
/// bitmap and the dirty bitmap written out to make room for it.
#[test]
fn the_reap_of_an_empty_file_needs_six_credits() {
    needs(6, |fs, dev, n| {
        crate::file::reap_unlinked_inode(fs, dev, n.a)
    });
    let (mut m, n) = walk();
    crate::file::reap_unlinked_inode(&mut m.fs, &mut m.dev, n.a).expect("reap");
    assert_eq!(m.fs.superblock.s_last_orphan, n.b.raw());
    assert!(!m.orphaned(n.a));
}

/// The directory block, the inodes of the directory and the removed name, and
/// the superblock. A rename also changes the inode it moves.
#[test]
fn removing_a_name_needs_no_bitmap_credits() {
    needs(4, |fs, dev, _| {
        crate::file::unlink(fs, dev, "/file").map(|outcome| assert!(outcome.requires_reap()))
    });
    needs(4, |fs, dev, _| {
        let root = fs.root_inode;
        crate::file::unlink_empty_directory_at_with_effect(fs, dev, root, FileName::new(b"dir")?)
            .into_unlink_result()
            .map(|outcome| assert!(outcome.requires_reap()))
    });
    needs(5, |fs, dev, _| {
        crate::file::rename(
            dev,
            fs,
            "/source",
            "/file",
            crate::file::RenameOptions::default(),
        )
        .map(|_| ())
    });
}
