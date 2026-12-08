//! A mount holds a bounded amount of memory for committed block images,
//! whatever the size of the disk's journal.
//!
//! Each test formats a disk with a 64 MiB journal (mkfs.ext4), then loops
//! create, write, sync, unlink, reap and sync, and counts the heap the mount
//! holds after each step against `Ext4::set_pending_checkpoint_bytes_maximum`.
//! This binary's allocator counts live bytes: allocated less freed. One test
//! runs the same loop with background writeback, answering each
//! journal-progress request the way an embedder's writeback worker would.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::RefCell,
    fs,
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rsext4::*;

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

const SECTOR: usize = 512;
const DISK_BYTES: usize = 256 << 20;
const JOURNAL_MEBIBYTES: &str = "64";

/// What a mount holds besides the committed images: cache entries it fills
/// during the cycles, the copies of the transactions committed since the last
/// check (one file's create or its unlink here) and the running transaction.
/// Measured at 51 KiB past the default bound and 11 KiB past the 256 KiB one;
/// 512 KiB leaves room for allocator and cache differences across targets.
const SLACK_BYTES: usize = 512 << 10;

/// Cycles enough to commit several times the default bound's worth of
/// images, and less than the journal, so that without the bound log space
/// never forces a checkpoint.
const CYCLES: usize = 1500;

#[derive(Clone)]
struct Disk(Rc<RefCell<Vec<u8>>>);

impl ForkBlockIo for Disk {
    fn fork_io(&self) -> Ext4Result<Self> {
        Ok(self.clone())
    }
}

impl BlockIo for Disk {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR as u32, (self.0.borrow().len() / SECTOR) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn read(&mut self, bytes: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.raw() as usize * SECTOR;
        bytes.copy_from_slice(&self.0.borrow()[start..start + bytes.len()]);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.raw() as usize * SECTOR;
        self.0.borrow_mut()[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

fn temporary(case: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "rsext4-pending-checkpoint-bytes-{case}-{}.img",
        std::process::id()
    ))
}

fn run(command: &mut Command) {
    let output = command.env("LC_ALL", "C").output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A disk mkfs.ext4 formatted with a 64 MiB journal, four times the one
/// rsext4's own format makes.
fn disk_with_a_large_journal(case: &str) -> Disk {
    let path = temporary(case);
    fs::write(&path, vec![0; DISK_BYTES]).unwrap();
    run(Command::new("mkfs.ext4")
        .args(["-F", "-q", "-b", "4096", "-J"])
        .arg(format!("size={JOURNAL_MEBIBYTES}"))
        .arg(&path));
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    Disk(Rc::new(RefCell::new(bytes)))
}

fn check(case: &str, disk: &Disk) {
    let path = temporary(case);
    fs::write(&path, &*disk.0.borrow()).unwrap();
    run(Command::new("e2fsck").arg("-fn").arg(&path));
    fs::remove_file(path).unwrap();
}

type Mount = Ext4<Disk, MountedServices<(), NoopObserver>>;

/// Durability in the two journal modes: a synchronous sync, or with
/// background writeback the detached commit an embedder runs outside its lock.
#[derive(Clone, Copy, PartialEq)]
enum Writeback {
    Synchronous,
    Background,
}

/// Answers a journal-progress request as an embedder's writeback worker does:
/// seal and publish the running transaction, and, when a checkpoint is due,
/// close admission while sealing it, then prepare and publish the checkpoint.
fn answer_progress(filesystem: &mut Mount, requests: &mut usize) {
    *requests += 1;
    if filesystem.writeback_checkpoint_needed().unwrap() {
        let mut progress = filesystem
            .prepare_writeback_progress_for_checkpoint()
            .unwrap()
            .execute();
        filesystem.finish_sync(&mut progress).unwrap();
        let mut checkpoint = filesystem.prepare_writeback_checkpoint().unwrap().execute();
        filesystem.finish_sync(&mut checkpoint).unwrap();
    } else {
        let mut progress = filesystem.prepare_writeback_progress().unwrap().execute();
        filesystem.finish_sync(&mut progress).unwrap();
    }
}

/// Runs `operation`, answering journal-progress requests until it succeeds.
fn with_progress<T>(
    filesystem: &mut Mount,
    requests: &mut usize,
    mut operation: impl FnMut(&mut Mount) -> Ext4Result<T>,
) -> T {
    loop {
        match operation(filesystem) {
            Ok(value) => return value,
            Err(error) if error.requires_journal_progress() => {
                answer_progress(filesystem, requests)
            }
            Err(error) => panic!("{error:?}"),
        }
    }
}

fn make_durable(filesystem: &mut Mount, writeback: Writeback, requests: &mut usize) {
    match writeback {
        Writeback::Synchronous => filesystem.sync().unwrap(),
        Writeback::Background => {
            let mut receipt =
                with_progress(filesystem, requests, |filesystem| filesystem.prepare_sync())
                    .execute();
            filesystem.finish_sync(&mut receipt).unwrap();
        }
    }
}

/// The most bytes the mount held above what it held once mounted, over
/// [`CYCLES`] cycles, under `bound` or else the default one.
fn peak_held_bytes(case: &str, bound: Option<usize>) -> usize {
    peak_held_bytes_with(case, bound, Writeback::Synchronous).0
}

/// [`peak_held_bytes`] in either writeback mode, with the number of
/// journal-progress requests the mount made.
fn peak_held_bytes_with(case: &str, bound: Option<usize>, writeback: Writeback) -> (usize, usize) {
    let disk = disk_with_a_large_journal(case);
    let mut filesystem: Mount = Ext4::mount(
        disk.clone(),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    if writeback == Writeback::Background {
        filesystem.enable_background_writeback().unwrap();
    }
    if let Some(bound) = bound {
        filesystem.set_pending_checkpoint_bytes_maximum(bound);
    }
    assert_eq!(
        filesystem.pending_checkpoint_bytes_maximum(),
        bound.unwrap_or(DEFAULT_PENDING_CHECKPOINT_BYTES_MAXIMUM)
    );
    let data = vec![0x5a; 4096];
    let name = FileName::new(b"cycle").unwrap();
    let mounted = LIVE_BYTES.load(Ordering::Relaxed);
    let mut peak = 0;
    let mut requests = 0;
    let note = |peak: &mut usize| {
        *peak = (*peak).max(LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(mounted));
    };
    for _ in 0..CYCLES {
        let root = filesystem.root_inode();
        let number = with_progress(&mut filesystem, &mut requests, |filesystem| {
            filesystem.create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                root,
                name,
                FilePermissions::new(0o600).unwrap(),
            )
        })
        .number;
        with_progress(&mut filesystem, &mut requests, |filesystem| {
            filesystem.write_inode(number, 0, &data)
        });
        make_durable(&mut filesystem, writeback, &mut requests);
        note(&mut peak);
        let outcome = with_progress(&mut filesystem, &mut requests, |filesystem| {
            filesystem.unlink(root, name)
        });
        assert!(outcome.requires_reap());
        with_progress(&mut filesystem, &mut requests, |filesystem| {
            filesystem.reap_unlinked_inode(number)
        });
        make_durable(&mut filesystem, writeback, &mut requests);
        note(&mut peak);
    }
    if writeback == Writeback::Background {
        filesystem.disable_background_writeback().unwrap();
    }
    filesystem.unmount().unwrap();
    check(case, &disk);
    (peak, requests)
}

#[test]
fn the_default_bound_holds_on_a_large_journal() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let bound = DEFAULT_PENDING_CHECKPOINT_BYTES_MAXIMUM;
    let peak = peak_held_bytes("default", None);
    assert!(
        peak <= bound + SLACK_BYTES,
        "held {peak} bytes, past {bound} and {SLACK_BYTES} of slack"
    );
}

#[test]
fn a_smaller_bound_holds_less() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let bound = 256 << 10;
    let peak = peak_held_bytes("small", Some(bound));
    assert!(
        peak <= bound + SLACK_BYTES,
        "held {peak} bytes, past {bound} and {SLACK_BYTES} of slack"
    );
}

/// The loop above is a fair test: with no bound, the same cycles hold far
/// more than the default bound and its slack, because a 64 MiB journal never
/// runs short of log space in them.
#[test]
fn without_a_bound_the_same_cycles_hold_more() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let peak = peak_held_bytes("unbounded", Some(usize::MAX));
    let bounded = DEFAULT_PENDING_CHECKPOINT_BYTES_MAXIMUM + SLACK_BYTES;
    assert!(
        peak > bounded,
        "held only {peak} bytes with no bound, not past {bounded}"
    );
}

/// With background writeback the mount cannot checkpoint by itself. Past the
/// bound it requests journal progress, and an embedder that answers keeps the
/// held images under the same bound and slack, about once per bound's worth
/// of committed images.
#[test]
fn background_writeback_holds_the_bound_when_the_embedder_answers() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let bound = 256 << 10;
    let (peak, requests) = peak_held_bytes_with("background", Some(bound), Writeback::Background);
    assert!(
        peak <= bound + SLACK_BYTES,
        "held {peak} bytes, past {bound} and {SLACK_BYTES} of slack"
    );
    assert!(requests > 0, "the bound never asked for progress");
}

#[test]
fn the_default_bound_is_four_mebibytes() {
    assert_eq!(DEFAULT_PENDING_CHECKPOINT_BYTES_MAXIMUM, 4_194_304);
}
