//! A mount of a multiple mount protection image claims and refreshes its
//! lease, and a reported runtime failure stops later mutation.

use crate::{
    crc32c::{crc32c_append, ext4_crc32c_seed_from_superblock},
    runtime::EntropySource,
    superblock::Ext4Superblock,
};

use super::*;

const PROTECTION_MAGIC: u32 = 0x004d_4d50;
const CLEAN_SEQUENCE: u32 = 0xff4d_4d50;
const RECORD_BYTES: usize = 1024;
const CHECKSUM_OFFSET: usize = 1020;

/// Fills every request with one repeated byte, so a claimed sequence is fixed.
struct RepeatedEntropy;

impl EntropySource for RepeatedEntropy {
    fn fill_bytes(&mut self, output: &mut [u8]) -> Ext4Result<()> {
        output.fill(0x11);
        Ok(())
    }
}

type ProtectedMount = Ext4<MemoryDevice, MountedServices<RepeatedEntropy, NoopObserver>>;

/// Mounts an image whose protection record lives in a block a file owns,
/// and returns the byte offset of that record.
fn protected_mount() -> (ProtectedMount, MemoryDevice, usize) {
    let mut mount = mounted_filesystem_of(LARGE_DEVICE_BYTES);
    let number = create_file(&mut mount);
    mount.write_inode(number, 0, &[0; 4096]).unwrap();
    mount.sync().unwrap();
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    let block = crate::loopfile::resolve_inode_blocks(
        &mut mount.filesystem,
        &mut mount.device,
        number,
        &mut inode,
    )
    .unwrap()[&0];
    let superblock = &mut mount.filesystem.superblock;
    superblock.s_mmp_block = block.raw();
    superblock.s_mmp_interval = 5;
    superblock.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_MMP;
    let superblock = *superblock;
    mount.filesystem.mark_superblock_dirty();
    mount.unmount().unwrap();
    let endpoint = mount.device.fork_read_endpoint().unwrap();
    let offset = block.raw() as usize * 4096;
    let mut record = [0; RECORD_BYTES];
    record[0..4].copy_from_slice(&PROTECTION_MAGIC.to_le_bytes());
    record[4..8].copy_from_slice(&CLEAN_SEQUENCE.to_le_bytes());
    let checksum = crc32c_append(
        ext4_crc32c_seed_from_superblock(&superblock),
        &record[..CHECKSUM_OFFSET],
    );
    record[CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
    endpoint.bytes.lock().unwrap()[offset..offset + RECORD_BYTES].copy_from_slice(&record);
    let device = MemoryDevice {
        bytes: Arc::clone(&endpoint.bytes),
    };
    let protected = Ext4::mount(
        device,
        MountServices::new(TestClock, RepeatedEntropy, NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    (protected, endpoint, offset)
}

fn sequence(device: &MemoryDevice, offset: usize) -> u32 {
    let bytes = device.bytes.lock().unwrap();
    u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap())
}

#[test]
fn mounting_refreshes_the_claimed_lease() {
    let (mount, device, offset) = protected_mount();
    assert_eq!(
        mount.mmp_refresh_interval(),
        Some(core::time::Duration::from_secs(5))
    );
    // The claim writes a sequence drawn from entropy; the refresh that
    // follows it restarts the sequence at one.
    assert_eq!(sequence(&device, offset), 1);
}

#[test]
fn remounting_read_write_refreshes_the_reclaimed_lease() {
    let (mut mount, device, offset) = protected_mount();
    mount
        .remount(MountOptions {
            readonly: true,
            ..MountOptions::read_write()
        })
        .unwrap();
    assert_eq!(sequence(&device, offset), CLEAN_SEQUENCE);
    mount.remount(MountOptions::read_write()).unwrap();
    // The reclaim writes a sequence drawn from entropy, never one, so only
    // the refresh after it leaves one on the device.
    assert_eq!(sequence(&device, offset), 1);
}

#[test]
fn a_reported_runtime_failure_refuses_later_mutation() {
    let (mut mount, _, _) = protected_mount();
    mount.report_mmp_runtime_failure(Ext4Error::io());
    assert_eq!(mount.mmp_refresh_interval(), None);
    assert!(
        mount
            .create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                mount.root_inode(),
                FileName::new(b"after").unwrap(),
                FilePermissions::new(0o600).unwrap(),
            )
            .is_err()
    );
}
