//! A lookup walks each record of a directory block by its length, matches only
//! a name that fits inside its record, and reads no block past the size of a
//! block-mapped directory. The reader here serves blocks from memory.

use alloc::{collections::BTreeMap, sync::Arc};

use super::*;
use crate::{
    Ext4ErrorKind,
    dir::{DirectoryBlockRead, find_named_entry},
    superblock::Ext4Superblock,
};

/// A directory of blocks of 1 KiB whose size covers only the first block,
/// while the block map may hold more.
struct MemoryDirectory {
    inode: Ext4Inode,
    superblock: Ext4Superblock,
    blocks: Vec<Vec<u8>>,
}

const FIRST_PHYSICAL_BLOCK: u64 = 100;
const BLOCK_BYTES: usize = 1024;

impl MemoryDirectory {
    fn new(blocks: Vec<Vec<u8>>) -> Self {
        let inode = Ext4Inode {
            i_mode: Ext4Inode::S_IFDIR | 0o755,
            i_size_lo: BLOCK_BYTES as u32,
            ..Ext4Inode::default()
        };
        Self {
            inode,
            superblock: Ext4Superblock::default(),
            blocks,
        }
    }
}

impl DirectoryBlockRead for MemoryDirectory {
    fn directory(&self) -> InodeNumber {
        InodeNumber::new(12).unwrap()
    }

    fn inode(&self) -> &Ext4Inode {
        &self.inode
    }

    fn superblock(&self) -> &Ext4Superblock {
        &self.superblock
    }

    fn map_block(&mut self, logical: u32) -> Ext4Result<Option<AbsoluteBN>> {
        let mapped = (logical as usize) < self.blocks.len();
        Ok(mapped.then(|| AbsoluteBN::new(FIRST_PHYSICAL_BLOCK + u64::from(logical))))
    }

    fn mapped_blocks(&mut self) -> Ext4Result<BTreeMap<u32, AbsoluteBN>> {
        Ok((0..self.blocks.len() as u32)
            .map(|logical| {
                (
                    logical,
                    AbsoluteBN::new(FIRST_PHYSICAL_BLOCK + u64::from(logical)),
                )
            })
            .collect())
    }

    fn read_block(&mut self, physical: AbsoluteBN) -> Ext4Result<Arc<Vec<u8>>> {
        Ok(Arc::new(
            self.blocks[(physical.raw() - FIRST_PHYSICAL_BLOCK) as usize].clone(),
        ))
    }
}

fn find_in(blocks: Vec<Vec<u8>>, name: &[u8]) -> Ext4Result<u32> {
    let mut directory = MemoryDirectory::new(blocks);
    find_named_entry(&mut directory, name).map(|entry| entry.ino.raw())
}

fn is_not_found(result: Ext4Result<u32>) -> bool {
    matches!(result, Err(error) if error.kind() == Ext4ErrorKind::NotFound)
}

#[test]
fn a_bare_header_record_does_not_end_the_walk() {
    let mut block = vec![0; BLOCK_BYTES];
    record(&mut block, 0, 12, 12, b".");
    record(&mut block, 12, 13, 8, b"");
    record(&mut block, 20, 14, (BLOCK_BYTES - 20) as u16, b"target");
    assert_eq!(find_in(vec![block], b"target").unwrap(), 14);
}

#[test]
fn a_record_shorter_than_its_header_ends_the_walk() {
    // A record of 4 bytes is followed by one whose inode number begins with
    // the bytes 4 and 0, which are also the length of the short record.
    let target = 0x0001_0004;
    let mut block = vec![0; BLOCK_BYTES];
    record(&mut block, 4, target, (BLOCK_BYTES - 4) as u16, b"target");
    assert_eq!(&block[4..6], &4_u16.to_le_bytes());
    assert!(is_not_found(find_in(vec![block.clone()], b"target")));
    // The same record found from the start of a block is found.
    let mut found = vec![0; BLOCK_BYTES];
    record(&mut found, 0, target, BLOCK_BYTES as u16, b"target");
    assert_eq!(find_in(vec![found], b"target").unwrap(), target);
}

#[test]
fn the_record_that_ends_the_block_is_searched() {
    let mut block = vec![0; BLOCK_BYTES];
    record(&mut block, 0, 12, 12, b".");
    record(&mut block, 12, 14, (BLOCK_BYTES - 12) as u16, b"target");
    assert_eq!(find_in(vec![block], b"target").unwrap(), 14);
}

#[test]
fn a_live_record_without_a_name_matches_no_name() {
    let mut block = vec![0; BLOCK_BYTES];
    record(&mut block, 0, 12, BLOCK_BYTES as u16, b"");
    assert!(is_not_found(find_in(vec![block], b"")));
}

#[test]
fn a_name_longer_than_its_record_is_not_matched() {
    let mut block = vec![0; BLOCK_BYTES];
    // The first record claims twelve name bytes in a record of twelve, so its
    // name would run into the header of the record after it.
    record(&mut block, 0, 12, 12, b"abcd");
    block[6] = 12;
    record(&mut block, 12, 13, (BLOCK_BYTES - 12) as u16, b"x");
    let claimed = block[8..20].to_vec();
    assert!(is_not_found(find_in(vec![block], &claimed)));
}

#[test]
fn a_block_mapped_directory_is_searched_only_up_to_its_size() {
    let mut first = vec![0; BLOCK_BYTES];
    record(&mut first, 0, 12, BLOCK_BYTES as u16, b".");
    let mut beyond = vec![0; BLOCK_BYTES];
    record(&mut beyond, 0, 14, BLOCK_BYTES as u16, b"beyond");
    assert!(is_not_found(find_in(vec![first, beyond], b"beyond")));
}
