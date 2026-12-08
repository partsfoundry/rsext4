//! `format_with_entropy`: a filesystem's UUID and directory hash seed come from
//! the caller's entropy source, as `mke2fs` draws them, and a source that fails
//! leaves the device as it was.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

use std::{cell::Cell, rc::Rc};

use rsext4::{error::Ext4Result, *};

/// Byte offset of the primary superblock.
const SUPERBLOCK: usize = 1024;
/// `s_uuid`, 16 bytes, within the superblock.
const UUID: usize = 0x68;
/// `s_hash_seed`, four little-endian words, within the superblock.
const HASH_SEED: usize = 0xEC;

struct Memory {
    data: Vec<u8>,
    /// Writes the device has taken, shared so a test can count them after the device is gone.
    writes: Rc<Cell<usize>>,
}

impl Memory {
    fn new() -> Self {
        Self {
            data: vec![0; 64 << 20],
            writes: Rc::new(Cell::new(0)),
        }
    }
}

impl BlockIo for Memory {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(&self.data[start..start + buffer.len()]);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.data[start..start + buffer.len()].copy_from_slice(buffer);
        self.writes.set(self.writes.get() + 1);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (self.data.len() / BLOCK_SIZE) as u64)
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

struct Seconds(Cell<i64>);

impl Clock for Seconds {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.0.get();
        self.0.set(seconds + 1);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

/// Bytes counting up from a starting value, so two sources differ.
struct Counting(u8);

impl EntropySource for Counting {
    fn fill_bytes(&mut self, output: &mut [u8]) -> Ext4Result<()> {
        for byte in output {
            *byte = self.0;
            self.0 = self.0.wrapping_add(1);
        }
        Ok(())
    }
}

fn formatted(start: u8) -> Memory {
    format_with_entropy(
        Memory::new(),
        Seconds(Cell::new(1_700_000_000)),
        &mut Counting(start),
        MkfsOptions::default(),
    )
    .expect("format with entropy")
}

fn uuid(device: &Memory) -> [u8; 16] {
    let at = SUPERBLOCK + UUID;
    device.data[at..at + 16].try_into().unwrap()
}

fn hash_seed(device: &Memory) -> [u8; 16] {
    let at = SUPERBLOCK + HASH_SEED;
    device.data[at..at + 16].try_into().unwrap()
}

/// A version 4 Request for Comments (RFC) 9562 UUID: version nibble 4, variant bits 10.
fn is_random_uuid(bytes: &[u8; 16]) -> bool {
    bytes[6] >> 4 == 4 && bytes[8] >> 6 == 0b10
}

#[test]
fn the_uuid_and_hash_seed_are_drawn_from_the_source() {
    let device = formatted(0x10);

    // The first 16 bytes drawn are the UUID and the next 16 the hash seed, with the version
    // and variant bits set over them.
    let mut expected_uuid: [u8; 16] = core::array::from_fn(|i| 0x10 + i as u8);
    expected_uuid[6] = (expected_uuid[6] & 0x0f) | 0x40;
    expected_uuid[8] = (expected_uuid[8] & 0x3f) | 0x80;
    let mut expected_seed: [u8; 16] = core::array::from_fn(|i| 0x20 + i as u8);
    expected_seed[6] = (expected_seed[6] & 0x0f) | 0x40;
    expected_seed[8] = (expected_seed[8] & 0x3f) | 0x80;

    assert_eq!(uuid(&device), expected_uuid);
    assert_eq!(hash_seed(&device), expected_seed);
    assert!(is_random_uuid(&uuid(&device)));
    assert!(is_random_uuid(&hash_seed(&device)));
}

#[test]
fn two_sources_make_two_identities() {
    let first = formatted(0);
    let second = formatted(0x80);

    assert_ne!(uuid(&first), uuid(&second));
    assert_ne!(hash_seed(&first), hash_seed(&second));
}

#[test]
fn the_fixed_identity_is_unchanged_without_a_source() {
    let device = format(
        Memory::new(),
        Seconds(Cell::new(1_700_000_000)),
        MkfsOptions::default(),
    )
    .expect("format");
    let drawn = formatted(0);

    assert_ne!(uuid(&device), uuid(&drawn));
    assert!(!is_random_uuid(&uuid(&device)));
}

#[test]
fn a_volume_formatted_with_entropy_mounts_and_takes_a_file() {
    let device = formatted(0x33);
    let services = MountServices::new(Seconds(Cell::new(1_800_000_000)), (), NoopObserver);
    let mut filesystem =
        Ext4::mount(device, services, MountOptions::read_write()).expect("mount read-write");
    let root = filesystem.root_inode();
    let context = MutationContext::new(0, 0, 0, 0o022);
    let name = FileName::new(b"made").expect("a valid name");
    let permissions = FilePermissions::new(0o644).expect("valid permissions");

    filesystem
        .create_regular_file(context, root, name, permissions)
        .expect("create a file");
}

/// A source that fails, as `()` does when the runtime has no entropy.
#[test]
fn a_failing_source_writes_nothing() {
    let device = Memory::new();
    let writes = Rc::clone(&device.writes);
    let error = format_with_entropy(
        device,
        Seconds(Cell::new(1_700_000_000)),
        &mut (),
        MkfsOptions::default(),
    )
    .err()
    .expect("a format with no entropy is refused");

    assert_eq!(error.kind(), Ext4ErrorKind::UnsupportedCapability);
    assert_eq!(writes.get(), 0);
}

/// A source of one repeated byte.
struct Repeating(u8);

impl EntropySource for Repeating {
    fn fill_bytes(&mut self, output: &mut [u8]) -> Ext4Result<()> {
        output.fill(self.0);
        Ok(())
    }
}

/// All ones and all zeros drawn still give version nibble exactly 4 and variant bits exactly 10,
/// in the UUID and in the hash seed: the marking clears what it replaces.
#[test]
fn the_version_and_variant_bits_are_exact_whatever_is_drawn() {
    for byte in [0x00, 0xFF] {
        let device = format_with_entropy(
            Memory::new(),
            Seconds(Cell::new(1_700_000_000)),
            &mut Repeating(byte),
            MkfsOptions::default(),
        )
        .expect("format with entropy");
        for identity in [uuid(&device), hash_seed(&device)] {
            assert_eq!(identity[6] >> 4, 4, "version nibble from {byte:#04x}");
            assert_eq!(identity[8] >> 6, 0b10, "variant bits from {byte:#04x}");
            assert_eq!(identity[6] & 0x0f, byte & 0x0f);
            assert_eq!(identity[8] & 0x3f, byte & 0x3f);
        }
    }
}
