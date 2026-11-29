//! Tests that pin how many bytes a read past the start of a file returns, the
//! last block a read ends in, the size of each device read of a contiguous
//! run, where a relative symlink target in a directory points, and the bytes
//! and buffer a whole-file read returns when blocks are mapped past the end of
//! the file or the file ends in a hole.

use alloc::{rc::Rc, string::String, vec, vec::Vec};
use core::cell::RefCell;

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4ErrorKind, Ext4Timestamp, MkfsOptions,
    SectorId,
    dir::{get_inode_with_num, mkdir},
    file::{create_symbol_link, mkfile, truncate, write_file},
    mkfs_with_options,
    runtime::Clock,
};

/// A device in memory that records the length of every read it serves.
struct MemoryDevice {
    bytes: Vec<u8>,
    sector_bytes: usize,
    bytes_per_read: Rc<RefCell<Vec<usize>>>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.sector_bytes;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.sector_bytes;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        self.bytes_per_read.borrow_mut().push(buffer.len());
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            self.sector_bytes as u32,
            (self.bytes.len() / self.sector_bytes) as u64,
        )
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

type Device = Jbd2Dev<MemoryDevice>;

const BLOCK: u64 = BLOCK_SIZE as u64;

fn mounted() -> (Device, Ext4FileSystem, Rc<RefCell<Vec<usize>>>) {
    mounted_with_block_size(BLOCK_SIZE)
}

/// A 64 MiB filesystem with blocks of `block_size` bytes.
fn mounted_with_block_size(block_size: usize) -> (Device, Ext4FileSystem, Rc<RefCell<Vec<usize>>>) {
    let bytes_per_read = Rc::new(RefCell::new(Vec::new()));
    let device = MemoryDevice {
        bytes: vec![0; 64 * 1024 * 1024],
        sector_bytes: block_size,
        bytes_per_read: Rc::clone(&bytes_per_read),
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    journal
        .set_filesystem_block_size(block_size)
        .expect("block size");
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size: block_size as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem, bytes_per_read)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

/// Writes "/f" with `data` and returns its inode number.
fn file_with(dev: &mut Device, fs: &mut Ext4FileSystem, data: &[u8]) -> InodeNumber {
    mkfile(dev, fs, "/f", None, None).expect("mkfile");
    write_file(dev, fs, "/f", 0, data).expect("write");
    number(fs, dev, "/f")
}

/// `blocks` blocks, block n filled with the byte n + 1.
fn numbered_blocks(blocks: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for block in 0..blocks {
        data.extend(core::iter::repeat_n(block + 1, BLOCK_SIZE));
    }
    data
}

#[test]
fn a_read_past_the_start_returns_only_the_bytes_up_to_the_end_of_the_file() {
    let (mut dev, mut fs, _) = mounted();
    let data: Vec<u8> = (1..=10).collect();
    let file = file_with(&mut dev, &mut fs, &data);
    let mut buffer = [0xaa; 100];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 4, &mut buffer).expect("read");
    assert_eq!(read, 6);
    assert_eq!(&buffer[..6], &data[4..]);
    assert!(buffer[6..].iter().all(|&byte| byte == 0xaa));
}

#[test]
fn a_read_ending_one_byte_before_a_block_end_stops_in_that_block() {
    let (mut dev, mut fs, _) = mounted();
    let data = vec![7; BLOCK_SIZE - 1];
    let file = file_with(&mut dev, &mut fs, &data);
    let mut buffer = vec![0; BLOCK_SIZE];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 0, &mut buffer).expect("read");
    assert_eq!(read, BLOCK_SIZE - 1);
    assert_eq!(&buffer[..BLOCK_SIZE - 1], &data[..]);
}

#[test]
fn a_read_of_a_contiguous_run_takes_it_from_the_device_in_one_read() {
    let (mut dev, mut fs, bytes_per_read) = mounted();
    let data = numbered_blocks(4);
    let file = file_with(&mut dev, &mut fs, &data);
    bytes_per_read.borrow_mut().clear();
    let mut buffer = vec![0; 4 * BLOCK_SIZE];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 0, &mut buffer).expect("read");
    assert_eq!(read, 4 * BLOCK_SIZE);
    assert_eq!(buffer, data);
    assert!(
        bytes_per_read.borrow().contains(&(4 * BLOCK_SIZE)),
        "reads were {:?}",
        bytes_per_read.borrow()
    );
}

#[test]
fn a_relative_symlink_target_in_a_directory_names_a_file_of_that_directory() {
    let (mut dev, mut fs, _) = mounted();
    mkdir(&mut dev, &mut fs, "/d").expect("mkdir");
    mkfile(&mut dev, &mut fs, "/f", Some(b"root"), None).expect("mkfile");
    mkfile(&mut dev, &mut fs, "/d/f", Some(b"inside"), None).expect("mkfile");
    create_symbol_link(&mut dev, &mut fs, "f", "/d/link").expect("symlink");
    assert_eq!(
        read_file(&mut dev, &mut fs, "/d/link", usize::MAX).expect("read"),
        b"inside"
    );
}

#[test]
fn a_whole_file_read_leaves_out_a_block_mapped_past_the_end_of_the_file() {
    let (mut dev, mut fs, _) = mounted();
    let file = file_with(&mut dev, &mut fs, &vec![1; BLOCK_SIZE]);
    write_file(&mut dev, &mut fs, "/f", 2 * BLOCK, &vec![3; BLOCK_SIZE]).expect("write");
    // Blocks 0 and 2 are mapped and block 1 is a hole; the recorded size is
    // cut to two blocks without unmapping block 2.
    fs.modify_inode(&mut dev, file, |inode| {
        inode.i_size_lo = (2 * BLOCK) as u32;
        inode.i_size_high = 0;
    })
    .expect("size");
    let mut wanted = vec![1; BLOCK_SIZE];
    wanted.extend(vec![0; BLOCK_SIZE]);
    assert_eq!(
        read_file(&mut dev, &mut fs, "/f", usize::MAX).expect("read"),
        wanted
    );
}

#[test]
fn a_whole_file_read_of_a_file_ending_in_a_hole_fits_the_buffer_it_reserves() {
    let (mut dev, mut fs, _) = mounted();
    file_with(&mut dev, &mut fs, &vec![1; BLOCK_SIZE]);
    truncate(&mut dev, &mut fs, "/f", 2 * BLOCK).expect("grow");
    let contents = read_file(&mut dev, &mut fs, "/f", usize::MAX).expect("read");
    let mut wanted = vec![1; BLOCK_SIZE];
    wanted.extend(vec![0; BLOCK_SIZE]);
    assert_eq!(contents, wanted);
    // The buffer is reserved for the two blocks of the file; one more block
    // appended past them would have grown it.
    assert!(contents.capacity() < 3 * BLOCK_SIZE);
}

#[test]
fn a_read_from_inside_the_first_block_takes_the_next_block_from_its_start() {
    let (mut dev, mut fs, _) = mounted();
    let data = numbered_blocks(2);
    let file = file_with(&mut dev, &mut fs, &data);
    let mut buffer = vec![0; 2 * BLOCK_SIZE - 10];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 10, &mut buffer).expect("read");
    assert_eq!(read, 2 * BLOCK_SIZE - 10);
    assert_eq!(buffer, data[10..]);
}

#[test]
fn a_read_of_a_symlink_past_its_start_returns_the_rest_of_its_target() {
    let (mut dev, mut fs, _) = mounted();
    mkfile(&mut dev, &mut fs, "/file", Some(b"data"), None).expect("mkfile");
    create_symbol_link(&mut dev, &mut fs, "/file", "/link").expect("symlink");
    let link = number(&mut fs, &mut dev, "/link");
    let mut buffer = [0xaa; 10];
    let read = read_inode_data_into(&mut dev, &mut fs, link, 1, &mut buffer).expect("read");
    assert_eq!(read, 4);
    assert_eq!(&buffer[..4], b"file");
}

#[test]
fn a_read_of_a_long_contiguous_run_takes_at_most_one_mebibyte_per_device_read() {
    let block_size = 1024;
    let (mut dev, mut fs, bytes_per_read) = mounted_with_block_size(block_size);
    let data: Vec<u8> = (0..2 * MAX_RUN_IO_BYTES)
        .map(|index| (index / block_size) as u8)
        .collect();
    let file = file_with(&mut dev, &mut fs, &data);
    bytes_per_read.borrow_mut().clear();
    let mut buffer = vec![0; data.len()];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 0, &mut buffer).expect("read");
    assert_eq!(read, data.len());
    assert!(buffer == data);
    let reads = bytes_per_read.borrow();
    assert!(reads.contains(&MAX_RUN_IO_BYTES), "reads were {reads:?}");
    assert!(
        reads.iter().all(|&bytes| bytes <= MAX_RUN_IO_BYTES),
        "reads were {reads:?}"
    );
}

#[test]
fn a_read_of_a_file_mapped_by_block_pointers_takes_each_block_and_zeroes_its_hole() {
    let (mut dev, mut fs, _) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    let file = number(&mut fs, &mut dev, "/f");
    fs.modify_inode(&mut dev, file, |inode| {
        inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
        inode.i_block = [0; 15];
    })
    .expect("block pointer inode");
    // The bytes differ inside each block, so a read that starts at the wrong
    // place in a block returns the wrong bytes.
    let data: Vec<u8> = (0..4 * BLOCK_SIZE)
        .map(|index| (index % 251) as u8)
        .collect();
    write_file(&mut dev, &mut fs, "/f", 0, &data[..BLOCK_SIZE]).expect("write");
    write_file(&mut dev, &mut fs, "/f", 2 * BLOCK, &data[2 * BLOCK_SIZE..]).expect("write");
    let mut wanted = data.clone();
    wanted[BLOCK_SIZE..2 * BLOCK_SIZE].fill(0);
    let mut buffer = vec![0xaa; 4 * BLOCK_SIZE - 20];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 10, &mut buffer).expect("read");
    assert_eq!(read, buffer.len());
    assert!(buffer == wanted[10..4 * BLOCK_SIZE - 10]);
}

#[test]
fn a_whole_file_read_takes_a_file_as_large_as_the_bound_and_refuses_a_larger_one() {
    let (mut dev, mut fs, _) = mounted();
    file_with(&mut dev, &mut fs, &[5; 10]);
    assert_eq!(
        read_file(&mut dev, &mut fs, "/f", 10).expect("read"),
        vec![5; 10]
    );
    let error = read_file(&mut dev, &mut fs, "/f", 9).expect_err("larger than the bound");
    assert_eq!(error.kind(), Ext4ErrorKind::FileTooLarge);
}

/// Creates "/file" and a chain of `hops` symlinks to it, "/link1" naming
/// "/link2" and so on, the last naming "/file".
fn symlink_chain(dev: &mut Device, fs: &mut Ext4FileSystem, hops: usize) {
    mkfile(dev, fs, "/file", Some(b"end"), None).expect("mkfile");
    for hop in (1..=hops).rev() {
        let target = if hop == hops {
            String::from("/file")
        } else {
            alloc::format!("/link{}", hop + 1)
        };
        create_symbol_link(dev, fs, &target, &alloc::format!("/link{hop}")).expect("symlink");
    }
}

#[test]
fn a_whole_file_read_follows_a_chain_of_eight_symlinks() {
    let (mut dev, mut fs, _) = mounted();
    symlink_chain(&mut dev, &mut fs, 8);
    assert_eq!(
        read_file(&mut dev, &mut fs, "/link1", usize::MAX).expect("read"),
        b"end"
    );
}

#[test]
fn a_whole_file_read_refuses_a_chain_of_nine_symlinks() {
    let (mut dev, mut fs, _) = mounted();
    symlink_chain(&mut dev, &mut fs, 9);
    let error = read_file(&mut dev, &mut fs, "/link1", usize::MAX).expect_err("too deep");
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
}

#[test]
fn a_symlink_whose_sixty_byte_target_is_kept_in_a_data_block_names_that_target() {
    let (mut dev, mut fs, _) = mounted();
    let target = alloc::format!("/{}", "t".repeat(59));
    assert_eq!(target.len(), 60);
    mkfile(&mut dev, &mut fs, &target, Some(b"long"), None).expect("mkfile");
    create_symbol_link(&mut dev, &mut fs, &target, "/link").expect("symlink");
    assert_eq!(
        read_file(&mut dev, &mut fs, "/link", usize::MAX).expect("read"),
        b"long"
    );
}

#[test]
fn a_read_ending_at_a_block_end_takes_no_block_past_it_from_the_device() {
    let (mut dev, mut fs, bytes_per_read) = mounted();
    let data = numbered_blocks(3);
    let file = file_with(&mut dev, &mut fs, &data);
    // The three blocks are one contiguous run; the recorded size is cut to
    // two blocks without unmapping the third.
    fs.modify_inode(&mut dev, file, |inode| {
        inode.i_size_lo = (2 * BLOCK) as u32;
        inode.i_size_high = 0;
    })
    .expect("size");
    bytes_per_read.borrow_mut().clear();
    let mut buffer = vec![0; 2 * BLOCK_SIZE];
    let read = read_inode_data_into(&mut dev, &mut fs, file, 0, &mut buffer).expect("read");
    assert_eq!(read, 2 * BLOCK_SIZE);
    assert_eq!(buffer, data[..2 * BLOCK_SIZE]);
    let reads = bytes_per_read.borrow();
    assert!(reads.contains(&(2 * BLOCK_SIZE)), "reads were {reads:?}");
    assert!(
        reads.iter().all(|&bytes| bytes <= 2 * BLOCK_SIZE),
        "reads were {reads:?}"
    );
}
