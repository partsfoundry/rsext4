//! What `s_state` says after a power cut on a mounted volume, and what
//! `e2fsck -p` does with it.
//!
//! Linux clears `EXT4_VALID_FS` at a writable mount only when no journal is in
//! use. With a journal, `RECOVER` marks the unclean shutdown: `e2fsck -p`
//! replays the log and stops there, where a clear `EXT4_VALID_FS` makes it
//! check the whole volume. Each test works on a volume `mkfs.ext4` made, cuts
//! the power by keeping only what the device had flushed, and reads the state
//! and the report of `e2fsck -p` from that image.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{
    cell::RefCell,
    fs,
    process::Command,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use rsext4::{endian::DiskFormat, superblock::Ext4Superblock, *};

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
const SUPERBLOCK_RANGE: std::ops::Range<usize> =
    SUPERBLOCK_OFFSET as usize..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE;
/// Byte offset of `s_start` in the journal superblock (big-endian).
const JOURNAL_START_OFFSET: usize = 28;
const VALID: u16 = Ext4Superblock::EXT4_VALID_FS;
const ERROR: u16 = Ext4Superblock::EXT4_ERROR_FS;

struct Storage {
    /// What the device answers a read with.
    accepted: Vec<u8>,
    /// What a power cut leaves: the accepted bytes as of the last flush.
    durable: Vec<u8>,
    /// Byte ranges accepted since the last flush.
    unflushed: Vec<std::ops::Range<usize>>,
}

/// A device with a volatile write cache and no Force Unit Access.
#[derive(Clone)]
struct Device(Rc<RefCell<Storage>>);

impl Device {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            accepted: bytes.clone(),
            durable: bytes,
            unflushed: Vec::new(),
        })))
    }

    fn cut_power(&self) -> Vec<u8> {
        self.0.borrow().durable.clone()
    }
}

impl BlockIo for Device {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().accepted[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let range = start..start + input.len();
        let mut storage = self.0.borrow_mut();
        storage.accepted[range.clone()].copy_from_slice(input);
        storage.unflushed.push(range);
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
        let mut storage = self.0.borrow_mut();
        let Storage {
            accepted,
            durable,
            unflushed,
        } = &mut *storage;
        for range in unflushed.drain(..) {
            durable[range.clone()].copy_from_slice(&accepted[range]);
        }
        Ok(())
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

impl Clock for Device {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        FixedClock.now()
    }
}

/// Runs `command` on a file holding `image`; returns its exit code, its
/// output, and the file's bytes afterwards.
fn run_on(image: &[u8], command: &mut Command) -> (i32, String, Vec<u8>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "rsext4-valid-state-{}-{}.img",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, image).unwrap();
    let output = command.env("LC_ALL", "C").arg(&path).output().unwrap();
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code().unwrap(), text, bytes)
}

/// A volume `mkfs.ext4` made, with or without a journal, whose `s_state` also
/// has the bits of `state`.
fn volume(journal: bool, state: u16) -> Vec<u8> {
    let feature = if journal {
        "has_journal"
    } else {
        "^has_journal"
    };
    let (code, text, mut bytes) = run_on(
        &vec![0; DEVICE_BYTES],
        Command::new("mkfs.ext4").args(["-F", "-q", "-b", "4096", "-O", feature]),
    );
    assert_eq!(code, 0, "{text}");
    let mut superblock = superblock(&bytes);
    assert_eq!(superblock.has_journal(), journal);
    superblock.s_state |= state;
    superblock.update_checksum();
    superblock.to_disk_bytes(&mut bytes[SUPERBLOCK_RANGE]);
    bytes
}

fn superblock(image: &[u8]) -> Ext4Superblock {
    Ext4Superblock::from_disk_bytes(&image[SUPERBLOCK_RANGE])
}

/// Whether the journal of `image` holds a log to replay.
fn has_log(image: &[u8]) -> bool {
    let mut journal = Jbd2Dev::initial_jbd2dev(0, Device::new(image.to_vec()), true);
    let options = MountOptions::read_only_no_journal_replay();
    let filesystem = Ext4FileSystem::mount_with_options(&mut journal, options).unwrap();
    let start = filesystem.journal_sb_block_start.unwrap().raw() as usize * BLOCK_SIZE
        + JOURNAL_START_OFFSET;
    image[start..start + 4] != [0; 4]
}

type Mount = Ext4<Device, MountedServices<(), NoopObserver>>;

fn read_only() -> MountOptions {
    MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    }
}

/// Mounts `image` read-write, at once or by a remount of a read-only mount.
fn mount(image: Vec<u8>, remounted: bool) -> (Device, Mount) {
    let device = Device::new(image);
    let services = MountServices::new(FixedClock, (), NoopObserver);
    let first = if remounted {
        read_only()
    } else {
        MountOptions::read_write()
    };
    let mut filesystem = Ext4::mount(device.clone(), services, first).unwrap();
    if remounted {
        filesystem.remount(MountOptions::read_write()).unwrap();
    }
    (device, filesystem)
}

fn create_and_sync(filesystem: &mut Mount) {
    filesystem
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0o022),
            filesystem.root_inode(),
            FileName::new(b"synced").unwrap(),
            FilePermissions::new(0o644).unwrap(),
        )
        .unwrap();
    filesystem.sync().unwrap();
}

/// `e2fsck -p` replays the journal and does not check further, and the replayed
/// volume has nothing to repair.
fn assert_only_replayed(image: &[u8], case: &str) {
    let (code, report, replayed) = run_on(image, Command::new("e2fsck").arg("-p"));
    assert_eq!(code, 0, "{case}: {report}");
    assert!(report.contains("recovering journal"), "{case}: {report}");
    assert!(report.contains(": clean,"), "{case}: {report}");
    assert!(!report.contains("check forced"), "{case}: {report}");
    let (code, report, _) = run_on(&replayed, Command::new("e2fsck").arg("-fn"));
    assert_eq!(code, 0, "{case}: {report}");
}

fn assert_check_forced(image: &[u8], reason: &str, case: &str) {
    let (_, report, _) = run_on(image, Command::new("e2fsck").arg("-p"));
    assert!(
        report.contains(&format!("{reason}, check forced")),
        "{case}: {report}"
    );
}

#[test]
fn a_journaled_volume_stays_valid_and_needs_only_a_replay() {
    let base = volume(true, 0);
    for remounted in [false, true] {
        let (device, mut filesystem) = mount(base.clone(), remounted);
        for synced in [false, true] {
            if synced {
                create_and_sync(&mut filesystem);
            }
            let case = format!("remounted: {remounted}, synced: {synced}");
            let image = device.cut_power();
            // The remount itself commits, so only a first mount has an empty log.
            assert_eq!(has_log(&image), synced || remounted, "{case}");
            let on_disk = superblock(&image);
            assert_eq!(on_disk.s_state, VALID, "{case}");
            assert!(
                on_disk.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER),
                "{case}"
            );
            assert_only_replayed(&image, &case);
        }
    }
}

#[test]
fn a_volume_without_a_journal_is_checked_in_full() {
    let base = volume(false, 0);
    for remounted in [false, true] {
        let (device, mut filesystem) = mount(base.clone(), remounted);
        create_and_sync(&mut filesystem);
        let case = format!("remounted: {remounted}");
        let image = device.cut_power();
        assert_eq!(superblock(&image).s_state, 0, "{case}");
        assert_check_forced(&image, "was not cleanly unmounted", &case);
    }
}

/// The device can be opened with its journal off. Nothing in the log then
/// repairs a torn update, so the volume counts as one without a journal, as
/// under Linux's `noload`.
#[test]
fn a_volume_mounted_without_its_journal_is_checked_in_full() {
    let device = Device::new(volume(true, 0));
    let mut direct = Jbd2Dev::initial_jbd2dev(0, device.clone(), false);
    let mut filesystem = Ext4FileSystem::mount(&mut direct).unwrap();
    filesystem.sync_filesystem(&mut direct).unwrap();
    let image = device.cut_power();
    assert!(superblock(&image).has_journal());
    assert_eq!(superblock(&image).s_state, 0);
    assert_check_forced(&image, "was not cleanly unmounted", "journal off");
}

/// A recorded error outlives the mount and the power cut whatever the journal
/// does with the valid bit, and still forces the check.
#[test]
fn a_recorded_error_survives_and_forces_the_check() {
    for (journal, state) in [(true, VALID | ERROR), (false, ERROR)] {
        let base = volume(journal, ERROR);
        for remounted in [false, true] {
            let (device, mut filesystem) = mount(base.clone(), remounted);
            create_and_sync(&mut filesystem);
            let case = format!("journal: {journal}, remounted: {remounted}");
            let image = device.cut_power();
            assert_eq!(superblock(&image).s_state, state, "{case}");
            assert_check_forced(&image, "contains a file system with errors", &case);
        }
    }
}
