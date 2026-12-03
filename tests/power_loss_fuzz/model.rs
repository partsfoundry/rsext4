//! Random operations, with a power loss between any two of them.
//!
//! Each file holds only its own tag and zeros. After every power loss the
//! volume mounts and no file reads the tag of another.
//!
//! The test beside this file and the `power_loss` fuzz target share this
//! model; they differ in where the choices come from. It reaches the crate
//! through its public interface alone, so that both can build it.

use std::{
    cell::RefCell,
    fmt,
    sync::{Arc, Mutex, Once},
};

use rsext4::{error::Ext4Result, *};

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
const SECTOR_SIZE: usize = 512;
const PAGE_SIZE: usize = 4096;
const LIVE_FILES: usize = 14;

/// Set, each operation is also printed as it starts, so a run that never ends
/// shows where it is.
const PRINT_VARIABLE: &str = "RSEXT4_POWER_LOSS_TRACE";

/// How the filesystem under test commits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Synchronous,
    Sealed,
    Background,
}

/// Where the decisions of a run come from.
pub trait Choices {
    /// Whether another step follows.
    fn next_step(&mut self) -> bool;

    /// The next decision, below `limit`.
    fn below(&mut self, limit: u64) -> u64;
}

/// Formats a volume with `block_size` and runs the operations `choices` makes
/// on it.
///
/// A panic, of the model or of the crate, first prints the operations so far
/// to standard error.
pub fn run(choices: impl Choices, block_size: u32, mode: Mode) {
    print_operations_on_panic();
    OPERATIONS.take();
    note(format_args!("{block_size} byte blocks, {mode:?} commits"));
    Model::new(choices, block_size, mode).run();
}

std::thread_local! {
    static OPERATIONS: RefCell<String> = const { RefCell::new(String::new()) };
}

fn note(text: fmt::Arguments<'_>) {
    let line = text.to_string();
    if std::env::var_os(PRINT_VARIABLE).is_some() {
        eprintln!("{line}");
    }
    OPERATIONS.with_borrow_mut(|operations| {
        operations.push_str(&line);
        operations.push('\n');
    });
}

/// Prints the operations from a panic hook, ahead of the hook that was set
/// before: the one of libFuzzer ends the process, so nothing after it, not
/// even a destructor, can print.
fn print_operations_on_panic() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            OPERATIONS.with_borrow(|operations| eprintln!("operations:\n{operations}"));
            previous(info);
        }));
    });
}

/// A device that shares its unwritten and unchanged pages with its copies, so
/// that a copy at each power loss costs little.
#[derive(Clone)]
struct Pages(Vec<Option<Arc<[u8; PAGE_SIZE]>>>);

impl Pages {
    fn new() -> Self {
        Self(vec![None; DEVICE_BYTES / PAGE_SIZE])
    }
}

/// Every handle forked from one device reads and writes the same pages.
struct Device(Arc<Mutex<Pages>>);

impl Device {
    fn new(pages: Pages) -> Self {
        Self(Arc::new(Mutex::new(pages)))
    }

    /// The byte offsets of the sectors, each with the part of its page that
    /// it covers.
    fn sectors(
        sector: SectorId,
        count: u32,
        bytes: usize,
    ) -> Ext4Result<impl Iterator<Item = (usize, core::ops::Range<usize>)>> {
        let first = sector.as_usize()?;
        let end = first + count as usize;
        if bytes != count as usize * SECTOR_SIZE || end > DEVICE_BYTES / SECTOR_SIZE {
            return Err(Ext4Error::invalid_input());
        }
        Ok((first..end).map(|sector| {
            let within = sector * SECTOR_SIZE % PAGE_SIZE;
            (
                sector * SECTOR_SIZE / PAGE_SIZE,
                within..within + SECTOR_SIZE,
            )
        }))
    }
}

impl BlockIo for Device {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let sectors = Self::sectors(sector, count, buffer.len())?;
        let pages = self.0.lock().unwrap();
        for ((page, within), output) in sectors.zip(buffer.as_chunks_mut::<SECTOR_SIZE>().0) {
            match &pages.0[page] {
                Some(bytes) => output.copy_from_slice(&bytes[within]),
                None => output.fill(0),
            }
        }
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let sectors = Self::sectors(sector, count, buffer.len())?;
        let mut pages = self.0.lock().unwrap();
        for ((page, within), input) in sectors.zip(buffer.as_chunks::<SECTOR_SIZE>().0) {
            let bytes = pages.0[page].get_or_insert_with(|| Arc::new([0; PAGE_SIZE]));
            Arc::make_mut(bytes)[within].copy_from_slice(input);
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR_SIZE as u32, (DEVICE_BYTES / SECTOR_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            barrier: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }

    fn barrier(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl ForkBlockIo for Device {
    fn fork_io(&self) -> Ext4Result<Self> {
        Ok(Self(Arc::clone(&self.0)))
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Mount = Ext4<Device, MountedServices<(), NoopObserver>>;

fn mount(device: Device) -> Ext4Result<Mount> {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device, services, MountOptions::read_write())
}

struct Model<C> {
    mount: Mount,
    device: Arc<Mutex<Pages>>,
    choices: C,
    mode: Mode,
    block_size: u64,
    live: Vec<(u64, InodeNumber)>,
    created: u64,
    sealed: Option<PreparedCommit<Device>>,
}

impl<C: Choices> Model<C> {
    fn new(choices: C, block_size: u32, mode: Mode) -> Self {
        let options = MkfsOptions {
            block_size,
            ..MkfsOptions::default()
        };
        let device = format(Device::new(Pages::new()), FixedClock, options).unwrap();
        let pages = Arc::clone(&device.0);
        let mut mount = mount(device).unwrap();
        mount.use_shared_device_cache().unwrap();
        if mode == Mode::Background {
            mount.enable_background_writeback().unwrap();
        }
        Self {
            mount,
            device: pages,
            choices,
            mode,
            block_size: u64::from(block_size),
            live: Vec::new(),
            created: 0,
            sealed: None,
        }
    }

    fn run(mut self) {
        let mut step = 0;
        while self.choices.next_step() {
            let choice = self.choices.below(100);
            if let Err(error) = self.operate(step, choice) {
                note(format_args!("   {error:?}"));
                assert_eq!(self.mount.writeback_failure(), None);
                if self.mode == Mode::Background && error.requires_journal_progress() {
                    self.drive_journal_progress();
                }
            }
            if self.choices.below(4) == 0 {
                self.lose_power();
            }
            if self.choices.below(3) == 0 {
                self.finish_sealed();
            }
            step += 1;
        }
        self.finish_sealed();
        note(format_args!("end: read every file"));
        assert_own_tags(&mut self.mount, self.created);
    }

    fn operate(&mut self, step: usize, choice: u64) -> Ext4Result<()> {
        let size = self.block_size;
        let pick = self.choices.below(self.live.len().max(1) as u64) as usize;
        let offset = self.choices.below(40) * size;
        let length = (1 + self.choices.below(8)) * size;
        let ragged = offset + self.choices.below(size / 512) * 512;
        let Some(&(serial, number)) = self.live.get(pick) else {
            return self.create(step);
        };
        let mount = &mut self.mount;
        let told = |operation: fmt::Arguments<'_>| note(format_args!("{step}: {operation}"));
        let mut operate = |range, at, operation| {
            told(format_args!("{range} file {serial} at {at} for {length}"));
            mount.operate_inode_range(number, at, length, operation)
        };
        match choice {
            0..=11 if self.live.len() < LIVE_FILES => self.create(step),
            0..=11 => {
                told(format_args!("nothing, {LIVE_FILES} files are live"));
                Ok(())
            }
            12..=44 => {
                told(format_args!("write file {serial} at {offset} for {length}"));
                let data = tag(serial).repeat(length as usize / 2);
                mount.write_inode(number, offset, &data)
            }
            45..=56 => {
                told(format_args!("truncate file {serial} to {ragged}"));
                mount.truncate_inode(number, ragged)
            }
            57..=66 => operate("punch a hole in", ragged, RangeOperation::PunchHole),
            67..=70 => {
                let zero = RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE);
                operate("zero", ragged, zero)
            }
            71..=73 => operate("collapse", offset, RangeOperation::Collapse),
            74..=76 => operate("insert into", offset, RangeOperation::Insert),
            77..=80 => {
                told(format_args!(
                    "preallocate file {serial} at {offset} for {length}"
                ));
                let options = PreallocationOptions::KEEP_SIZE;
                mount.preallocate_inode(number, offset, length, options)
            }
            81..=90 => self.delete(step, pick),
            91..=93 => {
                told(format_args!("set an attribute of file {serial}"));
                let (value, mode) = ([0xee; 700], XattrSetMode::Upsert);
                mount.set_xattr(number, XattrNamespace::User, b"name", &value, mode)
            }
            94..=95 => {
                told(format_args!("remove the attribute of file {serial}"));
                mount.remove_xattr(number, XattrNamespace::User, b"name")
            }
            _ => self.commit(step, choice),
        }
    }

    fn create(&mut self, step: usize) -> Ext4Result<()> {
        let serial = self.created;
        note(format_args!("{step}: create file {serial}"));
        let name = serial.to_string();
        let permissions = FilePermissions::new(0o600).unwrap();
        let context = MutationContext::new(0, 0, 0, 0);
        let root = self.mount.root_inode();
        let name = FileName::new(name.as_bytes()).unwrap();
        let number = self
            .mount
            .create_regular_file(context, root, name, permissions)?
            .number;
        self.live.push((serial, number));
        self.created += 1;
        Ok(())
    }

    fn delete(&mut self, step: usize, pick: usize) -> Ext4Result<()> {
        let (serial, number) = self.live[pick];
        note(format_args!("{step}: delete file {serial}"));
        let name = serial.to_string();
        let root = self.mount.root_inode();
        let _ = self
            .mount
            .unlink(root, FileName::new(name.as_bytes()).unwrap())?;
        self.live.swap_remove(pick);
        self.mount.reap_unlinked_inode(number)
    }

    fn commit(&mut self, step: usize, choice: u64) -> Ext4Result<()> {
        if self.sealed.is_some() {
            note(format_args!("{step}: nothing, a sealed commit is open"));
            return Ok(());
        }
        if self.mode == Mode::Background {
            note(format_args!("{step}: background commit"));
            self.drive_journal_progress();
            return Ok(());
        }
        if self.mode == Mode::Sealed && choice > 96 {
            note(format_args!("{step}: seal a commit"));
            self.sealed = Some(self.mount.prepare_sync()?);
            return Ok(());
        }
        note(format_args!("{step}: sync"));
        self.mount.sync()
    }

    /// Commits the metadata that is already published, then checkpoints it.
    fn drive_journal_progress(&mut self) {
        note(format_args!("   commit and checkpoint"));
        let mut receipt = self
            .mount
            .prepare_writeback_progress_for_checkpoint()
            .unwrap()
            .execute();
        self.mount.finish_sync(&mut receipt).unwrap();
        let mut receipt = self.mount.prepare_writeback_checkpoint().unwrap().execute();
        self.mount.finish_sync(&mut receipt).unwrap();
    }

    fn finish_sealed(&mut self) {
        if let Some(sealed) = self.sealed.take() {
            note(format_args!("   write and publish the sealed commit"));
            let mut receipt = sealed.execute();
            self.mount.finish_sync(&mut receipt).unwrap();
        }
    }

    /// Mounts a copy of what has reached the device and checks every file.
    /// The run continues on the device itself.
    fn lose_power(&mut self) {
        note(format_args!("   power loss"));
        let pages = self.device.lock().unwrap().clone();
        let mut after = mount(Device::new(pages)).unwrap();
        assert_own_tags(&mut after, self.created);
    }
}

fn tag(serial: u64) -> [u8; 2] {
    [(serial % 251) as u8 + 1, (serial / 251) as u8 + 1]
}

fn assert_own_tags(mount: &mut Mount, created: u64) {
    let root = mount.root_inode();
    let mut buffer = vec![0; 80 * 4096];
    for serial in 0..created {
        let name = serial.to_string();
        let name = FileName::new(name.as_bytes()).unwrap();
        let Some(number) = mount.lookup_child_number(root, name).unwrap() else {
            continue;
        };
        let read = mount
            .read_inode(number, 0, &mut buffer)
            .unwrap_or_else(|error| panic!("{error:?} reading file {serial}"));
        for pair in buffer[..read & !1].chunks(2) {
            assert!(
                pair == [0, 0] || pair == tag(serial),
                "file {serial} reads {pair:?}"
            );
        }
    }
}
