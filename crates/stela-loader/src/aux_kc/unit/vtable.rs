//! Rebind a consumer's own vtable during AuxKC linking. The recorded
//! override slots belong to one BootKC. Inherited methods are read from that
//! collection's parent table, and their signatures come from the oldest
//! declared ancestor that has each slot.
use alloc::{borrow::ToOwned, collections::BTreeMap, string::String, vec::Vec};

use stela_contracts::{refuse, require};

use super::{
    BootCollection, Dictionary, Kind, Region, Target, Unit, Value, Vtable, VtableBinding,
    plist, vtable_class,
};
use crate::Result;

pub(super) const INFO_KEY: &str = "StelaVtableBindings";

fn field<'a>(dict: &'a Dictionary, key: &str) -> Result<&'a plist::Value> {
    dict.get(key)
        .ok_or_else(|| refuse!("{INFO_KEY} has no {key}", INFO_KEY, key).into())
}

fn text<'a>(dict: &'a Dictionary, key: &str) -> Result<&'a str> {
    field(dict, key)?
        .as_string()
        .ok_or_else(|| refuse!("{key} must be a string", key).into())
}

fn array<'a>(dict: &'a Dictionary, key: &str) -> Result<&'a [plist::Value]> {
    match field(dict, key)? {
        plist::Value::Array(values) => Ok(values),
        _ => Err(refuse!("{key} must be an array", key).into()),
    }
}

fn method_index(dict: &Dictionary, key: &str) -> Result<u64> {
    match field(dict, key)? {
        plist::Value::Integer(slot) if (2..4096).contains(slot) => Ok(*slot - 2),
        _ => Err(refuse!("{key} must name a method slot", key).into()),
    }
}

impl Unit<'_> {
    pub(super) fn bind_vtable(
        &mut self,
        binding: plist::Value,
        vtables: &BTreeMap<String, Vtable>,
        boot: &BootCollection<'_>,
    ) -> Result<String> {
        let binding = binding
            .as_dictionary()
            .ok_or(refuse!("{INFO_KEY} must be a dictionary", INFO_KEY))?;
        require!(
            matches!(field(binding, "BootUUID")?, plist::Value::Data(uuid) if uuid.as_slice() == boot.uuid),
            "a vtable binding belongs to a different BootKC"
        );
        let name = text(binding, "Class")?;
        let library = text(binding, "Library")?;
        require!(
            self.info
                .get("OSBundleLibraries")
                .and_then(plist::Value::as_dictionary)
                .is_some_and(|libraries| libraries.contains_key(library)),
            "{name}'s vtable library {library} is not declared",
            name, library
        );
        let vtable = vtables
            .get(name)
            .ok_or(refuse!("the kext does not define vtable {name}", name))?;
        let class = vtable_class(name).ok_or(refuse!("invalid consumer vtable {name}", name))?;
        let donors = array(binding, "Donors")?
            .iter()
            .map(|donor| {
                donor
                    .as_string()
                    .filter(|name| vtable_class(name).is_some())
                    .ok_or_else(|| refuse!("a donor must name a C++ vtable").into())
            })
            .collect::<Result<Vec<_>>>()?;
        let parent = self.parent(name)?;
        require!(
            (1..=8).contains(&donors.len()) && donors.first().copied() == parent.as_deref(),
            "{name}'s first vtable donor must be its superclass",
            name
        );
        let tables = donors
            .iter()
            .map(|donor| boot.methods(library, donor))
            .collect::<Result<Vec<_>>>()?;
        let methods = &tables[0];
        require!(
            tables.windows(2).all(|pair| pair[0].len() >= pair[1].len())
                && (methods.len() as u64 + 2) * 8 <= vtable.end - vtable.start,
            "{name}'s compiled vtable cannot hold the BootKC method layout",
            name
        );

        let object = &self.objects[vtable.object];
        let input = &object.sections[vtable.section];
        let first = vtable.start - input.address + 16;
        let mut slots = BTreeMap::new();
        for relocation in &input.relocations {
            if relocation.offset < first || input.address + relocation.offset >= vtable.end {
                continue;
            }
            let offset = relocation.offset - first;
            let Target::Symbol(index) = relocation.target else {
                return Err(refuse!("{name} has a vtable slot without a symbol", name).into());
            };
            require!(
                offset.is_multiple_of(8)
                    && relocation.addend == 0
                    && matches!(relocation.kind, Kind::Authenticated { .. })
                    && slots.insert(offset / 8, (relocation, index)).is_none(),
                "{name} has an unsupported vtable relocation",
                name
            );
        }

        let owns = |symbol: &str| {
            symbol
                .strip_prefix("__ZN")
                .is_some_and(|rest| rest.strip_prefix('K').unwrap_or(rest).starts_with(class))
        };
        let mut overrides = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for spec in array(binding, "Overrides")? {
            let spec = spec
                .as_dictionary()
                .ok_or(refuse!("a vtable override must be a dictionary"))?;
            let source = method_index(spec, "ObjectSlot")?;
            let target = method_index(spec, "BootSlot")?;
            let method = text(spec, "Method")?;
            let (relocation, index) = slots
                .get(&source)
                .ok_or(refuse!("{name} has no compiled method {source}", name, source))?;
            require!(
                owns(method) && object.symbols[*index].name == method,
                "{method} is not {name}'s compiled method at slot {source}",
                method, name, source
            );
            let value = self.resolve(vtable.object, relocation.target)?;
            require!(
                matches!(value, Value::Local { section, .. } if self.sections[section].region == Region::TextExec)
                    && target < methods.len() as u64
                    && sources.insert(source, ()).is_none()
                    && overrides.insert(target, value).is_none(),
                "{method} has an invalid or duplicate vtable binding",
                method
            );
        }
        require!(
            slots
                .iter()
                .all(|(slot, (_, index))| !owns(&object.symbols[*index].name) || sources.contains_key(slot)),
            "{name} has a compiled override without a binding",
            name
        );
        for (slot, method) in methods.iter().enumerate() {
            let (relocation, _) = slots
                .get(&(slot as u64))
                .ok_or(refuse!("{name} has no relocation for vtable method {slot}", name, slot))?;
            let signature = tables
                .iter()
                .rev()
                .find_map(|table| table.get(slot))
                .unwrap()
                .signature;
            let value = overrides
                .get(&(slot as u64))
                .copied()
                .unwrap_or(Value::Boot(method.address));
            self.inherited.insert(
                (vtable.object, vtable.section, relocation.offset),
                VtableBinding {
                    value,
                    signature: Some(signature),
                },
            );
        }
        Ok(name.to_owned())
    }
}
