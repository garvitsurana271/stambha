//! The container: `nx_superblock_t`, its newest valid checkpoint and the
//! container object map (Apple File System Reference, "Container" and
//! "Mounting an Apple File System Partition").
use super::{
    ApfsError, Device, Result,
    btree::Omap,
    object::{self, Header, OBJECT_TYPE_NX_SUPERBLOCK},
    u32_at, u64_at, uuid_at,
    volume::Volume,
};
use crate::payload::ReadAt;
use alloc::{vec, vec::Vec};

/// `NX_MAGIC`, the four-character code 'BSXN' as stored on disk.
const NX_MAGIC: &[u8; 4] = b"NXSB";
const NX_MAX_FILE_SYSTEMS: usize = 100;
const NX_FS_OID_OFFSET: usize = 184;
/// Read first: the smallest block size, which holds the superblock.
const MINIMUM_BLOCK_SIZE: u32 = 4096;
const MAXIMUM_BLOCK_SIZE: u32 = 65536;
/// The top bit of `nx_xp_desc_blocks` marks a B-tree descriptor area.
const XP_DESC_NONCONTIGUOUS: u32 = 0x8000_0000;
/// Read the descriptor ring in bounded, contiguous transfers.
const XP_DESC_READ_BYTES: usize = 256 * 1024;
/// The largest ring searched on block zero's word alone: linux-apfs-rw's
/// `apfs_read_main_super` and apfsck stop at this many descriptor blocks.
const MAX_UNVERIFIED_DESC_BLOCKS: u32 = 10000;
const NX_INCOMPAT_VERSION1: u64 = 0x0000_0001;
const NX_INCOMPAT_VERSION2: u64 = 0x0000_0002;
const NX_INCOMPAT_FUSION: u64 = 0x0000_0100;

/// The fields of `nx_superblock_t` this reader uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub paddr: u64,
    pub xid: u64,
    pub block_size: u32,
    pub block_count: u64,
    pub features: u64,
    pub readonly_compatible_features: u64,
    pub incompatible_features: u64,
    pub uuid: [u8; 16],
    pub omap_oid: u64,
    /// Virtual identifiers of the volume superblocks, unused slots dropped.
    pub volumes: Vec<u64>,
    pub efi_jumpstart: u64,
}

impl Superblock {
    fn parse(block: &[u8], paddr: u64) -> Result<Self> {
        let header = Header::parse(block)?;
        if header.object_type() != OBJECT_TYPE_NX_SUPERBLOCK || &block[32..36] != NX_MAGIC {
            return Err(ApfsError::Malformed("not a container superblock"));
        }
        let max = (u32_at(block, 180)? as usize).min(NX_MAX_FILE_SYSTEMS);
        let volumes = (0..max)
            .map(|index| u64_at(block, NX_FS_OID_OFFSET + index * 8))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|&oid| oid != 0)
            .collect();
        Ok(Self {
            paddr,
            xid: header.xid,
            block_size: u32_at(block, 36)?,
            block_count: u64_at(block, 40)?,
            features: u64_at(block, 48)?,
            readonly_compatible_features: u64_at(block, 56)?,
            incompatible_features: u64_at(block, 64)?,
            uuid: uuid_at(block, 72)?,
            omap_oid: u64_at(block, 160)?,
            volumes,
            efi_jumpstart: u64_at(block, 1272)?,
        })
    }
}

/// Where a block zero that fails its checksum says the descriptor ring is.
/// It is trusted only as far as a ring superblock that passes its own
/// checksum repeats it.
struct Geometry {
    block_size: u32,
    block_count: u64,
    descriptor_base: u64,
    descriptor_blocks: u32,
}

impl Geometry {
    fn read(block: &[u8]) -> Result<Self> {
        Ok(Self {
            block_size: u32_at(block, 36)?,
            block_count: u64_at(block, 40)?,
            descriptor_base: u64_at(block, 112)?,
            descriptor_blocks: u32_at(block, 104)?,
        })
    }

    /// A contiguous ring of a size linux-apfs-rw and apfsck accept, past
    /// block zero and inside both the container and the source.
    fn plausible(&self, source_bytes: u64) -> bool {
        let blocks = u64::from(self.descriptor_blocks);
        let container_bytes = self.block_count.checked_mul(u64::from(self.block_size));
        self.descriptor_blocks != 0
            && self.descriptor_blocks <= MAX_UNVERIFIED_DESC_BLOCKS
            && self.descriptor_base != 0
            && container_bytes.is_some_and(|bytes| bytes <= source_bytes)
            && self
                .descriptor_base
                .checked_add(blocks)
                .is_some_and(|end| end <= self.block_count)
    }

    /// Whether `block`, which passed its checksum at `paddr` in the ring,
    /// repeats this geometry and is where its own `nx_xp_desc_index` and
    /// `nx_xp_desc_len` put the last block of its checkpoint.
    fn confirmed_by(&self, block: &[u8], paddr: u64) -> bool {
        let Ok(Self {
            block_size,
            block_count,
            descriptor_base: base,
            descriptor_blocks: blocks,
        }) = Self::read(block)
        else {
            return false;
        };
        let (Ok(index), Ok(len)) = (u32_at(block, 136), u32_at(block, 140)) else {
            return false;
        };
        // The geometry and the index are checked before the last block is
        // computed from them: a candidate of zero blocks, index and length
        // is refused, not an underflow.
        if block_size != self.block_size
            || block_count != self.block_count
            || base != self.descriptor_base
            || blocks != self.descriptor_blocks
            || index >= blocks
            || !(1..=blocks).contains(&len)
        {
            return false;
        }
        let last = (u64::from(index) + u64::from(len) - 1) % u64::from(blocks);
        base.checked_add(last) == Some(paddr)
    }
}

pub struct Container<R> {
    pub device: Device<R>,
    pub superblock: Superblock,
    pub omap: Omap,
}

impl<R: ReadAt> Container<R> {
    /// Whether a container superblock starts `offset` bytes into `source`:
    /// a partition a restore created but has not formatted yet holds none.
    pub fn starts_at(source: R, offset: u64) -> Result<bool> {
        let block = Device::new(source, offset, MINIMUM_BLOCK_SIZE).read_block(0)?;
        Ok(block.get(32..36) == Some(NX_MAGIC))
    }

    /// Open the container that starts `offset` bytes into `source`, from its
    /// newest valid checkpoint.
    pub fn open(source: R, offset: u64) -> Result<Self> {
        let mut device = Device::new(source, offset, MINIMUM_BLOCK_SIZE);
        let block = device.read_block(0)?;
        if block.get(32..36) != Some(NX_MAGIC) {
            return Err(ApfsError::Malformed(
                "no container superblock at block zero",
            ));
        }
        let block_size = u32_at(&block, 36)?;
        if !block_size.is_power_of_two()
            || !(MINIMUM_BLOCK_SIZE..=MAXIMUM_BLOCK_SIZE).contains(&block_size)
        {
            return Err(ApfsError::Malformed("container block size"));
        }
        let block = if block_size == MINIMUM_BLOCK_SIZE {
            block
        } else {
            device.set_block_size(block_size);
            device.read_block(0)?
        };
        let descriptor_blocks = u32_at(&block, 104)?;
        let descriptor_base = u64_at(&block, 112)?;
        // Block zero is only a copy of a checkpoint superblock, made at
        // unmount; the newest valid checkpoint of the descriptor ring is the
        // one to mount (Apple File System Reference, "Mounting an Apple File
        // System Partition"). A copy that fails its checksum is still read
        // for where the ring is, as linux-apfs-rw's `apfs_read_main_super`
        // does, but here only a ring superblock that confirms that geometry
        // is taken, never block zero itself.
        let (mut newest, unverified) = if object::checksum_valid(&block) {
            if descriptor_blocks & XP_DESC_NONCONTIGUOUS != 0 {
                return Err(ApfsError::Unsupported(
                    "checkpoint descriptor areas stored as B-trees",
                ));
            }
            (Some(Superblock::parse(&block, 0)?), None)
        } else {
            let geometry = Geometry::read(&block)?;
            let source_bytes = device.source.len().saturating_sub(device.base);
            if !geometry.plausible(source_bytes) {
                return Err(ApfsError::Checksum { paddr: 0 });
            }
            (None, Some(geometry))
        };
        let max_blocks = XP_DESC_READ_BYTES / block_size as usize;
        let mut batch = vec![0; max_blocks.min(descriptor_blocks as usize) * block_size as usize];
        let mut remaining = u64::from(descriptor_blocks);
        let mut paddr = descriptor_base;
        while remaining != 0 {
            let count = remaining.min(max_blocks as u64);
            let bytes = &mut batch[..(count * u64::from(block_size)) as usize];
            let offset = paddr
                .checked_mul(u64::from(block_size))
                .ok_or(ApfsError::Malformed("block address overflows"))?;
            device.read_bytes(offset, bytes)?;
            for (index, block) in bytes.chunks_exact(block_size as usize).enumerate() {
                let at = paddr + index as u64;
                if block.get(32..36) != Some(NX_MAGIC)
                    || u64_at(block, 16)? <= newest.as_ref().map_or(0, |newest| newest.xid)
                    || !object::checksum_valid(block)
                    || unverified
                        .as_ref()
                        .is_some_and(|geometry| !geometry.confirmed_by(block, at))
                {
                    continue;
                }
                if let Ok(candidate) = Superblock::parse(block, at) {
                    newest = Some(candidate);
                }
            }
            remaining -= count;
            paddr += count;
        }
        let newest = newest.ok_or(ApfsError::Checksum { paddr: 0 })?;
        let known = NX_INCOMPAT_VERSION1 | NX_INCOMPAT_VERSION2 | NX_INCOMPAT_FUSION;
        if newest.incompatible_features & NX_INCOMPAT_FUSION != 0 {
            return Err(ApfsError::Unsupported("Fusion containers"));
        }
        if newest.incompatible_features & !known != 0 {
            return Err(ApfsError::Unsupported(
                "an unknown incompatible container feature",
            ));
        }
        if newest.block_size != block_size {
            return Err(ApfsError::Malformed(
                "checkpoint block size differs from block zero",
            ));
        }
        let omap = Omap::open(&mut device, newest.omap_oid)?;
        Ok(Self {
            device,
            superblock: newest,
            omap,
        })
    }

    /// Every volume of the container, in `nx_fs_oid` order.
    pub fn volumes(&mut self) -> Result<Vec<Volume>> {
        let oids = self.superblock.volumes.clone();
        oids.into_iter().map(|oid| self.volume(oid)).collect()
    }

    /// The volume whose superblock has virtual identifier `oid`.
    pub fn volume(&mut self, oid: u64) -> Result<Volume> {
        let mapping = self
            .omap
            .lookup(&mut self.device, oid, self.superblock.xid)?;
        Volume::open(&mut self.device, mapping.paddr)
    }

    /// The first volume with this role (`APFS_VOL_ROLE_*`).
    pub fn volume_with_role(&mut self, role: u16) -> Result<Volume> {
        self.volumes()?
            .into_iter()
            .find(|volume| volume.role == role)
            .ok_or_else(|| ApfsError::NotFound(alloc::format!("a volume with role {role:#x}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apfs::tests::fixture;

    #[test]
    fn opens_the_fixture_from_its_newest_checkpoint() -> Result<()> {
        let mut container = Container::open(fixture(), 0)?;
        assert_eq!(container.superblock.block_size, 4096);
        assert_eq!(container.superblock.volumes.len(), 1);
        assert!(container.superblock.xid > 1);
        let volumes = container.volumes()?;
        assert_eq!(volumes[0].name, "Stela");
        Ok(())
    }

    #[test]
    fn skips_a_newer_checkpoint_with_a_bad_checksum() -> Result<()> {
        let mut image = fixture();
        let block_size = u32_at(&image.0, 36)? as usize;
        let xid = u64_at(&image.0, 16)?;
        let descriptor_base = (image.0.len() / block_size) as u64;
        image.0[104..108].copy_from_slice(&2u32.to_le_bytes());
        image.0[112..120].copy_from_slice(&descriptor_base.to_le_bytes());
        let mut candidate = image.0[..block_size].to_vec();
        image.0[..8].copy_from_slice(&object::fletcher64(&candidate).to_le_bytes());
        candidate[16..24].copy_from_slice(&(xid + 1).to_le_bytes());
        let checksum = object::fletcher64(&candidate);
        candidate[..8].copy_from_slice(&checksum.to_le_bytes());
        image.0.extend_from_slice(&candidate);
        // Change the transaction ID without recomputing the checksum.
        candidate[16..24].copy_from_slice(&(xid + 2).to_le_bytes());
        image.0.extend_from_slice(&candidate);
        let fallback = Container::open(image, 0)?.superblock;
        assert_eq!(fallback.xid, xid + 1);
        assert_eq!(fallback.paddr, descriptor_base);
        Ok(())
    }

    /// Flip a byte of block zero's free space, so that only its checksum
    /// fails.
    fn garble_block_zero(image: &mut crate::apfs::tests::Memory) {
        image.0[2000] ^= 0x40;
        assert!(!object::checksum_valid(&image.0[..4096]));
    }

    #[test]
    fn a_block_zero_that_fails_its_checksum_opens_from_the_ring() -> Result<()> {
        let clean = Container::open(fixture(), 0)?.superblock;
        let mut image = fixture();
        garble_block_zero(&mut image);
        let mut container = Container::open(image, 0)?;
        let superblock = &container.superblock;
        assert_eq!(superblock.xid, clean.xid);
        assert_ne!(superblock.paddr, 0);
        assert_eq!(
            (superblock.block_count, &superblock.volumes),
            (clean.block_count, &clean.volumes)
        );
        assert_eq!(container.volumes()?[0].name, "Stela");
        Ok(())
    }

    #[test]
    fn a_block_zero_that_fails_its_checksum_names_its_ring_plausibly_or_is_refused() {
        // A ring larger than linux-apfs-rw and apfsck search, one past the
        // container's end, and one without a superblock confirming it.
        for (at, value) in [(104, 20_000u64), (112, u64::MAX - 1), (136, 1)] {
            let mut image = fixture();
            if at == 136 {
                // Unchanged geometry; the ring's superblock is garbled too.
                let base = u64_at(&image.0, 112).unwrap() as usize;
                let blocks = u32_at(&image.0, 104).unwrap() as usize;
                for slot in base..base + blocks {
                    image.0[slot * 4096 + 2000] ^= 0x40;
                }
            } else if at == 104 {
                image.0[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
            } else {
                image.0[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            garble_block_zero(&mut image);
            assert!(
                matches!(
                    Container::open(image, 0).err(),
                    Some(ApfsError::Checksum { paddr: 0 })
                ),
                "{at}"
            );
        }
    }

    #[test]
    fn a_ring_superblock_naming_an_empty_ring_is_refused_without_an_overflow() {
        // The newest checkpoint's superblock, behind a garbled block zero,
        // under a valid checksum: its ring geometry, index and length all
        // zeroed, then only its index and length, the geometry kept so that
        // the length is what refuses it.
        for zero_geometry in [true, false] {
            let mut image = fixture();
            let base = u64_at(&image.0, 112).unwrap() as usize;
            let blocks = u32_at(&image.0, 104).unwrap() as usize;
            let index = u32_at(&image.0, 136).unwrap() as usize;
            let len = u32_at(&image.0, 140).unwrap() as usize;
            let slot = base + (index + len - 1) % blocks;
            let block = &mut image.0[slot * 4096..][..4096];
            if zero_geometry {
                block[104..108].fill(0);
            }
            block[136..144].fill(0);
            let checksum = object::fletcher64(block);
            block[..8].copy_from_slice(&checksum.to_le_bytes());
            garble_block_zero(&mut image);
            match Container::open(image, 0) {
                Ok(container) => assert_ne!(container.superblock.paddr, slot as u64),
                Err(error) => assert!(
                    matches!(error, ApfsError::Checksum { paddr: 0 }),
                    "{zero_geometry}: {error:?}"
                ),
            }
        }
    }

    #[test]
    fn refuses_sources_without_a_container() {
        let mut image = fixture();
        image.0[32] = b'X';
        assert!(matches!(
            Container::open(image, 0),
            Err(ApfsError::Malformed(_))
        ));
    }
}
