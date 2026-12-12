//! Truncate, punch, collapse, insert and an extent query each hold a bounded
//! amount of memory, however many extents the file has.
//!
//! Each case fills a file with unwritten extents, one block apart so that no
//! two merge, and measures the most heap held at once while the operation
//! runs, past what the mount held before the call. This binary's allocator
//! counts live bytes and keeps their peak.
//!
//! A removal of many extents commits several transactions, and the mount
//! keeps the block images of committed ones until a checkpoint, up to
//! `Ext4::set_pending_checkpoint_bytes_maximum` (4 MiB by default). Each
//! mount here sets that bound low, so that what it holds does not hide the
//! operation's own memory.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::RefCell,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rsext4::*;

struct Counting;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System` with the same arguments; the
// counters only record sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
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

/// The counters are global, so the tests here run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const SECTOR: usize = 512;
const BLOCK: u64 = 4096;
const DISK_BYTES: usize = 128 << 20;
const PENDING_CHECKPOINT_BYTES: usize = 64 << 10;

#[derive(Clone)]
struct Disk(Rc<RefCell<Vec<u8>>>);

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

/// The operation whose memory a case measures.
#[derive(Clone, Copy, Debug)]
enum Operation {
    Truncate,
    Punch,
    Collapse,
    Insert,
    Extents,
}

/// The most heap one operation holds at once on a file of `extents` unwritten
/// extents, past what the mount held before the call.
fn operation_peak_bytes(operation: Operation, extents: u64) -> usize {
    let disk = Disk(Rc::new(RefCell::new(vec![0; DISK_BYTES])));
    let disk = format(disk, TestClock, MkfsOptions::default()).unwrap();
    let mut filesystem = Ext4::mount(
        disk,
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    filesystem.set_pending_checkpoint_bytes_maximum(PENDING_CHECKPOINT_BYTES);
    let root = filesystem.root_inode();
    let name = FileName::new(b"file").unwrap();
    let number = filesystem
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            root,
            name,
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    for extent in 0..extents {
        filesystem
            .preallocate_inode(
                number,
                2 * extent * BLOCK,
                BLOCK,
                PreallocationOptions::EXTEND_SIZE,
            )
            .unwrap();
    }
    let size = 2 * extents * BLOCK;
    filesystem.sync().unwrap();

    let before = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(before, Ordering::Relaxed);
    match operation {
        Operation::Truncate => filesystem.truncate_inode(number, 0).unwrap(),
        Operation::Punch => filesystem
            .operate_inode_range(number, 0, size, RangeOperation::PunchHole)
            .unwrap(),
        Operation::Collapse => filesystem
            .operate_inode_range(number, BLOCK, BLOCK, RangeOperation::Collapse)
            .unwrap(),
        Operation::Insert => filesystem
            .operate_inode_range(number, 0, BLOCK, RangeOperation::Insert)
            .unwrap(),
        Operation::Extents => {
            let map = filesystem
                .inode_extents(number, 0, size, FileExtentTarget::Data, 0)
                .unwrap();
            assert!(map.complete);
        }
    }
    let peak = PEAK_BYTES.load(Ordering::Relaxed) - before;

    filesystem.unmount().unwrap();
    peak
}

/// A file fragmented into many extents once held every one of them in a list
/// of segments, so the heap grew with the file. Measured here, truncate and
/// punch peak at 82 KiB with 1200 extents and 51 KiB with 4800, the shifts
/// at 66 KiB and 8 KiB, and the extent query at 2 KiB and 3 KiB. The bound
/// for 4800 extents, under 64 KiB and at most 32 KiB above 1200, sits over
/// the largest of those, 51 KiB. Without the streaming they peak at 426 KiB
/// for truncate and punch, 246 KiB for the shifts and 491 KiB for the query
/// with 4800 extents, against 107, 115 and 123 KiB with 1200.
#[test]
fn the_heap_a_mapping_operation_holds_does_not_grow_with_the_extents_of_the_file() {
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    for operation in [
        Operation::Truncate,
        Operation::Punch,
        Operation::Collapse,
        Operation::Insert,
        Operation::Extents,
    ] {
        let small = operation_peak_bytes(operation, 1200);
        let large = operation_peak_bytes(operation, 4800);
        assert!(
            large <= small + (32 << 10) && large < (64 << 10),
            "{operation:?}: {large} bytes for 4800 extents, {small} for 1200"
        );
    }
}
