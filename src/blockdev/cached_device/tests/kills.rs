//! Tests that pin which reads an unpublished held edit blocks, when the held
//! image serves as a clean before-image, where the sector windows end and
//! which block sizes a sector size admits.

use alloc::{vec, vec::Vec};

use super::*;

/// A device whose logical sector size is chosen by the test, reading and
/// writing a flat byte image.
struct SizedSectorDevice {
    data: Vec<u8>,
    sector_size: u32,
}

impl SizedSectorDevice {
    fn new(sector_size: u32, sectors: usize) -> Self {
        Self {
            data: vec![0; sector_size as usize * sectors],
            sector_size,
        }
    }
}

impl BlockIo for SizedSectorDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.sector_size as usize;
        self.data[start..start + buffer.len()].copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.sector_size as usize;
        let end = start + buffer.len();
        if end > self.data.len() {
            return Err(Ext4Error::io().with_operation("test:read_past_the_device"));
        }
        buffer.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            self.sector_size,
            (self.data.len() / self.sector_size as usize) as u64,
        )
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

/// A device of sixteen filesystem blocks in 512-byte sectors.
fn sixteen_block_device() -> BlockDev<SizedSectorDevice> {
    let sectors = 16 * crate::config::BLOCK_SIZE / SECTOR_SIZE;
    BlockDev::new(SizedSectorDevice::new(SECTOR_SIZE as u32, sectors))
}

#[test]
fn a_direct_read_of_the_held_unpublished_block_is_refused() {
    let mut dev = sixteen_block_device();
    dev.read_block(AbsoluteBN::new(5)).expect("hold block 5");
    dev.buffer_mut()[0] = 0x5a;
    let mut output = vec![0; 2 * crate::config::BLOCK_SIZE];

    for (first, count) in [(5, 1), (4, 2)] {
        let error = dev
            .read_blocks(&mut output, AbsoluteBN::new(first), count)
            .expect_err("a read covering the unpublished block must wait for it");
        assert_eq!(error.kind(), crate::Ext4ErrorKind::Busy);
    }

    dev.read_blocks(&mut output, AbsoluteBN::new(3), 2)
        .expect("a run that ends just before the held block reads the device");
    dev.read_blocks(&mut output, AbsoluteBN::new(6), 2)
        .expect("a run that starts just after the held block reads the device");
    dev.discard_held();
}

#[test]
fn only_a_clean_image_of_the_same_block_serves_as_a_before_image() {
    let mut dev = sixteen_block_device();
    assert!(dev.clean_buffer_for_block(AbsoluteBN::new(2)).is_none());

    dev.read_block(AbsoluteBN::new(2)).expect("hold block 2");
    let clean = dev
        .clean_buffer_for_block(AbsoluteBN::new(2))
        .expect("a clean held image of the block is its before-image");
    assert_eq!(clean.len(), crate::config::BLOCK_SIZE);
    assert!(dev.clean_buffer_for_block(AbsoluteBN::new(3)).is_none());

    dev.buffer_mut()[0] = 0x5a;
    assert!(dev.clean_buffer_for_block(AbsoluteBN::new(2)).is_none());
    dev.discard_held();
}

#[test]
fn the_last_block_of_the_device_can_be_read_and_the_next_cannot() {
    let mut dev = sixteen_block_device();
    dev.read_block(AbsoluteBN::new(15))
        .expect("the last block ends exactly at the device end");

    let error = dev
        .read_block(AbsoluteBN::new(16))
        .expect_err("a block past the device end is refused");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::Io);
}

#[test]
fn byte_reads_end_at_the_last_sector_of_the_device() {
    let mut dev = sixteen_block_device();
    let device_bytes = (16 * crate::config::BLOCK_SIZE) as u64;
    let mut output = vec![0; SECTOR_SIZE];

    dev.read_device_bytes(device_bytes - SECTOR_SIZE as u64, &mut output)
        .expect("the last sector ends exactly at the device end");

    let mut output = vec![0; 2 * SECTOR_SIZE];
    let error = dev
        .read_device_bytes(device_bytes - SECTOR_SIZE as u64, &mut output)
        .expect_err("a range past the device end is refused");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::Io);
    assert_eq!(
        error.context(),
        Some(crate::error::ErrorContext::Operation {
            op: "device:byte_range_out_of_bounds"
        })
    );
}

#[test]
fn byte_reads_refuse_a_sector_size_that_is_not_a_power_of_two() {
    let mut dev = BlockDev::new(SizedSectorDevice::new(1536, 16));
    let mut output = vec![0; 16];

    let error = dev
        .read_device_bytes(0, &mut output)
        .expect_err("a sector of 1536 bytes cannot be addressed");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::BadSuperblock);
}

#[test]
fn a_block_buffer_is_empty_only_when_it_has_no_bytes() {
    assert!(BlockBuffer::new(0).is_empty());
    assert!(!BlockBuffer::new(crate::config::BLOCK_SIZE).is_empty());
}

#[test]
fn a_block_smaller_than_the_logical_sector_is_refused() {
    let mut dev = BlockDev::new(SizedSectorDevice::new(4096, 16));

    let error = dev
        .set_filesystem_block_size(1024)
        .expect_err("a block of 1024 bytes cannot be addressed in sectors of 4096");
    assert_eq!(error.kind(), crate::Ext4ErrorKind::BadSuperblock);
    dev.set_filesystem_block_size(4096)
        .expect("a block of one whole sector is valid");
}
