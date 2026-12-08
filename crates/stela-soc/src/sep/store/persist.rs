//! The SEP nonce store on a host partition: Stela's stand-in for xART's
//! gigalocker, which the real SEP keeps on effaceable NAND. This reuses the
//! NOR-persistence pattern ([`super::super::super::nor::persist`]): the
//! partition holds two generation-stamped banks, an update writes the idle
//! bank and flushes, and the newest valid bank wins. That gives the
//! [`Backend`] contract an atomic, durable compare-and-replace of the head and
//! record together, and detects rollback to an older *bank*.
//!
//! The head's extension ([`Head::extension`]) follows the record in the same
//! bank: its magic, its length, the bytes and a checksum over them. A bank
//! checksum covers the header and the record only, so a Stela that reads
//! only the record finds the bank valid and ignores what follows; a torn
//! extension fails the bank here, as a torn record does.
//!
//! The extension's checksum also covers the bank header up to the record
//! (magic, generation, length and the record's checksum), so an extension
//! belongs to exactly one bank write. A write torn at its record's end
//! leaves the new record beside the extension an older write left in that
//! bank; that extension fails, the bank with it, and the other bank, the
//! last complete write, is the store. Once bound so, an extension the store
//! then refuses (its MAC) was not torn: the store refuses it as it refuses a
//! forged record, rather than fall back to the older bank, which would undo
//! a commit that may have been acknowledged. Extensions of the first
//! layout, `STXARTE1`, checksummed without the bank header, read as none.
//!
//! One tear stays invisible: a write torn before its extension where no
//! extension magic follows the record (zeroed sectors, or an older record's
//! bytes). The bank reads as one without an extension, so its proposals are
//! dropped and the update in progress finds none and begins again, which is
//! safe: an uncommitted proposal binds nothing that boots. The record
//! cannot announce an extension, since a Stela that reads only the record
//! must find it unchanged.
//!
//! Limit: a medium that is rolled back as a whole (both banks together)
//! cannot be distinguished here, exactly as `store`'s HMAC cannot. True
//! anti-rollback needs a monotonic secret the host does not have; this adapter
//! provides durability and torn-write/older-bank protection only.
use super::{Backend, Head};
use crate::Result;
use alloc::{boxed::Box, vec, vec::Vec};
use stela_contracts::refuse;
use stela_crypto::Sha256;
use stela_crypto::digest::Digest;
use stela_drivers::block::BlockDevice;

const MAGIC: &[u8; 8] = b"STXARTB1";
const GENERATION: core::ops::Range<usize> = 8..16;
const LENGTH: core::ops::Range<usize> = 16..20;
const CHECKSUM: core::ops::Range<usize> = 20..52;
/// Record bytes begin after magic, generation, length and the bank checksum.
const RECORD: usize = 52;
const BANKS: u64 = 2;
/// One bank. Holds the store's largest record (`store::MAX_BYTES`, ~5.4 KiB)
/// with room to spare; a whole bank is written each commit so updates are
/// block-aligned and torn writes fail the bank checksum.
use stela_formats::machine_state::SEP_BANK_BYTES as BANK_BYTES;
const MAX_RECORD: usize = BANK_BYTES - RECORD;
/// The extension's header: magic and length; its checksum follows its bytes.
const EXTENSION_MAGIC: &[u8; 8] = b"STXARTE2";
const EXTENSION_HEADER: usize = 12;
const EXTENSION_SUM: usize = 32;

/// Over the bank header up to the record, which binds the extension to this
/// bank's record, then the extension's own header and bytes.
fn extension_checksum(bank: &[u8], header: &[u8], extension: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(&bank[..RECORD]);
    hash.update(header);
    hash.update(extension);
    hash.finalize().into()
}

/// The checksum guards a bank against torn writes; the record inside carries
/// its own HMAC, which `store` verifies and binds to the generation.
fn checksum(header: &[u8], record: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(&header[..CHECKSUM.start]);
    hash.update(record);
    hash.finalize().into()
}

fn parse(bank: &[u8]) -> Option<Head> {
    if &bank[..MAGIC.len()] != MAGIC {
        return None;
    }
    let length = u32::from_be_bytes(bank[LENGTH].try_into().unwrap()) as usize;
    if length > MAX_RECORD {
        return None;
    }
    let record = &bank[RECORD..RECORD + length];
    if bank[CHECKSUM] != checksum(bank, record) {
        return None;
    }
    let mut extension = Vec::new();
    let at = RECORD + length;
    if bank.get(at..at + EXTENSION_MAGIC.len()) == Some(EXTENSION_MAGIC) {
        let header = bank.get(at..at + EXTENSION_HEADER)?;
        let bytes = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
        let start = at + EXTENSION_HEADER;
        let body = bank.get(start..start + bytes)?;
        let sum = bank.get(start + bytes..start + bytes + EXTENSION_SUM)?;
        if sum != extension_checksum(bank, header, body) {
            return None;
        }
        extension = body.to_vec();
    }
    Some(Head {
        generation: u64::from_be_bytes(bank[GENERATION].try_into().unwrap()),
        record: record.to_vec(),
        extension,
    })
}

fn build(head: &Head) -> Result<Vec<u8>> {
    let extension = if head.extension.is_empty() {
        0
    } else {
        EXTENSION_HEADER + head.extension.len() + EXTENSION_SUM
    };
    if head.record.len() + extension > MAX_RECORD {
        return Err(refuse!("SEP nonce record exceeds the host bank"));
    }
    let mut bank = vec![0u8; BANK_BYTES];
    bank[..MAGIC.len()].copy_from_slice(MAGIC);
    bank[GENERATION].copy_from_slice(&head.generation.to_be_bytes());
    bank[LENGTH].copy_from_slice(&(head.record.len() as u32).to_be_bytes());
    bank[RECORD..RECORD + head.record.len()].copy_from_slice(&head.record);
    let sum = checksum(&bank, &head.record);
    bank[CHECKSUM].copy_from_slice(&sum);
    if !head.extension.is_empty() {
        let at = RECORD + head.record.len();
        let mut header = [0u8; EXTENSION_HEADER];
        header[..8].copy_from_slice(EXTENSION_MAGIC);
        header[8..].copy_from_slice(&(head.extension.len() as u32).to_be_bytes());
        let start = at + EXTENSION_HEADER;
        let end = start + head.extension.len();
        bank[at..start].copy_from_slice(&header);
        bank[start..end].copy_from_slice(&head.extension);
        // After the bank header is complete: the checksum covers it.
        let sum = extension_checksum(&bank, &header, &head.extension);
        bank[end..end + EXTENSION_SUM].copy_from_slice(&sum);
    }
    Ok(bank)
}

/// A nonce store kept on `device`. Owns the two banks; nothing else may share
/// the partition.
pub struct HostStore {
    device: Box<dyn BlockDevice>,
    blocks_per_bank: u64,
    /// The durable newest bank: its generation and index, once known.
    newest: Option<(u64, u64)>,
}

impl HostStore {
    /// Bind to a partition whose geometry can hold two banks. First
    /// provisioning and reopening are the store's decision ([`super::Nonces`]).
    pub fn new(device: Box<dyn BlockDevice>) -> Result<Self> {
        let identity = device.identity();
        let block = identity.block_size as usize;
        if block == 0 || !BANK_BYTES.is_multiple_of(block) {
            return Err(refuse!(
                "xART partition block size {block} does not divide a {BANK_BYTES}-byte bank",
                block,
                BANK_BYTES
            ));
        }
        let blocks_per_bank = (BANK_BYTES / block) as u64;
        if identity.read_only || identity.blocks < blocks_per_bank * BANKS {
            return Err(refuse!(
                "the xART partition is read-only or smaller than two banks"
            ));
        }
        Ok(Self {
            device,
            blocks_per_bank,
            newest: None,
        })
    }

    /// Hand the backing device back, for a reopen across a simulated reboot.
    #[cfg(test)]
    pub fn into_device(self) -> Box<dyn BlockDevice> {
        self.device
    }

    fn read_bank(&mut self, index: u64) -> Result<Vec<u8>> {
        let mut bank = vec![0u8; BANK_BYTES];
        self.device
            .read(index * self.blocks_per_bank, &mut bank)
            .map_err(|_| refuse!("SEP nonce store bank read failed"))?;
        Ok(bank)
    }
}

impl Backend for HostStore {
    fn load(&mut self) -> Result<Option<Head>> {
        let mut best: Option<(u64, u64, Head)> = None;
        let mut any_bytes = false;
        for index in 0..BANKS {
            let bank = self.read_bank(index)?;
            any_bytes |= bank.iter().any(|&byte| byte != 0);
            if let Some(head) = parse(&bank)
                && best.as_ref().is_none_or(|(g, _, _)| head.generation > *g)
            {
                best = Some((head.generation, index, head));
            }
        }
        match best {
            Some((generation, index, head)) => {
                self.newest = Some((generation, index));
                Ok(Some(head))
            }
            None if any_bytes => Err(refuse!(
                "the xART partition is neither blank nor a valid SEP nonce store"
            )),
            None => {
                self.newest = None;
                Ok(None)
            }
        }
    }

    fn commit(&mut self, expected: u64, next: Head) -> Result<()> {
        if self.newest.map_or(0, |(g, _)| g) != expected {
            return Err(refuse!(
                "SEP nonce store durable head does not match the expected generation"
            ));
        }
        if next.generation != expected + 1 {
            return Err(refuse!(
                "SEP nonce store commit must advance the generation by one"
            ));
        }
        // Write the idle bank, so a torn write cannot destroy the live one.
        let target = self.newest.map_or(0, |(_, index)| index ^ 1);
        let bank = build(&next)?;
        self.device
            .write(target * self.blocks_per_bank, &bank)
            .map_err(|_| refuse!("SEP nonce store bank write failed"))?;
        self.device
            .flush()
            .map_err(|_| refuse!("SEP nonce store bank flush failed"))?;
        self.newest = Some((next.generation, target));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Nonces;
    use super::*;
    use crate::sep::keys::Roots;
    use stela_drivers::block::RamDisk;

    fn roots() -> Roots {
        Roots::provisioned([9; 32], [8; 32], 0xa5a5_0003).unwrap()
    }
    fn entropy(bytes: &mut [u8]) -> Result<()> {
        bytes.fill(0x5a);
        Ok(())
    }
    fn disk() -> RamDisk {
        // Four banks of room, 512-byte blocks.
        RamDisk::new("xart", (BANK_BYTES as u64 / 512) * 4, 512)
    }

    #[test]
    fn a_blank_partition_provisions_and_survives_reopen_across_banks() {
        let mut store = Nonces::provision(&roots(), HostStore::new(Box::new(disk())).unwrap())
            .expect("blank partition provisions");
        let nonce = store.generate(7, &mut entropy).unwrap();
        store.commit_firmware([3; 48]).unwrap();
        // Several updates, so both banks are exercised and the newest wins.
        store.generate(9, &mut entropy).unwrap();
        store.invalidate(9).unwrap();

        let device = store.into_backend().into_device();
        let reopened = Nonces::open(&roots(), HostStore::new(device).unwrap()).expect("reopen");
        assert_eq!(reopened.read(7), Ok(nonce));
        assert_eq!(reopened.firmware(), Ok(Some([3; 48])));
        assert!(reopened.read(9).is_err());
        // A different machine root cannot open this store.
        let device = reopened.into_backend().into_device();
        assert!(
            Nonces::open(
                &Roots::provisioned([1; 32], [8; 32], 0xa5a5_0003).unwrap(),
                HostStore::new(device).unwrap(),
            )
            .is_err()
        );
    }

    #[test]
    fn the_newest_bank_wins_and_a_torn_bank_falls_back() {
        let mut store =
            Nonces::provision(&roots(), HostStore::new(Box::new(disk())).unwrap()).unwrap();
        let first = store.generate(1, &mut entropy).unwrap();
        store.generate(2, &mut entropy).unwrap(); // generation now spans both banks
        let mut device = store.into_backend().into_device();
        // Corrupt the newest bank's checksum; load must fall back to the older
        // valid bank rather than treat the store as foreign.
        let mut both = [vec![0u8; BANK_BYTES], vec![0u8; BANK_BYTES]];
        device.read(0, &mut both[0]).unwrap();
        device.read(BANK_BYTES as u64 / 512, &mut both[1]).unwrap();
        let newest = if u64::from_be_bytes(both[0][GENERATION].try_into().unwrap())
            > u64::from_be_bytes(both[1][GENERATION].try_into().unwrap())
        {
            0
        } else {
            1
        };
        let mut torn = both[newest].clone();
        torn[CHECKSUM.start] ^= 1;
        device
            .write(newest as u64 * (BANK_BYTES as u64 / 512), &torn)
            .unwrap();
        let reopened = Nonces::open(&roots(), HostStore::new(device).unwrap()).unwrap();
        // The surviving bank is the one before slot 2 was added: slot 1 only.
        assert_eq!(reopened.read(1), Ok(first));
    }

    #[test]
    fn a_pending_proposal_rides_beside_a_bank_an_older_stela_reads() {
        use super::super::PolicyNonce;
        let mut store =
            Nonces::provision(&roots(), HostStore::new(Box::new(disk())).unwrap()).unwrap();
        let slot = store.generate(7, &mut entropy).unwrap();
        store.propose(PolicyNonce::MacOs, Some([9; 32])).unwrap();
        let mut device = store.into_backend().into_device();
        let mut both = [vec![0u8; BANK_BYTES], vec![0u8; BANK_BYTES]];
        device.read(0, &mut both[0]).unwrap();
        device.read(BANK_BYTES as u64 / 512, &mut both[1]).unwrap();
        let generation = |bank: &[u8]| u64::from_be_bytes(bank[GENERATION].try_into().unwrap());
        let newest = usize::from(generation(&both[1]) > generation(&both[0]));
        let bank = both[newest].clone();
        // The bank as a Stela that knows no extension reads it: magic, length
        // and the checksum over header and record, then a version 2 record.
        let length = u32::from_be_bytes(bank[LENGTH].try_into().unwrap()) as usize;
        let record = &bank[RECORD..RECORD + length];
        assert_eq!(&bank[..MAGIC.len()], MAGIC);
        assert_eq!(bank[CHECKSUM], checksum(&bank, record));
        assert_eq!(&record[..8], b"STSEPN02");
        assert_eq!(&bank[RECORD + length..RECORD + length + 8], EXTENSION_MAGIC);
        let reopened = Nonces::open(&roots(), HostStore::new(device).unwrap()).unwrap();
        assert_eq!(reopened.read(7), Ok(slot));
        assert_eq!(
            reopened.proposal(PolicyNonce::MacOs),
            Ok(Some((0, [9; 32])))
        );

        // A torn extension fails its bank: the older bank, without the
        // proposal, is the store.
        let mut device = reopened.into_backend().into_device();
        let mut torn = bank.clone();
        torn[RECORD + length + EXTENSION_HEADER] ^= 1;
        device
            .write(newest as u64 * (BANK_BYTES as u64 / 512), &torn)
            .unwrap();
        let reopened = Nonces::open(&roots(), HostStore::new(device).unwrap()).unwrap();
        assert_eq!(reopened.read(7), Ok(slot));
        assert_eq!(reopened.proposal(PolicyNonce::MacOs), Ok(None));
    }

    /// Generation 2 (bank 1) proposes `stale`, generation 3 (bank 0) a
    /// second nonce, and generation 4 (bank 1) proposes `torn`, its write
    /// torn at its record's end: bank 1 holds generation 4's header and
    /// record and generation 2's bytes after them. The store as it reopens.
    fn torn_over(stale: Option<[u8; 32]>, torn: Option<[u8; 32]>) -> Nonces<HostStore> {
        use super::super::PolicyNonce::MacOs;
        let second = BANK_BYTES as u64 / 512;
        let mut bank = vec![0u8; BANK_BYTES];
        let mut store =
            Nonces::provision(&roots(), HostStore::new(Box::new(disk())).unwrap()).unwrap();
        store.propose(MacOs, stale).unwrap();
        let mut device = store.into_backend().into_device();
        device.read(second, &mut bank).unwrap();
        let old = bank.clone();
        let mut store = Nonces::open(&roots(), HostStore::new(device).unwrap()).unwrap();
        store.propose(MacOs, Some([2; 32])).unwrap();
        store.propose(MacOs, torn).unwrap();
        let mut device = store.into_backend().into_device();
        device.read(second, &mut bank).unwrap();
        assert_eq!(bank[GENERATION], 4u64.to_be_bytes());
        assert_eq!(bank[LENGTH], old[LENGTH]);
        let end = RECORD + u32::from_be_bytes(bank[LENGTH].try_into().unwrap()) as usize;
        bank[end..].copy_from_slice(&old[end..]);
        device.write(second, &bank).unwrap();
        Nonces::open(&roots(), HostStore::new(device).unwrap()).expect("the store opens")
    }

    /// The stale extension belongs to another bank write, whether the torn
    /// one had an extension of its own or withdrew its proposal: the bank
    /// fails and the last complete write, generation 3, is the store.
    #[test]
    fn a_new_record_beside_a_stale_extension_opens_from_the_other_bank() {
        use super::super::PolicyNonce::MacOs;
        for torn in [Some([3; 32]), None] {
            let store = torn_over(Some([1; 32]), torn);
            assert_eq!(store.generation(), Ok(3));
            assert_eq!(store.proposal(MacOs), Ok(Some((0, [2; 32]))));
        }
    }

    /// The tear no checksum here sees: the torn write's extension never
    /// reached the bank and none is there. The new record opens without a
    /// proposal, and the update in progress begins again.
    #[test]
    fn an_extension_the_tear_never_wrote_reads_as_no_proposal() {
        use super::super::PolicyNonce::MacOs;
        let store = torn_over(None, Some([3; 32]));
        assert_eq!(store.generation(), Ok(4));
        assert_eq!(store.proposal(MacOs), Ok(None));
    }

    #[test]
    fn a_foreign_partition_and_a_tiny_partition_refuse() {
        let mut foreign = disk();
        foreign.bytes[100] = 0x42;
        let mut backend = HostStore::new(Box::new(foreign)).unwrap();
        assert!(
            matches!(backend.load(), Err(reason) if reason.to_string().contains("neither blank"))
        );
        assert!(HostStore::new(Box::new(RamDisk::new("small", 4, 512))).is_err());
        assert!(HostStore::new(Box::new(RamDisk::new("odd", 1024, 3000))).is_err());
    }
}
