//! The boot kernel collection an auxiliary collection links against: its
//! identity, its base and the symbols each of its fileset entries defines.
use alloc::{collections::BTreeMap, vec::Vec};

use super::{fit, fixups::Signature};
use crate::{Result, Within};
use object::{
    LittleEndian as LE, macho,
    read::macho::{MachHeader, Nlist},
};
use stela_contracts::{refuse, require};

use crate::kernel_collection::KernelCollection;

/// The kernel's entry, which defines every `com.apple.kpi.*` interface.
pub const KERNEL: &str = "com.apple.kernel";

/// A virtual method in the boot collection, before XNU applies its fixup.
#[derive(Clone, Copy)]
pub(super) struct Method {
    pub address: u64,
    pub signature: Signature,
}

pub struct BootCollection<'a> {
    data: &'a [u8],
    collection: KernelCollection,
    pub uuid: [u8; 16],
}

impl<'a> BootCollection<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let collection =
            KernelCollection::parse(data).within(|| refuse!("reading the boot collection"))?;
        let uuid = collection
            .uuid
            .as_deref()
            .ok_or(refuse!("the boot collection has no LC_UUID"))
            .and_then(|uuid| {
                hex::decode(uuid)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(refuse!("the boot collection's UUID is not 16 bytes"))
            })?;
        Ok(Self {
            data,
            collection,
            uuid,
        })
    }

    /// Cache level 0's base: the collection's lowest address.
    pub fn base(&self) -> u64 {
        self.collection.vm_base
    }

    pub fn cpu_subtype(&self) -> u32 {
        self.collection.cpu_subtype
    }

    pub fn contains(&self, entry: &str) -> bool {
        self.collection.fileset_entry(entry).is_some()
    }

    fn span(&self, address: u64, size: u64) -> Result<&'a [u8]> {
        let segment = self
            .collection
            .segment_containing(address)
            .ok_or_else(|| refuse!("{address:#x} lies outside the boot collection", address))?;
        require!(
            size <= segment.file_size.saturating_sub(address - segment.vm_address),
            "{address:#x} has no bytes in the boot collection",
            address
        );
        let offset: usize = fit(
            segment.file_offset + (address - segment.vm_address),
            "a boot collection file offset",
        )?;
        let size: usize = fit(size, "a boot collection span size")?;
        self.data
            .get(offset..offset + size)
            .ok_or_else(|| refuse!("a boot collection span {address:#x} past the file", address).into())
    }

    /// The target of the pointer the collection holds at `address`, which
    /// its chained fixups encode, or `None` for a null slot.
    pub fn pointer(&self, address: u64) -> Result<Option<u64>> {
        let raw = u64::from_le_bytes(self.span(address, 8)?.try_into().unwrap());
        if raw == 0 {
            return Ok(None);
        }
        require!(
            raw >> 30 & 3 == 0,
            "the boot collection's pointer at {address:#x} leaves it",
            address
        );
        Ok(Some(self.base() + (raw & 0x3fff_ffff)))
    }

    /// Read a named C++ vtable from its own fileset member, including methods
    /// that are private to that member. This never adds them to its exports.
    pub(super) fn methods(&self, entry: &str, name: &str) -> Result<Vec<Method>> {
        let offset = self
            .collection
            .fileset_entry(entry)
            .ok_or_else(|| refuse!("the boot collection has no {entry}", entry))?
            .file_offset;
        let header = macho::MachHeader64::<LE>::parse(self.data, offset)?;
        let mut commands = header.load_commands(LE, self.data, offset)?;
        while let Some(command) = commands.next()? {
            let Some(symtab) = command.symtab()? else {
                continue;
            };
            let table = symtab.symbols::<macho::MachHeader64<LE>, _>(LE, self.data)?;
            let defined = |symbol: &&macho::Nlist64<LE>| {
                symbol.n_type() & (macho::N_STAB | macho::N_TYPE) == macho::N_SECT
            };
            for symbol in table.iter().filter(defined) {
                if symbol.name(LE, table.strings())? != name.as_bytes() {
                    continue;
                }
                let start = symbol.n_value(LE);
                let end = table
                    .iter()
                    .filter(defined)
                    .filter(|candidate| candidate.n_sect() == symbol.n_sect())
                    .map(|candidate| candidate.n_value(LE))
                    .filter(|&address| address > start)
                    .min()
                    .ok_or(refuse!("no boundary for {entry}'s {name}", entry, name))?;
                let size = end - start;
                require!(
                    (24..=32768).contains(&size) && size.is_multiple_of(8),
                    "{entry}'s {name} has an invalid size {size}",
                    entry, name, size
                );
                let words = self.span(start, size)?;
                require!(
                    words[..16] == [0; 16],
                    "{entry}'s {name} has a nonzero C++ vtable header",
                    entry, name
                );
                let methods = words[16..]
                    .chunks_exact(8)
                    .map(|word| u64::from_le_bytes(word.try_into().unwrap()));
                let mut methods = methods.collect::<Vec<_>>();
                while methods.last() == Some(&0) {
                    methods.pop();
                }
                require!(!methods.is_empty(), "{entry}'s {name} has no methods", entry, name);
                return methods
                    .into_iter()
                    .map(|word| {
                        require!(
                            word >> 63 == 1 && (word >> 30 & 3) == 0 && (word >> 48 & 7) == 1,
                            "{entry}'s {name} does not contain only authenticated boot methods",
                            entry, name
                        );
                        let address = self.base() + (word & 0x3fff_ffff);
                        require!(
                            self.collection.segment_containing(address).is_some_and(|segment| {
                                segment.initial_protection & 4 != 0
                                    && address - segment.vm_address < segment.file_size
                            }),
                            "{entry}'s {name} points outside boot code",
                            entry, name
                        );
                        Ok(Method {
                            address,
                            signature: Signature {
                                key: 0,
                                address_diversity: true,
                                diversity: (word >> 32) as u16,
                            },
                        })
                    })
                    .collect();
            }
        }
        Err(refuse!("no {name} in {entry}", name, entry).into())
    }

    /// The external symbols `entry` defines, by name, at their unslid
    /// addresses.
    pub fn exports(&self, entry: &str) -> Result<BTreeMap<&'a str, u64>> {
        let offset = self
            .collection
            .fileset_entry(entry)
            .ok_or_else(|| refuse!("the boot collection has no {entry}", entry))?
            .file_offset;
        let header = macho::MachHeader64::<LE>::parse(self.data, offset)
            .within(|| refuse!("{entry}'s Mach-O header", entry))?;
        let mut commands = header.load_commands(LE, self.data, offset)?;
        let mut exports = BTreeMap::new();
        while let Some(command) = commands.next()? {
            let Some(symtab) = command.symtab()? else {
                continue;
            };
            // Symbol and string offsets are relative to the collection.
            let table = symtab.symbols::<macho::MachHeader64<LE>, _>(LE, self.data)?;
            for nlist in table.iter() {
                let kind = nlist.n_type();
                if kind & macho::N_STAB == 0
                    && kind & macho::N_TYPE == macho::N_SECT
                    && kind & macho::N_EXT != 0
                    && kind & macho::N_PEXT == 0
                {
                    let name =
                        core::str::from_utf8(nlist.name(LE, table.strings())?).map_err(|_| {
                            refuse!("{entry} exports a symbol whose name is not UTF-8", entry)
                        })?;
                    exports.insert(name, nlist.n_value(LE));
                }
            }
        }
        require!(!exports.is_empty(), "{entry} exports no symbols", entry);
        Ok(exports)
    }
}
