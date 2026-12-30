//! Power loss at every commit of a tree removal and of a legacy write.
//!
//! Each case records what an operation writes to the device and mounts the
//! device as it stood before and after every commit record, as after a power
//! loss. The operation ends with a commit that does not write the metadata
//! caches back first, as a full log or another operation would make one.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::cell::{Cell, RefCell};

use super::{
    pending_shrink::{fail_sector, install_journal, power_loss},
    *,
};
use crate::{
    Ext4ErrorKind,
    blockgroup_description::Ext4GroupDesc,
    bmalloc::{AbsoluteBN, BGIndex},
    cache::bitmap::CacheKey,
    disknode::Ext4Inode,
    entries::DirEntryIterator,
    extents_tree::ExtentTree,
    jbd2::jbdstruct::JBD2_MAGIC,
};

const BLOCK: u64 = 4096;
const FIRST_FREE_INODE: u32 = 11;
/// Just large enough to release an inode, so a tree removal commits often.
const SMALL_JOURNAL_BLOCKS: u32 = 96;
const COMMIT_RECORD: u32 = 2;

struct DeviceWrite {
    sector: u64,
    bytes: Vec<u8>,
    /// How many device flushes completed before this write.
    flushes: usize,
}

impl DeviceWrite {
    fn apply(&self, image: &mut [u8]) {
        let start = self.sector as usize * 512;
        image[start..start + self.bytes.len()].copy_from_slice(&self.bytes);
    }
}

std::thread_local! {
    static WRITES: RefCell<Option<Vec<DeviceWrite>>> = const { RefCell::new(None) };
    static FLUSHES: Cell<usize> = const { Cell::new(0) };
}

/// Counts the device flushes that separate the recorded writes.
pub(super) fn record_flush() {
    FLUSHES.set(FLUSHES.get() + 1);
}

/// Keeps the bytes of every device write while a test records them.
pub(super) fn record_write(sector: SectorId, buffer: &[u8]) {
    WRITES.with_borrow_mut(|writes| {
        if let Some(writes) = writes {
            writes.push(DeviceWrite {
                sector: sector.raw(),
                bytes: buffer.to_vec(),
                flushes: FLUSHES.get(),
            });
        }
    });
}

fn is_commit_record(bytes: &[u8]) -> bool {
    bytes.len() as u64 == BLOCK
        && bytes[..4] == JBD2_MAGIC.to_be_bytes()
        && bytes[4..8] == COMMIT_RECORD.to_be_bytes()
}

/// Runs `operation`, commits, and mounts the device as it stood before and
/// after each commit record. Returns how many commits there were.
pub(super) fn cut_at_every_commit<T>(
    mount: &mut TestMount,
    operation: impl FnOnce(&mut TestMount) -> T,
    mut check: impl FnMut(&mut TestMount),
) -> (T, usize) {
    let baseline = {
        let mut baseline = power_loss(mount);
        Baseline::of(&mut baseline)
    };
    let mut image = device_image(mount);
    WRITES.with_borrow_mut(|writes| *writes = Some(Vec::new()));
    let value = operation(mount);
    mount.device.commit().unwrap();
    let writes = WRITES.take().unwrap();

    let mut commits = 0;
    let mut check_cut = |image: &[u8]| {
        let mut cut = mount_image(image.to_vec());
        baseline.assert_agrees(&mut cut);
        check(&mut cut);
    };
    for write in &writes {
        let commit = is_commit_record(&write.bytes);
        if commit {
            check_cut(&image);
            commits += 1;
        }
        write.apply(&mut image);
        if commit {
            check_cut(&image);
        }
    }
    check_cut(&image);
    (value, commits)
}

/// Runs `operation` and returns the first sector of each device write it made.
pub(super) fn written_sectors(operation: impl FnOnce()) -> Vec<u64> {
    WRITES.set(Some(Vec::new()));
    operation();
    let writes = WRITES.take().unwrap();
    writes.iter().map(|write| write.sector).collect()
}

/// Runs `operation` and mounts what a power loss at each of its device writes
/// can leave: every write so far, as on a disk that writes through, and those
/// writes without any one that no flush covers yet, as on a disk with a
/// volatile cache. Returns how many writes there were.
pub(super) fn cut_at_every_write(
    mount: &mut TestMount,
    operation: impl FnOnce(&mut TestMount),
    mut check: impl FnMut(&mut TestMount),
) -> usize {
    let mut durable = device_image(mount);
    WRITES.set(Some(Vec::new()));
    operation(mount);
    let writes = WRITES.take().unwrap();

    check(&mut mount_image(durable.clone()));
    let mut flushed = 0;
    for (last, write) in writes.iter().enumerate() {
        while writes[flushed].flushes < write.flushes {
            writes[flushed].apply(&mut durable);
            flushed += 1;
        }
        // Skipping `last` itself would repeat an earlier cut, so that index
        // stands for the cut that lost nothing.
        for lost in flushed..=last {
            let mut image = durable.clone();
            for (index, unflushed) in writes[flushed..=last].iter().enumerate() {
                if flushed + index != lost || lost == last {
                    unflushed.apply(&mut image);
                }
            }
            check(&mut mount_image(image));
        }
    }
    writes.len()
}

/// The bytes the device holds.
pub(super) fn device_image(mount: &mut TestMount) -> Vec<u8> {
    let blocks = mount.device.total_blocks();
    let mut image = alloc::vec![0; (blocks * BLOCK) as usize];
    mount
        .device
        .read_blocks_uncached(&mut image, AbsoluteBN::new(0), blocks as u32)
        .unwrap();
    image
}

pub(super) fn mount_image(image: Vec<u8>) -> TestMount {
    Ext4::mount(
        MemoryDevice {
            bytes: Arc::new(Mutex::new(image)),
        },
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}

/// What every state of the filesystem uses besides its files.
struct Baseline {
    system_blocks: BTreeSet<u64>,
}

impl Baseline {
    fn of(mount: &mut TestMount) -> Self {
        let mut system_blocks = used_blocks(mount);
        for block in Namespace::read(mount).blocks {
            assert!(system_blocks.remove(&block));
        }
        Self { system_blocks }
    }

    /// The names, the links, the inodes, the bitmaps, the descriptors and the
    /// superblock agree, and no block is leaked or used twice.
    fn assert_agrees(&self, mount: &mut TestMount) {
        let namespace = Namespace::read(mount);
        for (&number, &links) in &namespace.links {
            let inode = inode(mount, number);
            assert_eq!(u32::from(inode.i_links_count), links, "links of {number}");
        }
        let expected: BTreeSet<u64> = self
            .system_blocks
            .union(&namespace.blocks)
            .copied()
            .collect();
        assert!(self.system_blocks.is_disjoint(&namespace.blocks));
        let used = used_blocks(mount);
        assert_eq!(
            used.difference(&expected).collect::<Vec<_>>(),
            Vec::<&u64>::new(),
            "leaked blocks"
        );
        assert_eq!(
            expected.difference(&used).collect::<Vec<_>>(),
            Vec::<&u64>::new(),
            "free blocks in use"
        );
        let inodes: BTreeSet<u32> = used_inodes(mount)
            .into_iter()
            .filter(|number| *number >= FIRST_FREE_INODE)
            .collect();
        let reachable: BTreeSet<u32> = namespace
            .links
            .keys()
            .map(|number| number.raw())
            .filter(|number| *number >= FIRST_FREE_INODE)
            .collect();
        assert_eq!(inodes, reachable);
        let directories: u32 = mount
            .filesystem
            .group_descs
            .iter()
            .map(Ext4GroupDesc::used_dirs_count)
            .sum();
        assert_eq!(directories, namespace.directories);
        assert_counters_agree(mount);
    }
}

/// Everything that names reach from the root directory.
#[derive(Default)]
struct Namespace {
    links: BTreeMap<InodeNumber, u32>,
    blocks: BTreeSet<u64>,
    directories: u32,
}

impl Namespace {
    fn read(mount: &mut TestMount) -> Self {
        let mut namespace = Self::default();
        let root = mount.root_inode();
        namespace.links.insert(root, 0);
        let mut pending = alloc::vec![root];
        while let Some(number) = pending.pop() {
            namespace.add_blocks(mount, number);
            if !inode(mount, number).is_dir() {
                continue;
            }
            namespace.directories += 1;
            for target in entries(mount, number) {
                let links = namespace.links.entry(target).or_insert_with(|| {
                    pending.push(target);
                    0
                });
                *links += 1;
            }
        }
        namespace
    }

    fn add_blocks(&mut self, mount: &mut TestMount, number: InodeNumber) {
        let mut inode = inode(mount, number);
        let (fs, device) = (&mut mount.filesystem, &mut mount.device);
        let mut blocks: Vec<u64> = if inode.uses_extents() {
            let nodes = ExtentTree::with_filesystem(&mut inode, fs, number)
                .external_node_blocks(device)
                .unwrap();
            crate::loopfile::resolve_inode_blocks(fs, device, number, &mut inode)
                .unwrap()
                .into_values()
                .chain(nodes)
                .map(AbsoluteBN::raw)
                .collect()
        } else {
            let owned = crate::indirect::collect_legacy_inode_ownership(fs, device, number, &inode)
                .unwrap();
            owned
                .data_blocks
                .into_iter()
                .chain(owned.metadata_blocks)
                .map(AbsoluteBN::raw)
                .collect()
        };
        if inode.file_acl() != 0 {
            blocks.push(inode.file_acl());
        }
        assert_eq!(
            inode.blocks_count(BLOCK as u32, true),
            blocks.len() as u64 * (BLOCK / 512),
            "i_blocks of {number}"
        );
        for block in blocks {
            assert!(self.blocks.insert(block), "block {block} used twice");
        }
    }
}

fn inode(mount: &mut TestMount, number: InodeNumber) -> Ext4Inode {
    mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap()
}

/// The inodes that the entries of a directory name, `.` and `..` included.
fn entries(mount: &mut TestMount, number: InodeNumber) -> Vec<InodeNumber> {
    let mut directory = inode(mount, number);
    let (fs, device) = (&mut mount.filesystem, &mut mount.device);
    let blocks = crate::loopfile::resolve_inode_blocks(fs, device, number, &mut directory).unwrap();
    let mut targets = Vec::new();
    for block in blocks.into_values() {
        let cached = fs.datablock_cache.get_or_load(device, block).unwrap();
        targets.extend(
            DirEntryIterator::new(&cached.data)
                .map(|(entry, _)| InodeNumber::new(entry.inode).unwrap()),
        );
    }
    targets
}

fn bitmap(mount: &mut TestMount, key: CacheKey, block: u64) -> Vec<u8> {
    mount
        .filesystem
        .bitmap_cache
        .get_or_load(&mut mount.device, key, AbsoluteBN::new(block))
        .unwrap()
        .data
        .to_vec()
}

fn set_bits(bitmap: &[u8], count: u32) -> Vec<u32> {
    (0..count)
        .filter(|bit| bitmap[*bit as usize / 8] & (1 << (bit % 8)) != 0)
        .collect()
}

fn used_blocks(mount: &mut TestMount) -> BTreeSet<u64> {
    let mut used = BTreeSet::new();
    let blocks = mount.device.total_blocks();
    let per_group = mount.filesystem.superblock.s_blocks_per_group;
    for index in 0..mount.filesystem.group_count {
        let group = BGIndex::new(index);
        let block = mount.filesystem.group_descs[index as usize].block_bitmap();
        let bitmap = bitmap(mount, CacheKey::new_block(group), block);
        let start = u64::from(index) * u64::from(per_group);
        used.extend(
            set_bits(&bitmap, per_group)
                .into_iter()
                .map(|bit| start + u64::from(bit))
                .filter(|block| *block < blocks),
        );
    }
    used
}

fn used_inodes(mount: &mut TestMount) -> BTreeSet<u32> {
    let mut used = BTreeSet::new();
    let per_group = mount.filesystem.superblock.s_inodes_per_group;
    for index in 0..mount.filesystem.group_count {
        let group = BGIndex::new(index);
        let descriptor = mount.filesystem.group_descs[index as usize];
        if descriptor.is_inode_bitmap_uninit() {
            continue;
        }
        let bitmap = bitmap(mount, CacheKey::new_inode(group), descriptor.inode_bitmap());
        let bits = set_bits(&bitmap, per_group);
        assert_eq!(
            descriptor.free_inodes_count(),
            per_group - bits.len() as u32,
            "group {index}"
        );
        used.extend(bits.into_iter().map(|bit| index * per_group + bit + 1));
    }
    used
}

fn assert_counters_agree(mount: &mut TestMount) {
    for index in 0..mount.filesystem.group_count {
        let group = BGIndex::new(index);
        let descriptor = mount.filesystem.group_descs[index as usize];
        let bitmap = bitmap(mount, CacheKey::new_block(group), descriptor.block_bitmap());
        let free: u32 = bitmap.iter().map(|byte| byte.count_zeros()).sum();
        assert_eq!(descriptor.free_blocks_count(), free, "group {index}");
    }
    let descriptors = &mount.filesystem.group_descs;
    let blocks: u64 = descriptors
        .iter()
        .map(|group| u64::from(group.free_blocks_count()))
        .sum();
    let inodes: u32 = descriptors
        .iter()
        .map(Ext4GroupDesc::free_inodes_count)
        .sum();
    let superblock = &mount.filesystem.superblock;
    assert_eq!(superblock.free_blocks_count(), blocks);
    assert_eq!(superblock.s_free_inodes_count, inodes);
}

fn name(bytes: &[u8]) -> FileName<'_> {
    FileName::new(bytes).unwrap()
}

fn make_file(mount: &mut TestMount, parent: InodeNumber, bytes: &[u8], blocks: u64) -> InodeNumber {
    let number = mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            parent,
            name(bytes),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    if blocks != 0 {
        mount
            .write_inode(number, 0, &alloc::vec![7; (blocks * BLOCK) as usize])
            .unwrap();
    }
    number
}

fn make_directory(mount: &mut TestMount, parent: InodeNumber, bytes: &[u8]) -> InodeNumber {
    mount
        .create_directory(
            MutationContext::new(0, 0, 0, 0),
            parent,
            name(bytes),
            FilePermissions::new(0o700).unwrap(),
        )
        .unwrap()
        .number
}

fn make_legacy(mount: &mut TestMount, number: InodeNumber) {
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
            inode.i_block.fill(0);
        })
        .unwrap();
}

fn lookup(mount: &mut TestMount, path: &str) -> Option<InodeNumber> {
    crate::dir::get_inode_with_num(&mut mount.filesystem, &mut mount.device, path)
        .unwrap()
        .map(|(number, _)| number)
}

fn delete_tree(mount: &mut TestMount) -> Ext4Result<()> {
    crate::delete_dir(&mut mount.filesystem, &mut mount.device, "/tree")
}

/// A tree beside another directory, so that the count of links of the parent
/// of the tree is above the two of a directory with no subdirectory.
fn mount_with_tree() -> TestMount {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let root = mount.root_inode();
    make_directory(&mut mount, root, b"beside");
    let tree = make_directory(&mut mount, root, b"tree");
    make_file(&mut mount, tree, b"file", 2);
    let legacy = make_file(&mut mount, tree, b"legacy", 0);
    make_legacy(&mut mount, legacy);
    mount
        .write_inode(legacy, 11 * BLOCK, &[7; 3 * BLOCK as usize])
        .unwrap();
    make_file(&mut mount, tree, b"empty", 0);
    make_file(&mut mount, tree, b"not \xff UTF-8", 1);
    let attributes = make_file(&mut mount, tree, b"attributes", 0);
    mount
        .set_xattr(
            attributes,
            XattrNamespace::User,
            b"name",
            &[7; 1000],
            XattrSetMode::Create,
        )
        .unwrap();
    assert_ne!(inode(&mut mount, attributes).file_acl(), 0);
    for child in [&b"first"[..], b"second"] {
        let child = make_directory(&mut mount, tree, child);
        make_file(&mut mount, child, b"file", 1);
        make_directory(&mut mount, child, b"deep");
    }
    mount.sync().unwrap();
    mount
}

#[test]
fn a_tree_removal_cut_at_any_commit_leaves_a_valid_image() {
    let mut mount = mount_with_tree();
    let (result, commits) = cut_at_every_commit(&mut mount, delete_tree, |_| {});
    result.unwrap();
    assert!(commits >= 1);
    assert_eq!(lookup(&mut mount, "/tree"), None);
}

#[test]
fn a_tree_removal_in_a_small_log_cut_at_any_commit_leaves_a_valid_image() {
    let mut mount = mount_with_tree();
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    let (result, commits) = cut_at_every_commit(&mut mount, delete_tree, |_| {});
    result.unwrap();
    assert!(commits > 2, "{commits}");
}

/// A file with a name outside the tree loses only the names inside it.
#[test]
fn a_tree_removal_keeps_a_file_that_has_another_name() {
    let mut mount = mount_with_tree();
    let root = mount.root_inode();
    let file = make_file(&mut mount, root, b"kept", 1);
    let tree = lookup(&mut mount, "/tree").unwrap();
    for link in [&b"one"[..], b"two"] {
        mount.hard_link(file, tree, name(link)).unwrap();
    }
    mount.sync().unwrap();
    let (result, _) = cut_at_every_commit(&mut mount, delete_tree, |cut| {
        assert!(inode(cut, file).i_links_count >= 1);
    });
    result.unwrap();
    assert_eq!(inode(&mut mount, file).i_links_count, 1);
    assert_no_stale_data(&mut mount, file, &[7]);
}

#[test]
fn a_tree_removal_takes_a_path_without_a_slash() {
    let mut mount = mount_with_tree();
    crate::delete_dir(&mut mount.filesystem, &mut mount.device, "tree").unwrap();
    assert_eq!(lookup(&mut mount, "/tree"), None);
    assert!(lookup(&mut mount, "/beside").is_some());
    let error = crate::delete_dir(&mut mount.filesystem, &mut mount.device, "").unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
    assert!(lookup(&mut mount, "/beside").is_some());
}

/// A directory cannot be removed by its own name or that of its parent, and
/// nothing is removed before the refusal.
#[test]
fn a_tree_removal_refuses_a_reserved_name() {
    let mut mount = mount_with_tree();
    let before = Namespace::read(&mut mount).links;
    for path in ["/tree/.", "/tree/..", "/..", "."] {
        let error = crate::delete_dir(&mut mount.filesystem, &mut mount.device, path).unwrap_err();
        assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput, "{path}");
        assert_eq!(Namespace::read(&mut mount).links, before, "{path}");
    }
}

/// A tree removal follows names, so a directory that it meets twice is
/// damage, not another directory to empty.
#[test]
fn a_tree_removal_refuses_a_directory_cycle() {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let root = mount.root_inode();
    let tree = make_directory(&mut mount, root, b"tree");
    let child = make_directory(&mut mount, tree, b"child");
    let deep = make_directory(&mut mount, child, b"deep");
    let mut directory = inode(&mut mount, child);
    let (fs, device) = (&mut mount.filesystem, &mut mount.device);
    let block = crate::loopfile::resolve_inode_block(fs, device, child, &mut directory, 0)
        .unwrap()
        .unwrap();
    fs.datablock_cache
        .modify(device, block, |bytes| {
            let name = bytes.windows(4).position(|name| name == b"deep").unwrap();
            let entry = name - 8;
            assert_eq!(bytes[entry..entry + 4], deep.raw().to_le_bytes());
            bytes[entry..entry + 4].copy_from_slice(&tree.raw().to_le_bytes());
        })
        .unwrap();
    assert_eq!(
        delete_tree(&mut mount).unwrap_err().kind(),
        Ext4ErrorKind::Corrupted
    );
}

/// Writes at the direct, single, double and triple indirect levels.
const LEGACY_OFFSETS: [u64; 4] = [
    0,
    12 * BLOCK,
    (12 + 1024) * BLOCK,
    (12 + 1024 + 1024 * 1024) * BLOCK,
];

fn mount_with_legacy_file() -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let root = mount.root_inode();
    let number = make_file(&mut mount, root, b"legacy", 0);
    make_legacy(&mut mount, number);
    mount.sync().unwrap();
    (mount, number)
}

/// A write into pointer blocks that a commit already published.
#[test]
fn a_legacy_write_into_published_pointer_blocks_leaves_a_valid_image() {
    for (offset, publish_descriptor) in LEGACY_OFFSETS
        .into_iter()
        .flat_map(|offset| [(offset, false), (offset, true)])
    {
        let (mut mount, number) = mount_with_legacy_file();
        mount
            .write_inode(number, offset, &[7; BLOCK as usize])
            .unwrap();
        mount.sync().unwrap();
        dirty_free_blocks(&mut mount);
        let root = mount.root_inode();
        let (result, commits) = cut_at_every_commit(
            &mut mount,
            |mount| {
                let written = mount.write_inode(number, offset + BLOCK, &[7; 3 * BLOCK as usize]);
                if publish_descriptor {
                    // A new inode publishes the descriptor of its group.
                    make_file(mount, root, b"later", 0);
                }
                written
            },
            |cut| assert_no_stale_data(cut, number, &[0, 7]),
        );
        result.unwrap();
        assert!(commits >= 1);
    }
}

/// Every block below the size of the file holds the byte that the test wrote
/// or is a hole that reads as zeros.
fn assert_no_stale_data(mount: &mut TestMount, number: InodeNumber, allowed: &[u8]) {
    let size = inode(mount, number).size();
    let mut bytes = alloc::vec![0; BLOCK as usize];
    let last = size.div_ceil(BLOCK);
    for block in last.saturating_sub(200)..last {
        let read = mount.read_inode(number, block * BLOCK, &mut bytes).unwrap();
        assert!(
            bytes[..read].iter().all(|byte| allowed.contains(byte)),
            "block {block}"
        );
    }
}

/// Fills the free blocks with bytes that no file may show.
pub(super) fn dirty_free_blocks(mount: &mut TestMount) {
    let used = used_blocks(mount);
    for block in (0..mount.device.total_blocks()).filter(|block| !used.contains(block)) {
        mount
            .device
            .write_blocks(&[0xee; BLOCK as usize], AbsoluteBN::new(block), 1, false)
            .unwrap();
    }
}

#[test]
fn a_legacy_write_cut_at_any_commit_leaves_a_valid_image() {
    for offset in LEGACY_OFFSETS {
        let (mut mount, number) = mount_with_legacy_file();
        dirty_free_blocks(&mut mount);
        let (result, commits) = cut_at_every_commit(
            &mut mount,
            |mount| mount.write_inode(number, offset + 10, &[7; 2 * BLOCK as usize]),
            |cut| assert_no_stale_data(cut, number, &[0, 7]),
        );
        result.unwrap();
        assert!(commits >= 1);
        assert_eq!(inode(&mut mount, number).size(), offset + 10 + 2 * BLOCK);
    }
}

/// Holds the credits of three pointer blocks of a legacy write.
const LEGACY_JOURNAL_BLOCKS: u32 = 30;

#[test]
fn a_legacy_write_of_several_handles_cut_at_any_commit_leaves_a_valid_image() {
    let (mut mount, number) = mount_with_legacy_file();
    dirty_free_blocks(&mut mount);
    install_journal(&mut mount, LEGACY_JOURNAL_BLOCKS);
    let data = alloc::vec![7; 5000 * BLOCK as usize];
    let mut sizes = BTreeSet::new();
    let (result, commits) = cut_at_every_commit(
        &mut mount,
        |mount| mount.write_inode(number, 5 * BLOCK, &data),
        |cut| {
            sizes.insert(inode(cut, number).size());
            assert_no_stale_data(cut, number, &[0, 7]);
        },
    );
    result.unwrap();
    assert!(commits > 1, "{commits}");
    assert!(sizes.len() > 2, "{sizes:?}");
    assert_eq!(inode(&mut mount, number).size(), 5005 * BLOCK);
    assert_no_stale_data(&mut mount, number, &[0, 7]);
}

#[test]
fn a_legacy_write_that_fails_after_a_handle_keeps_a_valid_beginning() {
    let (mut mount, number) = mount_with_legacy_file();
    install_journal(&mut mount, LEGACY_JOURNAL_BLOCKS);
    leave_free_blocks(&mut mount, 3000);
    let data = alloc::vec![7; 5000 * BLOCK as usize];
    let (result, _) = cut_at_every_commit(
        &mut mount,
        |mount| mount.write_inode(number, 0, &data),
        |cut| assert_no_stale_data(cut, number, &[7]),
    );
    assert_eq!(result.unwrap_err().kind(), Ext4ErrorKind::NoSpace);
    let size = inode(&mut mount, number).size();
    assert!(size > 0 && size < 3000 * BLOCK, "{size}");
    assert_no_stale_data(&mut mount, number, &[7]);
    mount.sync().unwrap();
    Baseline::of(&mut power_loss(&mut mount)).assert_agrees(&mut mount);
}

/// The credits of a legacy write beside its pointer blocks, on one group.
const CREDITS_BESIDE_POINTER_BLOCKS: usize = 5;

#[test]
fn a_legacy_write_that_needs_every_credit_is_one_step() {
    let (mut mount, number) = mount_with_legacy_file();
    install_journal(&mut mount, LEGACY_JOURNAL_BLOCKS);
    let limit = mount.device.transaction_credit_limit().unwrap().unwrap();
    // One pointer block is the double indirect block.
    let leaves = limit - CREDITS_BESIDE_POINTER_BLOCKS - 1;
    let data = alloc::vec![7; leaves * 1024 * BLOCK as usize];
    let mut sizes = BTreeSet::new();
    let (result, _) = cut_at_every_commit(
        &mut mount,
        |mount| mount.write_inode(number, (12 + 1024) * BLOCK, &data),
        |cut| {
            sizes.insert(inode(cut, number).size());
        },
    );
    result.unwrap();
    let end = (12 + 1024) * BLOCK + data.len() as u64;
    assert_eq!(sizes, BTreeSet::from([0, end]));
}

#[test]
fn a_legacy_write_of_a_block_that_fits_no_handle_is_refused() {
    let (mut mount, number) = mount_with_legacy_file();
    install_journal(&mut mount, 18);
    let limit = mount.device.transaction_credit_limit().unwrap().unwrap();
    assert!(limit < CREDITS_BESIDE_POINTER_BLOCKS + 3, "{limit}");
    let error = mount
        .write_inode(number, LEGACY_OFFSETS[3], &[7])
        .unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    assert_eq!(inode(&mut mount, number).size(), 0);
}

/// The last block of the double indirect tree and the first of the triple
/// need five pointer blocks together, and no more than three apart.
#[test]
fn a_legacy_write_of_two_blocks_that_fit_no_handle_together_is_two_steps() {
    let (mut mount, number) = mount_with_legacy_file();
    install_journal(&mut mount, LEGACY_JOURNAL_BLOCKS);
    let boundary = (12 + 1024 + 1024 * 1024) * BLOCK;
    let mut sizes = BTreeSet::new();
    let (result, _) = cut_at_every_commit(
        &mut mount,
        |mount| mount.write_inode(number, boundary - BLOCK, &[7; 2 * BLOCK as usize]),
        |cut| {
            sizes.insert(inode(cut, number).size());
        },
    );
    result.unwrap();
    assert_eq!(sizes, BTreeSet::from([0, boundary, boundary + BLOCK]));
}

/// One block is in one group, however many groups there are.
#[test]
fn a_legacy_write_reserves_no_group_beyond_its_blocks() {
    let (mut mount, number) = mount_with_legacy_file();
    install_journal(&mut mount, LEGACY_JOURNAL_BLOCKS);
    let groups = mount.filesystem.group_count;
    mount.filesystem.group_count = 8;
    let result = mount.write_inode(number, 5 * BLOCK, &[7]);
    mount.filesystem.group_count = groups;
    result.unwrap();
    assert_eq!(inode(&mut mount, number).size(), 5 * BLOCK + 1);
}

#[test]
fn a_legacy_write_of_whole_contiguous_blocks_is_one_device_write() {
    let (mut mount, number) = mount_with_legacy_file();
    let data = alloc::vec![7; 8 * BLOCK as usize];
    WRITES.set(Some(Vec::new()));
    let result = mount.write_inode(number, 2 * BLOCK, &data);
    let writes = WRITES.take().unwrap();
    result.unwrap();
    let data_writes: Vec<usize> = writes
        .iter()
        .filter(|write| write.bytes.iter().all(|byte| *byte == 7))
        .map(|write| write.bytes.len())
        .collect();
    assert_eq!(data_writes, [data.len()]);
}

/// A failed device write inside the handle: the data of a new block.
#[test]
fn a_legacy_write_whose_data_fails_changes_no_metadata() {
    let (mut mount, number) = mount_with_legacy_file();
    let free = mount.filesystem.superblock.free_blocks_count();
    let sector = {
        let mut probe = power_loss(&mut mount);
        probe
            .write_inode(number, 2 * BLOCK, &[7; BLOCK as usize])
            .unwrap();
        u64::from(inode(&mut probe, number).i_block[2]) * (BLOCK / 512)
    };
    let before = inode(&mut mount, number);
    let (result, _) = cut_at_every_commit(
        &mut mount,
        |mount| {
            fail_sector(sector);
            mount.write_inode(number, 2 * BLOCK, &[7; BLOCK as usize])
        },
        |cut| assert_eq!(inode(cut, number).size(), 0),
    );
    assert_eq!(result.unwrap_err().kind(), Ext4ErrorKind::Io);
    assert_eq!(inode(&mut mount, number).i_block, before.i_block);
    assert_eq!(mount.filesystem.superblock.free_blocks_count(), free);
    mount
        .write_inode(number, 2 * BLOCK, &[7; BLOCK as usize])
        .unwrap();
    assert_no_stale_data(&mut mount, number, &[0, 7]);
}

/// A write over mapped blocks and holes keeps the bytes around it.
#[test]
fn a_legacy_write_over_mapped_blocks_and_holes_keeps_the_other_bytes() {
    let (mut mount, number) = mount_with_legacy_file();
    let mut expected = alloc::vec![0; 24 * BLOCK as usize];
    for (block, byte) in [(1, 1), (4, 2), (5, 3), (13, 4), (20, 5)] {
        let range = (block * BLOCK) as usize..((block + 1) * BLOCK) as usize;
        expected[range].fill(byte);
        mount
            .write_inode(number, block * BLOCK, &[byte; BLOCK as usize])
            .unwrap();
    }
    dirty_free_blocks(&mut mount);
    for (from, to) in [
        (3 * BLOCK + 7, 3 * BLOCK + 9),
        (BLOCK + 9, 8 * BLOCK + 11),
        (9 * BLOCK, 10 * BLOCK),
        (10 * BLOCK + 1, 12 * BLOCK),
        (11 * BLOCK, 23 * BLOCK + 5),
    ] {
        let data: Vec<u8> = (from..to).map(|at| (at % 251) as u8).collect();
        expected[from as usize..to as usize].copy_from_slice(&data);
        mount.write_inode(number, from, &data).unwrap();
    }
    expected.truncate((23 * BLOCK + 5) as usize);
    for mount in [&mut power_loss_after_sync(&mut mount), &mut mount] {
        assert_eq!(inode(mount, number).size(), expected.len() as u64);
        let mut bytes = alloc::vec![0; expected.len()];
        assert_eq!(
            mount.read_inode(number, 0, &mut bytes).unwrap(),
            expected.len()
        );
        assert!(bytes == expected);
    }
}

fn power_loss_after_sync(mount: &mut TestMount) -> TestMount {
    mount.sync().unwrap();
    power_loss(mount)
}

/// Leaves `count` blocks for a write that needs more.
fn leave_free_blocks(mount: &mut TestMount, count: u64) {
    loop {
        let free = mount.filesystem.superblock.free_blocks_count();
        if free == count {
            break;
        }
        let mut blocks = (free - count).min(1024) as u32;
        while mount
            .filesystem
            .alloc_blocks(&mut mount.device, blocks)
            .is_err()
        {
            blocks /= 2;
        }
    }
    mount.sync().unwrap();
}

#[test]
fn a_legacy_write_that_runs_out_of_space_returns_every_block() {
    for offset in LEGACY_OFFSETS {
        let (mut mount, number) = mount_with_legacy_file();
        leave_free_blocks(&mut mount, 3);
        let before = inode(&mut mount, number);
        let (result, _) = cut_at_every_commit(
            &mut mount,
            |mount| mount.write_inode(number, offset, &[7; 4 * BLOCK as usize]),
            |cut| assert_eq!(inode(cut, number).size(), 0),
        );
        assert_eq!(result.unwrap_err().kind(), Ext4ErrorKind::NoSpace);
        let after = inode(&mut mount, number);
        assert_eq!(after.i_block, before.i_block);
        assert_eq!(after.i_blocks_lo, before.i_blocks_lo);
        assert_eq!(mount.filesystem.superblock.free_blocks_count(), 3);
        mount.sync().unwrap();
        Baseline::of(&mut power_loss(&mut mount)).assert_agrees(&mut mount);
    }
}
