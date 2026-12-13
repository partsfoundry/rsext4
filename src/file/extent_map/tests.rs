//! Tests that pin the legacy file size limit and the merging of adjacent
//! mappings in an extent report.

use alloc::{vec, vec::Vec};

use super::*;

fn extent(logical_start: u64, physical_start: u64, length: u64) -> FileExtent {
    FileExtent {
        logical_start,
        physical_start,
        length,
        state: FileExtentState::Initialized,
        merged: false,
    }
}

fn pushed(first: FileExtent, second: FileExtent) -> Vec<FileExtent> {
    let mut output = Vec::new();
    push_overlapping_extent(&mut output, 0, u64::MAX, first).unwrap();
    push_overlapping_extent(&mut output, 0, u64::MAX, second).unwrap();
    output
}

#[test]
fn a_mapping_that_continues_the_previous_one_is_merged_into_it() {
    assert_eq!(
        pushed(extent(0, 8192, 4096), extent(4096, 12288, 4096)),
        vec![extent(0, 8192, 8192)]
    );
}

#[test]
fn a_mapping_after_a_logical_gap_is_kept_apart() {
    let first = extent(0, 8192, 4096);
    let second = extent(8192, 12288, 4096);
    assert_eq!(pushed(first, second), vec![first, second]);
}

#[test]
fn a_mapping_after_a_physical_gap_is_kept_apart() {
    let first = extent(0, 8192, 4096);
    let second = extent(4096, 16384, 4096);
    assert_eq!(pushed(first, second), vec![first, second]);
}

#[test]
fn a_mapping_in_another_state_is_kept_apart() {
    let first = extent(0, 8192, 4096);
    let second = FileExtent {
        state: FileExtentState::Unwritten,
        ..extent(4096, 12288, 4096)
    };
    assert_eq!(pushed(first, second), vec![first, second]);
}

#[test]
fn a_merged_legacy_mapping_is_kept_apart_from_an_extent_mapping() {
    let first = extent(0, 8192, 4096);
    let second = FileExtent {
        merged: true,
        ..extent(4096, 12288, 4096)
    };
    assert_eq!(pushed(first, second), vec![first, second]);
}

#[test]
fn the_legacy_limit_for_four_kibibyte_blocks_without_huge_files_is_bounded_by_the_block_count() {
    // 2^32 - 1 sectors of 512 bytes, less the indirect blocks that map them,
    // as Linux ext4_max_bitmap_size computes it.
    assert_eq!(
        maximum_legacy_bytes(12, 3, 1024, false).unwrap(),
        2_196_873_666_560
    );
}

#[test]
fn the_legacy_limit_for_sixty_four_kibibyte_blocks_stops_inside_the_double_indirect_tree() {
    // The block count limit leaves fewer blocks past the single indirect
    // block than one double indirect block maps.
    assert_eq!(
        maximum_legacy_bytes(16, 7, 16384, false).unwrap(),
        2_198_888_906_752
    );
}

#[test]
fn the_legacy_limit_with_huge_files_stops_one_block_below_two_to_the_forty_eighth() {
    // No mountable block size holds a tree larger than 2^48 blocks, so this
    // pointer count is the one that makes the huge file bound decide.
    assert_eq!(
        maximum_legacy_bytes(12, 3, 65536, true).unwrap(),
        1_152_903_912_152_358_912
    );
}

#[test]
fn a_query_covers_the_blocks_its_first_and_last_bytes_lie_in() {
    let query = |start, end| ExtentQuery {
        start,
        end,
        block_size: 1024,
    };
    assert_eq!(query(0, 1).blocks(), 0..1);
    assert_eq!(query(3 * 1024 + 1, 5 * 1024).blocks(), 3..5);
    assert_eq!(query(3 * 1024, 5 * 1024 + 1).blocks(), 3..6);
}
