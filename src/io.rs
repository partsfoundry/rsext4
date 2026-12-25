//! Synchronous block I/O capabilities required by the portable ext4 core.

use bitflags::bitflags;

use crate::error::{Ext4Error, Ext4Result};

/// Typed logical sector identifier exposed by a block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct SectorId(u64);

impl SectorId {
    /// Creates a sector identifier from its raw logical-sector number.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw logical-sector number.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Converts this sector number to the host `usize` width.
    ///
    /// Returns an overflow error when the value cannot be represented.
    pub fn as_usize(self) -> Ext4Result<usize> {
        usize::try_from(self.0).map_err(|_| Ext4Error::overflow())
    }

    /// Converts this sector number to a 32-bit sector count or index.
    ///
    /// Returns an overflow error when the value cannot be represented.
    pub fn to_u32(self) -> Ext4Result<u32> {
        u32::try_from(self.0).map_err(|_| Ext4Error::overflow())
    }

    /// Adds `count` logical sectors, returning an overflow error on wrap.
    pub fn checked_add(self, count: u32) -> Ext4Result<Self> {
        self.0
            .checked_add(u64::from(count))
            .map(Self)
            .ok_or_else(Ext4Error::overflow)
    }
}

/// Immutable geometry of the injected block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceGeometry {
    /// Size of one addressable logical sector in bytes.
    pub logical_block_size: u32,
    /// Preferred physical block size reported to callers, in bytes.
    pub physical_block_size: u32,
    /// Total device capacity in logical sectors.
    pub block_count: u64,
}

/// One zero-filled extent in the device's logical-sector units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorRange {
    /// First logical sector; no partition-relative translation is implicit.
    pub start: SectorId,
    /// Number of sectors; zero denotes an empty extent.
    pub count: u32,
}

impl DeviceGeometry {
    /// Creates geometry with the physical block size initially equal to
    /// `logical_block_size`.
    pub const fn new(logical_block_size: u32, block_count: u64) -> Self {
        Self {
            logical_block_size,
            physical_block_size: logical_block_size,
            block_count,
        }
    }

    /// Overrides the physical block size while preserving logical-sector I/O.
    pub const fn with_physical_block_size(mut self, physical_block_size: u32) -> Self {
        self.physical_block_size = physical_block_size;
        self
    }
}

/// Optional durability and maintenance operations provided by a device.
///
/// Setting `fua` requires [`BlockIo::write_with_flags`] to implement
/// [`WriteFlags::FUA`]. A device that cannot do so must leave `fua` clear; the
/// filesystem-block adapter may then emulate FUA with an advertised `flush`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceCapabilities {
    /// Whether the device rejects all write operations.
    pub read_only: bool,
    /// Whether [`BlockIo::flush`] durably commits prior writes.
    pub flush: bool,
    /// Whether [`BlockIo::barrier`] enforces write ordering.
    pub barrier: bool,
    /// Whether [`BlockIo::write_with_flags`] honors [`WriteFlags::FUA`].
    pub fua: bool,
    /// Whether [`BlockIo::discard`] can release device sectors.
    pub discard: bool,
}

bitflags! {
    /// Durability requirements attached to one block write.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct WriteFlags: u8 {
        /// Force the write and prior writes to stable storage before completion.
        const FUA = 1 << 0;
        /// Marks the write as filesystem metadata rather than user payload.
        const METADATA = 1 << 1;
    }
}

/// Low-level synchronous sector I/O interface used by the filesystem core.
///
/// Device lifecycle, asynchronous completion, IRQ handling, and OS locking are
/// deliberately outside this boundary. Addresses and counts are always in the
/// device's logical-sector units; ext4 filesystem blocks are translated by the
/// core's private block layer.
pub trait BlockIo {
    /// Writes exactly `count * geometry().logical_block_size` bytes.
    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()>;

    /// Reads exactly `count * geometry().logical_block_size` bytes.
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()>;

    /// Writes zeros to every extent, preserving gaps and validating all bounds
    /// before the first write. Success means all I/O has completed, not that it
    /// is durable: callers still own flush/commit ordering. Errors may leave a
    /// partially zeroed medium, but no writes may remain in flight on return.
    /// The default uses bounded ordinary writes; optimized backends may batch
    /// ranges or use a guaranteed-zero operation, never discard alone.
    fn write_zeroes(&mut self, ranges: &[SectorRange]) -> Ext4Result<()> {
        let geometry = self.geometry();
        let block_size = geometry.logical_block_size as usize;
        if block_size == 0 {
            return Err(Ext4Error::invalid_input());
        }
        for range in ranges {
            if range
                .start
                .raw()
                .checked_add(u64::from(range.count))
                .is_none_or(|end| end > geometry.block_count)
            {
                return Err(Ext4Error::invalid_input());
            }
        }
        let maximum = ranges.iter().map(|range| range.count).max().unwrap_or(0);
        if maximum == 0 {
            return Ok(());
        }
        if self.capabilities().read_only {
            return Err(Ext4Error::read_only());
        }
        let buffered = (2 * 1024 * 1024 / block_size).max(1).min(maximum as usize);
        let bytes = buffered
            .checked_mul(block_size)
            .ok_or_else(Ext4Error::overflow)?;
        let mut zeroes = alloc::vec::Vec::new();
        zeroes
            .try_reserve_exact(bytes)
            .map_err(|_| Ext4Error::no_memory())?;
        zeroes.resize(bytes, 0);
        for range in ranges {
            let mut offset = 0;
            while offset < range.count {
                let count = (range.count - offset).min(buffered as u32);
                self.write(
                    &zeroes[..count as usize * block_size],
                    range.start.checked_add(offset)?,
                    count,
                )?;
                offset += count;
            }
        }
        Ok(())
    }

    /// Writes with an explicit durability requirement.
    ///
    /// Implementations that advertise [`DeviceCapabilities::fua`] must honor
    /// [`WriteFlags::FUA`] here. The default deliberately rejects FUA instead
    /// of reporting false durability.
    fn write_with_flags(
        &mut self,
        buffer: &[u8],
        sector: SectorId,
        count: u32,
        flags: WriteFlags,
    ) -> Ext4Result<()> {
        if flags.is_empty() || flags == WriteFlags::METADATA {
            self.write(buffer, sector, count)
        } else {
            Err(Ext4Error::unsupported())
        }
    }

    /// Returns immutable device geometry.
    fn geometry(&self) -> DeviceGeometry;

    /// Returns optional operations supported by this device.
    fn capabilities(&self) -> DeviceCapabilities;

    /// Flushes device state to stable storage.
    fn flush(&mut self) -> Ext4Result<()>;

    /// Establishes an ordering barrier when supported by the device.
    fn barrier(&mut self) -> Ext4Result<()> {
        Err(Ext4Error::unsupported())
    }

    /// Discards a logical device-sector range when supported by the device.
    fn discard(&mut self, _start: SectorId, _count: u32) -> Ext4Result<()> {
        Err(Ext4Error::unsupported())
    }
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::Ext4ErrorKind;

    /// A device held in memory. It refuses a write of no sectors and every
    /// write past `writes_left`, so a zeroing loop that never ends returns an
    /// error instead of running on.
    struct MemoryIo {
        data: Vec<u8>,
        writes_left: usize,
    }

    impl BlockIo for MemoryIo {
        fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
            if count == 0 || self.writes_left == 0 {
                return Err(Ext4Error::io());
            }
            self.writes_left -= 1;
            let start = sector.as_usize()? * 512;
            self.data[start..start + buffer.len()].copy_from_slice(buffer);
            Ok(())
        }

        fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
            let start = sector.as_usize()? * 512;
            buffer.copy_from_slice(&self.data[start..start + buffer.len()]);
            Ok(())
        }

        fn geometry(&self) -> DeviceGeometry {
            DeviceGeometry::new(512, (self.data.len() / 512) as u64)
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

    #[test]
    fn zero_ranges_validate_before_writing_and_preserve_gaps() {
        let mut io = MemoryIo {
            data: alloc::vec![0xa5; 8 * 512],
            writes_left: 8,
        };
        let ranges = [
            SectorRange {
                start: SectorId::new(1),
                count: 2,
            },
            SectorRange {
                start: SectorId::new(6),
                count: 2,
            },
        ];
        assert!(
            io.write_zeroes(&[
                ranges[0],
                SectorRange {
                    start: SectorId::new(8),
                    count: 1
                }
            ])
            .is_err()
        );
        assert!(
            io.data.iter().all(|&byte| byte == 0xa5),
            "invalid suffix must not write its valid prefix"
        );
        io.write_zeroes(&ranges).unwrap();
        for (block, bytes) in io.data.as_chunks::<512>().0.iter().enumerate() {
            let expected = if (1..3).contains(&block) || block >= 6 {
                0
            } else {
                0xa5
            };
            assert!(bytes.iter().all(|&byte| byte == expected));
        }
    }

    #[test]
    fn optional_durability_operations_never_fake_success() {
        let mut io = MemoryIo {
            data: alloc::vec![0; 4096],
            writes_left: 8,
        };
        let data = [0x5a; 512];

        assert_eq!(
            io.write_with_flags(&data, SectorId::new(0), 1, WriteFlags::FUA)
                .expect_err("FUA requires an explicit backend implementation")
                .kind(),
            Ext4ErrorKind::Unsupported
        );
        assert_eq!(
            io.barrier()
                .expect_err("barrier requires an explicit backend implementation")
                .kind(),
            Ext4ErrorKind::Unsupported
        );
        assert_eq!(
            io.discard(SectorId::new(0), 1)
                .expect_err("discard requires an explicit backend implementation")
                .kind(),
            Ext4ErrorKind::Unsupported
        );
        io.flush().expect("declared memory flush must succeed");
    }

    #[test]
    fn plain_and_metadata_writes_reach_the_backend_write() {
        let mut io = MemoryIo {
            data: alloc::vec![0; 4096],
            writes_left: 8,
        };
        let plain = [0x11; 512];
        let metadata = [0x22; 512];

        io.write_with_flags(&plain, SectorId::new(1), 1, WriteFlags::empty())
            .expect("an unflagged write needs no durability support");
        io.write_with_flags(&metadata, SectorId::new(2), 1, WriteFlags::METADATA)
            .expect("a metadata hint alone needs no durability support");
        assert_eq!(
            io.write_with_flags(
                &metadata,
                SectorId::new(3),
                1,
                WriteFlags::METADATA | WriteFlags::FUA
            )
            .expect_err("FUA with a metadata hint still requires backend support")
            .kind(),
            Ext4ErrorKind::Unsupported
        );

        let mut sectors = [0u8; 1536];
        io.read(&mut sectors, SectorId::new(1), 3)
            .expect("memory read must succeed");
        assert_eq!(&sectors[..512], &plain);
        assert_eq!(&sectors[512..1024], &metadata);
        assert!(sectors[1024..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn sector_id_conversions_report_overflow_instead_of_truncating() {
        let small = SectorId::new(41);
        assert_eq!(small.raw(), 41);
        assert_eq!(small.as_usize(), Ok(41));
        assert_eq!(small.to_u32(), Ok(41));
        assert_eq!(small.checked_add(1), Ok(SectorId::new(42)));

        let wide = SectorId::new(u64::from(u32::MAX) + 1);
        assert_eq!(wide.to_u32().unwrap_err().kind(), Ext4ErrorKind::Overflow);
        assert_eq!(
            SectorId::new(u64::MAX).checked_add(1).unwrap_err().kind(),
            Ext4ErrorKind::Overflow
        );
        assert_eq!(
            SectorId::new(u64::MAX - 2).checked_add(2),
            Ok(SectorId::new(u64::MAX))
        );
    }

    #[test]
    fn physical_block_size_override_keeps_logical_geometry() {
        let geometry = DeviceGeometry::new(512, 8).with_physical_block_size(4096);
        assert_eq!(geometry.logical_block_size, 512);
        assert_eq!(geometry.physical_block_size, 4096);
        assert_eq!(geometry.block_count, 8);
        assert_eq!(DeviceGeometry::new(512, 8).physical_block_size, 512);
    }

    /// A device that records each write it is asked for and stores nothing.
    /// It refuses every write past `limit`, so a zeroing loop that never ends
    /// returns an error instead of running on.
    struct WriteLog {
        writes: Vec<(u64, u32, usize)>,
        limit: usize,
    }

    impl BlockIo for WriteLog {
        fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
            if self.writes.len() == self.limit {
                return Err(Ext4Error::io());
            }
            self.writes.push((sector.raw(), count, buffer.len()));
            Ok(())
        }

        fn read(&mut self, _buffer: &mut [u8], _sector: SectorId, _count: u32) -> Ext4Result<()> {
            Ok(())
        }

        fn geometry(&self) -> DeviceGeometry {
            DeviceGeometry::new(512, 1 << 20)
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }

        fn flush(&mut self) -> Ext4Result<()> {
            Ok(())
        }
    }

    #[test]
    fn zeroing_writes_at_most_two_mebibytes_at_a_time_and_stops_at_the_range_end() {
        let mut io = WriteLog {
            writes: Vec::new(),
            limit: 8,
        };
        io.write_zeroes(&[SectorRange {
            start: SectorId::new(10),
            count: 5000,
        }])
        .expect("two writes cover the range, well inside the device's write limit");
        assert_eq!(
            io.writes,
            [(10, 4096, 4096 * 512), (10 + 4096, 904, 904 * 512)]
        );
    }
}
