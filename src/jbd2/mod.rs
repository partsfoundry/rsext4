//! JBD2 journal support for the ext4 implementation.

#[allow(clippy::module_inception)]
pub mod jbd2;
/// Journal implementation data structures.
pub mod jbdstruct;
mod journal_map;
mod log_run;

pub(crate) use journal_map::{JournalMap, JournalMapBuilder};
