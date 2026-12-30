//! Extents inserted below the first block of a file, whose new key every index
//! node on the leftmost path of the extent tree has to record.

use alloc::collections::BTreeSet;

use super::{handle_power_loss::cut_at_every_commit, *};
use crate::{
    Ext4ErrorKind, PreallocationOptions, RangeOperation, ZeroRangeOptions, extents_tree::ExtentTree,
};

/// Gives four entries per inode root and 84 per block, so a tree of depth 3
/// fits the device.
const SMALL_BLOCK: usize = 1024;
const LARGE_BLOCK: usize = 4096;
/// The fewest single-block extents, written in ascending order into nodes of
/// 340 entries, that give a tree of depth 2.
const DEPTH_TWO_EXTENTS: u64 = 683;

#[test]
fn a_block_written_before_the_first_one_is_read_back_after_a_remount() {
    let mut mount = Fixture::new(LARGE_BLOCK);
    let number = mount.file_of_depth_two();
    mount.write(number, 0);
    let blocks = (0..=DEPTH_TWO_EXTENTS).map(|index| index * 2).collect();
    let mut mount = mount.remounted();
    mount.assert_holds(number, &blocks);
    mount.assert_reaps(number);
}

#[test]
fn a_block_written_before_the_first_one_keeps_the_synced_ones_readable() {
    let mut mount = Fixture::new(LARGE_BLOCK);
    let number = mount.file_of_depth_two();
    let synced: BTreeSet<u64> = (1..=DEPTH_TWO_EXTENTS).map(|index| index * 2).collect();
    mount.mount.sync().unwrap();
    mount.power_loss().assert_holds(number, &synced);

    mount.write(number, 0);
    let mut all = synced;
    all.insert(0);
    mount.assert_holds(number, &all);
    mount.mount.device.commit().unwrap();
    mount.power_loss().assert_holds(number, &all);
}

#[test]
fn a_power_loss_keeps_either_key_on_the_whole_leftmost_path() {
    let mut mount = Fixture::new(LARGE_BLOCK);
    let number = mount.file_of_depth_two();
    let blocks: BTreeSet<u64> = (1..=DEPTH_TWO_EXTENTS).map(|index| index * 2).collect();
    mount.mount.sync().unwrap();
    let mut seen = BTreeSet::new();
    let ((), commits) = cut_at_every_commit(
        &mut mount.mount,
        |mount| write(mount, number, 0, LARGE_BLOCK),
        |cut| {
            let mut present = blocks.clone();
            let written = read(cut, number, 0, LARGE_BLOCK) == content(0, LARGE_BLOCK);
            if written {
                present.insert(0);
            }
            seen.insert(written);
            assert_holds(cut, number, &present, LARGE_BLOCK);
        },
    );
    assert!(commits > 0);
    assert_eq!(seen, BTreeSet::from([false, true]));
}

#[test]
fn blocks_written_in_descending_order_are_read_back_at_depth_three() {
    assert_order_reads_back((1..=8000).rev().map(|index| index * 2).collect());
}

#[test]
fn blocks_written_in_random_order_are_read_back_at_depth_three() {
    let mut order: Vec<u64> = (0..18_000).map(|index| index * 2).collect();
    let mut random = Random(7);
    for index in (1..order.len()).rev() {
        order.swap(index, random.below(index as u64 + 1) as usize);
    }
    assert_order_reads_back(order);
}

#[test]
fn a_preallocation_before_the_first_block_keeps_the_rest_readable() {
    let mut mount = Fixture::new(LARGE_BLOCK);
    let number = mount.file_of_depth_two();
    mount
        .mount
        .preallocate_inode(
            number,
            0,
            LARGE_BLOCK as u64,
            PreallocationOptions::KEEP_SIZE,
        )
        .unwrap();
    let blocks = (1..=DEPTH_TWO_EXTENTS).map(|index| index * 2).collect();
    mount.assert_holds(number, &blocks);
    let mut mount = mount.remounted();
    mount.assert_holds(number, &blocks);
    mount.assert_reaps(number);
}

/// Writes, punches, zeroed ranges, preallocations and truncates at either end
/// of the tree and in its middle.
#[test]
fn mixed_changes_of_a_deep_tree_are_read_back() {
    const SPAN: u64 = 6000;
    for seed in 1..=2 {
        let mut random = Random(seed);
        let mut mount = Fixture::new(SMALL_BLOCK);
        let number = create_file(&mut mount.mount);
        let mut blocks = BTreeSet::new();
        for index in 600..1400 {
            mount.write(number, index * 2);
            blocks.insert(index * 2);
        }
        assert!(mount.depth(number) >= 2);
        for step in 0..1500 {
            let first = blocks.first().copied().unwrap_or(SPAN);
            let start = if random.below(2) == 0 {
                first.saturating_sub(random.below(4))
            } else {
                random.below(SPAN)
            };
            let count = 1 + random.below(6);
            let offset = start * SMALL_BLOCK as u64;
            let length = count * SMALL_BLOCK as u64;
            match random.below(16) {
                0..=8 => {
                    mount.write(number, start);
                    blocks.insert(start);
                }
                9..=11 => {
                    punch(&mut mount.mount, number, offset, length);
                    blocks.retain(|block| !(start..start + count).contains(block));
                }
                12 => {
                    let zero = RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE);
                    mount
                        .mount
                        .operate_inode_range(number, offset, length, zero)
                        .unwrap();
                    blocks.retain(|block| !(start..start + count).contains(block));
                }
                13 | 14 => {
                    mount
                        .mount
                        .preallocate_inode(number, offset, length, PreallocationOptions::KEEP_SIZE)
                        .unwrap();
                }
                _ => {
                    // The last blocks only, so the tree stays deep.
                    let end = blocks.last().copied().unwrap_or(0).saturating_sub(3);
                    mount
                        .mount
                        .truncate_inode(number, end * SMALL_BLOCK as u64)
                        .unwrap();
                    blocks.retain(|block| *block < end);
                }
            }
            if step % 250 == 249 {
                mount.assert_holds(number, &blocks);
                mount = mount.remounted();
                mount.assert_holds(number, &blocks);
            }
        }
        assert!(mount.depth(number) >= 2);
        mount.assert_reaps(number);
    }
}

fn assert_order_reads_back(order: Vec<u64>) {
    let mut mount = Fixture::new(SMALL_BLOCK);
    let number = create_file(&mut mount.mount);
    for &block in &order {
        mount.write(number, block);
    }
    assert_eq!(mount.depth(number), 3);
    let blocks = order.into_iter().collect();
    mount.assert_holds(number, &blocks);
    let mut mount = mount.remounted();
    mount.assert_holds(number, &blocks);
    mount.assert_reaps(number);
}

/// A mount with the bytes its device holds.
struct Fixture {
    mount: TestMount,
    bytes: Arc<Mutex<Vec<u8>>>,
    block_size: usize,
    /// The free blocks of the filesystem before it had a file.
    free: u64,
}

impl Fixture {
    fn new(block_size: usize) -> Self {
        let bytes = Arc::new(Mutex::new(alloc::vec![0; LARGE_DEVICE_BYTES]));
        let device = MemoryDevice {
            bytes: Arc::clone(&bytes),
        };
        let options = MkfsOptions {
            block_size: block_size as u32,
            ..MkfsOptions::default()
        };
        let device = format(device, TestClock, options).unwrap();
        drop(device);
        let mut fixture = Self::mounted(bytes, block_size, 0);
        fixture.free = fixture.free_blocks();
        fixture
    }

    fn mounted(bytes: Arc<Mutex<Vec<u8>>>, block_size: usize, free: u64) -> Self {
        let device = MemoryDevice {
            bytes: Arc::clone(&bytes),
        };
        let mount = Ext4::mount(
            device,
            MountServices::new(TestClock, (), NoopObserver),
            MountOptions::read_write(),
        )
        .unwrap();
        Self {
            mount,
            bytes,
            block_size,
            free,
        }
    }

    fn remounted(mut self) -> Self {
        self.mount.sync().unwrap();
        let Self {
            mut mount,
            bytes,
            block_size,
            free,
        } = self;
        mount.unmount().unwrap();
        Self::mounted(bytes, block_size, free)
    }

    /// Mounts a copy of what has reached the device.
    fn power_loss(&self) -> Self {
        let bytes = self.bytes.lock().unwrap().clone();
        Self::mounted(Arc::new(Mutex::new(bytes)), self.block_size, self.free)
    }

    /// A file of single-block extents at every even block but the first.
    fn file_of_depth_two(&mut self) -> InodeNumber {
        let number = create_file(&mut self.mount);
        for index in 1..=DEPTH_TWO_EXTENTS {
            self.write(number, index * 2);
        }
        assert_eq!(self.depth(number), 2);
        number
    }

    fn write(&mut self, number: InodeNumber, block: u64) {
        write(&mut self.mount, number, block, self.block_size);
    }

    fn assert_holds(&mut self, number: InodeNumber, blocks: &BTreeSet<u64>) {
        assert_holds(&mut self.mount, number, blocks, self.block_size);
    }

    fn depth(&mut self, number: InodeNumber) -> u16 {
        let mut inode = self
            .mount
            .filesystem
            .get_inode_by_num(&mut self.mount.device, number)
            .unwrap();
        ExtentTree::with_filesystem(&mut inode, &self.mount.filesystem, number)
            .load_root_from_inode()
            .unwrap()
            .header()
            .eh_depth
    }

    fn free_blocks(&self) -> u64 {
        self.mount.filesystem.superblock.free_blocks_count()
    }

    /// Reaping the only file gives back every block it and its tree used.
    fn assert_reaps(mut self, number: InodeNumber) {
        let removed = self
            .mount
            .unlink(self.mount.root_inode(), FileName::new(b"input").unwrap())
            .unwrap();
        assert!(removed.requires_reap());
        self.mount.reap_unlinked_inode(number).unwrap();
        let mount = self.remounted();
        assert_eq!(mount.free_blocks(), mount.free);
    }
}

fn content(block: u64, block_size: usize) -> Vec<u8> {
    (block + 1).to_le_bytes().repeat(block_size / 8)
}

fn write(mount: &mut TestMount, number: InodeNumber, block: u64, block_size: usize) {
    mount
        .write_inode(
            number,
            block * block_size as u64,
            &content(block, block_size),
        )
        .unwrap();
}

fn punch(mount: &mut TestMount, number: InodeNumber, offset: u64, length: u64) {
    match mount.operate_inode_range(number, offset, length, RangeOperation::PunchHole) {
        Ok(()) => {}
        // Nothing of the file lies past its end.
        Err(error) => assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput),
    }
}

fn read(mount: &mut TestMount, number: InodeNumber, block: u64, block_size: usize) -> Vec<u8> {
    let mut buffer = alloc::vec![0; block_size];
    let offset = block * block_size as u64;
    let count = mount.read_inode(number, offset, &mut buffer).unwrap();
    buffer.truncate(count);
    buffer
}

/// The file holds `blocks`, and every other block before its end is a hole.
fn assert_holds(
    mount: &mut TestMount,
    number: InodeNumber,
    blocks: &BTreeSet<u64>,
    block_size: usize,
) {
    let size = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap()
        .size();
    assert!(
        blocks
            .last()
            .is_none_or(|&last| last * (block_size as u64) < size)
    );
    let mut found = alloc::vec![0; size as usize];
    assert_eq!(
        mount.read_inode(number, 0, &mut found).unwrap(),
        size as usize
    );
    for (block, found) in (0..).zip(found.chunks(block_size)) {
        let expected = if blocks.contains(&block) {
            content(block, block_size)
        } else {
            alloc::vec![0; block_size]
        };
        assert_eq!(found, &expected[..found.len()], "block {block}");
    }
}

/// A small generator, so a failure repeats.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (value ^ (value >> 31)) % bound
    }
}
