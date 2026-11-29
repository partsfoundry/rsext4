use super::*;

fn device() -> Jbd2Dev<TestBlockDevice> {
    Jbd2Dev::initial_jbd2dev(0, TestBlockDevice::new(1024), false)
}

#[test]
fn a_new_cache_keeps_its_own_blocks() {
    let cache = DataBlockCache::new(8, BLOCK_SIZE);
    assert!(!cache.uses_shared_device_cache());
}

#[test]
fn a_shared_device_cache_reads_an_uncached_block_without_keeping_it() {
    let mut cache = DataBlockCache::new(8, BLOCK_SIZE);
    let mut device = device();
    cache.use_shared_device_cache(&mut device).unwrap();
    assert!(cache.uses_shared_device_cache());

    cache.get_or_load(&mut device, AbsoluteBN::new(10)).unwrap();

    assert_eq!(cache.stats().total_entries, 0);
}

#[test]
fn an_invalidated_block_leaves_the_eviction_order() {
    let mut cache = DataBlockCache::new(1, BLOCK_SIZE);
    let mut device = device();
    cache.create_new(&mut device, AbsoluteBN::new(10)).unwrap();
    cache.invalidate(AbsoluteBN::new(10));
    cache.create_new(&mut device, AbsoluteBN::new(11)).unwrap();

    // The cache is full, so making a third block evicts the second; an
    // eviction order that still named the first block would evict nothing.
    cache.create_new(&mut device, AbsoluteBN::new(12)).unwrap();

    assert_eq!(cache.stats().total_entries, 1);
    assert!(cache.get(AbsoluteBN::new(11)).is_none());
    assert!(cache.get(AbsoluteBN::new(12)).is_some());
}

#[test]
fn marking_a_loaded_block_dirty_counts_it_as_dirty() {
    let mut cache = DataBlockCache::new(8, BLOCK_SIZE);
    let mut device = device();
    cache.get_or_load(&mut device, AbsoluteBN::new(10)).unwrap();
    assert_eq!(cache.stats().dirty_entries, 0);

    cache.mark_dirty(AbsoluteBN::new(10));

    assert_eq!(cache.stats().dirty_entries, 1);
}

#[test]
fn a_run_buffer_longer_than_the_run_is_accepted_and_a_shorter_one_is_refused() {
    let mut cache = DataBlockCache::new(8, BLOCK_SIZE);
    let mut device = device();
    let mut long = alloc::vec![0x5a; BLOCK_SIZE * 2];

    cache
        .write_run(&mut device, AbsoluteBN::new(10), 1, &long)
        .unwrap();
    long.fill(0);
    cache
        .read_run(&mut device, AbsoluteBN::new(10), 1, &mut long)
        .unwrap();
    assert_eq!(long[..BLOCK_SIZE], [0x5a; BLOCK_SIZE]);

    let mut short = alloc::vec![0; BLOCK_SIZE - 1];
    assert!(
        cache
            .write_run(&mut device, AbsoluteBN::new(10), 1, &short)
            .is_err()
    );
    assert!(
        cache
            .read_run(&mut device, AbsoluteBN::new(10), 1, &mut short)
            .is_err()
    );
}

#[test]
fn a_run_write_refreshes_each_cached_block_with_its_own_part_of_the_run() {
    let mut cache = DataBlockCache::new(8, BLOCK_SIZE);
    let mut device = device();
    cache.get_or_load(&mut device, AbsoluteBN::new(10)).unwrap();
    cache.get_or_load(&mut device, AbsoluteBN::new(11)).unwrap();
    let mut run = alloc::vec![1; BLOCK_SIZE * 2];
    run[BLOCK_SIZE..].fill(2);

    cache
        .write_run(&mut device, AbsoluteBN::new(10), 2, &run)
        .unwrap();

    assert_eq!(
        cache.get(AbsoluteBN::new(10)).unwrap().data[..],
        run[..BLOCK_SIZE]
    );
    assert_eq!(
        cache.get(AbsoluteBN::new(11)).unwrap().data[..],
        run[BLOCK_SIZE..]
    );
}

#[cfg(feature = "USE_MULTILEVEL_CACHE")]
#[test]
fn flushing_one_dirty_block_as_data_or_metadata_leaves_it_clean() {
    let mut cache = DataBlockCache::new(8, BLOCK_SIZE);
    let mut device = device();
    cache
        .modify_new(&mut device, AbsoluteBN::new(10), |data| data.fill(0xa5))
        .unwrap();
    assert!(cache.get(AbsoluteBN::new(10)).unwrap().dirty);

    cache.flush(&mut device, AbsoluteBN::new(10)).unwrap();

    assert!(!cache.get(AbsoluteBN::new(10)).unwrap().dirty);
    assert_eq!(cache.stats().dirty_entries, 0);

    cache
        .modify_new(&mut device, AbsoluteBN::new(11), |data| data.fill(0x5a))
        .unwrap();
    cache
        .flush_metadata(&mut device, AbsoluteBN::new(11))
        .unwrap();

    assert!(!cache.get(AbsoluteBN::new(11)).unwrap().dirty);
    assert_eq!(cache.stats().dirty_entries, 0);
}

#[test]
fn a_touched_block_outlives_a_block_loaded_after_it() {
    let mut cache = DataBlockCache::new(2, BLOCK_SIZE);
    let mut device = device();
    cache.get_or_load(&mut device, AbsoluteBN::new(10)).unwrap();
    cache.get_or_load(&mut device, AbsoluteBN::new(11)).unwrap();
    assert!(cache.get_mut(AbsoluteBN::new(10)).is_some());

    // The cache is full, so loading a third block evicts the one used least
    // recently, which the access to the first block has made the second.
    cache.get_or_load(&mut device, AbsoluteBN::new(12)).unwrap();

    assert!(cache.get(AbsoluteBN::new(10)).is_some());
    assert!(cache.get(AbsoluteBN::new(11)).is_none());
    assert!(cache.get(AbsoluteBN::new(12)).is_some());
}
