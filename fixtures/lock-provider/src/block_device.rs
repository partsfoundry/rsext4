use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicI64, Ordering};

use rsext4::{
    BLOCK_SIZE, BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4Error, Ext4Result,
    Ext4Timestamp, SectorId,
};

const DISK_BLOCKS: usize = 8 * 1024;
const DISK_BYTES: usize = DISK_BLOCKS * BLOCK_SIZE;

pub(crate) struct MemoryDisk {
    bytes: Vec<u8>,
    clock: AtomicI64,
}

impl MemoryDisk {
    pub(crate) fn new() -> Self {
        Self {
            bytes: vec![0; DISK_BYTES],
            clock: AtomicI64::new(1_700_000_000),
        }
    }

    fn block_count(&self) -> u64 {
        (self.bytes.len() / BLOCK_SIZE) as u64
    }
}

impl BlockIo for MemoryDisk {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector
            .as_usize()?
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        let end = start
            .checked_add(buffer.len())
            .ok_or_else(Ext4Error::overflow)?;
        if end > self.bytes.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                self.block_count(),
            ));
        }
        buffer.copy_from_slice(&self.bytes[start..end]);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector
            .as_usize()?
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        let end = start
            .checked_add(buffer.len())
            .ok_or_else(Ext4Error::overflow)?;
        if end > self.bytes.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                self.block_count(),
            ));
        }
        self.bytes[start..end].copy_from_slice(buffer);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.block_count())
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for MemoryDisk {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.clock.fetch_add(1, Ordering::Relaxed);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}
