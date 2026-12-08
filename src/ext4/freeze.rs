//! Leaving a mounted volume clean between writes.
//!
//! A freeze drains the journal and clears `RECOVER`, so the medium reads as
//! cleanly unmounted while the mount stays open. The next change publishes
//! `RECOVER` again before anything reaches the log. The order is the one
//! unmount and remount already follow: `RECOVER` is cleared only after every
//! transaction has checkpointed and the journal start is zero, and it is set
//! with a Force Unit Access write before the log holds anything to replay.

use super::sync::{clean_superblock, write_superblock_home};
use super::*;

impl Ext4FileSystem {
    /// Commits every transaction, checkpoints it home and writes a clean
    /// superblock. Returns `false` when the volume can only be committed:
    /// without a journal, or while an orphan is live, since an orphan list
    /// under a clean superblock would not be reaped at the next mount.
    ///
    /// Once the clean write is attempted the volume counts as frozen even if
    /// the write fails, because a failed write may still reach the medium.
    /// The next change then publishes `RECOVER` first, whatever the medium
    /// holds.
    pub(crate) fn freeze<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<bool> {
        if block_dev.recovery_withdrawn() {
            self.sync_filesystem(block_dev)?;
            return Ok(true);
        }
        if !self.superblock.has_journal()
            || !block_dev.is_use_journal()
            || self.superblock.s_last_orphan != 0
        {
            self.sync_filesystem(block_dev)?;
            return Ok(false);
        }

        let previous_superblock = self.superblock;
        let previous_superblock_dirty = self.superblock_dirty;
        let drained = self
            .sync_filesystem(block_dev)
            .and_then(|()| block_dev.umount_commit());
        if let Err(error) = drained {
            self.superblock = previous_superblock;
            self.superblock_dirty = previous_superblock_dirty;
            return Err(error);
        }

        let clean = clean_superblock(self.superblock);
        block_dev.set_recovery_withdrawn(true);
        self.superblock = clean;
        self.superblock_dirty = false;
        write_superblock_home(block_dev, &clean)?;
        Ok(true)
    }

    /// Publishes `RECOVER` again, with the state a writable mount keeps,
    /// before a change after a freeze. On failure the volume stays frozen and
    /// the change is refused; the next change tries again.
    pub(crate) fn thaw<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<()> {
        if !block_dev.recovery_withdrawn() {
            return Ok(());
        }
        let mut dirty = self.superblock;
        dirty.s_state &= !Ext4Superblock::EXT4_VALID_FS;
        dirty.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
        dirty.update_checksum();
        write_superblock_home(block_dev, &dirty)?;
        self.superblock = dirty;
        block_dev.set_recovery_withdrawn(false);
        Ok(())
    }
}
