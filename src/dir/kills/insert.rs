//! Inserting a name keeps a live record whose inode has a zero low byte, walks
//! past a bare header record to reach free room, and grows a directory by one
//! block of 512-byte sectors, refusing a block-mapped one past its direct blocks.

use super::*;
use crate::{
    Ext4ErrorKind, dir::MountedDirectoryRead, dir::find_named_entry, mkdir, mkfile,
    superblock::Ext4Superblock,
};

fn find(fs: &mut Ext4FileSystem, device: &mut Device, path: &str, name: &[u8]) -> Option<u32> {
    let (number, inode) = lookup(fs, device, path);
    let mut reader = MountedDirectoryRead::new(fs, device, number, inode);
    find_named_entry(&mut reader, name)
        .ok()
        .map(|entry| entry.ino.raw())
}

#[test]
fn a_record_whose_inode_has_a_zero_low_byte_is_not_reused() {
    let (mut device, mut fs) = mounted();
    mkdir(&mut device, &mut fs, "/d").expect("d");
    mkfile(&mut device, &mut fs, "/d/a", None, None).expect("a");
    // The record of `a` follows `.` and `..` and holds the rest of the block.
    rewrite_directory_block(&mut fs, &mut device, "/d", 0, |data| {
        assert_eq!(&data[32..33], b"a");
        data[24..28].copy_from_slice(&256_u32.to_le_bytes());
    });
    mkfile(&mut device, &mut fs, "/d/b", None, None).expect("b");
    assert_eq!(find(&mut fs, &mut device, "/d", b"a"), Some(256));
    assert!(find(&mut fs, &mut device, "/d", b"b").is_some());
}

#[test]
fn a_bare_header_record_does_not_end_the_search_for_room() {
    let (mut device, mut fs) = mounted();
    mkdir(&mut device, &mut fs, "/d").expect("d");
    let (number, _) = lookup(&mut fs, &mut device, "/d");
    let block_bytes = fs.block_size();
    let tail = if fs
        .superblock
        .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_METADATA_CSUM)
    {
        12
    } else {
        0
    };
    rewrite_directory_block(&mut fs, &mut device, "/d", 0, |data| {
        // `..` shrinks to its own length, a live record of only a header
        // follows, and a free record holds the rest of the room.
        record(data, 12, 2, 12, b"..");
        data[19] = 2;
        record(data, 24, number.raw(), 8, b"");
        record(data, 32, 0, (block_bytes - 32 - tail) as u16, b"");
    });
    mkfile(&mut device, &mut fs, "/d/x", None, None).expect("x");
    assert!(find(&mut fs, &mut device, "/d", b"x").is_some());
    assert_eq!(
        lookup(&mut fs, &mut device, "/d").1.size(),
        block_bytes as u64
    );
}

/// Adds names of 250 bytes to the directory `path` until it holds `blocks`
/// blocks, with the hash tree index turned off so that each new block is
/// appended.
fn grow_to(fs: &mut Ext4FileSystem, device: &mut Device, path: &str, blocks: u64) {
    fs.superblock.s_feature_compat &= !Ext4Superblock::EXT4_FEATURE_COMPAT_DIR_INDEX;
    let block_bytes = fs.block_size() as u64;
    let mut index = 0;
    while lookup(fs, device, path).1.size() < blocks * block_bytes {
        let before = lookup(fs, device, path).1;
        mkfile(
            device,
            fs,
            &format!("{path}/{}", long_name(index)),
            None,
            None,
        )
        .expect("file");
        let after = lookup(fs, device, path).1;
        if after.size() > before.size() {
            assert_eq!(after.size(), before.size() + block_bytes);
            if !after.uses_extents() {
                assert_eq!(
                    after.i_blocks_lo,
                    before.i_blocks_lo + (block_bytes / 512) as u32
                );
            }
        }
        index += 1;
    }
}

#[test]
fn an_extent_mapped_directory_grows_past_twelve_blocks() {
    let (mut device, mut fs) = mounted();
    mkdir(&mut device, &mut fs, "/e").expect("e");
    grow_to(&mut fs, &mut device, "/e", 12);
    let block_bytes = fs.block_size() as u64;
    let before = lookup(&mut fs, &mut device, "/e").1;
    assert!(before.uses_extents());
    assert_eq!(before.i_blocks_lo, (12 * block_bytes / 512) as u32);
    let mut index = 1000;
    while lookup(&mut fs, &mut device, "/e").1.size() == 12 * block_bytes {
        mkfile(
            &mut device,
            &mut fs,
            &format!("/e/{}", long_name(index)),
            None,
            None,
        )
        .expect("file");
        index += 1;
    }
    let after = lookup(&mut fs, &mut device, "/e").1;
    assert_eq!(after.size(), 13 * block_bytes);
    assert!(find(&mut fs, &mut device, "/e", long_name(index - 1).as_bytes()).is_some());
}

/// Creates a block-mapped directory at `path` on a filesystem that keeps the
/// extent feature, as a filesystem converted from ext3 holds.
fn block_mapped_directory(fs: &mut Ext4FileSystem, device: &mut Device, path: &str) {
    fs.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    mkdir(device, fs, path).expect("directory");
    fs.superblock.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    assert!(!lookup(fs, device, path).1.uses_extents());
}

#[test]
fn a_block_mapped_directory_on_an_extent_filesystem_grows_through_its_block_map() {
    let (mut device, mut fs) = mounted();
    block_mapped_directory(&mut fs, &mut device, "/m");
    grow_to(&mut fs, &mut device, "/m", 2);
    let (number, mut inode) = lookup(&mut fs, &mut device, "/m");
    assert!(!inode.uses_extents());
    let blocks = resolve_inode_blocks(&mut fs, &mut device, number, &mut inode).expect("map");
    assert_eq!(blocks.len(), 2);
    assert_eq!(u64::from(inode.i_block[1]), blocks[&1].raw());
}

#[test]
fn a_block_mapped_directory_is_refused_a_block_past_its_twelve_direct_blocks() {
    let (mut device, mut fs) = mounted();
    block_mapped_directory(&mut fs, &mut device, "/m");
    grow_to(&mut fs, &mut device, "/m", 12);
    let mut index = 1000;
    let error = loop {
        match mkfile(
            &mut device,
            &mut fs,
            &format!("/m/{}", long_name(index)),
            None,
            None,
        ) {
            Ok(_) => index += 1,
            Err(error) => break error,
        }
    };
    assert_eq!(error.kind(), Ext4ErrorKind::Unsupported);
    assert_eq!(
        lookup(&mut fs, &mut device, "/m").1.size(),
        12 * fs.block_size() as u64
    );
}
