//! Looking a name up in a directory holds a bounded amount of memory, however
//! many blocks the directory's size and extents claim.
//!
//! The image is crafted the way a hostile one would be: a directory whose
//! first block is its own, and whose other extents claim tens of thousands of
//! blocks more, with a size that holds them all. The name looked up is in the
//! first block. This binary's allocator counts live bytes and keeps their
//! peak, and the test measures the peak past what the mount held before the
//! lookup.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rsext4::{
    disknode::{Ext4Extent, Ext4ExtentHeader},
    extents_tree::{ExtentNode, ExtentTree},
    loopfile::{get_file_inode, resolve_inode_block},
    *,
};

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

const BLOCK: usize = 4096;
const DEVICE_BLOCKS: usize = 32 * 1024;
/// Where the claimed extents point: free blocks of the one group, clear of its
/// metadata, so the tree passes its checks. The three extents share them.
const CLAIMED_START: u64 = 16_000;
const CLAIMED_LEN: u16 = 9_000;

struct Disk(Vec<u8>);

impl BlockIo for Disk {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        buffer.copy_from_slice(
            self.0
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        self.0
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK as u32, (self.0.len() / BLOCK) as u64)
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

impl Clock for Disk {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

/// Mounts a fresh image holding `/d/x`, and rewrites the extents of `/d` so
/// that it keeps its first block and claims `3 * CLAIMED_LEN` more.
fn crafted() -> (Ext4FileSystem, Jbd2Dev<Disk>) {
    let mut device = Jbd2Dev::initial_jbd2dev(0, Disk(vec![0; DEVICE_BLOCKS * BLOCK]), true);
    mkfs_with_options(
        &mut device,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .unwrap();
    let mut fs = Ext4FileSystem::mount(&mut device).unwrap();
    mkdir(&mut device, &mut fs, "/d").unwrap();
    mkfile(&mut device, &mut fs, "/d/x", None, None).unwrap();

    let (number, mut inode) = get_file_inode(&mut fs, &mut device, "/d").unwrap().unwrap();
    let first = resolve_inode_block(&mut fs, &mut device, number, &mut inode, 0)
        .unwrap()
        .unwrap();
    let mut entries = vec![Ext4Extent::new(0, first.raw(), 1)];
    entries.extend((0..3u32).map(|slot| {
        Ext4Extent::new(
            1 + slot * u32::from(CLAIMED_LEN),
            CLAIMED_START,
            CLAIMED_LEN,
        )
    }));
    let root = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 4,
            eh_max: 4,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries,
    };
    ExtentTree::with_filesystem(&mut inode, &fs, number)
        .store_root_to_inode(&root)
        .unwrap();
    inode.set_size((1 + 3 * u64::from(CLAIMED_LEN)) * BLOCK as u64);
    fs.modify_inode(&mut device, number, |stored| *stored = inode)
        .unwrap();
    (fs, device)
}

/// A map of every block the directory claims holds 27,001 entries, which took
/// 709,968 bytes here; the lookup reads one block of the directory and holds
/// what that block and the path walk need.
#[test]
fn a_lookup_does_not_hold_a_map_of_every_block_the_directory_claims() {
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    let (mut fs, mut device) = crafted();

    let before = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(before, Ordering::Relaxed);
    let found = get_file_inode(&mut fs, &mut device, "/d/x").unwrap();
    let peak = PEAK_BYTES.load(Ordering::Relaxed) - before;

    assert!(found.is_some());
    assert!(peak < 64 << 10, "the lookup held {peak} bytes at its peak");
}
