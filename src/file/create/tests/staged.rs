//! Tests of creates whose initial data needs more than one transaction, on a
//! filesystem of 1 KiB blocks with a journal too small for the whole create.

use alloc::{vec, vec::Vec};

use super::{
    super::staged::takes_several_transactions,
    budget::{KIB, Sparse, SparseDevice, fill, sparse_on, sparse_with},
    *,
};
use crate::{
    blockdev::COMMIT_EACH_HANDLE,
    ext4::Ext4FileSystem,
    jbd2::jbdstruct::{
        JBD2_BLOCKTYPE_COMMIT, JBD2_BLOCKTYPE_SUPERBLOCK_V1, JBD2_MAGIC, JournalSuperBlock,
    },
};

/// A journal whose transactions hold a create, but not this much data.
const JOURNAL_BLOCKS: u32 = 144;
const GROUPS: u64 = 2;
const DATA_BYTES: usize = 2000 * KIB + 700;
const FILE: &str = "/file";

/// Checkpoints the journal and installs a smaller one in its place.
fn install_journal(device: &mut Sparse, fs: &mut Ext4FileSystem, blocks: u32) {
    fs.sync_filesystem(device).unwrap();
    device.flush().unwrap();
    let mut journal = JournalSuperBlock::default();
    journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
    journal.s_blocksize = KIB as u32;
    journal.s_maxlen = blocks;
    journal.s_first = 1;
    journal.s_sequence = 1;
    device
        .set_journal_superblock(journal, fs.journal_sb_block_start.unwrap())
        .unwrap();
}

fn small_journal() -> (Sparse, Ext4FileSystem) {
    let (mut device, mut fs) = sparse_with(GROUPS, KIB);
    install_journal(&mut device, &mut fs, JOURNAL_BLOCKS);
    (device, fs)
}

fn data() -> Vec<u8> {
    (0..DATA_BYTES).map(|at| (at / 7 + 1) as u8).collect()
}

fn create(device: &mut Sparse, fs: &mut Ext4FileSystem, data: &[u8]) -> Ext4Result<Ext4Inode> {
    mkfile(device, fs, FILE, Some(data), None)
}

/// Free blocks and inodes, counted in the descriptors and the superblock.
fn free_counts(fs: &Ext4FileSystem) -> (u64, u64) {
    let sum = |count: fn(&crate::blockgroup_description::Ext4GroupDesc) -> u32| {
        fs.group_descs.iter().map(|one| u64::from(count(one))).sum()
    };
    let counts: (u64, u64) = (
        sum(|group| group.free_blocks_count()),
        sum(|group| group.free_inodes_count()),
    );
    assert_eq!(fs.superblock.free_blocks_count(), counts.0);
    assert_eq!(u64::from(fs.superblock.s_free_inodes_count), counts.1);
    counts
}

#[test]
fn a_create_in_stages_stores_the_file() {
    let (mut device, mut fs) = small_journal();
    let data = data();
    let inode = create(&mut device, &mut fs, &data).expect("create");
    assert_eq!(inode.size(), DATA_BYTES as u64);
    assert_eq!(inode.i_links_count, 1);
    assert_eq!(inode.i_dtime, 0);
    assert_eq!(fs.superblock.s_last_orphan, 0);
    assert_eq!(
        read_file(&mut device, &mut fs, FILE, data.len()).unwrap(),
        data
    );
    fs.sync_filesystem(&mut device).unwrap();
    fs.umount(&mut device).unwrap();
    let mut fs = Ext4FileSystem::mount(&mut device).unwrap();
    assert_eq!(
        read_file(&mut device, &mut fs, FILE, data.len()).unwrap(),
        data
    );
}

/// Mounts what a device holds, as after a power loss.
fn power_loss(device: SparseDevice) -> (Sparse, Ext4FileSystem) {
    let mut device = Jbd2Dev::initial_jbd2dev(0, device, true);
    device.set_filesystem_block_size(KIB).unwrap();
    let fs = Ext4FileSystem::mount(&mut device).expect("mount after power loss");
    (device, fs)
}

fn is_commit(block: &[u8]) -> bool {
    block.starts_with(&JBD2_MAGIC.to_be_bytes())
        && block[4..8] == JBD2_BLOCKTYPE_COMMIT.to_be_bytes()
}

#[test]
fn a_power_loss_during_a_create_in_stages_keeps_all_or_nothing() {
    let (device, writes) = SparseDevice::new(GROUPS, KIB).recorded();
    let (mut device, mut fs) = sparse_on(device, KIB);
    install_journal(&mut device, &mut fs, JOURNAL_BLOCKS);
    let before = free_counts(&fs);
    let data = data();
    let start = writes.lock().unwrap().len();
    COMMIT_EACH_HANDLE.set(true);
    let created = create(&mut device, &mut fs, &data);
    COMMIT_EACH_HANDLE.set(false);
    created.expect("create");
    device.commit().unwrap();
    let after = free_counts(&fs);
    let writes = writes.lock().unwrap();
    let mut image = SparseDevice::new(GROUPS, KIB);
    for (block, bytes) in &writes[..start] {
        image.write(bytes, SectorId::new(*block), 1).unwrap();
    }

    let mut commits = 0;
    let mut whole = 0;
    for (block, bytes) in &writes[start..] {
        // The last state before each commit record and the first with it.
        let boundary = is_commit(bytes);
        if boundary {
            commits += 1;
            whole += usize::from(recovers_whole(image.copy(), &data, before, after));
        }
        image.write(bytes, SectorId::new(*block), 1).unwrap();
        if boundary {
            whole += usize::from(recovers_whole(image.copy(), &data, before, after));
        }
    }
    assert!(commits > 60, "{commits} commits");
    assert_eq!(whole, 1);
    assert!(recovers_whole(image, &data, before, after));
}

/// Whether recovery finds the whole file. Otherwise it must find none of it.
fn recovers_whole(image: SparseDevice, data: &[u8], before: (u64, u64), after: (u64, u64)) -> bool {
    let (mut device, mut fs) = power_loss(image);
    assert_eq!(fs.superblock.s_last_orphan, 0);
    let root = fs.get_root(&mut device).unwrap();
    let number = fs.root_inode;
    let found = find_named_entry_in_parent(&mut fs, &mut device, number, &root, b"file");
    if found.is_err() {
        assert_eq!(free_counts(&fs), before);
        return false;
    }
    assert_eq!(free_counts(&fs), after);
    assert_eq!(
        read_file(&mut device, &mut fs, FILE, data.len()).unwrap(),
        data
    );
    true
}

#[test]
fn a_failed_create_in_stages_leaves_nothing() {
    let (mut device, mut fs) = small_journal();
    fill(&mut device, &mut fs, |group| 700 + group);
    let before = free_counts(&fs);
    let error = create(&mut device, &mut fs, &data()).expect_err("too few blocks");
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    assert_eq!(free_counts(&fs), before);
    assert_eq!(fs.superblock.s_last_orphan, 0);
    create(&mut device, &mut fs, &vec![1; 100 * KIB]).expect("room for a small file");
}

/// One transaction takes a bound up to the journal's limit.
#[test]
fn stages_are_for_regular_files_past_the_transaction_limit() {
    let (device, mut fs) = small_journal();
    let limit = device.transaction_credit_limit().unwrap().unwrap();
    let file = Ext4Inode::S_IFREG | 0o644;
    let link = Ext4Inode::S_IFLNK | 0o777;
    let staged = |fs: &Ext4FileSystem, mode, bound| {
        takes_several_transactions(&device, fs, mode, bound).unwrap()
    };
    assert!(!staged(&fs, file, limit));
    assert!(staged(&fs, file, limit + 1));
    assert!(!staged(&fs, link, limit + 1));
    fs.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    assert!(!staged(&fs, file, limit + 1));
}

/// A journal of exactly the credits that allocate an extent takes stages.
#[test]
fn stages_are_for_journals_that_hold_each_of_them() {
    let (mut device, mut fs) = small_journal();
    let mode = Ext4Inode::S_IFREG | 0o644;
    let mut staged_with = Vec::new();
    for blocks in 48..JOURNAL_BLOCKS {
        install_journal(&mut device, &mut fs, blocks);
        let limit = device.transaction_credit_limit().unwrap().unwrap();
        if takes_several_transactions(&device, &fs, mode, 1000).unwrap() {
            staged_with.push(limit);
        }
    }
    // Eleven tree blocks, two bitmaps, their descriptor block and six more.
    assert_eq!(staged_with.first(), Some(&20));
}

/// With background commits a full journal asks its caller to commit and try
/// again, and a create cannot go on from the stage it reached.
#[test]
fn no_stages_with_background_commits() {
    let (mut device, mut fs) = small_journal();
    device.enable_background_commits().unwrap();
    let data = data();
    let inode = create(&mut device, &mut fs, &data).expect("one transaction");
    assert_eq!(inode.size(), DATA_BYTES as u64);
    assert_eq!(fs.superblock.s_last_orphan, 0);
    let mode = Ext4Inode::S_IFREG | 0o644;
    assert!(!takes_several_transactions(&device, &fs, mode, 1000).unwrap());
    device.disable_background_commits().unwrap();
    assert!(takes_several_transactions(&device, &fs, mode, 1000).unwrap());
}
