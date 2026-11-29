//! Tests that pin the bounds of a prepared file read: the largest request it
//! takes, the blocks it covers, the runs it refuses, how far it merges device
//! reads, and the destination length a completed read needs.

use alloc::{vec, vec::Vec};

use super::*;
use crate::{
    BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId,
    blockdev::MetadataBlockRead,
    dir::get_inode_with_num,
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx, Ext4Inode},
    endian::DiskFormat,
    error::Ext4ErrorKind,
    ext4::BlockMapContext,
    extents_tree::ExtentNode,
    mkfile, mkfs,
    runtime::Clock,
    superblock::Ext4Superblock,
    write_file,
};

struct MemoryDevice {
    bytes: Vec<u8>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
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

fn mounted() -> (Device, Ext4FileSystem) {
    let device = MemoryDevice {
        bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
    };
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut journal).expect("mkfs");
    let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
    (journal, filesystem)
}

fn number(fs: &mut Ext4FileSystem, dev: &mut Device, path: &str) -> InodeNumber {
    get_inode_with_num(fs, dev, path)
        .expect("lookup")
        .expect("present")
        .0
}

const BLOCK: u64 = BLOCK_SIZE as u64;

/// A mounted filesystem with "/f" holding `blocks` blocks, block n filled
/// with the byte n + 1.
fn written(blocks: u8) -> (Device, Ext4FileSystem, InodeNumber) {
    let (mut dev, mut fs) = mounted();
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    let mut data = Vec::new();
    for block in 0..blocks {
        data.extend(core::iter::repeat_n(block + 1, BLOCK_SIZE));
    }
    write_file(&mut dev, &mut fs, "/f", 0, &data).expect("write");
    let file = number(&mut fs, &mut dev, "/f");
    (dev, fs, file)
}

fn prepared(blocks: u8, range: Range<u64>) -> Ext4Result<Option<PreparedFileRead>> {
    let (mut dev, mut fs, file) = written(blocks);
    PreparedFileRead::prepare(&mut fs, &mut dev, file, range)
}

#[test]
fn a_request_of_exactly_the_largest_read_is_prepared() {
    let plan = prepared(2, 0..MAX_READ_BYTES as u64)
        .expect("prepare")
        .expect("a request of the largest size is taken");
    assert_eq!(plan.data.valid, 0..2 * BLOCK_SIZE);
}

#[test]
fn a_request_one_byte_past_the_largest_read_is_left_to_the_serialized_path() {
    assert!(
        prepared(2, 0..MAX_READ_BYTES as u64 + 1)
            .expect("prepare")
            .is_none()
    );
}

#[test]
fn a_read_that_ends_on_a_block_boundary_covers_only_the_blocks_it_touches() {
    let plan = prepared(3, BLOCK..3 * BLOCK)
        .expect("prepare")
        .expect("plan");
    assert_eq!(plan.data.bytes.len(), 2 * BLOCK_SIZE);
    assert_eq!(plan.data.valid, 0..2 * BLOCK_SIZE);
}

#[test]
fn a_read_from_the_middle_of_one_extent_is_not_refused() {
    let plan = prepared(6, 2 * BLOCK..6 * BLOCK)
        .expect("a run inside the range is accepted")
        .expect("plan");
    assert_eq!(plan.data.valid, 0..4 * BLOCK_SIZE);
}

#[test]
fn a_completed_read_copies_into_a_destination_of_exactly_its_length() {
    let completed = CompletedFileRead {
        inode: InodeNumber::new(12).unwrap(),
        bytes: vec![5; 8],
        valid: 2..6,
    };
    let mut exact = [0; 4];
    assert_eq!(completed.copy_to(&mut exact).unwrap(), 4);
    assert_eq!(exact, [5; 4]);
    let mut longer = [0; 6];
    assert_eq!(completed.copy_to(&mut longer).unwrap(), 4);
    assert_eq!(longer, [5, 5, 5, 5, 0, 0]);
    let mut shorter = [0; 3];
    assert_eq!(
        completed.copy_to(&mut shorter).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
}

#[test]
fn a_read_of_a_directory_is_left_to_the_serialized_path() {
    let (mut dev, mut fs) = mounted();
    let root = number(&mut fs, &mut dev, "/");
    assert!(
        PreparedFileRead::prepare(&mut fs, &mut dev, root, 0..16)
            .expect("prepare")
            .is_none()
    );
}

#[test]
fn completing_a_read_needs_a_destination_of_at_least_its_length() {
    let (mut dev, mut fs, file) = written(1);
    let completed = CompletedFileRead {
        inode: file,
        bytes: vec![1; 30],
        valid: 10..20,
    };
    let mut exact = [0; 10];
    assert_eq!(
        completed.complete(&mut fs, &mut dev, &mut exact).unwrap(),
        10
    );
    assert_eq!(exact, [1; 10]);
    let mut longer = [0; 12];
    assert_eq!(
        completed.complete(&mut fs, &mut dev, &mut longer).unwrap(),
        10
    );
    assert_eq!(longer, [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0]);
    let mut shorter = [0; 9];
    assert_eq!(
        completed
            .complete(&mut fs, &mut dev, &mut shorter)
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::InvalidInput
    );
}

/// A reader that serves extent leaf blocks from a list and reports every
/// data block as missing from the cache, so each one becomes a device read.
struct UncachedReader {
    leaves: Vec<(u64, Vec<u8>)>,
}

impl MetadataBlockRead for UncachedReader {
    fn total_blocks(&self) -> u64 {
        16 * 1024
    }

    fn with_block<T>(
        &mut self,
        block: AbsoluteBN,
        inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        let bytes = self
            .leaves
            .iter()
            .find(|(number, _)| *number == block.raw())
            .map(|(_, bytes)| bytes.as_slice())
            .ok_or_else(Ext4Error::io)?;
        inspect(bytes)
    }
}

impl FileBlockRead for UncachedReader {
    fn data_images(
        &mut self,
        _physical: AbsoluteBN,
        count: u32,
    ) -> Ext4Result<Vec<Option<Arc<Vec<u8>>>>> {
        Ok(vec![None; count as usize])
    }
}

fn leaf_block(extents: &[Ext4Extent]) -> Vec<u8> {
    let mut bytes = vec![0u8; BLOCK_SIZE];
    let entry_size = Ext4Extent::disk_size();
    Ext4ExtentHeader {
        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
        eh_entries: extents.len() as u16,
        eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size()) / entry_size) as u16,
        eh_depth: 0,
        eh_generation: 0,
    }
    .to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
    for (slot, extent) in extents.iter().enumerate() {
        let start = Ext4ExtentHeader::disk_size() + slot * entry_size;
        extent.to_disk_bytes(&mut bytes[start..start + entry_size]);
    }
    bytes
}

/// Prepares `range` of a regular file of `size` bytes whose extent tree root
/// is `root`, on the geometry of a fresh filesystem without metadata
/// checksums, so hand-built leaf blocks need no checksum.
fn prepare_with_root(
    root: &ExtentNode,
    reader: &mut UncachedReader,
    size: u64,
    range: Range<u64>,
) -> Ext4Result<Option<PreparedFileRead>> {
    let (mut dev, mut fs, file) = written(1);
    let mut inode: Ext4Inode = fs.get_inode_by_num(&mut dev, file).unwrap();
    ExtentTree::new(&mut inode, BLOCK_SIZE)
        .store_root_to_inode(root)
        .unwrap();
    inode.set_size(size);
    let mut superblock = fs.superblock;
    superblock.s_feature_ro_compat &= !Ext4Superblock::EXT4_FEATURE_RO_COMPAT_METADATA_CSUM;
    PreparedFileRead::prepare_with_reader(
        FileReadMapping {
            number: file,
            inode,
            context: BlockMapContext {
                superblock: &superblock,
                system_zones: &fs.system_zones,
            },
        },
        reader,
        range,
    )
}

#[test]
fn leaves_whose_extents_overlap_are_refused() {
    let mut reader = UncachedReader {
        leaves: vec![
            (9000, leaf_block(&[Ext4Extent::new(0, 10000, 4)])),
            (9001, leaf_block(&[Ext4Extent::new(2, 11000, 4)])),
        ],
    };
    let root = ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 2,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: [(0, 9000u32), (2, 9001)]
            .iter()
            .map(|&(key, block)| Ext4ExtentIdx {
                ei_block: key,
                ei_leaf_lo: block,
                ei_leaf_hi: 0,
                ei_unused: 0,
            })
            .collect(),
    };
    let error = prepare_with_root(&root, &mut reader, 6 * BLOCK, 0..6 * BLOCK)
        .expect_err("the second leaf maps blocks the first one maps");
    assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
}

#[test]
fn one_device_read_grows_to_the_largest_read_and_no_further() {
    let blocks = (MAX_READ_BYTES / BLOCK_SIZE) as u16 + 1;
    let root = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries: vec![Ext4Extent::new(0, 10000, blocks)],
    };
    let mut reader = UncachedReader { leaves: Vec::new() };
    // One byte into the first block, so the request of the largest size
    // touches one block more than the largest read holds.
    let plan = prepare_with_root(
        &root,
        &mut reader,
        u64::from(blocks) * BLOCK,
        1..1 + MAX_READ_BYTES as u64,
    )
    .expect("prepare")
    .expect("plan");
    let spans: Vec<_> = plan
        .reads
        .iter()
        .map(|span| (span.physical.raw(), span.destination.clone()))
        .collect();
    assert_eq!(
        spans,
        [
            (10000, 0..MAX_READ_BYTES),
            (
                10000 + u64::from(blocks) - 1,
                MAX_READ_BYTES..MAX_READ_BYTES + BLOCK_SIZE
            ),
        ]
    );
}
