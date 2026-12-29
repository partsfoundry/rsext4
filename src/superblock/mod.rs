//! Ext4 superblock definitions, helpers, and disk encoding.

mod constants;
mod default;
mod disk;
mod features;
mod geometry;
#[cfg(kani)]
mod kani_proofs;
#[cfg(test)]
#[cfg(not(miri))]
mod tests;
mod types;
#[cfg(feature = "verus")]
mod verification;

pub use types::{Ext4Superblock, UUID};
