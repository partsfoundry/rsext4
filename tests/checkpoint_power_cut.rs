//! `sync`, then `prepare_sync_for_checkpoint`, then
//! `prepare_writeback_checkpoint` leave a mounted volume with an empty log,
//! and a power cut at any point on the way loses nothing already synced.
//!
//! The device records each write and flush of the sequence. The test then
//! rebuilds the images a cut after each of them can leave: every flushed or
//! Force Unit Access write is there, and of the others none, all, only one,
//! or all but one. Each image is mounted and read back.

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

const DEVICE_BYTES: usize = 32 * 1024 * 1024;
const SUPERBLOCK_RANGE: std::ops::Range<usize> =
    SUPERBLOCK_OFFSET as usize..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE;
/// The magic number and block type 4 that open a version 2 journal
/// superblock (big-endian).
const JOURNAL_SUPERBLOCK_OPENING: [u8; 8] = [0xC0, 0x3B, 0x39, 0x98, 0, 0, 0, 4];
/// Byte range of `s_start` in the journal superblock.
const JOURNAL_START: std::ops::Range<usize> = 28..32;
const KEPT: (&str, &[u8]) = ("kept", b"on the volume before the mount");
const SYNCED: (&str, &[u8]) = ("synced", b"written before the sequence");
const AFTER: (&str, &[u8]) = ("after", b"written after the sequence");

enum Operation {
    Write {
        start: usize,
        bytes: Vec<u8>,
        fua: bool,
    },
    Flush,
}

struct Storage {
    bytes: Vec<u8>,
    fua: bool,
    operations: Vec<Operation>,
}

#[derive(Clone)]
struct Device(Rc<RefCell<Storage>>);

impl Device {
    fn new(bytes: Vec<u8>, fua: bool) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            bytes,
            fua,
            operations: Vec::new(),
        })))
    }

    fn operation_count(&self) -> usize {
        self.0.borrow().operations.len()
    }

    fn record_write(&self, input: &[u8], sector: SectorId, fua: bool) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let mut storage = self.0.borrow_mut();
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        storage.operations.push(Operation::Write {
            start,
            bytes: input.to_vec(),
            fua,
        });
        Ok(())
    }
}

impl ForkBlockIo for Device {
    fn fork_io(&self) -> Ext4Result<Self> {
        Ok(self.clone())
    }
}

impl BlockIo for Device {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        self.record_write(input, sector, false)
    }

    fn write_with_flags(
        &mut self,
        input: &[u8],
        sector: SectorId,
        _count: u32,
        flags: WriteFlags,
    ) -> Ext4Result<()> {
        self.record_write(input, sector, flags.contains(WriteFlags::FUA))
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (DEVICE_BYTES / BLOCK_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            fua: self.0.borrow().fua,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.0.borrow_mut().operations.push(Operation::Flush);
        Ok(())
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Mount = Ext4<Device, MountedServices<(), NoopObserver>>;

fn mount(device: &Device) -> Mount {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device.clone(), services, MountOptions::read_write()).unwrap()
}

fn create(filesystem: &mut Mount, (name, bytes): (&str, &[u8])) {
    let file = filesystem
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0o022),
            filesystem.root_inode(),
            FileName::new(name.as_bytes()).unwrap(),
            FilePermissions::new(0o644).unwrap(),
        )
        .unwrap();
    filesystem.write_inode(file.number, 0, bytes).unwrap();
}

fn read(filesystem: &mut Mount, name: &str) -> Option<Vec<u8>> {
    let root = filesystem.root_inode();
    let number = filesystem
        .lookup_child_number(root, FileName::new(name.as_bytes()).unwrap())
        .unwrap()?;
    let mut bytes = vec![0; 64];
    let length = filesystem.read_inode(number, 0, &mut bytes).unwrap();
    bytes.truncate(length);
    Some(bytes)
}

/// Runs `command` on a file holding `image` and returns the file's bytes
/// afterwards.
fn run_on(image: &[u8], command: &mut Command) -> Vec<u8> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "rsext4-checkpoint-power-cut-{}-{}.img",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, image).unwrap();
    let output = command.arg(&path).output().unwrap();
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(output.status.success(), "{command:?}: {output:?}");
    bytes
}

/// A volume `mkfs.ext4` made that holds `KEPT`, cleanly unmounted.
fn volume() -> Vec<u8> {
    let formatted = run_on(
        &vec![0; DEVICE_BYTES],
        Command::new("mkfs.ext4").args(["-F", "-q", "-b", "4096"]),
    );
    let device = Device::new(formatted, true);
    let mut filesystem = mount(&device);
    create(&mut filesystem, KEPT);
    filesystem.unmount().unwrap();
    device.0.borrow().bytes.clone()
}

fn journal_start(image: &[u8]) -> u32 {
    let journal = image
        .chunks(BLOCK_SIZE)
        .find(|block| block.starts_with(&JOURNAL_SUPERBLOCK_OPENING))
        .unwrap();
    u32::from_be_bytes(journal[JOURNAL_START].try_into().unwrap())
}

fn needs_recovery(image: &[u8]) -> bool {
    Ext4Superblock::from_disk_bytes(&image[SUPERBLOCK_RANGE])
        .has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER)
}

/// `base` after `operations`, less the writes `lost` names by position.
fn image(base: &[u8], operations: &[Operation], lost: impl Fn(usize) -> bool) -> Vec<u8> {
    let mut image = base.to_vec();
    for (position, operation) in operations.iter().enumerate() {
        if let Operation::Write { start, bytes, .. } = operation
            && !lost(position)
        {
            image[*start..start + bytes.len()].copy_from_slice(bytes);
        }
    }
    image
}

/// The positions of the writes a power cut after `operations` may lose.
fn volatile_writes(operations: &[Operation]) -> Vec<usize> {
    let flushed = operations
        .iter()
        .rposition(|operation| matches!(operation, Operation::Flush))
        .map_or(0, |flush| flush + 1);
    (flushed..operations.len())
        .filter(|&position| matches!(operations[position], Operation::Write { fua: false, .. }))
        .collect()
}

/// The images a power cut after `operations` can leave.
fn images_after_a_cut(base: &[u8], operations: &[Operation]) -> Vec<Vec<u8>> {
    let volatile = volatile_writes(operations);
    let mut images = vec![
        image(base, operations, |position| volatile.contains(&position)),
        image(base, operations, |_| false),
    ];
    for &chosen in &volatile {
        images.push(image(base, operations, |position| {
            position != chosen && volatile.contains(&position)
        }));
        images.push(image(base, operations, |position| position == chosen));
    }
    images
}

/// Mounts `image`, which replays any log, and checks its files: each is whole
/// or absent, and those of `durable` are there.
fn assert_recovers(image: Vec<u8>, durable: &[(&str, &[u8])], case: &str) {
    let mut filesystem = mount(&Device::new(image, true));
    for file @ (name, bytes) in [KEPT, SYNCED, AFTER] {
        match read(&mut filesystem, name) {
            Some(found) => assert_eq!(found, bytes, "{case}: {name}"),
            None => assert!(!durable.contains(&file), "{case}: {name} was lost"),
        }
    }
}

#[test]
fn the_checkpoint_sequence_empties_the_log_and_survives_every_power_cut() {
    let base = volume();
    for fua in [false, true] {
        let device = Device::new(base.clone(), fua);
        let mut filesystem = mount(&device);
        create(&mut filesystem, SYNCED);

        filesystem.sync().unwrap();
        let synced = device.operation_count();
        let mut commit = filesystem.prepare_sync_for_checkpoint().unwrap().execute();
        filesystem.finish_sync(&mut commit).unwrap();
        let mut checkpoint = filesystem.prepare_writeback_checkpoint().unwrap().execute();
        filesystem.finish_sync(&mut checkpoint).unwrap();
        let checkpointed = device.operation_count();

        create(&mut filesystem, AFTER);
        filesystem.sync().unwrap();

        let storage = device.0.borrow();
        let operations = &storage.operations;
        let after_sync = image(&base, &operations[..synced], |_| false);
        assert_ne!(journal_start(&after_sync), 0, "the sync leaves a log");
        let sequence = &operations[..checkpointed];
        assert!(volatile_writes(sequence).is_empty(), "fua {fua}");
        let emptied = image(&base, sequence, |_| false);
        assert_eq!(journal_start(&emptied), 0, "fua {fua}");
        assert!(needs_recovery(&emptied), "fua {fua}");
        run_on(&emptied, Command::new("e2fsck").arg("-fn"));
        assert_ne!(journal_start(&storage.bytes), 0, "the mount goes on");

        for cut in 0..=operations.len() {
            let durable: &[_] = match cut {
                cut if cut == operations.len() => &[KEPT, SYNCED, AFTER],
                cut if cut >= synced => &[KEPT, SYNCED],
                _ => &[KEPT],
            };
            let images = images_after_a_cut(&base, &operations[..cut]);
            for (index, image) in images.into_iter().enumerate() {
                let case = format!("fua {fua}, cut after {cut} operations, image {index}");
                assert_recovers(image, durable, &case);
            }
        }
    }
}
