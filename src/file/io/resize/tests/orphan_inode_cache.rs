//! The orphan walk inside handles with an inode cache full of dirty inodes.

use super::*;
use crate::config::INODE_CACHE_MAX;

/// A filesystem whose orphan list holds more inodes than the inode cache, with
/// `INODE_CACHE_MAX` orphans cached and dirty. A walk evicts one dirty inode
/// after another only when the cache's least-recently-used order follows the
/// list, so the fixture loads and dirties them in creation order when
/// `newest_first` is false and in reverse when it is true; the reap walks the
/// list once before its handle opens.
fn long_orphan_list(newest_first: bool) -> (Mount, Vec<InodeNumber>) {
    let mut m = mount_with_inode_size(1024);
    let file = m.file("/file", false);
    crate::file::write_inode_data(&mut m.dev, &mut m.fs, file, 0, &[0x5a; 4]).expect("write");
    m.file("/source", false);
    let paths: Vec<_> = (0..=INODE_CACHE_MAX)
        .map(|index| alloc::format!("/o{index}"))
        .collect();
    for path in &paths {
        m.file(path, false);
    }
    let mut orphans = Vec::new();
    for path in &paths {
        let outcome = crate::file::unlink(&mut m.fs, &mut m.dev, path).expect("unlink");
        assert!(outcome.requires_reap());
        orphans.push(outcome.inode);
    }
    m.fs.sync_filesystem(&mut m.dev).expect("sync");
    m.dev.commit().expect("commit");

    let cached = &orphans[..INODE_CACHE_MAX];
    if newest_first {
        for &inode in cached.iter().rev() {
            m.fs.get_inode_by_num(&mut m.dev, inode).expect("load");
            m.fs.inodetable_cache.mark_dirty(inode);
        }
    } else {
        for &inode in cached {
            m.fs.get_inode_by_num(&mut m.dev, inode).expect("load");
            m.fs.inodetable_cache.mark_dirty(inode);
        }
    }
    let stats = m.fs.inodetable_cache.stats();
    assert_eq!(stats.total_entries, INODE_CACHE_MAX);
    assert_eq!(stats.dirty_entries, INODE_CACHE_MAX);
    assert_eq!(
        m.fs.superblock.s_last_orphan,
        orphans[INODE_CACHE_MAX].raw()
    );
    (m, orphans)
}

#[test]
fn a_reap_with_a_long_orphan_list_and_a_full_dirty_inode_cache_succeeds() {
    let (mut m, orphans) = long_orphan_list(false);
    let head = m.fs.superblock.s_last_orphan;
    assert_eq!(
        crate::file::reap_unlinked_inode(&mut m.fs, &mut m.dev, orphans[0]),
        Ok(())
    );
    assert!(!m.orphaned(orphans[0]));
    assert_eq!(m.fs.superblock.s_last_orphan, head);
}

#[test]
fn an_unlink_with_a_long_orphan_list_and_a_full_dirty_inode_cache_succeeds() {
    let (mut m, _) = long_orphan_list(true);
    let outcome = crate::file::unlink(&mut m.fs, &mut m.dev, "/file").expect("unlink");
    assert!(outcome.requires_reap());
    assert_eq!(outcome.inode.raw(), m.fs.superblock.s_last_orphan);
}

#[test]
fn a_truncate_with_a_long_orphan_list_and_a_full_dirty_inode_cache_succeeds() {
    let (mut m, _) = long_orphan_list(true);
    let file = m.number("/file");
    assert_eq!(
        crate::file::truncate(&mut m.dev, &mut m.fs, "/file", 1),
        Ok(())
    );
    assert!(!m.orphaned(file));
}

#[test]
fn a_rename_with_a_long_orphan_list_and_a_full_dirty_inode_cache_succeeds() {
    let (mut m, _) = long_orphan_list(true);
    let outcome = crate::file::rename(
        &mut m.dev,
        &mut m.fs,
        "/source",
        "/file",
        crate::file::RenameOptions::default(),
    )
    .expect("rename");
    let replaced = outcome.replaced.expect("replaced inode");
    assert!(replaced.requires_reap());
    assert_eq!(replaced.inode.raw(), m.fs.superblock.s_last_orphan);
}
