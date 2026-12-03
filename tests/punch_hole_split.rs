//! Punching a hole inside an extent adds an extent, and a full tree grows.
//!
//! Every test punches with the public calls, checks what the file reads, and
//! checks the image with `e2fsck`. The power-cut tests cut after every device
//! write of one punch that splits, up to a clean unmount, and check that a
//! mount finds the file before or after that punch.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    cell::RefCell,
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
    process::Command,
    rc::Rc,
};

use rsext4::*;

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
const PATH: &str = "/punched";
const BLOCK: u64 = BLOCK_SIZE as u64;
/// Enough holes to take the tree from the inode to depth two.
const FILE_BLOCKS: u64 = 1800;

#[derive(Default)]
struct Storage {
    bytes: Vec<u8>,
    /// Every write since the log was started.
    log: Option<Vec<(usize, Vec<u8>)>>,
}

#[derive(Clone, Default)]
struct LoggingDevice(Rc<RefCell<Storage>>);

impl BlockIo for LoggingDevice {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let mut storage = self.0.borrow_mut();
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        if let Some(log) = &mut storage.log {
            log.push((start, input.to_vec()));
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (DEVICE_BYTES / BLOCK_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for LoggingDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

struct Mounted {
    storage: LoggingDevice,
    device: Jbd2Dev<LoggingDevice>,
    fs: Ext4FileSystem,
}

impl Mounted {
    fn format(journal: bool) -> Self {
        let storage = LoggingDevice::default();
        storage.0.borrow_mut().bytes = vec![0; DEVICE_BYTES];
        let mut device = Jbd2Dev::initial_jbd2dev(0, storage.clone(), journal);
        mkfs(&mut device).unwrap();
        Self::mount(storage.0.borrow().bytes.clone(), journal)
    }

    fn mount(bytes: Vec<u8>, journal: bool) -> Self {
        let storage = LoggingDevice::default();
        storage.0.borrow_mut().bytes = bytes;
        let mut device = Jbd2Dev::initial_jbd2dev(0, storage.clone(), journal);
        let fs = Ext4FileSystem::mount(&mut device).unwrap();
        Self {
            storage,
            device,
            fs,
        }
    }

    fn unmount(mut self) -> LoggingDevice {
        umount(self.fs, &mut self.device).unwrap();
        self.storage
    }

    fn write(&mut self, block: u64, count: u64) {
        let data = vec![0x5a; (count * BLOCK) as usize];
        write_file(&mut self.device, &mut self.fs, PATH, block * BLOCK, &data).unwrap();
    }

    fn inode(&mut self) -> (InodeNumber, u32) {
        let (number, inode) = dir::get_inode_with_num(&mut self.fs, &mut self.device, PATH)
            .unwrap()
            .unwrap();
        (number, inode.i_blocks_lo)
    }

    fn punch(&mut self, offset: u64, length: u64) -> Ext4Result<()> {
        let (number, _) = self.inode();
        punch_hole_inode(&mut self.device, &mut self.fs, number, offset, length)
    }

    /// Punches one block and returns how many blocks the tree gained.
    fn punch_block(&mut self, block: u64) -> u32 {
        let (_, before) = self.inode();
        self.punch(block * BLOCK, BLOCK).unwrap();
        let (_, after) = self.inode();
        after / 8 + 1 - before / 8
    }

    fn contents(&mut self) -> Vec<u8> {
        read_file(&mut self.device, &mut self.fs, PATH, 1 << 24).unwrap()
    }
}

/// A file of one run of blocks.
fn run_file(journal: bool) -> Mounted {
    let mut mounted = Mounted::format(journal);
    mkfile(&mut mounted.device, &mut mounted.fs, PATH, None, None).unwrap();
    mounted.write(0, FILE_BLOCKS);
    mounted
}

fn blocks_read(contents: &[u8]) -> Vec<bool> {
    contents
        .chunks(BLOCK_SIZE)
        .map(|block| {
            assert!(block.iter().all(|byte| *byte == block[0]));
            assert!(matches!(block[0], 0 | 0x5a));
            block[0] == 0x5a
        })
        .collect()
}

fn check(bytes: &[u8], name: &str) {
    let path: PathBuf =
        std::env::temp_dir().join(format!("rsext4-punch-{name}-{}", std::process::id()));
    let mut file = File::create(&path).unwrap();
    file.set_len(bytes.len() as u64).unwrap();
    for (index, block) in bytes.chunks(BLOCK_SIZE).enumerate() {
        if block.iter().any(|byte| *byte != 0) {
            file.seek(SeekFrom::Start((index * BLOCK_SIZE) as u64))
                .unwrap();
            file.write_all(block).unwrap();
        }
    }
    drop(file);
    let output = Command::new("e2fsck")
        .arg("-fn")
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(
        output.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_hole_inside_an_extent_of_a_full_inode_root_moves_the_tree_out() {
    for journal in [true, false] {
        let mut mounted = Mounted::format(journal);
        mkfile(&mut mounted.device, &mut mounted.fs, PATH, None, None).unwrap();
        for start in [0, 16, 32, 48] {
            mounted.write(start, 8);
        }
        let (_, before) = mounted.inode();
        mounted.punch(18 * BLOCK, BLOCK).unwrap();
        let (_, after) = mounted.inode();
        // The tree takes two blocks and the hole gives one back.
        assert_eq!(after, before + 8);
        let expected: Vec<bool> = (0..56).map(|block| block % 16 < 8 && block != 18).collect();
        assert_eq!(blocks_read(&mounted.contents()), expected);

        let storage = mounted.unmount();
        check(&storage.0.borrow().bytes, "root");
        let mut remounted = Mounted::mount(storage.0.borrow().bytes.clone(), journal);
        assert_eq!(blocks_read(&remounted.contents()), expected);
    }
}

#[test]
fn a_hole_with_partial_ends_zeroes_them_and_splits_a_full_root() {
    let mut mounted = Mounted::format(true);
    mkfile(&mut mounted.device, &mut mounted.fs, PATH, None, None).unwrap();
    for start in [0, 16, 32, 48] {
        mounted.write(start, 8);
    }
    mounted.punch(18 * BLOCK - 100, BLOCK + 200).unwrap();
    let contents = mounted.contents();
    let hole = (18 * BLOCK - 100) as usize..(19 * BLOCK + 100) as usize;
    for block in [17, 18, 19] {
        let range = block * BLOCK_SIZE..(block + 1) * BLOCK_SIZE;
        for (offset, byte) in range.clone().zip(&contents[range]) {
            let expected = if hole.contains(&offset) { 0 } else { 0x5a };
            assert_eq!(*byte, expected, "byte {offset}");
        }
    }
    check(&mounted.unmount().0.borrow().bytes, "partial");
}

#[test]
fn holes_in_every_second_block_grow_the_tree_to_depth_two() {
    for journal in [true, false] {
        let mut mounted = run_file(journal);
        let mut gained: Vec<u32> = (1..FILE_BLOCKS - 1)
            .step_by(2)
            .map(|block| mounted.punch_block(block))
            .filter(|gain| *gain != 0)
            .collect();
        // The root moves out, its leaves split, and a full index moves out.
        assert_eq!(gained.first(), Some(&2));
        assert_eq!(gained.iter().filter(|gain| **gain == 3).count(), 1);
        gained.retain(|gain| *gain == 1);
        assert!(gained.len() >= 3, "{gained:?}");
        let punched: Vec<bool> = (0..FILE_BLOCKS)
            .map(|block| block % 2 == 0 || block == FILE_BLOCKS - 1)
            .collect();
        assert_eq!(blocks_read(&mounted.contents()), punched);

        let half = FILE_BLOCKS / 2;
        let storage = mounted.unmount();
        check(&storage.0.borrow().bytes, "deep");
        let mut mounted = Mounted::mount(storage.0.borrow().bytes.clone(), journal);
        truncate(&mut mounted.device, &mut mounted.fs, PATH, half * BLOCK).unwrap();
        assert_eq!(
            blocks_read(&mounted.contents()),
            punched[..half as usize].to_vec()
        );
        let storage = mounted.unmount();
        check(&storage.0.borrow().bytes, "half");
        let mut mounted = Mounted::mount(storage.0.borrow().bytes.clone(), journal);
        truncate(&mut mounted.device, &mut mounted.fs, PATH, 0).unwrap();
        assert_eq!(mounted.inode().1, 0);
        check(&mounted.unmount().0.borrow().bytes, "empty");
    }
}

/// Cuts power after every write of the first punch that adds `gain` blocks to
/// the tree.
fn cut_power_in_a_punch_that_adds(gain: u32) {
    let mut mounted = run_file(true);
    let mut before = Vec::new();
    let mut punched = 0;
    for block in (1..FILE_BLOCKS - 1).step_by(2) {
        // A copy costs far more than a punch, so take it only near the split.
        if splits_at(gain).contains(&block) {
            mounted.fs.sync_filesystem(&mut mounted.device).unwrap();
            mounted.device.flush().unwrap();
            let mut storage = mounted.storage.0.borrow_mut();
            before.clone_from(&storage.bytes);
            storage.log = Some(Vec::new());
        }
        if mounted.punch_block(block) == gain {
            punched = block;
            break;
        }
        mounted.storage.0.borrow_mut().log = None;
    }
    let expected = |last: u64| -> Vec<bool> {
        (0..FILE_BLOCKS)
            .map(|block| block % 2 == 0 || block > last)
            .collect()
    };
    let storage = mounted.unmount();
    let log = storage
        .0
        .borrow_mut()
        .log
        .take()
        .expect("the split is logged");
    let (old, new) = (expected(punched - 2), expected(punched));
    let mut image = before;
    let mut seen = [false; 2];
    for (index, (start, bytes)) in log.iter().enumerate() {
        image[*start..*start + bytes.len()].copy_from_slice(bytes);
        let mut mounted = Mounted::mount(image.clone(), true);
        let read = blocks_read(&mounted.contents());
        assert!(read == old || read == new, "cut after write {index}");
        seen[usize::from(read == new)] = true;
        check(
            &mounted.unmount().0.borrow().bytes,
            &format!("cut-{gain}-{index}"),
        );
    }
    assert_eq!(seen, [true, true]);
}

/// Where to look for the punch that adds `gain` blocks.
fn splits_at(gain: u32) -> std::ops::Range<u64> {
    match gain {
        1 => 600..700,
        2 => 0..20,
        _ => FILE_BLOCKS / 2..FILE_BLOCKS,
    }
}

#[test]
fn a_power_cut_in_a_punch_that_moves_the_root_out_keeps_the_old_or_the_new_file() {
    cut_power_in_a_punch_that_adds(2);
}

#[test]
fn a_power_cut_in_a_punch_that_splits_a_leaf_keeps_the_old_or_the_new_file() {
    cut_power_in_a_punch_that_adds(1);
}

#[test]
fn a_power_cut_in_a_punch_that_adds_a_level_keeps_the_old_or_the_new_file() {
    cut_power_in_a_punch_that_adds(3);
}
