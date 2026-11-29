//! Tests for the compact directory record length and the entry iterator.

use alloc::vec::Vec;

use super::*;

#[test]
fn a_zero_or_all_ones_record_length_spans_the_block() {
    assert_eq!(decode_directory_record_length(0, 4096), 4096);
    assert_eq!(decode_directory_record_length(u16::MAX, 65_536), 65_536);
}

#[test]
fn a_small_record_length_decodes_as_itself() {
    assert_eq!(decode_directory_record_length(12, 4096), 12);
    assert_eq!(decode_directory_record_length(0x1004, 65_536), 0x1004);
}

#[test]
fn the_low_bits_of_a_record_length_become_bits_sixteen_and_seventeen() {
    assert_eq!(decode_directory_record_length(1, 262_144), 65_536);
    assert_eq!(decode_directory_record_length(0x8005, 262_144), 0x1_8004);
    assert_eq!(
        decode_directory_record_length(0xFFFF - 1, 262_144),
        0x2_FFFC
    );
}

#[test]
fn a_record_longer_than_its_block_is_refused() {
    assert_eq!(encode_directory_record_length(4100, 4096), None);
    assert_eq!(encode_directory_record_length(4096, 4096), Some(4096));
}

#[test]
fn a_block_larger_than_the_format_allows_is_refused() {
    assert_eq!(encode_directory_record_length(12, (1 << 18) + 4), None);
    assert_eq!(encode_directory_record_length(1 << 18, 1 << 18), Some(0));
}

#[test]
fn a_record_length_that_is_not_a_multiple_of_four_is_refused() {
    assert_eq!(encode_directory_record_length(10, 4096), None);
    assert_eq!(encode_directory_record_length(12, 4096), Some(12));
}

#[test]
fn the_largest_record_below_sixty_five_thousand_five_hundred_thirty_six_encodes_as_itself() {
    assert_eq!(
        encode_directory_record_length(65_532, 1 << 17),
        Some(65_532)
    );
}

#[test]
fn a_record_of_exactly_sixty_five_thousand_five_hundred_thirty_six_bytes_is_split() {
    assert_eq!(encode_directory_record_length(65_536, 1 << 17), Some(1));
}

#[test]
fn a_record_that_spans_the_block_encodes_as_the_block_marker() {
    assert_eq!(
        encode_directory_record_length(65_536, 65_536),
        Some(u16::MAX)
    );
    assert_eq!(encode_directory_record_length(1 << 17, 1 << 17), Some(0));
}

#[test]
fn a_long_record_keeps_its_high_bits_in_the_low_bits_of_the_field() {
    assert_eq!(
        encode_directory_record_length(0x1_8004, 1 << 18),
        Some(0x8005)
    );
    assert_eq!(
        encode_directory_record_length(0x2_1238, 1 << 18),
        Some(0x123A)
    );
    assert_eq!(
        encode_directory_record_length(0x3_FFFC, 1 << 18),
        Some(0xFFFF)
    );
}

#[test]
fn encoding_then_decoding_returns_the_record_length() {
    for record_len in [12, 4096, 65_532, 65_536, 0x1_8004, 0x2_1238, 0x3_0004] {
        let encoded = encode_directory_record_length(record_len, 1 << 18).unwrap();
        assert_eq!(decode_directory_record_length(encoded, 1 << 18), record_len);
    }
}

/// An entry of `rec_len` bytes at the start of a buffer of `buffer_len`.
fn entry(inode: u32, rec_len: u16, name: &[u8], buffer_len: usize) -> Vec<u8> {
    let mut bytes = alloc::vec![0; buffer_len];
    bytes[..4].copy_from_slice(&inode.to_le_bytes());
    bytes[4..6].copy_from_slice(&rec_len.to_le_bytes());
    bytes[6] = name.len() as u8;
    bytes[7] = 1;
    bytes[8..8 + name.len()].copy_from_slice(name);
    bytes
}

#[test]
fn an_entry_of_exactly_eight_bytes_parses_with_an_empty_name() {
    let bytes = entry(5, 8, b"", 8);
    let info = Ext4DirEntryInfo::parse_from_bytes(&bytes).unwrap();
    assert_eq!((info.inode, info.file_type, info.name), (5, 1, &b""[..]));
}

#[test]
fn fewer_than_eight_bytes_do_not_parse() {
    let bytes = entry(5, 8, b"", 8);
    assert!(Ext4DirEntryInfo::parse_from_bytes(&bytes[..7]).is_none());
    assert!(Ext4DirEntryInfo::parse_from_bytes(&bytes[..3]).is_none());
}

#[test]
fn a_record_length_of_eight_is_the_smallest_accepted() {
    assert!(Ext4DirEntryInfo::parse_from_bytes(&entry(5, 8, b"a", 12)).is_some());
    assert!(Ext4DirEntryInfo::parse_from_bytes(&entry(5, 7, b"a", 12)).is_none());
}

#[test]
fn a_name_longer_than_the_bytes_given_does_not_parse() {
    let mut bytes = entry(5, 12, b"abcd", 12);
    bytes[6] = 5;
    assert!(Ext4DirEntryInfo::parse_from_bytes(&bytes).is_none());
    bytes[6] = 4;
    assert!(Ext4DirEntryInfo::parse_from_bytes(&bytes).is_some());
}

#[test]
fn an_entry_with_inode_zero_does_not_parse() {
    assert!(Ext4DirEntryInfo::parse_from_bytes(&entry(0, 12, b"abcd", 12)).is_none());
}

#[test]
fn the_iterator_yields_an_entry_of_exactly_eight_bytes_at_the_end() {
    let mut block = entry(2, 12, b"abcd", 20);
    block[12..].copy_from_slice(&entry(3, 8, b"", 8));
    let found: Vec<(u32, usize)> = DirEntryIterator::new(&block)
        .map(|(info, offset)| (info.inode, offset))
        .collect();
    assert_eq!(found, [(2, 0), (3, 12)]);
}

#[test]
fn the_iterator_stops_at_a_tail_shorter_than_an_entry_header() {
    let mut block = entry(2, 12, b"abcd", 17);
    block[12..].copy_from_slice(&[9, 0, 0, 0, 0]);
    let found: Vec<u32> = DirEntryIterator::new(&block)
        .map(|(info, _)| info.inode)
        .collect();
    assert_eq!(found, [2]);
}

#[test]
fn the_iterator_stops_at_a_record_longer_than_the_rest_of_the_block() {
    let block = entry(2, 16, b"abcd", 12);
    assert_eq!(DirEntryIterator::new(&block).count(), 0);
}

#[test]
fn the_iterator_skips_an_entry_with_inode_zero() {
    let mut block = entry(0, 12, b"abcd", 24);
    block[12..].copy_from_slice(&entry(4, 12, b"efgh", 12));
    let found: Vec<(u32, usize)> = DirEntryIterator::new(&block)
        .map(|(info, offset)| (info.inode, offset))
        .collect();
    assert_eq!(found, [(4, 12)]);
}

#[test]
fn a_name_of_the_longest_length_the_format_stores_parses() {
    let name = [b'n'; 255];
    let bytes = entry(5, 264, &name, 264);
    let info = Ext4DirEntryInfo::parse_from_bytes(&bytes).unwrap();
    assert_eq!(info.name, &name[..]);
}

#[test]
fn the_iterator_moves_past_each_record_it_reads() {
    let mut block = entry(2, 12, b"abcd", 24);
    block[12..].copy_from_slice(&entry(3, 12, b"efgh", 12));
    let found: Vec<(u32, usize)> = DirEntryIterator::new(&block)
        .take(3)
        .map(|(info, offset)| (info.inode, offset))
        .collect();
    assert_eq!(found, [(2, 0), (3, 12)]);
}
