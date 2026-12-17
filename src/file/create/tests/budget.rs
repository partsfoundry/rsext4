//! Tests of the journal credits a create reserves: initial data spread over
//! many groups, and a directory insertion that allocates in as many groups as
//! it can.

use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec};
use std::sync::Mutex;

use super::*;
use crate::{
    bmalloc::{BGIndex, InodeNumber},
    cache::bitmap::{BitmapCache, CacheKey},
    config::USE_MULTILEVEL_CACHE,
    dir::{LinkEntryRequest, mkdir::create_directory_with_credits},
    ext4::{MkfsOptions, mkfs_with_options},
    file::link::link_inode_with_credits,
};

pub(super) const KIB: usize = 1024;

/// A block and the bytes written to it.
pub(super) type Write = (u64, Box<[u8]>);

/// A device that stores only the blocks that are not zero, so a filesystem of
/// many allocation groups stays small.
pub(super) struct SparseDevice {
    blocks: BTreeMap<u64, Box<[u8]>>,
    total_blocks: u64,
    block_size: usize,
    /// Every block written, for a test that asks for them.
    writes: Option<Arc<Mutex<Vec<Write>>>>,
}

impl SparseDevice {
    pub(super) fn new(groups: u64, block_size: usize) -> Self {
        Self {
            blocks: BTreeMap::new(),
            total_blocks: groups * 8 * block_size as u64,
            block_size,
            writes: None,
        }
    }

    /// The device with every block written to it from now on.
    pub(super) fn recorded(mut self) -> (Self, Arc<Mutex<Vec<Write>>>) {
        let writes = Arc::new(Mutex::new(Vec::new()));
        self.writes = Some(writes.clone());
        (self, writes)
    }

    /// Another device with the same contents, which records nothing.
    pub(super) fn copy(&self) -> Self {
        Self {
            blocks: self.blocks.clone(),
            writes: None,
            ..*self
        }
    }
}

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks(self.block_size).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            if let Some(writes) = &self.writes {
                writes.lock().unwrap().push((block, chunk.into()));
            }
            if chunk.iter().all(|byte| *byte == 0) {
                self.blocks.remove(&block);
            } else {
                self.blocks.insert(block, chunk.into());
            }
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks_mut(self.block_size).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            match self.blocks.get(&block) {
                Some(stored) => chunk.copy_from_slice(stored),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(self.block_size as u32, self.total_blocks)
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

impl Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

pub(super) type Sparse = Jbd2Dev<SparseDevice>;

fn sparse(groups: u64) -> (Sparse, Ext4FileSystem) {
    sparse_with(groups, BLOCK_SIZE)
}

pub(super) fn sparse_with(groups: u64, block_size: usize) -> (Sparse, Ext4FileSystem) {
    sparse_on(SparseDevice::new(groups, block_size), block_size)
}

pub(super) fn sparse_on(device: SparseDevice, block_size: usize) -> (Sparse, Ext4FileSystem) {
    let groups = device.total_blocks / (8 * block_size as u64);
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    dev.set_filesystem_block_size(block_size).unwrap();
    mkfs_with_options(
        &mut dev,
        MkfsOptions {
            block_size: block_size as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    assert_eq!(u64::from(fs.group_count), groups);
    (dev, fs)
}

/// Allocates blocks until each group has `left(group)` free blocks.
pub(super) fn fill(dev: &mut Sparse, fs: &mut Ext4FileSystem, left: impl Fn(u32) -> u32) {
    let mut kept = Vec::new();
    for group in 0..fs.group_count {
        let free = fs
            .get_group_desc(BGIndex::new(group))
            .unwrap()
            .free_blocks_count();
        let taken = fs.alloc_blocks(dev, free).unwrap();
        kept.extend_from_slice(&taken[..left(group) as usize]);
    }
    for block in kept {
        fs.free_block(dev, block).unwrap();
    }
    fs.sync_filesystem(dev).unwrap();
}

fn pattern(blocks: usize) -> Vec<u8> {
    (0..blocks * BLOCK_SIZE).map(|at| (at / 7) as u8).collect()
}

/// Creates a file of `blocks` blocks in `groups` groups of one free block each.
fn create_over_groups(groups: u64, blocks: usize) {
    let (mut dev, mut fs) = sparse(groups);
    fill(&mut dev, &mut fs, |_| 1);
    let data = pattern(blocks);
    mkfile(&mut dev, &mut fs, "/f", Some(&data), None).expect("mkfile");
    assert_eq!(
        read_file(&mut dev, &mut fs, "/f", data.len()).unwrap(),
        data
    );
}

#[test]
fn initial_data_spreads_over_thirty_one_groups() {
    create_over_groups(31, 26);
}

#[test]
fn initial_data_spreads_over_forty_one_groups() {
    create_over_groups(41, 36);
}

/// Entries of an extent node that fills a 1 KiB block.
const NODE_ENTRIES: u16 = 84;
/// Entries of an htree index block that fills a 1 KiB block without checksums.
const DX_ENTRIES: u16 = 127;
/// Logical block of the only htree leaf that names of the test reach.
const LEAF: u32 = 4;

fn extent_header(entries: u16, depth: u16) -> Vec<u8> {
    let mut node = vec![0; KIB];
    for (at, word) in [0xf30a, entries, NODE_ENTRIES, depth]
        .into_iter()
        .enumerate()
    {
        node[2 * at..2 * at + 2].copy_from_slice(&word.to_le_bytes());
    }
    node
}

/// Writes one 12-byte extent record: a first logical block and eight bytes.
fn extent_record(node: &mut [u8], at: usize, logical: u32, rest: [u16; 4]) {
    let record = &mut node[12 + 12 * at..24 + 12 * at];
    record[..4].copy_from_slice(&logical.to_le_bytes());
    for (word, value) in rest.into_iter().enumerate() {
        record[4 + 2 * word..6 + 2 * word].copy_from_slice(&value.to_le_bytes());
    }
}

/// An index entry holds its child block's low half first, an extent its
/// length and the high half first.
fn index_record(node: &mut [u8], at: usize, logical: u32, child: u64) {
    extent_record(
        node,
        at,
        logical,
        [child as u16, (child >> 16) as u16, (child >> 32) as u16, 0],
    );
}

fn leaf_record(node: &mut [u8], at: usize, logical: u32, length: u16, block: u64) {
    extent_record(
        node,
        at,
        logical,
        [
            length,
            (block >> 32) as u16,
            block as u16,
            (block >> 16) as u16,
        ],
    );
}

/// An htree entry table whose first entry covers every name of the test. The
/// hashes of a table lie below those of the table a level above it.
fn dx_table(block: &mut [u8], level: u32, at: usize, count: u16, first: u32) {
    let limit = ((KIB - at) / 8) as u16;
    block[at..at + 2].copy_from_slice(&limit.to_le_bytes());
    block[at + 2..at + 4].copy_from_slice(&count.to_le_bytes());
    block[at + 4..at + 8].copy_from_slice(&first.to_le_bytes());
    for entry in 1..usize::from(count) {
        let hash = 0xffff_f000 - 0x1_0000 * level + 2 * entry as u32;
        block[at + 8 * entry..at + 8 * entry + 4].copy_from_slice(&hash.to_le_bytes());
        block[at + 8 * entry + 4..at + 8 * entry + 8].copy_from_slice(&LEAF.to_le_bytes());
    }
}

fn directory_entry(block: &mut [u8], at: usize, inode: u32, length: u16, name: &[u8]) {
    block[at..at + 4].copy_from_slice(&inode.to_le_bytes());
    block[at + 4..at + 6].copy_from_slice(&length.to_le_bytes());
    block[at + 6] = name.len() as u8;
    block[at + 7] = Ext4DirEntry2::EXT4_FT_DIR;
    block[at + 8..at + 8 + name.len()].copy_from_slice(name);
}

/// A filesystem whose root directory needs every block an insertion can take:
/// each htree index block and the leaf of a name are full, and so is each
/// extent node at the end of the directory.
struct FullDirectory {
    device: Sparse,
    fs: Ext4FileSystem,
    /// A file that the directory does not name.
    target: InodeNumber,
}

impl FullDirectory {
    /// `levels` are the htree's index levels below its root; three-level trees
    /// (two of them) need the large-directory feature.
    /// `depth` is the depth of the directory's extent tree.
    fn new(levels: u32, depth: u16, groups: u64) -> Self {
        let (mut device, mut fs) = sparse_with(groups, KIB);
        fs.superblock.s_feature_ro_compat &= !Ext4Superblock::EXT4_FEATURE_RO_COMPAT_METADATA_CSUM;
        if levels == 2 {
            fs.superblock.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_LARGEDIR;
        }
        mkfile(&mut device, &mut fs, "/target", None, None).expect("mkfile");
        let (target, _) = get_inode_with_num(&mut fs, &mut device, "/target")
            .unwrap()
            .unwrap();
        let root = fs.root_inode;
        let data = fs.alloc_blocks(&mut device, 16).unwrap()[0].raw();
        let nodes = fs.alloc_blocks(&mut device, 2 * u32::from(depth)).unwrap()[0].raw();

        let mut blocks = vec![vec![0u8; KIB]; 5];
        directory_entry(&mut blocks[0], 0, root.raw(), 12, b".");
        directory_entry(&mut blocks[0], 12, root.raw(), KIB as u16 - 12, b"..");
        blocks[0][28..32].copy_from_slice(&[1, 8, levels as u8, 0]);
        dx_table(&mut blocks[0], 0, 32, 2, 1);
        for level in 1..=levels {
            let next = if level == levels { LEAF } else { level + 1 };
            let block = &mut blocks[level as usize];
            block[4..6].copy_from_slice(&(KIB as u16).to_le_bytes());
            dx_table(block, level, 8, DX_ENTRIES, next);
        }
        for at in 0..KIB / 16 {
            let name = format!("entry{at:03}");
            directory_entry(
                &mut blocks[LEAF as usize],
                16 * at,
                root.raw(),
                16,
                name.as_bytes(),
            );
        }
        // The first blocks have a path of their own; the last path is full.
        let levels_down = (0..depth).rev();
        let last_path = nodes + u64::from(depth);
        let mut images = Vec::new();
        for (below, level) in (1..).zip(levels_down.clone()) {
            let mut node = extent_header(1, level);
            if level == 0 {
                leaf_record(&mut node, 0, 0, 16, data);
            } else {
                index_record(&mut node, 0, 0, nodes + below);
            }
            images.push(node);
        }
        let mut first = 300;
        for (below, level) in (1..).zip(levels_down) {
            let mut node = extent_header(NODE_ENTRIES, level);
            for at in 0..NODE_ENTRIES {
                let logical = first + u32::from(at);
                if level == 0 {
                    let block = data + 8 + u64::from(at % 2) * 2;
                    leaf_record(&mut node, usize::from(at), logical, 1, block);
                } else {
                    index_record(&mut node, usize::from(at), logical, last_path + below);
                }
            }
            first += u32::from(NODE_ENTRIES) - 1;
            images.push(node);
        }
        let directory_blocks = first + 1;
        for (block, image) in (data..).zip(&blocks) {
            Self::write(&mut device, block, image);
        }
        for (block, image) in (nodes..).zip(&images) {
            Self::write(&mut device, block, image);
        }
        fs.datablock_cache.clear();
        fs.modify_inode(&mut device, root, |inode| {
            let mut tree = extent_header(4, depth);
            tree[4..6].copy_from_slice(&4u16.to_le_bytes());
            for (at, logical) in [0, 100, 200, 300].into_iter().enumerate() {
                let child = if logical == 300 { last_path } else { nodes };
                index_record(&mut tree, at, logical, child);
            }
            for (word, bytes) in inode.i_block.iter_mut().zip(tree.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*bytes);
            }
            inode.i_size_lo = directory_blocks * KIB as u32;
            inode.i_flags |= Ext4Inode::EXT4_INDEX_FL;
        })
        .unwrap();
        Self { device, fs, target }
    }

    fn write(device: &mut Sparse, block: u64, image: &[u8]) {
        device
            .update_block(crate::bmalloc::AbsoluteBN::new(block), false, |buffer| {
                buffer.copy_from_slice(image);
                Ok(())
            })
            .unwrap();
    }
}

/// Groups whose descriptors share a block of 1 KiB.
const DESCRIPTOR_GROUPS: u32 = 16;
const GROUPS: u32 = 10 * DESCRIPTOR_GROUPS;

#[derive(Clone, Copy, Debug)]
enum Insertion {
    Create,
    Symlink,
    Mkdir,
    Link,
}

impl FullDirectory {
    /// Leaves one free block in a group of each descriptor block and free
    /// inodes only in a group of the last one.
    fn spread(levels: u32, depth: u16) -> Self {
        Self::spread_over(levels, depth, |group| {
            group % DESCRIPTOR_GROUPS == 1 && group < GROUPS - DESCRIPTOR_GROUPS
        })
    }

    /// Leaves one free block in each group of `with_space` and free inodes
    /// only in the last group, and fills the bitmap cache with dirty bitmaps
    /// of the other groups.
    fn spread_over(levels: u32, depth: u16, with_space: impl Fn(u32) -> bool) -> Self {
        let mut full = Self::new(levels, depth, u64::from(GROUPS));
        let (device, fs) = (&mut full.device, &mut full.fs);
        fill(device, fs, |group| u32::from(with_space(group)));
        for group in 0..GROUPS - 1 {
            fs.get_group_desc_mut(BGIndex::new(group))
                .unwrap()
                .bg_free_inodes_count_lo = 0;
        }
        fs.sync_filesystem(device).unwrap();
        let cached = 40;
        fs.bitmap_cache = BitmapCache::new(cached);
        for group in (0..GROUPS).filter(|group| !with_space(*group)).take(cached) {
            let group = BGIndex::new(group);
            let block = fs.get_group_desc(group).unwrap().block_bitmap();
            let key = CacheKey::new_block(group);
            fs.bitmap_cache
                .get_or_load(device, key, crate::bmalloc::AbsoluteBN::new(block))
                .unwrap();
            fs.bitmap_cache.mark_dirty(&key);
        }
        full
    }

    /// Runs the operation with the credits it reserves itself.
    fn insert_in_budget(&mut self, insertion: Insertion) -> Ext4Result<()> {
        let Self { device, fs, target } = self;
        let parent = fs.root_inode;
        let name = FileName::new(b"new").unwrap();
        match insertion {
            Insertion::Create => mkfile(device, fs, "/new", None, None).map(drop),
            Insertion::Symlink => {
                let data = [b'x'; 100];
                let link = Some(Ext4DirEntry2::EXT4_FT_SYMLINK);
                mkfile(device, fs, "/new", Some(&data), link).map(drop)
            }
            Insertion::Mkdir => mkdir(device, fs, "/new").map(drop),
            Insertion::Link => {
                let target = *target;
                let request = LinkEntryRequest {
                    parent,
                    name,
                    target,
                };
                crate::file::link_inode_at_with_effect(fs, device, request)
                    .completion
                    .map(drop)
            }
        }
    }

    fn insert(&mut self, insertion: Insertion, credits: usize) -> Ext4Result<Ext4Inode> {
        let target = self.target;
        let Self { device, fs, .. } = self;
        let parent = fs.root_inode;
        let name = FileName::new(b"new").unwrap();
        let request = |mode| CreateEntryRequest {
            parent,
            name,
            mode,
            uid: 0,
            gid: 0,
        };
        match insertion {
            Insertion::Create => create_inode_with_credits(
                device,
                fs,
                request(Ext4Inode::S_IFREG | 0o644),
                CreateInodePayload::Empty,
                Ext4DirEntry2::EXT4_FT_REG_FILE,
                credits,
            ),
            Insertion::Symlink => create_inode_with_credits(
                device,
                fs,
                request(Ext4Inode::S_IFLNK | 0o777),
                CreateInodePayload::Data(&[b'x'; 100]),
                Ext4DirEntry2::EXT4_FT_SYMLINK,
                credits,
            ),
            Insertion::Mkdir => create_directory_with_credits(
                device,
                fs,
                request(Ext4Inode::S_IFDIR | 0o755),
                credits,
            ),
            Insertion::Link => link_inode_with_credits(
                fs,
                device,
                LinkEntryRequest {
                    parent,
                    name,
                    target,
                },
                credits,
            ),
        }
    }
}

impl Insertion {
    /// The credits that the public operation reserves at least.
    fn minimum(self) -> usize {
        match self {
            Self::Link => 37,
            _ => 39,
        }
    }

    fn budget(self, fs: &Ext4FileSystem, parent: &Ext4Inode) -> usize {
        match self {
            Self::Create => super::super::credits::create_credits(fs, parent, 0),
            Self::Symlink => super::super::credits::create_credits(fs, parent, 1),
            Self::Mkdir => credits::mkdir_credits(fs, parent, self.minimum()),
            Self::Link => credits::link_credits(fs, parent, self.minimum()),
        }
        .unwrap()
    }
}

/// Checks that an insertion takes exactly `need` credits and that the public
/// operation reserves them.
fn check_insertion(insertion: Insertion, levels: u32, depth: u16, need: usize) {
    // A write-through cache holds clean bitmaps for a later search to replace.
    if USE_MULTILEVEL_CACHE {
        let error = FullDirectory::spread(levels, depth)
            .insert(insertion, need - 1)
            .expect_err("one credit fewer");
        assert_eq!(error.kind(), Ext4ErrorKind::NoSpace, "{insertion:?}");
    }

    let mut full = FullDirectory::spread(levels, depth);
    full.insert(insertion, need).unwrap_or_else(|error| {
        panic!("{insertion:?} with {levels} levels and depth {depth}: {error:?}")
    });
    let root = full.fs.get_root(&mut full.device).unwrap();
    let blocks = root.size() / KIB as u64;

    let mut full = FullDirectory::spread(levels, depth);
    let root = full.fs.get_root(&mut full.device).unwrap();
    assert_eq!(
        blocks - root.size() / KIB as u64,
        u64::from(levels) + 1,
        "{insertion:?}"
    );
    assert_eq!(
        insertion.budget(&full.fs, &root),
        need.max(insertion.minimum()),
        "{insertion:?}"
    );
    full.insert_in_budget(insertion).expect("public operation");
}

#[test]
fn insertion_into_full_directory() {
    check_insertion(Insertion::Create, 1, 2, 35);
    check_insertion(Insertion::Symlink, 1, 2, 38);
    check_insertion(Insertion::Mkdir, 1, 2, 39);
    check_insertion(Insertion::Link, 1, 2, 32);
}

#[test]
fn insertion_into_full_directory_of_extent_depth_three() {
    check_insertion(Insertion::Create, 1, 3, 40);
    check_insertion(Insertion::Symlink, 1, 3, 43);
    check_insertion(Insertion::Mkdir, 1, 3, 44);
    check_insertion(Insertion::Link, 1, 3, 37);
}

#[test]
fn insertion_into_full_three_level_directory() {
    check_insertion(Insertion::Create, 2, 2, 40);
    check_insertion(Insertion::Symlink, 2, 2, 43);
    check_insertion(Insertion::Mkdir, 2, 2, 44);
    check_insertion(Insertion::Link, 2, 2, 37);
}

#[test]
fn insertion_into_full_three_level_directory_of_extent_depth_three() {
    check_insertion(Insertion::Create, 2, 3, 45);
    check_insertion(Insertion::Symlink, 2, 3, 48);
    check_insertion(Insertion::Mkdir, 2, 3, 49);
    check_insertion(Insertion::Link, 2, 3, 42);
}

/// Creates a file of 24 blocks in a full directory. Its blocks, its two extent
/// nodes and the six blocks of the insertion each lie in one of 32 groups.
fn create_data_in_full_directory(credits: usize) -> Ext4Result<FullDirectory> {
    let mut full = FullDirectory::spread_over(1, 2, |group| group % 5 == 1);
    let root = full.fs.get_root(&mut full.device).unwrap();
    assert_eq!(
        super::super::credits::create_credits(&full.fs, &root, 24).unwrap(),
        92
    );
    let parent = full.fs.root_inode;
    let data = vec![7; 24 * KIB];
    create_inode_with_credits(
        &mut full.device,
        &mut full.fs,
        CreateEntryRequest {
            parent,
            name: FileName::new(b"new").unwrap(),
            mode: Ext4Inode::S_IFREG | 0o644,
            uid: 0,
            gid: 0,
        },
        CreateInodePayload::Data(&data),
        Ext4DirEntry2::EXT4_FT_REG_FILE,
        credits,
    )?;
    Ok(full)
}

#[test]
fn initial_data_in_full_directory_takes_its_budget() {
    let full = create_data_in_full_directory(92).expect("the budget");
    for descriptor in &full.fs.group_descs {
        assert_eq!(descriptor.free_blocks_count(), 0);
    }
    if USE_MULTILEVEL_CACHE {
        let error = create_data_in_full_directory(91).err().expect("one fewer");
        assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    }
}

/// The budget of a file of `blocks` blocks in the root of 160 empty groups.
fn file_budget(fs: &Ext4FileSystem, root: &Ext4Inode, blocks: usize) -> usize {
    super::super::credits::create_credits(fs, root, blocks).unwrap()
}

#[test]
fn a_budget_counts_the_extent_nodes_of_the_data() {
    let (mut dev, mut fs) = sparse_with(160, KIB);
    let root = fs.get_root(&mut dev).unwrap();
    // An entry: four allocations, seven writes; one inode, three more blocks.
    // Each allocation writes two bitmaps and each block in a new group the
    // descriptor of it, of which the filesystem has ten blocks.
    let budget = |allocated: usize, written: usize| {
        let bitmaps = allocated.min(160) + 1;
        (written + 2 * bitmaps + bitmaps.min(10) + 3).max(39)
    };
    let expected = [
        (0, budget(4, 7)),
        (4, budget(8, 7)),
        (5, budget(4 + 5 + 2, 9)),
        (42, budget(4 + 42 + 2, 9)),
        (43, budget(4 + 43 + 3, 10)),
        // Five leaves take an index node, which counts two.
        (84 * 2, budget(4 + 168 + 5 + 2, 14)),
    ];
    for (blocks, credits) in expected {
        assert_eq!(file_budget(&fs, &root, blocks), credits, "{blocks} blocks");
    }

    let mut mapped_by_blocks = root;
    mapped_by_blocks.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
    mapped_by_blocks.i_block[1] = 3 << 16;
    assert_eq!(file_budget(&fs, &mapped_by_blocks, 20), budget(26, 9));
    fs.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    assert_eq!(file_budget(&fs, &root, 20), budget(24, 7));
}

/// An insertion that takes 32 credits, and the block of the orphan list.
#[test]
fn a_publication_counts_a_link_and_a_predecessor() {
    let mut full = FullDirectory::spread(1, 2);
    let root = full.fs.get_root(&mut full.device).unwrap();
    let credits = super::super::credits::publication_credits(&full.fs, &root);
    assert_eq!(credits.unwrap(), 33);
}

/// The journal of a device takes a bound down to its limit and no further
/// than the minimum.
#[test]
fn a_budget_past_the_journal_limit_is_lowered() {
    let (mut device, _fs) = sparse_with(2, KIB);
    let limit = device.transaction_credit_limit().unwrap().unwrap();
    let lowered =
        |credits, minimum| credits::credits_within_journal(&device, credits, minimum).unwrap();
    assert_eq!(lowered(limit - 1, 39), limit - 1);
    assert_eq!(lowered(limit + 1, 39), limit);
    assert_eq!(lowered(limit + 5, limit + 2), limit + 2);
    device.set_journal_use(false).unwrap();
    let limitless = credits::credits_within_journal(&device, limit + 5, 39).unwrap();
    assert_eq!(limitless, limit + 5);
}
