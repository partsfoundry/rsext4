//! A mount accepts the journal layouts `mke2fs` writes, and the memory it
//! keeps for the journal's block mapping does not grow with the journal.
//!
//! The images come from `mke2fs`, so these tests need e2fsprogs. A
//! block-mapped journal, as `mke2fs -t ext3` writes it, has an indirect block
//! between every few hundred of its data blocks, so its blocks fall into one
//! run per indirect block. An extent journal is one run however long it is.
//! This binary's allocator counts live bytes, so a test can measure what a
//! mount keeps.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rsext4::{
    error::{Ext4Error, Ext4Result},
    *,
};

struct Counting;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System` with the same arguments; the
// counter only records sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded from this function's own contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded from this function's own contract.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The counter is global, so the tests here run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const SECTOR: u32 = 512;

struct FileDisk {
    file: File,
    sectors: u64,
}

impl FileDisk {
    fn open(path: &Path) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open image");
        let sectors = file.metadata().expect("image metadata").len() / u64::from(SECTOR);
        Self { file, sectors }
    }

    fn seek(&mut self, sector: SectorId) -> Ext4Result<()> {
        self.file
            .seek(SeekFrom::Start(sector.raw() * u64::from(SECTOR)))
            .map(|_| ())
            .map_err(|_| Ext4Error::io())
    }
}

impl BlockIo for FileDisk {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let bytes = SECTOR as usize * count as usize;
        self.seek(sector)?;
        self.file
            .read_exact(buffer.get_mut(..bytes).ok_or_else(Ext4Error::io)?)
            .map_err(|_| Ext4Error::io())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let bytes = SECTOR as usize * count as usize;
        self.seek(sector)?;
        self.file
            .write_all(buffer.get(..bytes).ok_or_else(Ext4Error::io)?)
            .map_err(|_| Ext4Error::io())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.file.sync_all().map_err(|_| Ext4Error::io())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR, self.sectors)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_800_000_000, 0))
    }
}

/// A sparse image of `size` formatted by `mke2fs` with `arguments`, in a
/// directory of its own that the caller removes.
fn formatted(name: &str, size: &str, arguments: &[&str]) -> (PathBuf, PathBuf) {
    let directory = std::env::temp_dir().join(format!(
        "rsext4-journal-layout-{name}-{}",
        std::process::id()
    ));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove a stale directory");
    }
    fs::create_dir(&directory).expect("create the image directory");
    let image = directory.join("fs.img");
    File::create(&image)
        .and_then(|file| file.set_len(parse_size(size)))
        .expect("create the sparse image");
    let output = Command::new("mke2fs")
        .args(["-F", "-q"])
        .args(arguments)
        .arg(&image)
        .output()
        .expect("run mke2fs");
    assert!(
        output.status.success(),
        "mke2fs failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (directory, image)
}

fn parse_size(size: &str) -> u64 {
    let (digits, unit) = size.split_at(size.len() - 1);
    let shift = match unit {
        "M" => 20,
        "G" => 30,
        _ => panic!("size {size} needs an M or G suffix"),
    };
    digits.parse::<u64>().expect("size digits") << shift
}

fn e2fsck_clean(image: &Path) {
    let output = Command::new("e2fsck")
        .arg("-fn")
        .arg(image)
        .output()
        .expect("run e2fsck");
    assert!(
        output.status.success(),
        "e2fsck found problems:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn mount(image: &Path) -> Ext4Result<Ext4<FileDisk, MountedServices<(), NoopObserver>>> {
    Ext4::mount(
        FileDisk::open(image),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
}

/// The runs of the journal inode's data blocks, from the extents `debugfs`
/// lists, with the indirect blocks left out and each physically contiguous
/// sequence counted once.
fn journal_data_runs(image: &Path) -> usize {
    let output = Command::new("debugfs")
        .args(["-R", "stat <8>"])
        .arg(image)
        .output()
        .expect("run debugfs");
    assert!(output.status.success(), "debugfs stat <8> failed");
    let text = String::from_utf8_lossy(&output.stdout);
    let listing = text
        .split("BLOCKS:")
        .nth(1)
        .and_then(|rest| rest.split("TOTAL:").next())
        .expect("debugfs lists the journal's blocks");
    let mut runs = 0;
    let mut next = None;
    for entry in listing.split(',') {
        let Some((label, physical)) = entry.trim().split_once(':') else {
            continue;
        };
        if label.contains("IND") {
            continue;
        }
        let mut ends = physical.trim().split('-').map(|block| {
            block
                .trim()
                .parse::<u64>()
                .expect("a physical block number")
        });
        let first = ends.next().expect("a first block");
        let last = ends.next().unwrap_or(first);
        if next != Some(first) {
            runs += 1;
        }
        next = Some(last + 1);
    }
    runs
}

/// `mke2fs -t ext3` maps the journal through indirect blocks it places among
/// the journal's data blocks. A 64 MiB journal of 1 KiB blocks then falls
/// into more than 256 runs, and the image is one `e2fsck` passes and Linux
/// mounts. The mount takes it, commits a change through the journal, and
/// leaves an image `e2fsck` still passes.
#[test]
fn a_block_mapped_ext3_journal_mounts_and_commits() {
    let _guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (directory, image) = formatted(
        "ext3",
        "1G",
        &["-t", "ext3", "-b", "1024", "-N", "2048", "-J", "size=64"],
    );
    e2fsck_clean(&image);
    let runs = journal_data_runs(&image);
    assert!(runs > 256, "the journal has {runs} runs, too few to test");

    let mut filesystem = mount(&image).expect("mount the ext3 image");
    let root = filesystem.root_inode();
    filesystem
        .create_directory(
            MutationContext::new(0, 0, 0, 0o022),
            root,
            FileName::new(b"committed").unwrap(),
            FilePermissions::new(0o755).unwrap(),
        )
        .expect("create a directory");
    filesystem.sync().expect("commit through the journal");
    filesystem.unmount().expect("unmount");

    e2fsck_clean(&image);
    let mut filesystem = mount(&image).expect("mount the ext3 image again");
    assert!(
        filesystem
            .lookup_child(root, FileName::new(b"committed").unwrap())
            .unwrap()
            .is_some()
    );
    filesystem.unmount().expect("unmount again");
    fs::remove_dir_all(directory).expect("remove the image directory");
}

/// A copy of the image taken while the mount holds committed transactions
/// is the image a crash leaves. Mounting it replays those transactions
/// through the same block-mapped journal, looked up through its indirect
/// blocks, and the replayed image holds the change and passes `e2fsck`.
#[test]
fn a_block_mapped_ext3_journal_replays_after_a_crash() {
    let _guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (directory, image) = formatted(
        "ext3-replay",
        "1G",
        &["-t", "ext3", "-b", "1024", "-N", "2048", "-J", "size=64"],
    );
    let crashed = directory.join("crashed.img");

    let mut filesystem = mount(&image).expect("mount the ext3 image");
    let root = filesystem.root_inode();
    for name in [&b"first"[..], b"second", b"third"] {
        filesystem
            .create_directory(
                MutationContext::new(0, 0, 0, 0o022),
                root,
                FileName::new(name).unwrap(),
                FilePermissions::new(0o755).unwrap(),
            )
            .expect("create a directory");
        filesystem.sync().expect("commit through the journal");
    }
    fs::copy(&image, &crashed).expect("copy the image as a crash leaves it");
    filesystem.unmount().expect("unmount");
    assert!(
        dumpe2fs_header(&crashed).contains("needs_recovery"),
        "the copy must hold transactions to replay"
    );

    let mut filesystem = mount(&crashed).expect("mount and replay the crashed image");
    for name in [&b"first"[..], b"second", b"third"] {
        assert!(
            filesystem
                .lookup_child(root, FileName::new(name).unwrap())
                .unwrap()
                .is_some()
        );
    }
    filesystem.unmount().expect("unmount the replayed image");
    e2fsck_clean(&crashed);
    fs::remove_dir_all(directory).expect("remove the image directory");
}

fn dumpe2fs_header(image: &Path) -> String {
    let output = Command::new("dumpe2fs")
        .arg("-h")
        .arg(image)
        .output()
        .expect("run dumpe2fs");
    assert!(output.status.success(), "dumpe2fs -h failed");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A list of every block of a 1 GiB journal of 4 KiB blocks holds 262,144
/// entries of eight bytes, 2 MiB, and a mount that kept one held 2,127,128
/// bytes here. The mount keeps the journal inode in place of a list, and
/// holds about 30,000.
#[test]
fn a_mount_does_not_keep_a_list_of_every_journal_block() {
    let _guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (directory, image) = formatted(
        "memory",
        "8G",
        &["-t", "ext4", "-b", "4096", "-N", "4096", "-J", "size=1024"],
    );

    let before = LIVE_BYTES.load(Ordering::Relaxed);
    let mut filesystem = mount(&image).expect("mount the image");
    let held = LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
    filesystem.unmount().expect("unmount");

    assert!(held < 256 << 10, "the mount held {held} bytes");
    fs::remove_dir_all(directory).expect("remove the image directory");
}
