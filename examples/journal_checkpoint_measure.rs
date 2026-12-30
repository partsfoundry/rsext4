//! Counts the device writes and flushes of a long run of small synced
//! writes, and times it.
//!
//! The workload has the shape of the one in
//! `tests/journal_superblock_writes.rs`, which runs fewer steps on a smaller
//! volume and journal. Here it is a 32 mebibyte volume formatted with the
//! default options (a 4096-block journal), ten files, and 3000 steps that
//! each write one block to one file and sync. Every 40 steps one file is
//! removed, created again, and synced. The workload fills the journal ring
//! several times over.
//!
//! ```text
//! cargo run --release --example journal_checkpoint_measure -- [memory | file DIRECTORY] [RUNS] [WARMUPS]
//! ```
//!
//! The device keeps the volume in memory, or in a file it creates and
//! removes in `DIRECTORY`, where each flush calls `fdatasync`. It reports
//! flush but not forced unit access, so each forced write reaches it as a
//! write and a flush. Each run prints one line:
//!
//! - `workload_nanoseconds`: from mount to the last sync of the workload.
//! - `format_flushes` and `workload_flushes`: calls to the device's `flush`
//!   while formatting, and from mount to the last sync.
//! - `journal_superblock_writes`, `journal_area_writes` (the other writes
//!   into the journal) and `other_writes`, from mount to the last sync.
//! - `step_median_nanoseconds`, `step_percentile_99_nanoseconds` and
//!   `step_maximum_nanoseconds`: the time of each of the 3000 write-and-sync
//!   steps. They leave out the removal, creation and sync every 40 steps.

use std::{
    cell::RefCell,
    env,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write as _},
    rc::Rc,
    time::Instant,
};

use rsext4::{
    BLOCK_SIZE, BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4, Ext4Result,
    Ext4Timestamp, FileName, FilePermissions, MkfsOptions, MountOptions, MountServices,
    MountedServices, MutationContext, NoopObserver, SectorId, format,
};

const VOLUME_BYTES: usize = 32 << 20;
/// The files the workload rewrites in turn.
const FILES: u64 = 10;
/// The write-and-sync steps of the workload.
const STEPS: u64 = 3000;
/// Every this many steps, one file is removed and created again.
const RECREATE_EVERY: u64 = 40;
/// The blocks of each file that the workload rewrites.
const FILE_BLOCKS: u64 = 4;
/// The journal superblock magic and its two version-2 block types.
const JOURNAL_MAGIC: [u8; 4] = [0xc0, 0x3b, 0x39, 0x98];
const JOURNAL_SUPERBLOCK_TYPES: [u8; 2] = [3, 4];
/// Byte offset of `s_maxlen` in the journal superblock (big-endian).
const JOURNAL_LENGTH_OFFSET_BYTES: usize = 16;

fn is_journal_superblock(block: &[u8]) -> bool {
    block[..4] == JOURNAL_MAGIC && JOURNAL_SUPERBLOCK_TYPES.contains(&block[7])
}

#[derive(Default)]
struct Counts {
    /// Every block written, in order.
    written_blocks: Vec<usize>,
    /// The blocks written that hold a journal superblock.
    journal_superblock_blocks: Vec<usize>,
    /// The journal length, read from the last journal superblock written.
    journal_length_blocks: usize,
    flushes: usize,
}

struct Storage {
    /// The volume when it is kept in memory.
    bytes: Vec<u8>,
    /// The volume when it is kept in a file.
    file: Option<File>,
    counts: Counts,
}

#[derive(Clone)]
struct Device(Rc<RefCell<Storage>>);

impl BlockIo for Device {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        let mut storage = self.0.borrow_mut();
        if let Some(file) = storage.file.as_mut() {
            file.seek(SeekFrom::Start(start as u64)).unwrap();
            file.read_exact(output).unwrap();
        } else {
            output.copy_from_slice(&storage.bytes[start..start + output.len()]);
        }
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let first = sector.as_usize()?;
        let mut storage = self.0.borrow_mut();
        for (index, block) in input.chunks(BLOCK_SIZE).enumerate() {
            storage.counts.written_blocks.push(first + index);
            if is_journal_superblock(block) {
                storage.counts.journal_superblock_blocks.push(first + index);
                let length = &block[JOURNAL_LENGTH_OFFSET_BYTES..JOURNAL_LENGTH_OFFSET_BYTES + 4];
                storage.counts.journal_length_blocks =
                    u32::from_be_bytes(length.try_into().unwrap()) as usize;
            }
        }
        let start = first * BLOCK_SIZE;
        if let Some(file) = storage.file.as_mut() {
            file.seek(SeekFrom::Start(start as u64)).unwrap();
            file.write_all(input).unwrap();
        } else {
            storage.bytes[start..start + input.len()].copy_from_slice(input);
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (VOLUME_BYTES / BLOCK_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        storage.counts.flushes += 1;
        if let Some(file) = storage.file.as_mut() {
            file.sync_data().unwrap();
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_600_000_000, 0))
    }
}

type Mounted = Ext4<Device, MountedServices<(), NoopObserver>>;

fn name(raw: &str) -> FileName<'_> {
    FileName::new(raw.as_bytes()).unwrap()
}

fn file_name(index: u64) -> String {
    format!("j{index}")
}

fn create(file_system: &mut Mounted, file: &str) {
    let root = file_system.root_inode();
    file_system
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            root,
            name(file),
            FilePermissions::new(0o644).unwrap(),
        )
        .unwrap();
}

fn write_and_sync(file_system: &mut Mounted, step: u64) {
    let root = file_system.root_inode();
    let file = file_name(step % FILES);
    let inode = file_system
        .lookup_child(root, name(&file))
        .unwrap()
        .unwrap()
        .number;
    let offset = ((step / FILES) % FILE_BLOCKS) * BLOCK_SIZE as u64;
    let bytes = u32::try_from(step)
        .unwrap()
        .to_le_bytes()
        .repeat(BLOCK_SIZE / 4);
    file_system.write_inode(inode, offset, &bytes).unwrap();
    file_system.sync().unwrap();
}

fn recreate_and_sync(file_system: &mut Mounted, file: &str) {
    let root = file_system.root_inode();
    let outcome = file_system.unlink(root, name(file)).unwrap();
    if outcome.requires_reap() {
        file_system.reap_unlinked_inode(outcome.inode).unwrap();
    }
    create(file_system, file);
    file_system.sync().unwrap();
}

/// Runs the workload and returns the nanoseconds of each write-and-sync step.
fn run_workload(file_system: &mut Mounted) -> Vec<u128> {
    for index in 0..FILES {
        create(file_system, &file_name(index));
    }
    let mut step_nanoseconds = Vec::new();
    for step in 0..STEPS {
        let started = Instant::now();
        write_and_sync(file_system, step);
        step_nanoseconds.push(started.elapsed().as_nanos());
        if step % RECREATE_EVERY == RECREATE_EVERY - 1 {
            recreate_and_sync(file_system, &file_name((step / RECREATE_EVERY) % FILES));
        }
    }
    step_nanoseconds
}

/// An open file of the volume's size, already removed from `directory`.
fn volume_file(directory: &str) -> File {
    let path = format!("{directory}/journal-checkpoint-{}.img", std::process::id());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    file.set_len(VOLUME_BYTES as u64).unwrap();
    file.sync_all().unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}

struct Run {
    format_flushes: usize,
    counts: Counts,
    workload_nanoseconds: u128,
    step_nanoseconds: Vec<u128>,
}

fn run_once(directory: Option<&str>) -> Run {
    let storage = Rc::new(RefCell::new(Storage {
        bytes: if directory.is_some() {
            Vec::new()
        } else {
            vec![0; VOLUME_BYTES]
        },
        file: directory.map(volume_file),
        counts: Counts::default(),
    }));
    let device = format(
        Device(Rc::clone(&storage)),
        FixedClock,
        MkfsOptions::default(),
    )
    .unwrap();
    let format_flushes = std::mem::take(&mut storage.borrow_mut().counts).flushes;
    let started = Instant::now();
    let services = MountServices::new(FixedClock, (), NoopObserver);
    let mut file_system = Ext4::mount(device, services, MountOptions::read_write()).unwrap();
    let step_nanoseconds = run_workload(&mut file_system);
    let workload_nanoseconds = started.elapsed().as_nanos();
    let counts = std::mem::take(&mut storage.borrow_mut().counts);
    drop(file_system);
    Run {
        format_flushes,
        counts,
        workload_nanoseconds,
        step_nanoseconds,
    }
}

fn report(device: &str, index: usize, mut run: Run) {
    let counts = &run.counts;
    let journal_superblock = counts.journal_superblock_blocks[0];
    let journal_area = journal_superblock + 1..journal_superblock + counts.journal_length_blocks;
    let journal_area_writes = counts
        .written_blocks
        .iter()
        .filter(|block| journal_area.contains(block))
        .count();
    let journal_superblock_writes = counts.journal_superblock_blocks.len();
    let other_writes =
        counts.written_blocks.len() - journal_area_writes - journal_superblock_writes;
    let steps = &mut run.step_nanoseconds;
    steps.sort_unstable();
    println!(
        "device={device} run={index} workload_nanoseconds={} format_flushes={} \
         workload_flushes={} writes_total={} journal_superblock_writes={journal_superblock_writes} \
         journal_area_writes={journal_area_writes} other_writes={other_writes} \
         journal_length_blocks={} step_median_nanoseconds={} step_percentile_99_nanoseconds={} \
         step_maximum_nanoseconds={}",
        run.workload_nanoseconds,
        run.format_flushes,
        counts.flushes,
        counts.written_blocks.len(),
        counts.journal_length_blocks,
        steps[steps.len() / 2],
        steps[steps.len() * 99 / 100],
        steps[steps.len() - 1],
    );
}

fn main() {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let (directory, rest) = match arguments.first().map(String::as_str) {
        Some("file") => (
            Some(arguments.get(1).expect("file needs a directory").clone()),
            &arguments[2.min(arguments.len())..],
        ),
        Some("memory") => (None, &arguments[1..]),
        _ => (None, &arguments[..]),
    };
    let number = |index: usize, default: usize| {
        rest.get(index)
            .map_or(default, |value| value.parse().expect("a count"))
    };
    let (runs, warmups) = (number(0, 1), number(1, 0));
    let device = if directory.is_some() {
        "file"
    } else {
        "memory"
    };
    for _ in 0..warmups {
        run_once(directory.as_deref());
    }
    for index in 0..runs {
        report(device, index, run_once(directory.as_deref()));
    }
}
