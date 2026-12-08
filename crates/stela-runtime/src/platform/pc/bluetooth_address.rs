//! The last lent Bluetooth controller's address, on the machine-state
//! partition.
//!
//! bluetoothd names the machine by its controller's address and the board's
//! system identifier, and keeps that name in the keychain. When it starts
//! with another it deletes its keychain items, the pairings' keys among
//! them, and exits ("New machine detected, need to clear our keychain and
//! restart", macOS 27.2). So a boot that lends no controller gives the model
//! the address of the last one lent, not one of its own.
//!
//! The region starts at [`OFFSET`] of the partition, after the RTC anchor
//! and the [`FAILURE_RECORD_BYTES`] after it where Stela 0.3.0 and 0.3.1
//! kept a failed start's record, and holds two [`SLOT_BYTES`] slots written in turn, so a torn write
//! leaves the other slot's address. Each slot begins with a record,
//! little-endian; the rest of the slot is zero:
//!
//! | Offset | Bytes | Field |
//! | --- | --- | --- |
//! | 0 | 8 | magic `STELABTA` |
//! | 8 | 8 | sequence, one more than the other slot's at the write |
//! | 16 | 6 | the address, in HCI order |
//! | 24 | 32 | SHA-256 of bytes 0..24 |
//!
//! A blank, foreign or torn slot holds no address.
use alloc::{boxed::Box, vec, vec::Vec};
use stela_contracts::bytes::le64;
use stela_crypto::Sha256;
use stela_crypto::digest::Digest;
use stela_drivers::block::{BlockDevice, BlockError, Request, Shared};

/// What Stela 0.3.0 and 0.3.1 wrote after the RTC anchor: a machine may
/// still start with one of them, so no region shares those bytes.
const FAILURE_RECORD_BYTES: u64 = 64 << 10;
/// Where the region starts in the machine-state partition.
pub const OFFSET: u64 = super::rtc_anchor::PARTITION_BYTES + FAILURE_RECORD_BYTES;
/// One slot: one block on 4096-byte devices, eight on 512-byte ones.
pub const SLOT_BYTES: usize = 4096;
/// The region's bytes: two slots.
pub const BYTES: u64 = 2 * SLOT_BYTES as u64;
/// The smallest machine-state partition that holds the region.
pub const PARTITION_BYTES: u64 = OFFSET + BYTES;
const MAGIC: &[u8; 8] = b"STELABTA";
const FIELDS: usize = 24;
const HASH: usize = 32;

/// The address the region holds, and where the next one goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    address: Option<[u8; 6]>,
    slot: usize,
    sequence: u64,
}

/// The region's device and what it holds.
pub type Opened = (Box<dyn BlockDevice>, Saved);

/// The region on the machine-state partition `disk`, as a device of its own,
/// and what it holds; `None`, with nothing read or written, for a partition
/// too small for it.
pub fn open(disk: &Shared) -> Result<Option<Opened>, BlockError> {
    let whole = disk.whole();
    let block = u64::from(whole.identity().block_size.max(1));
    if whole.identity().blocks.saturating_mul(block) < PARTITION_BYTES {
        return Ok(None);
    }
    let mut device: Box<dyn BlockDevice> = Box::new(disk.window(OFFSET / block, BYTES / block)?);
    let saved = Saved::read(&mut *device)?;
    Ok(Some((device, saved)))
}

fn decode(slot: &[u8]) -> Option<(u64, [u8; 6])> {
    if &slot[..8] != MAGIC || Sha256::digest(&slot[..FIELDS])[..] != slot[FIELDS..FIELDS + HASH] {
        return None;
    }
    Some((le64(slot, 8), slot[16..22].try_into().ok()?))
}

fn encode(sequence: u64, address: [u8; 6]) -> Vec<u8> {
    let mut slot = vec![0; SLOT_BYTES];
    slot[..8].copy_from_slice(MAGIC);
    slot[8..16].copy_from_slice(&sequence.to_le_bytes());
    slot[16..22].copy_from_slice(&address);
    let digest = Sha256::digest(&slot[..FIELDS]);
    slot[FIELDS..FIELDS + HASH].copy_from_slice(&digest);
    slot
}

impl Saved {
    /// What `device`, the region alone, holds.
    pub fn read(device: &mut dyn BlockDevice) -> Result<Self, BlockError> {
        let block = device.identity().block_size as usize;
        if block == 0 || !SLOT_BYTES.is_multiple_of(block) {
            return Err(BlockError::Protocol(
                "the device's blocks do not divide a Bluetooth address slot",
            ));
        }
        let mut bytes = vec![0; BYTES as usize];
        device.read(0, &mut bytes)?;
        let newest = bytes
            .chunks(SLOT_BYTES)
            .enumerate()
            .filter_map(|(slot, bytes)| Some((slot, decode(bytes)?)))
            .max_by_key(|(_, (sequence, _))| *sequence);
        Ok(match newest {
            Some((slot, (sequence, address))) => Self {
                address: Some(address),
                slot: 1 - slot,
                sequence: sequence.wrapping_add(1),
            },
            None => Self {
                address: None,
                slot: 0,
                sequence: 1,
            },
        })
    }

    pub fn address(&self) -> Option<[u8; 6]> {
        self.address
    }

    /// Keep `address` on `device`, durably, unless it is the one held.
    /// Whether it was written.
    pub fn keep(
        &mut self,
        device: &mut dyn BlockDevice,
        address: [u8; 6],
    ) -> Result<bool, BlockError> {
        if self.address == Some(address) {
            return Ok(false);
        }
        let block = u64::from(device.identity().block_size.max(1));
        Request::Write {
            lba: (self.slot * SLOT_BYTES) as u64 / block,
            data: encode(self.sequence, address),
            durable: true,
        }
        .run(device)?;
        *self = Self {
            address: Some(address),
            slot: 1 - self.slot,
            sequence: self.sequence.wrapping_add(1),
        };
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::machine_state::MACHINE_STATE_BYTES;
    use super::*;
    use stela_drivers::block::RamDisk;

    const FIRST: [u8; 6] = [1, 2, 3, 4, 5, 6];
    const SECOND: [u8; 6] = [6, 5, 4, 3, 2, 1];

    #[test]
    fn the_last_lent_address_survives_and_is_written_once() {
        for block in [512, 4096] {
            let mut disk = RamDisk::new("state", BYTES / u64::from(block), block);
            let mut saved = Saved::read(&mut disk).unwrap();
            assert_eq!(saved.address(), None);
            assert_eq!(saved.keep(&mut disk, FIRST), Ok(true));
            let written = disk.bytes.clone();
            let mut saved = Saved::read(&mut disk).unwrap();
            assert_eq!(saved.address(), Some(FIRST));
            assert_eq!(saved.keep(&mut disk, FIRST), Ok(false));
            assert!(disk.bytes == written);
            assert_eq!(saved.keep(&mut disk, SECOND), Ok(true));
            assert_eq!(Saved::read(&mut disk), Ok(saved));
            assert_eq!(saved.address(), Some(SECOND));
            // The newest torn: the one before it reads.
            disk.bytes[SLOT_BYTES + 16] ^= 1;
            assert_eq!(Saved::read(&mut disk).unwrap().address(), Some(FIRST));
            disk.bytes[0] ^= 1;
            assert_eq!(Saved::read(&mut disk).unwrap().address(), None);
        }
    }

    /// Zeros, junk and a record of Stela 0.3's magic hold no address, and
    /// reading writes nothing.
    #[test]
    fn zeros_junk_and_foreign_records_hold_no_address_and_stay() {
        let mut foreign = vec![0; BYTES as usize];
        foreign[..8].copy_from_slice(b"STELAFRC");
        let mut unhashed = vec![0x5a; BYTES as usize];
        unhashed[..8].copy_from_slice(MAGIC);
        let junk = (0..BYTES as usize).map(|n| (n * 31 + 7) as u8).collect();
        for bytes in [
            vec![0; BYTES as usize],
            vec![0xff; BYTES as usize],
            junk,
            foreign,
            unhashed,
        ] {
            let mut disk = RamDisk::new("state", BYTES / 512, 512);
            disk.bytes.copy_from_slice(&bytes);
            assert_eq!(Saved::read(&mut disk).unwrap().address(), None);
            assert!(disk.bytes == bytes);
        }
    }

    /// Keeping an address changes the region's bytes alone; a partition one
    /// block too small has no region, and stays as it was.
    #[test]
    fn only_the_region_is_written_and_a_small_partition_never() {
        let blocks = MACHINE_STATE_BYTES / 512;
        let mut disk = RamDisk::new("state", blocks, 512);
        disk.bytes.fill(0xa5);
        let shared = Shared::new(Box::new(disk));
        let (mut device, mut saved) = open(&shared).unwrap().unwrap();
        for address in [FIRST, SECOND, FIRST] {
            assert_eq!(saved.keep(&mut *device, address), Ok(true));
        }
        // Past the region's own device nothing can be written.
        assert!(device.write(BYTES / 512, &[0; 512]).is_err());
        let mut bytes = vec![0; MACHINE_STATE_BYTES as usize];
        shared.whole().read(0, &mut bytes).unwrap();
        let (start, end) = (OFFSET as usize, PARTITION_BYTES as usize);
        assert!(bytes[..start].iter().all(|&byte| byte == 0xa5));
        assert!(bytes[end..].iter().all(|&byte| byte == 0xa5));
        assert_eq!(&bytes[start..start + 8], MAGIC);

        let small = PARTITION_BYTES / 512 - 1;
        let mut disk = RamDisk::new("small", small, 512);
        disk.bytes.fill(0xa5);
        let shared = Shared::new(Box::new(disk));
        assert!(open(&shared).unwrap().is_none());
        let mut bytes = vec![0; small as usize * 512];
        shared.whole().read(0, &mut bytes).unwrap();
        assert!(bytes.iter().all(|&byte| byte == 0xa5));
    }

    #[test]
    fn the_region_lies_past_every_older_one_inside_the_machine_state() {
        // The RTC anchor ends at 0xe12000, Stela 0.3's record at 0xe22000.
        assert_eq!((OFFSET, PARTITION_BYTES), (0xe2_2000, 0xe2_4000));
        const { assert!(PARTITION_BYTES <= MACHINE_STATE_BYTES) };
    }
}
