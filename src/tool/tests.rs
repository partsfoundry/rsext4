//! Tests that pin the values the deterministic identifier helpers produce.

use super::*;

#[test]
fn the_word_identifier_is_the_same_on_every_call() {
    assert_eq!(generate_uuid().0, [1, 0, 0, 1]);
}

#[test]
fn the_byte_identifier_is_the_same_on_every_call() {
    assert_eq!(
        generate_uuid_8(),
        [1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1]
    );
}
