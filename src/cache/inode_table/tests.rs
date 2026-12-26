use super::*;
use crate::{DeviceCapabilities, DeviceGeometry, SectorId, endian::DiskFormat};

#[test]
fn reader_observes_updates_without_owning_the_mutation_or_io_lock() {
    let (mut cache, device, number) = populated_cache();
    let reader = cache.reader();
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 5);
    let mut io = device.into_inner();
    io.reader = Some(reader.clone());
    let mut device = Jbd2Dev::initial_jbd2dev(0, io, false);

    cache
        .modify(&mut device, number, AbsoluteBN::new(0), 0, |inode, _| {
            assert_eq!(reader.try_get(number).unwrap().i_size_lo, 5);
            inode.i_size_lo = 7;
            Ok(())
        })
        .unwrap();
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 7);
    cache.flush(&mut device, number).unwrap();
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 7);
}

#[test]
fn failed_mutation_keeps_the_original_reader_snapshot() {
    let (mut cache, mut device, number) = populated_cache();
    let reader = cache.reader();
    let cause = Ext4Error::no_space();
    assert_eq!(
        cache.modify(&mut device, number, AbsoluteBN::new(0), 0, |inode, _| {
            inode.i_size_lo = 99;
            Err(cause)
        }),
        Err(cause)
    );
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 5);
}

#[test]
fn rollback_restores_contents_without_changing_reader_identity() {
    let (mut cache, mut device, number) = populated_cache();
    let reader = cache.reader();
    let outer = cache.pause_readers();
    let snapshot = cache.clone();
    let nested = cache.pause_readers();
    cache
        .modify(&mut device, number, AbsoluteBN::new(0), 0, |inode, _| {
            inode.i_size_lo = 99;
            Ok(())
        })
        .unwrap();
    assert!(reader.try_get(number).is_none());
    drop(nested);
    assert!(reader.try_get(number).is_none());
    cache.restore_snapshot(snapshot);
    assert!(reader.try_get(number).is_none());
    drop(outer);
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 5);
}

#[test]
fn reader_returns_miss_after_eviction_clear_or_owner_retirement() {
    let (mut cache, mut device, number) = populated_cache();
    let reader = cache.reader();
    let held = cache.cache.entries.lock();
    assert!(reader.try_get(number).is_none());
    drop(held);
    let snapshot = cache.clone();
    cache.evict(&mut device, number).unwrap();
    assert!(reader.try_get(number).is_none());
    cache.restore_snapshot(snapshot);
    assert_eq!(reader.try_get(number).unwrap().i_size_lo, 5);
    cache.clear();
    assert!(reader.try_get(number).is_none());
    let (replacement, _, replacement_number) = populated_cache();
    cache = replacement;
    assert!(reader.try_get(number).is_none());
    let replacement_reader = cache.reader();
    assert!(replacement_reader.try_get(replacement_number).is_some());
    drop(cache);
    assert!(replacement_reader.try_get(replacement_number).is_none());
}

#[test]
fn test_inode_location_calc() {
    let cache = InodeCache::default(DEFAULT_INODE_SIZE);
    let inodes_per_group = 128;
    let inode_table_start = AbsoluteBN::new(100);

    let (block, offset, group) = cache
        .calc_inode_location(
            InodeNumber::new(1).unwrap(),
            inodes_per_group,
            inode_table_start,
            BLOCK_SIZE,
        )
        .unwrap();
    assert_eq!(block, inode_table_start);
    assert_eq!(offset, 0);
    assert_eq!(group, BGIndex::new(0));

    let inodes_per_block = (BLOCK_SIZE / DEFAULT_INODE_SIZE as usize) as u32;
    let (block, offset, group) = cache
        .calc_inode_location(
            InodeNumber::new(inodes_per_block + 1).unwrap(),
            inodes_per_group,
            inode_table_start,
            BLOCK_SIZE,
        )
        .unwrap();
    assert_eq!(block, AbsoluteBN::new(101));
    assert_eq!(offset, 0);
    assert_eq!(group, BGIndex::new(0));
}

#[test]
fn demand_load_reuses_the_canonical_cache_without_dirty_eviction() {
    let (mut cache, _, number) = populated_cache();
    cache.max_entries = 1;
    cache.mark_dirty(number);
    let other = InodeNumber::new(2).unwrap();
    let pending = cache.prepare_load(other);
    let record = CachedInode::new(
        Ext4Inode::default(),
        alloc::vec![0; 256],
        other,
        AbsoluteBN::new(0),
        256,
    );

    assert!(cache.publish_load(&pending, record).unwrap().is_some());
    assert!(cache.get(number).unwrap().dirty);
    assert!(cache.get(other).is_none());
    assert_eq!(cache.stats().total_entries, 1);
}

#[test]
fn demand_load_can_replace_a_clean_record() {
    let (mut cache, _, number) = populated_cache();
    cache.max_entries = 1;
    let other = InodeNumber::new(2).unwrap();
    let pending = cache.prepare_load(other);
    let record = CachedInode::new(
        Ext4Inode::default(),
        alloc::vec![0; 256],
        other,
        AbsoluteBN::new(0),
        256,
    );

    cache.publish_load(&pending, record).unwrap().unwrap();
    assert!(cache.get(number).is_none());
    assert!(cache.reader().try_get(other).is_some());
    assert_eq!(cache.stats().total_entries, 1);
}

#[test]
fn unrelated_inode_mutation_does_not_cancel_a_pending_load() {
    let (mut cache, mut device, number) = populated_cache();
    let other = InodeNumber::new(2).unwrap();
    let pending = cache.prepare_load(other);
    cache
        .modify(&mut device, number, AbsoluteBN::new(0), 0, |inode, _| {
            inode.i_size_lo = 17;
            Ok(())
        })
        .unwrap();
    assert!(cache.validate_load(&pending).unwrap());
}

#[test]
fn current_inode_wins_over_a_cancelled_demand_load() {
    let (mut cache, mut device, number) = populated_cache();
    let stale = cache.get(number).unwrap();
    let pending = cache.prepare_load(number);
    cache
        .modify(&mut device, number, AbsoluteBN::new(0), 0, |inode, _| {
            inode.i_size_lo = 17;
            Ok(())
        })
        .unwrap();
    assert!(!cache.validate_load(&pending).unwrap());
    assert_eq!(
        cache
            .publish_load(&pending, stale)
            .unwrap()
            .unwrap()
            .i_size_lo,
        17
    );
}

#[test]
fn rollback_and_eviction_do_not_resurrect_an_old_demand_load() {
    let (mut cache, mut device, number) = populated_cache();
    let record = cache.get(number).unwrap();
    let snapshot = cache.clone();
    let pending = cache.prepare_load(number);
    cache.restore_snapshot(snapshot);
    assert!(!cache.validate_load(&pending).unwrap());
    cache.evict(&mut device, number).unwrap();
    assert!(cache.publish_load(&pending, record).unwrap().is_none());
    let fresh = cache.prepare_load(number);
    assert!(cache.validate_load(&fresh).unwrap());
    assert!(!cache.validate_load(&pending).unwrap());
}

#[test]
fn a_foreign_cache_cannot_accept_a_load_even_when_its_inode_is_cached() {
    let (mut origin, _, number) = populated_cache();
    let pending = origin.prepare_load(number);
    let record = origin.get(number).unwrap();
    let (mut foreign, ..) = populated_cache();
    assert_eq!(
        foreign.publish_load(&pending, record).unwrap_err().kind(),
        Ext4ErrorKind::InvalidInput
    );
    assert_eq!(foreign.get(number).unwrap().inode.i_size_lo, 5);
}

#[test]
fn abandoned_load_registrations_are_retired_on_the_next_preparation() {
    let (mut cache, _, number) = populated_cache();
    let pending = cache.prepare_load(number);
    let concurrent = cache.prepare_load(number);
    assert_eq!(cache.pending_reads.len(), 1);
    cache.mark_dirty(number);
    assert!(!cache.validate_load(&pending).unwrap());
    assert!(!cache.validate_load(&concurrent).unwrap());
    drop(pending);
    drop(concurrent);
    let other = InodeNumber::new(2).unwrap();
    let _fresh = cache.prepare_load(other);
    assert_eq!(cache.pending_reads.len(), 1);
    assert!(!cache.pending_reads.contains_key(&number));
}

struct MemoryDevice {
    bytes: Vec<u8>,
    reader: Option<InodeCacheReader>,
}

impl crate::Clock for MemoryDevice {
    fn now(&self) -> Ext4Result<crate::Ext4Timestamp> {
        Ok(crate::Ext4Timestamp::UNIX_EPOCH)
    }
}

impl BlockIo for MemoryDevice {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE_U32, 8)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn read(&mut self, bytes: &mut [u8], sector: SectorId, _: u32) -> Ext4Result<()> {
        self.observe_unlocked_cache();
        let offset = sector.as_usize()? * BLOCK_SIZE;
        bytes.copy_from_slice(&self.bytes[offset..offset + bytes.len()]);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], sector: SectorId, _: u32) -> Ext4Result<()> {
        self.observe_unlocked_cache();
        let offset = sector.as_usize()? * BLOCK_SIZE;
        self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.observe_unlocked_cache();
        Ok(())
    }
}

impl MemoryDevice {
    fn observe_unlocked_cache(&self) {
        if let Some(reader) = &self.reader {
            assert!(
                reader.try_get(InodeNumber::new(1).unwrap()).is_some(),
                "I/O retained cache exclusion"
            );
        }
    }
}

fn populated_cache() -> (InodeCache, Jbd2Dev<MemoryDevice>, InodeNumber) {
    let cache = InodeCache::default(DEFAULT_INODE_SIZE);
    let number = InodeNumber::new(1).unwrap();
    let inode = Ext4Inode {
        i_size_lo: 5,
        ..Default::default()
    };
    cache.cache.entries.lock().insert(
        number,
        CachedInode::new(
            inode,
            alloc::vec![0; DEFAULT_INODE_SIZE as usize],
            number,
            AbsoluteBN::new(0),
            0,
        ),
    );
    let device = Jbd2Dev::initial_jbd2dev(
        0,
        MemoryDevice {
            bytes: alloc::vec![0; 8 * BLOCK_SIZE],
            reader: None,
        },
        false,
    );
    (cache, device, number)
}

fn encoded_record(size_lo: u32) -> Vec<u8> {
    let mut bytes = alloc::vec![0xff; DEFAULT_INODE_SIZE as usize];
    Ext4Inode {
        i_size_lo: size_lo,
        ..Default::default()
    }
    .to_disk_bytes(&mut bytes);
    bytes
}

fn encoded_device(records: &[(u64, usize, u32)]) -> Jbd2Dev<MemoryDevice> {
    let mut bytes = alloc::vec![0xff; 8 * BLOCK_SIZE];
    for &(block, offset, size_lo) in records {
        let start = block as usize * BLOCK_SIZE + offset;
        bytes[start..start + DEFAULT_INODE_SIZE as usize].copy_from_slice(&encoded_record(size_lo));
    }
    Jbd2Dev::initial_jbd2dev(
        0,
        MemoryDevice {
            bytes,
            reader: None,
        },
        false,
    )
}

fn device_block(device: &mut Jbd2Dev<MemoryDevice>, block: u64) -> Vec<u8> {
    let mut bytes = alloc::vec![0; BLOCK_SIZE];
    device
        .read_blocks(&mut bytes, AbsoluteBN::new(block), 1)
        .expect("read block");
    bytes
}

#[test]
fn a_load_without_writeback_replaces_only_clean_records() {
    let size = DEFAULT_INODE_SIZE as usize;
    let [first, second, third, fourth] =
        [1, 2, 3, 4].map(|number| InodeNumber::new(number).unwrap());
    let mut device = encoded_device(&[(0, 0, 11), (1, 0, 22), (2, 0, 33), (3, 0, 44)]);
    let original: Vec<Vec<u8>> = (0..4)
        .map(|block| device_block(&mut device, block))
        .collect();
    let mut cache = InodeCache::new(2, size);
    cache
        .get_or_load(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("load first");
    cache
        .get_or_load(&mut device, second, AbsoluteBN::new(1), 0)
        .expect("load second");
    cache.get_mut(first).expect("touch first");
    {
        let mut entries = cache.cache.entries.lock();
        let cached = entries.get_mut(&first).expect("first cached");
        cached.inode.i_size_lo = 0x5a5a_5a5a;
        alloc::sync::Arc::make_mut(&mut cached.raw_inode).fill(0x5a);
        cached.mark_dirty();
    }

    let third_record = cache
        .read_without_writeback(&mut device, third, AbsoluteBN::new(2), 0)
        .expect("load third");
    assert_eq!(third_record.inode.i_size_lo, 33);
    assert!(!third_record.dirty);
    assert!(cache.get(first).expect("dirty first stays").dirty);
    assert_eq!(cache.get(first).unwrap().inode.i_size_lo, 0x5a5a_5a5a);
    assert!(cache.get(second).is_none());
    assert!(cache.get(third).is_some());
    assert_eq!(cache.stats().total_entries, 2);
    assert_eq!(cache.stats().dirty_entries, 1);
    for (block, bytes) in original.iter().enumerate() {
        assert_eq!(&device_block(&mut device, block as u64), bytes);
    }

    cache.mark_dirty(third);
    let fourth_record = cache
        .read_without_writeback(&mut device, fourth, AbsoluteBN::new(3), 0)
        .expect("load fourth");
    assert_eq!(fourth_record.inode.i_size_lo, 44);
    assert!(cache.get(fourth).is_none());
    assert!(cache.get(first).expect("first dirty").dirty);
    assert!(cache.get(third).expect("third dirty").dirty);
    assert_eq!(cache.stats().total_entries, 2);
    assert_eq!(cache.stats().dirty_entries, 2);

    let resident = cache
        .read_without_writeback(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("resident dirty record");
    assert_eq!(resident.inode.i_size_lo, 0x5a5a_5a5a);
    assert!(resident.dirty);
    assert!(resident.raw_inode().iter().all(|byte| *byte == 0x5a));
    for (block, bytes) in original.iter().enumerate() {
        assert_eq!(&device_block(&mut device, block as u64), bytes);
    }

    // Two clean records: the least recently used one is replaced.
    let mut device = encoded_device(&[(0, 0, 11), (1, 0, 22), (2, 0, 33)]);
    let mut cache = InodeCache::new(2, size);
    cache
        .read_without_writeback(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("load first");
    cache
        .read_without_writeback(&mut device, second, AbsoluteBN::new(1), 0)
        .expect("load second");
    cache.get_mut(first).expect("touch first");
    cache
        .read_without_writeback(&mut device, third, AbsoluteBN::new(2), 0)
        .expect("load third");
    assert!(cache.get(first).is_some());
    assert!(cache.get(second).is_none());
    assert!(cache.get(third).is_some());
    assert_eq!(cache.stats().total_entries, 2);
    assert_eq!(cache.stats().dirty_entries, 0);
}

#[test]
fn modify_when_the_cache_is_full_of_dirty_inodes_writes_through() {
    let size = DEFAULT_INODE_SIZE as usize;
    let first = InodeNumber::new(1).unwrap();
    let second = InodeNumber::new(2).unwrap();
    let mut device = encoded_device(&[(1, 128, 22)]);
    let mut cache = InodeCache::new(1, size);
    cache
        .initialize_zeroed(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("install first");
    cache.mark_dirty(first);
    let first_block = device_block(&mut device, 0);
    assert_eq!(first_block, alloc::vec![0xff; BLOCK_SIZE]);

    cache
        .modify(
            &mut device,
            second,
            AbsoluteBN::new(1),
            128,
            |inode, raw| {
                inode.i_size_lo = 77;
                raw[4..8].copy_from_slice(&77u32.to_le_bytes());
                Ok(())
            },
        )
        .expect("modify second");
    assert!(cache.get(first).expect("first stays").dirty);
    assert!(cache.get(second).is_none());
    let second_block = device_block(&mut device, 1);
    assert_eq!(
        &second_block[128..128 + size],
        encoded_record(77).as_slice()
    );
    assert!(second_block[..128].iter().all(|byte| *byte == 0xff));
    assert!(second_block[128 + size..].iter().all(|byte| *byte == 0xff));
    assert_eq!(device_block(&mut device, 0), first_block);

    let before = device_block(&mut device, 1);
    let cause = Ext4Error::no_space();
    assert_eq!(
        cache.modify(&mut device, second, AbsoluteBN::new(1), 128, |_, _| Err(
            cause
        )),
        Err(cause)
    );
    assert!(cache.get(first).expect("first stays").dirty);
    assert!(cache.get(second).is_none());
    assert_eq!(cache.stats().total_entries, 1);
    assert_eq!(cache.stats().dirty_entries, 1);
    assert_eq!(device_block(&mut device, 1), before);

    // A full cache with a clean record replaces it instead.
    let mut device = encoded_device(&[(0, 0, 11), (1, 128, 22)]);
    let mut cache = InodeCache::new(1, size);
    cache
        .read_without_writeback(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("load clean first");
    cache
        .modify(
            &mut device,
            second,
            AbsoluteBN::new(1),
            128,
            |inode, raw| {
                inode.i_size_lo = 77;
                raw[4..8].copy_from_slice(&77u32.to_le_bytes());
                Ok(())
            },
        )
        .expect("modify second");
    assert!(cache.get(first).is_none());
    let cached = cache.get(second).expect("second replaces clean record");
    assert_eq!(cached.inode.i_size_lo, 77);
    assert_eq!(cached.raw_inode(), encoded_record(77).as_slice());
    #[cfg(feature = "USE_MULTILEVEL_CACHE")]
    {
        assert!(cached.dirty);
        let block = device_block(&mut device, 1);
        assert_eq!(&block[128..128 + size], encoded_record(22).as_slice());
    }
    #[cfg(not(feature = "USE_MULTILEVEL_CACHE"))]
    {
        assert!(!cached.dirty);
        let block = device_block(&mut device, 1);
        assert_eq!(&block[128..128 + size], encoded_record(77).as_slice());
    }
}

#[test]
fn initialize_zeroed_when_the_cache_is_full_of_dirty_inodes_writes_through() {
    let size = DEFAULT_INODE_SIZE as usize;
    let first = InodeNumber::new(1).unwrap();
    let second = InodeNumber::new(2).unwrap();
    let mut device = encoded_device(&[]);
    let mut cache = InodeCache::new(1, size);
    cache
        .initialize_zeroed(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("install first");
    cache.mark_dirty(first);
    let first_block = device_block(&mut device, 0);

    cache
        .initialize_zeroed(&mut device, second, AbsoluteBN::new(1), 64)
        .expect("initialize second");
    assert!(cache.get(first).expect("first stays").dirty);
    assert!(cache.get(second).is_none());
    assert_eq!(cache.stats().total_entries, 1);
    let block = device_block(&mut device, 1);
    assert!(block[64..64 + size].iter().all(|byte| *byte == 0));
    assert!(block[..64].iter().all(|byte| *byte == 0xff));
    assert!(block[64 + size..].iter().all(|byte| *byte == 0xff));
    assert_eq!(device_block(&mut device, 0), first_block);
}

#[test]
fn a_load_that_replaces_a_dirty_record_writes_it_first() {
    let size = DEFAULT_INODE_SIZE as usize;
    let [first, second] = [1, 2].map(|number| InodeNumber::new(number).unwrap());
    let mut device = encoded_device(&[(1, 128, 22)]);
    let mut cache = InodeCache::new(1, size);
    cache
        .initialize_zeroed(&mut device, first, AbsoluteBN::new(0), 0)
        .expect("install first");
    cache.mark_dirty(first);

    let loaded = cache
        .get_or_load(&mut device, second, AbsoluteBN::new(1), 128)
        .expect("load second");
    assert_eq!(loaded.inode.i_size_lo, 22);
    assert!(cache.get(first).is_none());
    let block = device_block(&mut device, 0);
    assert!(block[..size].iter().all(|byte| *byte == 0));
    assert!(block[size..].iter().all(|byte| *byte == 0xff));
}

#[test]
fn a_zeroed_record_may_end_the_table_block_but_not_pass_it() {
    let (mut cache, mut device, _) = populated_cache();
    let number = InodeNumber::new(2).unwrap();
    let last = BLOCK_SIZE - DEFAULT_INODE_SIZE as usize;

    cache
        .initialize_zeroed(&mut device, number, AbsoluteBN::new(1), last)
        .unwrap();
    assert_eq!(cache.get(number).unwrap().offset_in_block, last);

    let past = InodeNumber::new(3).unwrap();
    assert!(
        cache
            .initialize_zeroed(&mut device, past, AbsoluteBN::new(1), last + 1)
            .is_err()
    );
    assert!(cache.get(past).is_none());
}

#[test]
fn a_full_cache_evicts_the_record_used_longest_ago() {
    let (_, mut device, _) = populated_cache();
    let mut cache = InodeCache::new(2, DEFAULT_INODE_SIZE as usize);
    let [first, second, third] = [2, 3, 4].map(|number| InodeNumber::new(number).unwrap());
    cache
        .initialize_zeroed(&mut device, first, AbsoluteBN::new(1), 0)
        .unwrap();
    cache
        .initialize_zeroed(
            &mut device,
            second,
            AbsoluteBN::new(1),
            DEFAULT_INODE_SIZE as usize,
        )
        .unwrap();
    assert!(cache.get_mut(first).is_some());

    cache
        .initialize_zeroed(
            &mut device,
            third,
            AbsoluteBN::new(1),
            2 * DEFAULT_INODE_SIZE as usize,
        )
        .unwrap();

    assert_eq!(cache.stats().total_entries, 2);
    assert!(cache.get(first).is_some());
    assert!(cache.get(second).is_none());
    assert!(cache.get(third).is_some());
}

#[test]
fn a_pending_load_and_a_reader_name_themselves_when_debug_printed() {
    let (mut cache, _, number) = populated_cache();
    let pending = cache.prepare_load(number);
    assert!(alloc::format!("{pending:?}").starts_with("InodeLoadVersion"));
    assert!(alloc::format!("{:?}", cache.reader()).starts_with("InodeCacheReader"));
}
