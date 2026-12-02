//! Tests for writes that need preparation: which blocks need it, when the
//! preparation reserves the credits that convert the extents afterward, how
//! many extent leaves it saves for a rollback, and where the data of each
//! prepared run lands.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    dir::get_inode_with_num,
    file::write_inode_data,
    jbd2::jbdstruct::{JBD2_BLOCKTYPE_SUPERBLOCK_V1, JournalSuperBlock},
    mkfile, mkfs,
    runtime::Clock,
};

const BLOCK: u64 = BLOCK_SIZE as u64;

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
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

struct Mounted {
    dev: Jbd2Dev<MemoryDevice>,
    fs: Ext4FileSystem,
    file: InodeNumber,
}

/// Block n of a pattern holds the byte n + 1.
fn block_of(n: u8) -> Vec<u8> {
    vec![n + 1; BLOCK_SIZE]
}

/// A mounted filesystem with an empty "/f", then each listed logical block
/// of it written on its own with `block_of`, so the blocks between them stay
/// holes.
fn file_with_blocks(blocks: &[u8]) -> Mounted {
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
    };
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut dev).expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    let file = get_inode_with_num(&mut fs, &mut dev, "/f")
        .expect("lookup")
        .expect("present")
        .0;
    let mut mounted = Mounted { dev, fs, file };
    for &block in blocks {
        mounted
            .write(u64::from(block) * BLOCK, &block_of(block))
            .expect("write");
    }
    mounted
}

impl Mounted {
    fn write(&mut self, offset: u64, data: &[u8]) -> Ext4Result<()> {
        write_inode_data(&mut self.dev, &mut self.fs, self.file, offset, data)
    }

    fn contents(&mut self) -> Vec<u8> {
        crate::file::read_file(&mut self.dev, &mut self.fs, "/f", usize::MAX).expect("read")
    }

    fn needs_preparation(&mut self, start: u32, end: u32) -> bool {
        let mut inode = self.fs.get_inode_by_num(&mut self.dev, self.file).unwrap();
        extent_write_needs_preparation(&mut self.dev, &self.fs, self.file, &mut inode, start, end)
            .unwrap()
    }

    /// Prepares logical blocks `start..=end` for an unwritten write and
    /// returns what the preparation holds.
    fn prepare(&mut self, start: u32, end: u32) -> PreparedUnwrittenWrite {
        prepare::prepare_unwritten_write(
            &mut self.dev,
            &mut self.fs,
            WriteTarget {
                number: self.file,
                logical: start..=end,
            },
        )
        .expect("prepare")
    }

    fn release(&mut self, mut prepared: PreparedUnwrittenWrite) {
        free_unwritten_finish_reservation(&mut self.dev, &mut prepared.finish_reservation)
            .expect("release");
    }

    /// Checkpoints the journal and installs one of `maxlen` blocks whose
    /// transactions hold `credits` credits.
    fn install_journal(&mut self, maxlen: u32, credits: usize) {
        self.fs.sync_filesystem(&mut self.dev).expect("sync");
        self.dev.flush().expect("flush");
        let start = self.fs.journal_sb_block_start.expect("journal");
        let mut journal = JournalSuperBlock::default();
        journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
        journal.s_blocksize = BLOCK as u32;
        journal.s_maxlen = maxlen;
        journal.s_first = 1;
        journal.s_sequence = 1;
        self.dev
            .set_journal_superblock(journal, start)
            .expect("install journal");
        assert_eq!(
            self.dev.transaction_credit_limit().unwrap(),
            Some(credits),
            "journal capacity"
        );
    }
}

#[test]
fn a_hole_before_the_next_extent_needs_preparation() {
    let mut mounted = file_with_blocks(&[0, 2]);
    assert!(mounted.needs_preparation(1, 1));
    assert!(!mounted.needs_preparation(0, 0));
}

#[test]
fn a_write_from_the_middle_of_an_extent_needs_no_preparation() {
    let mut mounted = file_with_blocks(&[]);
    mounted.write(0, &[7; 3 * BLOCK_SIZE]).expect("write");
    assert!(!mounted.needs_preparation(1, 2));
}

#[test]
fn a_write_whose_last_block_follows_the_extent_needs_preparation() {
    let mut mounted = file_with_blocks(&[]);
    mounted.write(0, &[7; 2 * BLOCK_SIZE]).expect("write");
    assert!(!mounted.needs_preparation(0, 1));
    assert!(mounted.needs_preparation(0, 2));
}

#[test]
fn the_last_run_reserves_the_credits_that_convert_it() {
    let mut mounted = file_with_blocks(&[0, 2]);
    let prepared = mounted.prepare(1, 1);
    assert_eq!(prepared.prepared.len(), 1);
    assert!(prepared.finish_reservation.is_some());
    mounted.release(prepared);
}

#[test]
fn no_reservation_is_taken_when_preparing_and_converting_do_not_fit_one_transaction() {
    let mut mounted = file_with_blocks(&[0, 2]);
    // Preparing one run of a tree held in the inode takes seven credits and
    // converting it two; nine do not fit in eight, though two fit in half.
    // The hole is preallocated first, because filling it does not fit eight.
    preallocate_inode(
        &mut mounted.dev,
        &mut mounted.fs,
        mounted.file,
        BLOCK,
        BLOCK,
        PreallocationOptions::KEEP_SIZE,
    )
    .expect("preallocate");
    mounted.install_journal(30, 8);
    let prepared = mounted.prepare(1, 1);
    assert_eq!(prepared.prepared.len(), 1);
    assert!(prepared.finish_reservation.is_none());
    mounted.release(prepared);
}

#[test]
fn no_reservation_is_taken_when_converting_needs_more_than_half_a_transaction() {
    // Eleven written blocks with a hole after each of the first ten: the
    // tree needs an external leaf, so preparing a run takes nine credits and
    // converting the ten runs eleven. Both fit in twenty-one, but eleven is
    // more than half of it.
    let written: Vec<u8> = (0..11).map(|block| 2 * block).collect();
    let mut mounted = file_with_blocks(&written);
    mounted.install_journal(70, 21);
    let prepared = mounted.prepare(1, 19);
    assert_eq!(prepared.prepared.len(), 10);
    assert!(prepared.finish_reservation.is_none());
    mounted.release(prepared);
}

#[test]
fn runs_in_one_external_leaf_save_that_leaf_once() {
    let written: Vec<u8> = (0..6).map(|block| 2 * block).collect();
    let mut mounted = file_with_blocks(&written);
    let prepared = mounted.prepare(1, 3);
    assert_eq!(prepared.prepared.len(), 2);
    assert_eq!(prepared.leaf_snapshots.len(), 1);
    mounted.release(prepared);
}

#[test]
fn a_write_that_starts_on_a_written_block_before_a_hole_fills_both() {
    let mut mounted = file_with_blocks(&[0]);
    let mut data = vec![9; BLOCK_SIZE];
    data.extend(vec![8; BLOCK_SIZE]);
    mounted.write(0, &data).expect("write");
    assert_eq!(mounted.contents(), data);
}

#[test]
fn a_write_across_a_hole_of_several_blocks_reaches_the_written_blocks_after_it() {
    let mut mounted = file_with_blocks(&[0, 1, 5, 6]);
    mounted
        .write(2 * BLOCK, &[9; 5 * BLOCK_SIZE])
        .expect("write");
    let mut wanted = block_of(0);
    wanted.extend(block_of(1));
    wanted.extend(vec![9; 5 * BLOCK_SIZE]);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_write_from_inside_a_hole_to_its_end_keeps_the_zeros_before_it() {
    let mut mounted = file_with_blocks(&[0]);
    mounted
        .write(BLOCK + 100, &[9; BLOCK_SIZE - 100])
        .expect("write");
    let mut wanted = block_of(0);
    wanted.extend(vec![0; 100]);
    wanted.extend(vec![9; BLOCK_SIZE - 100]);
    assert_eq!(mounted.contents(), wanted);
}

#[test]
fn a_write_that_ends_inside_a_hole_of_several_blocks_keeps_the_zeros_after_it() {
    let mut mounted = file_with_blocks(&[0, 4]);
    mounted.write(BLOCK, &[9; BLOCK_SIZE + 100]).expect("write");
    let mut wanted = block_of(0);
    wanted.extend(vec![9; BLOCK_SIZE + 100]);
    wanted.extend(vec![0; 2 * BLOCK_SIZE - 100]);
    wanted.extend(block_of(4));
    assert_eq!(mounted.contents(), wanted);
}

/// Each write here fills a hole of two or more blocks, so a run that moved
/// `lbn` by a product instead of a sum jumps past the written blocks instead
/// of stopping on the same block for ever.
#[test]
fn a_hole_of_three_blocks_before_written_blocks_moves_on_by_its_length() {
    let mut mounted = file_with_blocks(&[]);
    mounted
        .write(5 * BLOCK, &[8; 2 * BLOCK_SIZE])
        .expect("write");
    mounted
        .write(2 * BLOCK, &[9; 5 * BLOCK_SIZE])
        .expect("write");
    let mut wanted = vec![0; 2 * BLOCK_SIZE];
    wanted.extend(vec![9; 5 * BLOCK_SIZE]);
    assert_eq!(mounted.contents(), wanted);
}
