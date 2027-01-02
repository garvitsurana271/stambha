//! The kernel boot bundle of an installed system, built from its APFS
//! container's Preboot volume (`stela_formats::preboot`), in `no_std` so
//! `stela.efi` builds the same bundle `stela-dev boot prepare --disk` writes.
//!
//! The volume group is the one NVRAM's boot volume names
//! (`stela_loader::boot_selection`), else any. Within a group the boot
//! directory is named as LLB names it: by the LocalPolicy's `nsih`
//! (`stela_loader::local_policy`), and when no such directory exists by
//! `boot/active`, unless a software update has made another the installed
//! system's ([`updated`]); a `--boot-hash` names it instead. The LocalPolicy's
//! signature is the SEP's, so without a [`PolicyAuthority`] its `nsih` only
//! narrows the choice. Whatever names it, a candidate
//! `<volume-group>/boot/<hash>/` checks by evidence when all three hold,
//! and exactly one candidate must:
//!
//! - its Image4 objects carry one manifest whose SHA-384 is the directory's
//!   name: `nsih` is the SHA-384 of the next stage's Image4 manifest (Apple
//!   Platform Security, "Contents of a LocalPolicy file");
//! - its `isys` object, the System volume's root hash, has the digest that
//!   manifest records for `isys` (SHA-384 of the `IM4P`, as the 26A434
//!   BuildManifest's `SystemVolume` digest is of its `.root_hash` file);
//! - the hash in that object equals the seal of the file system the volume
//!   group's System volume roots from (`apfs_root_to_xid`). The payload is
//!   the 208-byte metadata-hash record `apfs_prepare_cryptex -M` writes:
//!   `u32` version 2, `u32` 0, `u32` hash type (`apfs_hash_type_t`), `u32`
//!   hash length, then the hash; it matches the APFS seal for the IPSW's
//!   sealed AppCryptex and for volumes sealed by that tool.
//!
//! Otherwise every candidate is refused with what failed.
//!
//! The boot objects are the Image4 files of the boot directory, chosen by
//! payload type; each is split into its payload, decoded unchanged, and its
//! personalized manifest. The kernel collection's manifest is the boot
//! manifest. The product version and build come from the volume group's
//! `SystemVersion.plist` on Preboot, its Cryptex1's when it has one, the model
//! and board name from the DeviceTree, and chip and board identifiers from
//! the boot manifest.
use crate::aux_kc::{self, Kext, Linked};
use crate::recovery::BASE_SYSTEM_IMAGE;
use crate::{Error, Result, Within};
use crate::{
    apple_device_tree::DeviceTree,
    boot_bundle::{self, Bundle, Input, Inputs, KernelInput, Options, RootHash, Source, Target},
    boot_policy::{KextGrant, SealedVolume},
    boot_selection::{BootVolume, VolumeType, uuid_text},
    im4m, im4p,
    local_policy::{LocalPolicy, PolicyAuthority},
    root_selection::Root,
};
use alloc::{format, string::String, vec::Vec};
use stela_contracts::{refuse, require};
use {
    stela_formats::apfs,
    stela_formats::apfs::Container,
    stela_formats::apfs::Volume,
    stela_formats::apfs::btree::Hash,
    stela_formats::apfs::volume::APFS_VOL_ROLE_RECOVERY,
    stela_formats::apfs::{ApfsError, FileKind},
    stela_formats::img4,
    stela_formats::payload::ReadAt,
    stela_formats::preboot,
    stela_formats::preboot::BootSet,
    stela_formats::preboot::{CRYPTEX_SYSTEM_VERSION, SYSTEM_VERSION, SYSTEM_VERSION_LIMIT},
    stela_formats::sha256,
};

/// The variant recorded for a bundle read from an installed system.
pub const INSTALLED_SYSTEM: &str = "installed system (Preboot)";
pub const KERNEL_LIMIT: u64 = 512 * 1024 * 1024;
pub const COMPONENT_LIMIT: u64 = 64 * 1024 * 1024;
const SEP_FIRMWARE_TYPE: &[u8; 4] = b"sepi";
/// The System volume's root hash, as an Image4 object.
const ROOT_HASH_TYPE: &[u8; 4] = b"isys";
/// The BaseSystem's root hash, as an Image4 object.
const BASE_SYSTEM_ROOT_HASH_TYPE: &[u8; 4] = b"csys";
const ROOT_HASH_RECORD_VERSION: u32 = 2;
/// What iBoot adds to a post-upgrade start's boot-args (26B131: the builder
/// at 0xeaaec, its predicate 0xead70, the string 0x230bb6): BaseSystem roots
/// from a ramdisk and finishes the update.
const POST_UPGRADE_BOOT_ARGS: [&str; 2] = ["-bsdmgroot-ramdisk", "-post-upgrade"];
/// The kernel roots from the installed System volume with it, without the
/// pivot through the Recovery volume's BaseSystem image.
pub const NO_PIVOT_BOOT_ARG: &str = "-nobsdmgroot";
/// The record's header: version, reserved, hash type and hash length.
const ROOT_HASH_HEADER_BYTES: usize = 16;
/// The most a root-hash object has: a record and a manifest.
const ROOT_HASH_LIMIT: u64 = 2 * 1024 * 1024;

/// Why a boot directory is, or is not, the installed system's.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Evidence {
    pub directory: String,
    /// SHA-384 of the manifest the directory's objects carry.
    pub manifest_sha384: Option<String>,
    /// The root hash its `isys` object records.
    pub root_hash: Option<String>,
    /// The seal root of its System volume's root file system.
    pub system_seal: Option<String>,
    /// What named the directory: a LocalPolicy, `boot/active`, the
    /// `--boot-hash`, or nothing (evidence alone).
    pub named_by: Option<String>,
    /// Every requirement that failed; empty when the directory checks.
    pub problems: Vec<String>,
    /// What else was found while the directory was chosen, for the log.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What to boot from a disk: everything is optional.
#[derive(Default, Clone, Copy)]
pub struct Request<'a> {
    /// The `boot/<hash>` directory, overriding every other name.
    pub boot_hash: Option<&'a str>,
    /// The model the system must be, such as `Mac14,3`.
    pub model: Option<&'a str>,
    /// NVRAM's boot volume: its partition and volume group.
    pub volume: Option<BootVolume>,
    /// Verifies LocalPolicy signatures; the SEP model's.
    pub authority: Option<&'a dyn PolicyAuthority>,
    /// Kexts to link against the system's boot collection (`aux_kc`).
    pub kexts: &'a [Kext<'a>],
    /// Start the system as the machine its one personalized Cryptex1 ticket
    /// names when it holds none for the options' ECID: the ECID is an
    /// option of the USB that installed, and a USB made again has another.
    pub adopt_ecid: bool,
    /// Which board's name to take the Cryptex1 ticket under, which is the
    /// board the system starts as ([`TicketBoard`]).
    pub board: TicketBoard,
    /// The start an update's ramdisk asks for when it is done
    /// (`post-upgrade`), which is of the system it installed. [`prepare`]
    /// sets it from the options' boot command.
    pub post_upgrade: bool,
}

pub use stela_formats::preboot::TicketBoard;

/// The collection of `request`'s kexts, linked against `kernel`, and what
/// admits it.
fn auxiliary_collection(kernel: &[u8], request: &Request) -> Result<Option<(Decoded, KextGrant)>> {
    if request.kexts.is_empty() {
        return Ok(None);
    }
    let linked = aux_kc::link(kernel, request.kexts)?;
    let source = linked.source(request.kexts);
    let grant = linked.grant();
    let bytes = linked.collection;
    Ok(Some((Decoded { source, bytes }, grant)))
}

/// The hash type and hash of a root-hash record: an `isys` object's payload,
/// or a `csys` one's (BaseSystem's), which has the same layout.
pub fn root_hash_record(payload: &[u8]) -> Result<(Hash, &[u8])> {
    let word = |at: usize| -> Result<u32> {
        Ok(u32::from_le_bytes(
            payload
                .get(at..at + 4)
                .ok_or(refuse!("truncated root-hash record"))?
                .try_into()
                .unwrap(),
        ))
    };
    let version = word(0)?;
    require!(
        version == ROOT_HASH_RECORD_VERSION,
        "root-hash record version {version} is not {ROOT_HASH_RECORD_VERSION}",
        version,
        ROOT_HASH_RECORD_VERSION
    );
    let hash = Hash::from_type(word(8)?)?;
    let length = word(12)? as usize;
    require!(
        length == hash.size(),
        "root-hash record holds {length} bytes for a {hash} hash",
        length,
        ?hash
    );
    let bytes = payload
        .get(ROOT_HASH_HEADER_BYTES..ROOT_HASH_HEADER_BYTES + length)
        .ok_or(refuse!("truncated root-hash record"))?;
    Ok((hash, bytes))
}

/// The hash a root-hash record holds, and its algorithm.
type Record = (Hash, Vec<u8>);

fn evaluate<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    set: &BootSet,
) -> Result<Evidence> {
    let (mut evidence, record) = signed(container, preboot, set)?;
    check_seal(container, set, record, &mut evidence);
    Ok(evidence)
}

/// The evidence within the directory itself, and its root-hash record.
fn signed<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    set: &BootSet,
) -> Result<(Evidence, Option<Record>)> {
    let mut evidence = Evidence {
        directory: set.directory(),
        manifest_sha384: None,
        root_hash: None,
        system_seal: None,
        named_by: None,
        problems: Vec::new(),
        notes: Vec::new(),
    };
    let mut manifests: Vec<Vec<u8>> = Vec::new();
    for object in &set.objects {
        if let Some(manifest) = preboot::manifest(container, preboot, object)?
            && !manifests.contains(&manifest)
        {
            manifests.push(manifest);
        }
    }
    let manifest = match &manifests[..] {
        [manifest] => {
            let digest = hex::encode_upper(im4m::sha384(manifest));
            if !digest.eq_ignore_ascii_case(&set.boot_hash) {
                evidence.problems.push(format!(
                    "its name is not the SHA-384 of its objects' manifest ({digest})"
                ));
            }
            evidence.manifest_sha384 = Some(digest);
            Some(im4m::parse(manifest)?)
        }
        [] => {
            evidence
                .problems
                .push("no object carries a manifest".into());
            None
        }
        _ => {
            evidence.problems.push(format!(
                "its objects carry {} different manifests",
                manifests.len()
            ));
            None
        }
    };
    let root_hash = match set.object(ROOT_HASH_TYPE) {
        Ok(Some(object)) => Some(object.clone()),
        Ok(None) => {
            evidence
                .problems
                .push("it has no isys root-hash object".into());
            None
        }
        Err(error) => {
            evidence.problems.push(format!("{error}"));
            None
        }
    };
    let record = match root_hash {
        Some(object) => {
            require!(
                object.bytes <= ROOT_HASH_LIMIT,
                "{path} is larger than {ROOT_HASH_LIMIT} bytes",
                path = object.path
            );
            let file = preboot::read(container, preboot, &object)?;
            let parts = img4::parse(&file).within(|| refuse!("{path}", path = object.path))?;
            let digest = manifest
                .as_ref()
                .and_then(|m| m.object("isys"))
                .and_then(|o| o.properties.iter().find(|p| p.name == "DGST"))
                .map(|p| &p.value);
            match digest {
                Some(im4m::Value::Data(digest))
                    if digest.as_slice() == im4m::sha384(parts.payload).as_slice() => {}
                Some(_) => evidence
                    .problems
                    .push("its manifest's isys digest is not the root-hash object's".into()),
                None if manifest.is_some() => evidence
                    .problems
                    .push("its manifest records no isys digest".into()),
                None => {}
            }
            let im4p = im4p::parse(parts.payload)?;
            require!(
                im4p.compression_algorithm.is_none(),
                "{path}: a compressed root-hash object",
                path = object.path
            );
            let (hash, bytes) =
                root_hash_record(im4p.payload).within(|| refuse!("{path}", path = object.path))?;
            evidence.root_hash = Some(hex::encode(bytes));
            Some((hash, bytes.to_vec()))
        }
        None => None,
    };
    Ok((evidence, record))
}

/// Hold the root hash of `record` to the seal of the System volume.
fn check_seal<R: ReadAt>(
    container: &mut Container<R>,
    set: &BootSet,
    record: Option<Record>,
    evidence: &mut Evidence,
) {
    match preboot::system_seal(container, &set.volume_group, evidence.root_hash.as_deref()) {
        Ok(Some(seal)) => {
            evidence.system_seal = Some(hex::encode(&seal.root));
            if let Some((hash, bytes)) = &record
                && (*hash != seal.hash || *bytes != seal.root)
            {
                evidence.problems.push(
                    "its root hash is not the seal of the System volume's root file system".into(),
                );
            }
        }
        Ok(None) => evidence
            .problems
            .push("its System volume's root file system is not sealed".into()),
        Err(error) => evidence.problems.push(format!("{error}")),
    }
}

/// A `ProductVersion` and `ProductBuildVersion`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    product: String,
    build: String,
}

impl core::fmt::Display for Version {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({})", self.product, self.build)
    }
}

/// The versions the `SystemVersion.plist` at `path` names; `None` when no
/// such file reads.
fn version_at<R: ReadAt>(
    device: &mut apfs::Device<R>,
    volume: &Volume,
    path: &str,
) -> Option<Version> {
    let inode = volume.lookup(device, path, true).ok()?;
    if inode.size.max(inode.logical_size()) > SYSTEM_VERSION_LIMIT {
        return None;
    }
    let bytes = volume.read(device, &inode).ok()?;
    let text = core::str::from_utf8(&bytes).ok()?;
    let field = |key| plist_string(text, key).ok().flatten();
    Some(Version {
        product: field("ProductVersion")?,
        build: field("ProductBuildVersion")?,
    })
}

/// A boot directory whose evidence checks and whose root snapshot the System
/// volume has.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rooted {
    hash: String,
    /// The transaction of that snapshot.
    xid: u64,
    /// The version that snapshot holds.
    version: Option<Version>,
}

/// Which of `rooted` is the installed system's, and why; `cryptex` is the
/// version of the volume group's Cryptex1. `None` leaves it to `boot/active`.
///
/// A software update's ramdisk makes its system's root snapshot, then puts its
/// Cryptex1 in place of the old one, and rewrites `boot/active` last or not at
/// all. A system starts with its own Cryptex1 only, so that tells which one
/// can: the update's, or its predecessor when the update was cut short before
/// it. Only the start the ramdisk asks for comes before the Cryptex1, and is of
/// the newest.
///
/// A security improvement gives the Cryptex1 a build of its own and leaves the
/// system's: then the version tells, when one system alone has it. With a
/// directory that is `damaged` none is known to be alone.
///
/// A system prepared twice has two directories, one for each ticket, and one
/// root snapshot: of those, the one `active` names.
///
/// Only the directories' own root snapshots count. A software update makes
/// others with the same prefix, one of them named for its boot directory and
/// newer than its root snapshot.
fn installed_one<'a>(
    rooted: &'a [Rooted],
    cryptex: Option<&Version>,
    active: Option<&str>,
    post_upgrade: bool,
    damaged: bool,
) -> Option<(&'a Rooted, &'static str)> {
    let version = |one: &Rooted| one.version.clone();
    let age = |one: &&Rooted| {
        let named = active.is_some_and(|hash| one.hash.eq_ignore_ascii_case(hash));
        (one.xid, named)
    };
    if post_upgrade {
        let newest = rooted.iter().max_by_key(age)?;
        return Some((newest, "the newest, for the update's post-upgrade start"));
    }
    let cryptex = cryptex?;
    let of_build = rooted
        .iter()
        .filter(|one| version(one).is_some_and(|v| v.build == cryptex.build))
        .max_by_key(age);
    if let Some(one) = of_build {
        return Some((one, "the installed Cryptex1 is of its build"));
    }
    let mut of_version = rooted
        .iter()
        .filter(|one| version(one).is_some_and(|v| v.product == cryptex.product));
    let one = of_version.clone().max_by_key(age)?;
    let alone = !damaged && of_version.all(|other| other.xid == one.xid);
    alone.then_some((one, "it alone is of the installed Cryptex1's version"))
}

/// The boot directory of `group` that is the installed system's though
/// `active` names another ([`installed_one`]), and what named it.
///
/// LLB boots the LocalPolicy's `nsih`, which a software update rewrites. macOS
/// keeps that policy on the iBootSystemContainer's iSCPreboot volume, which
/// nothing here reads. An update that ends in a post-upgrade start leaves
/// `boot/active` on the system it replaced, and that system, started again,
/// takes the update back: its software update service reverts the System volume
/// to its own root snapshot.
fn updated<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
    sets: &[BootSet],
    active: Option<&str>,
    post_upgrade: bool,
    notes: &mut Vec<String>,
) -> Option<(String, String)> {
    let in_group = || sets.iter().filter(|s| s.volume_group == group);
    if in_group().count() < 2 {
        return None;
    }
    let mut rooted = Vec::new();
    let mut damaged = false;
    for set in in_group() {
        // One that cannot be read is no reason to refuse the others.
        match rooted_at(container, preboot, set) {
            Ok(Some(one)) => rooted.push(one),
            Ok(None) => notes.push(format!(
                "{}: the System volume has no root snapshot of its name",
                set.directory()
            )),
            Err(error) => {
                damaged = true;
                notes.push(format!("{}: {error:#}", set.directory()));
            }
        }
    }
    let path = format!("{group}/{CRYPTEX_SYSTEM_VERSION}");
    let cryptex = version_at(&mut container.device, preboot, &path);
    let text =
        |version: Option<&Version>| version.map_or("unread".into(), |version| format!("{version}"));
    for one in &rooted {
        notes.push(format!(
            "{group}/boot/{} has root snapshot xid {}, version {}",
            one.hash,
            one.xid,
            text(one.version.as_ref())
        ));
    }
    notes.push(format!(
        "{group}'s installed Cryptex1 is version {}",
        text(cryptex.as_ref())
    ));
    let (one, why) = installed_one(&rooted, cryptex.as_ref(), active, post_upgrade, damaged)?;
    if post_upgrade && one.version != cryptex {
        notes.push(
            "the installed Cryptex1 is not this system's: while it is not, the start after this \
             one is of the system it replaced, which takes the update back"
                .into(),
        );
    }
    if active.is_some_and(|hash| one.hash.eq_ignore_ascii_case(hash)) {
        return None;
    }
    let same = rooted.iter().filter(|other| other.xid == one.xid).count();
    if same > 1 {
        notes.push(format!(
            "{same} boot directories have the root snapshot xid {}, and boot/active names none \
             of them: the last is taken",
            one.xid
        ));
    }
    Some((
        one.hash.clone(),
        format!("its root snapshot (xid {}: {why})", one.xid),
    ))
}

/// The boot hash of the system `group` starts, chosen as [`select`] chooses
/// it without a verified policy: its paired recoveryOS's directory has the
/// same name.
pub(crate) fn installed_boot_hash<R: ReadAt>(
    container: &mut Container<R>,
    group: &str,
) -> Result<Option<String>> {
    let (preboot, sets) = preboot::candidates(container)?;
    let mut in_group = sets.iter().filter(|s| s.volume_group == group);
    if let (Some(only), None) = (in_group.next(), in_group.next()) {
        return Ok(Some(only.boot_hash.clone()));
    }
    let named = named(
        container,
        &preboot,
        group,
        &sets,
        &Request::default(),
        &mut Vec::new(),
    )?;
    Ok(named.map(|(hash, _)| hash))
}

/// `set` with its root snapshot, when its evidence checks; `None` when the
/// System volume does not have that snapshot (any more, or yet).
fn rooted_at<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    set: &BootSet,
) -> Result<Option<Rooted>> {
    let checked = |evidence: &Evidence| -> Result<()> {
        require!(
            evidence.problems.is_empty(),
            "{problems}",
            problems = evidence.problems.join("; ")
        );
        Ok(())
    };
    let (mut evidence, record) = signed(container, preboot, set)?;
    checked(&evidence)?;
    let root_hash = evidence.root_hash.as_deref().unwrap_or_default();
    // Without its snapshot the seal is another system's.
    let Some(root) = preboot::root_snapshot(container, &set.volume_group, root_hash)? else {
        return Ok(None);
    };
    check_seal(container, set, record, &mut evidence);
    checked(&evidence)?;
    Ok(Some(Rooted {
        hash: set.boot_hash.clone(),
        xid: root.xid,
        version: version_at(&mut container.device, &root, SYSTEM_VERSION),
    }))
}

/// The directory LLB would boot in `group`, and what named it: the
/// LocalPolicy's `nsih` when that directory exists, else the one a software
/// update installed since ([`updated`]), else `boot/active`.
fn named<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
    sets: &[BootSet],
    request: &Request,
    notes: &mut Vec<String>,
) -> Result<Option<(String, String)>> {
    let authority = request.authority;
    let exists = |hash: &str| {
        sets.iter()
            .any(|s| s.volume_group == group && s.boot_hash.eq_ignore_ascii_case(hash))
    };
    let files = preboot::local_policies(container, preboot, group)?;
    let mut policies = Vec::new();
    for (path, bytes) in &files {
        match LocalPolicy::parse(path, bytes) {
            Ok(policy) => policies.push(policy),
            Err(error) => notes.push(format!("{path}: {error:#}")),
        }
    }
    match &mut policies[..] {
        [] => {}
        [policy] => {
            let label = match authority {
                Some(authority) => match policy.verify(authority) {
                    Ok(()) => Some("verified"),
                    Err(error) => {
                        notes.push(format!("{error:#}; its nsih is not used"));
                        None
                    }
                },
                None => Some("signature not verified"),
            };
            let group_matches = policy
                .volume_group
                .is_none_or(|vuid| uuid_text(&vuid).eq_ignore_ascii_case(group));
            if !group_matches {
                notes.push(format!("{} names another volume group", policy.path));
            }
            if let (Some(label), Some(nsih), true) = (label, &policy.nsih, group_matches) {
                if exists(nsih) {
                    return Ok(Some((
                        nsih.clone(),
                        format!("LocalPolicy {} ({label})", policy.path),
                    )));
                }
                notes.push(format!("{}: no boot/{nsih} directory", policy.path));
            }
        }
        several => notes.push(format!(
            "{group} has {} LocalPolicies; none names the boot directory",
            several.len()
        )),
    }
    let active = preboot::active(container, preboot, group)?;
    let newer = updated(
        container,
        preboot,
        group,
        sets,
        active.as_deref(),
        request.post_upgrade,
        notes,
    );
    if newer.is_some() {
        return Ok(newer);
    }
    match active {
        Some(hash) if exists(&hash) => Ok(Some((hash, format!("{group}/boot/active")))),
        Some(hash) => {
            notes.push(format!("{group}/boot/active names a missing boot/{hash}"));
            Ok(None)
        }
        None => Ok(None),
    }
}

/// The boot directory the evidence shows to be the installed system's,
/// among those `request` names.
pub fn select<R: ReadAt>(
    container: &mut Container<R>,
    request: &Request,
) -> Result<(Volume, BootSet, Evidence)> {
    let (preboot, sets) = preboot::candidates(container)?;
    let listed = || {
        sets.iter()
            .map(BootSet::directory)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let wanted = request.volume.map(|v| uuid_text(&v.volume_group));
    let mut groups: Vec<String> = Vec::new();
    for set in &sets {
        if wanted
            .as_ref()
            .is_none_or(|g| g.eq_ignore_ascii_case(&set.volume_group))
            && !groups.contains(&set.volume_group)
        {
            groups.push(set.volume_group.clone());
        }
    }
    require!(
        !groups.is_empty(),
        "NVRAM boots volume group {unwrap_or_default}, which has no boot directory here; the candidates are {listed}",
        unwrap_or_default = wanted.unwrap_or_default(),
        listed = listed()
    );
    let mut notes = Vec::new();
    let mut chosen: Vec<(BootSet, Option<String>)> = Vec::new();
    for group in &groups {
        let in_group = sets.iter().filter(|s| &s.volume_group == group);
        if let Some(hash) = request.boot_hash {
            chosen.extend(
                in_group
                    .filter(|s| s.boot_hash.eq_ignore_ascii_case(hash))
                    .map(|s| (s.clone(), Some("--boot-hash".into()))),
            );
            continue;
        }
        match named(container, &preboot, group, &sets, request, &mut notes)? {
            Some((hash, by)) => chosen.extend(
                in_group
                    .filter(|s| s.boot_hash.eq_ignore_ascii_case(&hash))
                    .map(|s| (s.clone(), Some(by.clone()))),
            ),
            None => chosen.extend(in_group.map(|s| (s.clone(), None))),
        }
    }
    require!(
        !chosen.is_empty(),
        "no boot directory is named {unwrap_or_default}; the candidates are {listed}",
        unwrap_or_default = request.boot_hash.unwrap_or_default(),
        listed = listed()
    );
    let mut qualified = Vec::new();
    let mut refused = Vec::new();
    for (set, by) in chosen {
        let mut evidence = evaluate(container, &preboot, &set)?;
        evidence.named_by = by;
        if evidence.problems.is_empty() {
            qualified.push((set, evidence));
        } else {
            refused.push(format!(
                "{}: {}",
                evidence.directory,
                evidence.problems.join("; ")
            ));
        }
    }
    refused.extend(notes.iter().cloned());
    match qualified.len() {
        1 => {
            let (set, mut evidence) = qualified.remove(0);
            evidence.notes = notes;
            Ok((preboot, set, evidence))
        }
        0 => Err(refuse!(
            "no boot directory is shown to be the installed system's ({refused})",
            refused = refused.join(" | ")
        )
        .into()),
        count => {
            let directories = qualified
                .iter()
                .map(|(set, _)| set.directory())
                .collect::<Vec<_>>();
            Err(refuse!("{count} boot directories ({directories}) each match their System volume, and neither a \
                 LocalPolicy nor boot/active names one ({refused})", count, directories = directories.join(", "), refused = refused.join(" | ")).into())
        }
    }
}

/// A bundle and where on the container its objects came from.
pub struct Installed {
    /// The ECID the bundle starts the system as ([`Request::adopt_ecid`]).
    pub ecid: Option<u64>,
    pub bundle: Bundle,
    pub preboot: Volume,
    pub set: BootSet,
    pub evidence: Evidence,
    /// What was found of the BaseSystem image this start pivots through, or
    /// why it does not ([`skip_pivot`]).
    pub pivot: Vec<String>,
}

/// The installed loader's inputs. Its constructor stays in this module
/// where the owned kernel and its exact decode receipt originate.
pub(crate) struct BundleInputs<'a>(Inputs<'a>);

impl<'a> BundleInputs<'a> {
    pub(crate) fn into_inputs(self) -> Inputs<'a> {
        self.0
    }
}

pub struct Decoded {
    bytes: Vec<u8>,
    source: Source,
}

impl Decoded {
    fn input(&self) -> Input<'_> {
        Input {
            bytes: &self.bytes,
            source: self.source.clone(),
        }
    }
}

struct Disk<'a, R: ReadAt> {
    container: &'a mut Container<R>,
    preboot: Volume,
    set: BootSet,
}

impl<R: ReadAt> Disk<'_, R> {
    fn read(&mut self, object: &preboot::Object) -> Result<Vec<u8>> {
        preboot::read(self.container, &self.preboot, object)
            .within(|| refuse!("{path}", path = object.path))
    }

    /// The single object of `kind`, decoded, and its manifest.
    fn decode(&mut self, kind: &[u8; 4], limit: u64) -> Result<(Decoded, Option<Vec<u8>>)> {
        let object = self.set.require(kind)?.clone();
        let streamed = if object.bytes >= im4p::stream::MIN_FILE_BYTES {
            let mut prefix = [0; im4p::stream::PREFIX_BYTES];
            let mut file =
                preboot::open_regular(self.container, &self.preboot, &object, &mut prefix)
                    .within(|| refuse!("{path}", path = object.path))?;
            im4p::stream::decode(&mut file, &prefix, limit)?
        } else {
            None
        };
        let decoded = if let Some(image) = streamed {
            image
        } else {
            let file = self.read(&object)?;
            let parts = img4::parse(&file).within(|| refuse!("{path}", path = object.path))?;
            let im4p = im4p::parse(parts.payload)?;
            let (bytes, _) = im4p.decode_payload(limit)?;
            im4p::DecodedImage {
                bytes,
                payload_type: im4p.payload_type,
                description: im4p.description,
                container_sha256: sha256(&file),
                decoded_sha256: None,
                manifest: parts.manifest.map(<[u8]>::to_vec),
            }
        };
        let decoded_sha256 = match decoded.decoded_sha256 {
            Some(digest) => digest,
            None => sha256(&decoded.bytes),
        };
        let source = Source {
            component: format!("Preboot {}", String::from_utf8_lossy(kind)),
            member: object.path,
            container_sha256: decoded.container_sha256,
            payload_type: decoded.payload_type,
            description: decoded.description,
            decoded_bytes: decoded.bytes.len() as u64,
            decoded_sha256,
        };
        Ok((
            Decoded {
                bytes: decoded.bytes,
                source,
            },
            decoded.manifest,
        ))
    }

    /// The build the boot set's iBoot names itself with.
    fn iboot_build(&mut self) -> Result<Option<String>> {
        let Some(object) = self.set.object(b"ibot")?.cloned() else {
            return Ok(None);
        };
        let file = self.read(&object)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = object.path))?;
        Ok(Some(crate::im4p::parse(parts.payload)?.description))
    }

    /// An optional object kept as its encoded payload, as the SEP firmware is.
    fn opaque(&mut self, kind: &[u8; 4]) -> Result<Option<Decoded>> {
        let Some(object) = self.set.object(kind)?.cloned() else {
            return Ok(None);
        };
        let file = self.read(&object)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = object.path))?;
        Ok(Some(Decoded {
            source: Source {
                component: format!("Preboot {}", String::from_utf8_lossy(kind)),
                member: object.path.clone(),
                container_sha256: sha256(&file),
                payload_type: "opaque".into(),
                description: String::new(),
                decoded_bytes: parts.payload.len() as u64,
                decoded_sha256: sha256(parts.payload),
            },
            bytes: parts.payload.to_vec(),
        }))
    }

    /// The ECIDs the system's personalized Cryptex1 tickets name.
    fn cryptex1_ecids(&mut self) -> Result<Vec<u64>> {
        preboot::cryptex1_ticket_ecids(self.container, &self.preboot, &self.set.volume_group)
            .within(|| refuse!("the Cryptex1 tickets"))
    }

    /// The machine's personalized Cryptex1 manifest.
    fn cryptex1_manifest(&mut self, ecid: u64, board: TicketBoard) -> Result<Option<Decoded>> {
        let ticket = preboot::cryptex1_ticket(
            self.container,
            &self.preboot,
            &self.set.volume_group,
            ecid,
            board,
        )
        .within(|| refuse!("the Cryptex1 manifest"))?;
        Ok(ticket.map(|(path, bytes)| Decoded {
            source: Source {
                component: "Cryptex1 manifest".into(),
                member: path,
                container_sha256: sha256(&bytes),
                payload_type: "im4m".into(),
                description: "the personalized Cryptex1 manifest".into(),
                decoded_bytes: bytes.len() as u64,
                decoded_sha256: sha256(&bytes),
            },
            bytes,
        }))
    }

    /// `ProductVersion` and `ProductBuildVersion` of the volume group.
    fn system_version(&mut self) -> Result<(String, String)> {
        let group = &self.set.volume_group;
        let device = &mut self.container.device;
        let mut path = format!("{group}/{CRYPTEX_SYSTEM_VERSION}");
        let mut found = self.preboot.lookup(device, &path, true);
        if matches!(found, Err(ApfsError::NotFound(_))) {
            path = format!("{group}/{SYSTEM_VERSION}");
            found = self.preboot.lookup(device, &path, true);
        }
        let inode = found.within(|| refuse!("{path}", path))?;
        let bytes = self
            .preboot
            .read(device, &inode)
            .within(|| refuse!("{path}", path))?;
        let text =
            core::str::from_utf8(&bytes).map_err(|_| refuse!("{path} is not UTF-8", path))?;
        let field = |key: &str| -> Result<String> {
            plist_string(text, key)
                .within(|| refuse!("{path}", path))?
                .ok_or_else(|| refuse!("{path} has no {key}", path, key).into())
        };
        Ok((field("ProductVersion")?, field("ProductBuildVersion")?))
    }
}

/// The `<string>` value of `key` in the top-level dictionary of an XML
/// property list; `None` when the key is absent. Binary property lists are
/// refused.
pub(crate) fn plist_string(text: &str, key: &str) -> Result<Option<String>> {
    require!(
        !text.starts_with("bplist"),
        "binary property lists are unsupported"
    );
    require!(
        text.contains("<plist") && text.contains("<dict>"),
        "not an XML property list"
    );
    let marker = format!("<key>{key}</key>");
    let Some(at) = text.find(&marker) else {
        return Ok(None);
    };
    let rest = text[at + marker.len()..].trim_start();
    let value = rest
        .strip_prefix("<string>")
        .and_then(|rest| rest.split_once("</string>"))
        .map(|(value, _)| value)
        .ok_or_else(|| refuse!("{key} is not a string", key))?;
    let mut decoded = String::new();
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        let (entity, after) = rest[at..]
            .split_once(';')
            .ok_or(refuse!("unterminated XML entity"))?;
        decoded.push(match entity {
            "&amp" => '&',
            "&lt" => '<',
            "&gt" => '>',
            "&quot" => '"',
            "&apos" => '\'',
            _ => return Err(refuse!("unsupported XML entity {entity};", entity).into()),
        });
        rest = after;
    }
    decoded.push_str(rest);
    Ok(Some(decoded))
}

fn root_string(tree: &DeviceTree, property: &str) -> Result<String> {
    tree.property("/", property)
        .and_then(|p| p.as_str())
        .map(Into::into)
        .ok_or_else(|| refuse!("the DeviceTree root has no {property}", property).into())
}

fn manifest_id(manifest: Option<&im4m::Manifest>, key: &str) -> Result<Option<u32>> {
    match manifest.and_then(|m| m.property(key)) {
        Some(im4m::Value::Integer(value)) => Ok(Some(u32::try_from(*value).map_err(|_| {
            refuse!(
                "boot manifest {key} {value:#x} exceeds u32",
                key,
                value = *value
            )
        })?)),
        Some(_) => Err(refuse!("boot manifest {key} is not an integer", key).into()),
        None => Ok(None),
    }
}

/// Add `arg` to `boot_args` unless it is there.
fn add_boot_arg(boot_args: &mut String, arg: &str) {
    if !boot_args.split_ascii_whitespace().any(|a| a == arg) {
        boot_args.push(' ');
        boot_args.push_str(arg);
    }
}

/// Why this start must not pivot through the BaseSystem image of the chosen
/// directory on the Recovery volume, or `None` when nothing speaks against it.
///
/// - A software update's template migration is pending for `group`. Through the
///   pivot macOS would start the BaseSystem to migrate, whose Data volume is a
///   template in memory that Stambha's Metal plugin is not on: WindowServer
///   aborts again and again and the migration never ends (26C62).
/// - The image is missing or empty, on which the kernel panics at every start
///   (`imageboot_pivot_image`). An update that failed left an empty one: the
///   directory's file is a link to the staged image, which the update replaces.
///
/// The installed system starts without the pivot. What cannot be read is no
/// reason to skip it and goes to `notes`.
fn no_pivot<R: ReadAt>(
    container: &mut Container<R>,
    set: &BootSet,
    notes: &mut Vec<String>,
) -> Option<String> {
    let group = &set.volume_group;
    match preboot::template_migration_pending(container, group) {
        Ok(false) => {}
        Ok(true) => {
            return Some(format!(
                "a software update's migration is pending ({group}/{})",
                preboot::TEMPLATE_MIGRATION_COOKIE
            ));
        }
        Err(error) => notes.push(format!(
            "whether a software update's migration is pending could not be read: {error}"
        )),
    }
    let path = format!("{}/{BASE_SYSTEM_IMAGE}", set.directory());
    let recovery = container.volume_with_role(APFS_VOL_ROLE_RECOVERY);
    let image =
        recovery.and_then(
            |volume| match volume.lookup(&mut container.device, &path, true) {
                Err(ApfsError::NotFound(_)) => Ok(None),
                found => found.map(Some),
            },
        );
    match image {
        Ok(None) => Some(format!("the Recovery volume has no {path}")),
        Ok(Some(inode)) if inode.kind != FileKind::Regular => {
            notes.push(format!("the Recovery volume's {path} is not a file"));
            None
        }
        Ok(Some(inode)) if inode.logical_size() == 0 => {
            Some(format!("the Recovery volume's {path} is empty"))
        }
        Ok(Some(_)) => None,
        Err(error) => {
            notes.push(format!("the Recovery volume's {path}: {error}"));
            None
        }
    }
}

/// Add [`NO_PIVOT_BOOT_ARG`] to `boot_args` when [`no_pivot`] has a reason;
/// what to log of it.
fn skip_pivot<R: ReadAt>(
    container: &mut Container<R>,
    set: &BootSet,
    boot_args: &mut String,
) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(why) = no_pivot(container, set, &mut notes) {
        add_boot_arg(boot_args, NO_PIVOT_BOOT_ARG);
        notes.push(format!(
            "{why}: this start roots from the installed system without the BaseSystem image \
             ({NO_PIVOT_BOOT_ARG})"
        ));
    }
    notes
}

/// Build the boot bundle of the installed system on `container`, as
/// `request` names it; its `model`, when given, must match the DeviceTree's.
pub fn prepare<R: ReadAt>(
    container: &mut Container<R>,
    request: &Request,
    options: &Options,
    sep_firmware: Option<&Decoded>,
    sfr_manifest: Option<&Decoded>,
) -> Result<Installed> {
    let model = request.model;
    let request = &Request {
        post_upgrade: options.boot_command == Some(crate::handoff::BootCommand::PostUpgrade),
        ..*request
    };
    let (preboot, set, evidence) = select(container, request)?;
    let mut disk = Disk {
        container,
        preboot,
        set,
    };
    let (kernel, boot_manifest) = disk.decode(b"krnl", KERNEL_LIMIT)?;
    let (sptm, _) = disk.decode(b"sptm", COMPONENT_LIMIT)?;
    let (txm, _) = disk.decode(b"trxm", COMPONENT_LIMIT)?;
    let (device_tree, _) = disk.decode(b"dtre", COMPONENT_LIMIT)?;
    let (trust_cache, _) = disk.decode(b"trst", COMPONENT_LIMIT)?;
    // The root pivots through BaseSystem (`Inputs::pivot_root_hash`), whose
    // code, the dyld shared cache among it, this trust cache lists.
    let base_system_trust_cache = disk
        .set
        .object(b"bstc")?
        .is_some()
        .then(|| disk.decode(b"bstc", COMPONENT_LIMIT))
        .transpose()?
        .map(|(decoded, _)| decoded);
    let boot_set_sep = disk.opaque(SEP_FIRMWARE_TYPE)?;
    let sep = boot_set_sep.as_ref().or(sep_firmware);
    // The evidence already required this object and checked its signature.
    let root_hash = disk.opaque(ROOT_HASH_TYPE)?;
    let pivot_root_hash = disk.opaque(BASE_SYSTEM_ROOT_HASH_TYPE)?;
    let firmware_version = disk.iboot_build()?;
    let mut ecid = options.ecid;
    let mut cryptex1_manifest = ecid
        .map(|ecid| disk.cryptex1_manifest(ecid, request.board))
        .transpose()?
        .flatten();
    if cryptex1_manifest.is_none()
        && request.adopt_ecid
        && let [own] = disk.cryptex1_ecids()?[..]
    {
        ecid = Some(own);
        cryptex1_manifest = disk.cryptex1_manifest(own, request.board)?;
    }
    let (product_version, product_build) = disk.system_version()?;
    let tree = DeviceTree::parse(&device_tree.bytes)?;
    let product_type = root_string(&tree, "model")?;
    if let Some(wanted) = model {
        require!(
            wanted == product_type,
            "the disk's system is a {product_type}, not a {wanted}",
            product_type,
            wanted
        );
    }
    let target_type = root_string(&tree, "target-type")?;
    let manifest = boot_manifest.as_deref().map(im4m::parse).transpose()?;
    let boot_manifest = boot_manifest.map(|bytes| Decoded {
        source: Source {
            component: "Boot manifest".into(),
            member: kernel.source.member.clone(),
            container_sha256: sha256(&bytes),
            payload_type: "im4m".into(),
            description: "the kernel collection's personalized manifest".into(),
            decoded_bytes: bytes.len() as u64,
            decoded_sha256: sha256(&bytes),
        },
        bytes,
    });
    let (auxiliary, kexts) = auxiliary_collection(&kernel.bytes, request)?.unzip();
    let kext_code =
        Linked::trust_cache(request.kexts)?.map(|(source, bytes)| Decoded { source, bytes });
    let inputs = Inputs {
        target: Target {
            product_type,
            // The model the install personalized this system for, which a
            // development restore changes.
            device_class: cryptex1_manifest
                .as_ref()
                .and_then(|ticket| preboot::cryptex1_ticket_model(&ticket.source.member))
                .map_or_else(
                    || format!("{}ap", target_type.to_ascii_lowercase()),
                    String::from,
                ),
            product_version,
            product_build,
            variant: INSTALLED_SYSTEM.into(),
            chip_id: manifest_id(manifest.as_ref(), "CHIP")?,
            board_id: manifest_id(manifest.as_ref(), "BORD")?,
        },
        kernel_collection: KernelInput {
            bytes: kernel.bytes.into(),
            source: kernel.source,
        },
        auxiliary_collection: auxiliary.as_ref().map(Decoded::input),
        sptm: sptm.input(),
        txm: txm.input(),
        device_tree: device_tree.input(),
        static_trust_cache: trust_cache.input(),
        sep_firmware: sep.map(Decoded::input),
        boot_manifest: boot_manifest.as_ref().map(Decoded::input),
        sfr_manifest: sfr_manifest.map(Decoded::input),
        cryptex1_manifest: cryptex1_manifest.as_ref().map(Decoded::input),
        extra_trust_caches: base_system_trust_cache
            .iter()
            .chain(&kext_code)
            .map(Decoded::input)
            .collect(),
        ramdisk: None,
        // The installed volumes hold none: the engine reads the board's flash.
        board_firmware: Vec::new(),
        root_hash: Some(RootHash {
            volume: SealedVolume::System,
            im4p: root_hash.as_ref().map(Decoded::input),
            snapshot: evidence
                .root_hash
                .as_deref()
                .map(preboot::root_snapshot_name),
        }),
        pivot_root_hash: pivot_root_hash.as_ref().map(Decoded::input),
        firmware_version: firmware_version.as_deref(),
    };
    let mut options = options.placed_at(inputs.dram_base()?);
    options.ecid = ecid;
    options.security.kexts = kexts;
    options.boot_command = Some(crate::handoff::installed_command(
        options.boot_command,
        &options.boot_args,
    )?);
    // iBoot appends -x for the safe entry command (0x29a34..0x29abc).
    if options.boot_command == Some(crate::handoff::BootCommand::FsbootSafe)
        && !options
            .boot_args
            .split_ascii_whitespace()
            .any(|arg| arg == "-x")
    {
        options.boot_args.push_str(" -x");
    }
    if request.post_upgrade {
        for arg in POST_UPGRADE_BOOT_ARGS {
            add_boot_arg(&mut options.boot_args, arg);
        }
    }
    let pivot = skip_pivot(disk.container, &disk.set, &mut options.boot_args);
    options.root = Some(Root::System {
        volume_group: disk.set.volume_group.clone(),
        boot_hash: disk.set.boot_hash.clone(),
    });
    let mut bundle = boot_bundle::prepare_moving_kernel(BundleInputs(inputs), &options)?;
    if !evidence
        .named_by
        .as_deref()
        .is_some_and(|by| by.ends_with("(verified)"))
    {
        bundle.manifest.unresolved.push(format!(
            "no SEP-verified LocalPolicy names {}: it was chosen by {} and its evidence (its \
             manifest's SHA-384, its isys digest and its System volume's seal); the \
             LocalPolicy's other hashes are not inputs",
            disk.set.directory(),
            evidence.named_by.as_deref().unwrap_or("evidence alone")
        ));
    }
    Ok(Installed {
        ecid,
        bundle,
        preboot: disk.preboot,
        set: disk.set,
        evidence,
        pivot,
    })
}

/// The installed system on `source`: a disk with a GUID partition table or
/// one APFS container. With a boot volume, only its partition is read and
/// its type must be APFS; otherwise exactly one container must hold a
/// bootable system. Returns the container's byte offset and the bundle.
pub fn prepare_disk<R: ReadAt>(
    source: &mut R,
    request: &Request,
    options: &Options,
) -> Result<(u64, Installed)> {
    let mut partitions = apfs::container_partitions(source)?;
    if let Some(volume) = &request.volume {
        require!(
            volume.kind == VolumeType::Apfs,
            "NVRAM boots a {kind} partition, not an APFS container",
            kind = alloc::format!("{:?}", volume.kind)
        );
        partitions.retain(|(_, guid)| guid.is_none_or(|g| g.0 == volume.partition));
        require!(
            !partitions.is_empty(),
            "NVRAM boots partition {partition}, which this disk does not have",
            partition = uuid_text(&volume.partition)
        );
    }
    let sep_firmware = preboot::sep_firmware(&mut *source)
        .within(|| refuse!("the SEP firmware"))?
        .map(|(path, bytes)| {
            let digest = sha256(&bytes);
            Decoded {
                source: Source {
                    component: "SEP firmware".into(),
                    member: path,
                    container_sha256: digest.clone(),
                    payload_type: "img4".into(),
                    description: "the iBootSystemContainer's SEP firmware".into(),
                    decoded_bytes: bytes.len() as u64,
                    decoded_sha256: digest,
                },
                bytes,
            }
        });
    // The SFR manifest only serves a software update's firmware step: a
    // machine whose iBootSystemContainer has none, or one that cannot be
    // read, boots without `sfr-manifest-hash`.
    let sfr_manifest = preboot::sfr_manifest(&mut *source)
        .ok()
        .flatten()
        .map(|(path, bytes)| {
            let digest = sha256(&bytes);
            Decoded {
                source: Source {
                    component: "SFR manifest".into(),
                    member: path,
                    container_sha256: digest.clone(),
                    payload_type: "im4m".into(),
                    description: "the iBootSystemContainer's system firmware manifest".into(),
                    decoded_bytes: bytes.len() as u64,
                    decoded_sha256: digest,
                },
                bytes,
            }
        });
    let mut found = Vec::new();
    let mut failures = Vec::new();
    for (offset, _) in partitions {
        let result = Container::open(&mut *source, offset)
            .map_err(Error::from)
            .and_then(|mut container| {
                prepare(
                    &mut container,
                    request,
                    options,
                    sep_firmware.as_ref(),
                    sfr_manifest.as_ref(),
                )
            });
        match result {
            Ok(installed) => found.push((offset, installed)),
            Err(error) => failures.push(format!("container at {offset:#x}: {error:#}")),
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(refuse!(
            "no installed system to boot: {failures}",
            failures = failures.join("; ")
        )
        .into()),
        count => {
            let offsets = found
                .iter()
                .map(|(offset, _)| format!("{offset:#x}"))
                .collect::<Vec<_>>();
            Err(refuse!("{count} containers hold a bootable system (at {offsets}); NVRAM's boot-volume must name one", count, offsets = offsets.join(", ")).into())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::apfs_image::{Files, Image};
    use crate::im4m::tests::{der, entry, manifest};
    use stela_formats::apfs::volume::{APFS_VOL_ROLE_PREBOOT, APFS_VOL_ROLE_SYSTEM};

    pub(crate) const GROUP: [u8; 16] = [0x11; 16];

    pub(crate) struct Memory(pub(crate) Vec<u8>);

    impl ReadAt for Memory {
        type Error = &'static str;
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Self::Error> {
            let start = offset as usize;
            buffer.copy_from_slice(self.0.get(start..start + buffer.len()).ok_or("past end")?);
            Ok(())
        }
    }

    /// The `SystemVersion.plist` of a build: 27.2's, 27.2.1's or 27.3's.
    pub(crate) fn plist(build: &str) -> Vec<u8> {
        let version = match build {
            "26B123" => "27.2",
            // The second is of a security improvement of the first.
            "26B131" | "26B731131a" => "27.2.1",
            _ => "27.3",
        };
        format!(
            "<plist><dict><key>ProductBuildVersion</key><string>{build}</string>\
             <key>ProductVersion</key><string>{version}</string></dict></plist>"
        )
        .into_bytes()
    }

    /// One system of a made-up installed disk: its root's files and seal, its
    /// boot hash, its root-hash object and its paired recoveryOS's files.
    #[derive(Clone)]
    pub(crate) struct System {
        root: Files,
        snapshot: String,
        pub(crate) hash: String,
        object: Vec<u8>,
        pub(crate) recovery: Vec<(String, Vec<u8>)>,
    }

    /// A payload of type `kind`, and its manifest entry.
    fn payload(kind: &str, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let text = |text: &str| der(&[0x16], text.as_bytes());
        let payload = [text("IM4P"), text(kind), text("1"), der(&[4], bytes)].concat();
        let payload = der(&[0x30], &payload);
        let digest = entry("DGST", &der(&[4], &im4m::sha384(&payload)));
        (payload, entry(kind, &der(&[0x31], &digest)))
    }

    pub(crate) fn system(image: &mut Image, build: &str) -> System {
        let root = image.files(&[(SYSTEM_VERSION, &plist(build))], true);
        personalized(root, build, &[])
    }

    /// The system of `one` prepared again: another ticket, and so another
    /// boot directory, for the same root.
    pub(crate) fn again(one: &System, build: &str) -> System {
        personalized(one.root, build, &[entry("BNCH", &der(&[4], &[7; 32]))])
    }

    fn personalized(root: Files, build: &str, properties: &[Vec<u8>]) -> System {
        let seal = root.seal.unwrap();
        let mut record = vec![0; 208];
        for (at, word) in [(0, 2u32), (8, 1), (12, 32)] {
            record[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        record[16..48].copy_from_slice(&seal);
        const RECOVERY: [&str; 6] = ["krnl", "dtre", "sptm", "trxm", "bstc", "csys"];
        let (record, signed) = payload("isys", &record);
        let recovery = RECOVERY.map(|kind| (kind, payload(kind, build.as_bytes())));
        let mut objects = vec![signed];
        objects.extend(recovery.iter().map(|(_, (_, signed))| signed.clone()));
        let ticket = manifest(properties, &objects);
        let object = |payload: &[u8]| {
            let magic = der(&[0x16], b"IMG4");
            let object = [&magic, payload, &der(&[0xa0], &ticket)].concat();
            der(&[0x30], &object)
        };
        let mut recovery: Vec<_> = recovery
            .iter()
            .map(|(kind, (payload, _))| {
                (
                    format!("usr/standalone/firmware/{kind}.img4"),
                    object(payload),
                )
            })
            .collect();
        recovery.push((crate::recovery::BASE_SYSTEM_IMAGE.into(), b"koly".to_vec()));
        System {
            root,
            snapshot: preboot::root_snapshot_name(&hex::encode(seal)),
            hash: hex::encode_upper(im4m::sha384(&ticket)),
            object: object(&record),
            recovery,
        }
    }

    /// Add a Recovery volume with the paired recoveryOS of each of `systems`.
    pub(crate) fn recovery_volume(image: &mut Image, systems: &[&System]) {
        let group = uuid_text(&GROUP);
        let files: Vec<_> = systems
            .iter()
            .flat_map(|system| system.recovery.iter().map(move |file| (system, file)))
            .map(|(system, (path, bytes))| (format!("{group}/boot/{}/{path}", system.hash), bytes))
            .collect();
        let files: Vec<_> = files.iter().map(|(p, b)| (p.as_str(), &b[..])).collect();
        let files = image.files(&files, false);
        image.volume(apfs::volume::APFS_VOL_ROLE_RECOVERY, GROUP, files, &[]);
    }

    /// A container whose System volume has the root snapshots of `rooted`,
    /// oldest first, and whose Preboot volume has the boot directories of
    /// `systems`, an `active` of `active` and a Cryptex1 of `cryptex`.
    ///
    /// The System volume also has the other snapshots software updates left
    /// on our fork (27.2.1 and 27.3): one named for the boot directory three
    /// transactions after each root snapshot, and those of an update that is
    /// only prepared, the newest of all.
    pub(crate) fn disk(
        mut image: Image,
        systems: &[&System],
        rooted: &[&System],
        active: &str,
        cryptex: &[u8],
    ) -> Vec<u8> {
        let group = uuid_text(&GROUP);
        let live = image.files(&[], false);
        let mut snapshots = Vec::new();
        for (xid, system) in (10..).step_by(10).zip(rooted) {
            snapshots.push((system.snapshot.clone(), xid, system.root));
            snapshots.push((preboot::root_snapshot_name(&system.hash), xid + 3, live));
        }
        let pending = format!("{}.pending", preboot::root_snapshot_name(&"7C".repeat(32)));
        snapshots.push((preboot::root_snapshot_name(&"5E".repeat(48)), 900, live));
        snapshots.push((pending, 901, live));
        snapshots.push(("com.apple.os.update-MSUPrepareUpdate".into(), 902, live));
        let snapshots: Vec<_> = snapshots
            .iter()
            .map(|(name, xid, files)| (name.as_str(), *xid, *files))
            .collect();
        image.volume(APFS_VOL_ROLE_SYSTEM, GROUP, live, &snapshots);
        let mut files = vec![
            (format!("{group}/boot/active"), active.as_bytes()),
            (format!("{group}/{CRYPTEX_SYSTEM_VERSION}"), cryptex),
        ];
        for system in systems {
            let path = format!("{group}/boot/{}/usr/standalone/root_hash.img4", system.hash);
            files.push((path, &system.object));
        }
        let files: Vec<_> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let files = image.files(&files, false);
        image.volume(APFS_VOL_ROLE_PREBOOT, GROUP, files, &[]);
        image.finish()
    }

    fn evidence(disk: Vec<u8>, post_upgrade: bool) -> Result<(String, Evidence)> {
        let mut container = Container::open(Memory(disk), 0)?;
        let request = Request {
            post_upgrade,
            ..Request::default()
        };
        let (_, set, evidence) = select(&mut container, &request)?;
        Ok((set.boot_hash, evidence))
    }

    fn chosen(disk: Vec<u8>, post_upgrade: bool) -> Result<(String, String)> {
        let (hash, evidence) = evidence(disk, post_upgrade)?;
        Ok((hash, evidence.named_by.unwrap_or_default()))
    }

    /// A state a software update leaves a disk in, and the system that must
    /// start from it.
    pub(crate) struct State {
        pub(crate) what: &'static str,
        pub(crate) disk: Vec<u8>,
        pub(crate) post_upgrade: bool,
        pub(crate) starts: String,
    }

    /// The states of a disk through the updates from 27.2 (`a`) to 27.2.1
    /// (`b`, and `d` when prepared [`again`]) and 27.3 (`c`). The systems are
    /// named by their letters: the boot directories, the root snapshots,
    /// `boot/active`, the build of the Cryptex1 (`B` is a security improvement
    /// of 27.2.1's) and what must start.
    pub(crate) fn states(image: &Image, [a, b, c, d]: [&System; 4]) -> Vec<State> {
        let system = |letter: char| match letter {
            'a' => a,
            'b' => b,
            'd' => d,
            _ => c,
        };
        let systems = |letters: &str| letters.chars().map(system).collect::<Vec<_>>();
        let build = |letter| match letter {
            'a' => "26B123",
            'b' => "26B131",
            'B' => "26B731131a",
            _ => "26C62",
        };
        let rows = [
            // What, directories, roots, active, Cryptex1, post-upgrade, starts.
            ("27.2, nothing else", "a", "a", 'a', 'a', false, 'a'),
            ("27.2.1's own start", "ab", "ab", 'a', 'a', true, 'b'),
            (
                "27.2.1's own start, Cryptex1 in place",
                "ab",
                "ab",
                'a',
                'b',
                true,
                'b',
            ),
            (
                "27.2.1 is in, active is stale",
                "ab",
                "ab",
                'a',
                'b',
                false,
                'b',
            ),
            // Not to be told from an update cut short. 27.2 starts, which takes
            // the update back: without --guest-eapfs an update ends here.
            (
                "27.2.1 has started, its Cryptex1 is not in",
                "ab",
                "ab",
                'a',
                'a',
                false,
                'a',
            ),
            ("27.2.1 taken back", "ab", "a", 'a', 'a', false, 'a'),
            (
                "27.2.1 taken back before its own start",
                "ab",
                "a",
                'a',
                'a',
                true,
                'a',
            ),
            (
                "27.2.1 with a security improvement",
                "ab",
                "ab",
                'a',
                'B',
                false,
                'b',
            ),
            ("27.2's root is gone", "ab", "b", 'a', 'b', false, 'b'),
            (
                "27.2's root is gone, security improvement",
                "ab",
                "b",
                'a',
                'B',
                false,
                'b',
            ),
            ("27.3 is prepared", "abc", "ab", 'a', 'b', false, 'b'),
            (
                "27.3 cut short before its Cryptex1",
                "abc",
                "abc",
                'a',
                'b',
                false,
                'b',
            ),
            (
                "the same, security improvement",
                "abc",
                "abc",
                'a',
                'B',
                false,
                'b',
            ),
            (
                "the same, 27.2's root is gone",
                "abc",
                "bc",
                'a',
                'B',
                false,
                'b',
            ),
            (
                "the same, active is right",
                "bc",
                "bc",
                'b',
                'b',
                false,
                'b',
            ),
            (
                "27.3 cut short after its Cryptex1",
                "bc",
                "bc",
                'b',
                'c',
                false,
                'c',
            ),
            (
                "the same, active is stale",
                "abc",
                "abc",
                'a',
                'c',
                false,
                'c',
            ),
            ("27.3 is done", "bc", "bc", 'c', 'c', false, 'c'),
            (
                "27.3 is done, 27.2.1 is gone",
                "bc",
                "c",
                'c',
                'c',
                false,
                'c',
            ),
            (
                "27.2.1 is prepared twice, active names the first",
                "abd",
                "ab",
                'b',
                'b',
                false,
                'b',
            ),
            (
                "27.2.1 is prepared twice, active names the second",
                "abd",
                "ab",
                'd',
                'b',
                false,
                'd',
            ),
            ("the first's own start", "abd", "ab", 'b', 'a', true, 'b'),
            ("the second's own start", "abd", "ab", 'd', 'a', true, 'd'),
            (
                "the first, security improvement",
                "abd",
                "ab",
                'b',
                'B',
                false,
                'b',
            ),
            (
                "the second, security improvement",
                "abd",
                "ab",
                'd',
                'B',
                false,
                'd',
            ),
        ];
        rows.map(
            |(what, directories, roots, active, cryptex, post_upgrade, starts)| {
                let (directories, roots) = (systems(directories), systems(roots));
                let (active, cryptex) = (&system(active).hash, plist(build(cryptex)));
                State {
                    what,
                    disk: disk(image.clone(), &directories, &roots, active, &cryptex),
                    post_upgrade,
                    starts: system(starts).hash.clone(),
                }
            },
        )
        .into()
    }

    #[test]
    fn the_installed_system_starts_from_every_state_an_update_leaves() {
        let mut image = Image::new();
        let [a, b, c] = ["26B123", "26B131", "26C62"].map(|build| system(&mut image, build));
        let d = again(&b, "26B131");
        let mut wrong = Vec::new();
        for state in states(&image, [&a, &b, &c, &d]) {
            let started = chosen(state.disk, state.post_upgrade).map(|(hash, _)| hash);
            if !started.as_ref().is_ok_and(|hash| *hash == state.starts) {
                wrong.push((state.what, started.map_err(|error| error.to_string())));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn the_log_has_what_the_choice_was_made_from() {
        let mut image = Image::new();
        let old = system(&mut image, "26B123");
        let new = system(&mut image, "26B131");
        let disk = |cryptex: &str| {
            let image = image.clone();
            let systems = [&new, &old];
            disk(image, &systems, &[&old, &new], &old.hash, &plist(cryptex))
        };
        let (_, found) = evidence(disk("26B131"), false).unwrap();
        let by = found.named_by.unwrap();
        assert!(by.starts_with("its root snapshot (xid 20: "), "{by}");
        let notes = found.notes.join("\n");
        for part in [
            &format!(
                "{} has root snapshot xid 10, version 27.2 (26B123)",
                old.hash
            ),
            &format!(
                "{} has root snapshot xid 20, version 27.2.1 (26B131)",
                new.hash
            ),
            "installed Cryptex1 is version 27.2.1 (26B131)",
        ] {
            assert!(notes.contains(part), "{notes}");
        }
        assert!(!notes.contains("takes the update back"), "{notes}");
        // The update asks for its own start and left its Cryptex1 out.
        let (_, found) = evidence(disk("26B123"), true).unwrap();
        assert!(found.notes.join("\n").contains("takes the update back"));
    }

    #[test]
    fn a_damaged_directory_or_version_leaves_the_choice_to_boot_active() {
        let mut image = Image::new();
        let old = system(&mut image, "26B131");
        let new = system(&mut image, "26C62");
        // An object that is an Image4 file in its first bytes only.
        let mut broken = new.clone();
        broken.object.truncate(100);
        // One with more behind its payload than a manifest has.
        let mut long = new.clone();
        long.object.resize(3 << 20, 0);
        for (second, cryptex) in [
            (&broken, plist("26C62")),
            (&long, plist("26C62")),
            (&new, Vec::new()),
            (&new, b"bplist00".to_vec()),
            (&new, vec![0xff; 9]),
            (&new, plist(&"9".repeat(70_000))),
        ] {
            let image = image.clone();
            let disk = disk(image, &[second, &old], &[&old, &new], &old.hash, &cryptex);
            let (hash, found) = evidence(disk, false).unwrap();
            assert_eq!(hash, old.hash);
            // What did not read is told, by the directory or the version.
            let told = |note: &String| note.contains("unread") || note.contains(&new.hash);
            assert!(found.notes.iter().any(told));
            // It is refused for its length, before it is read.
            let length = |note: &String| note.contains("more than a manifest has");
            assert_eq!(
                found.notes.iter().any(length),
                second.object.len() > 1 << 20
            );
        }
        // The old system does not stand in for a damaged one that ran.
        let systems = [&broken, &old];
        let disk = disk(image, &systems, &[&old, &new], &new.hash, &plist("26C62"));
        assert!(chosen(disk, false).is_err());
    }

    #[test]
    fn an_older_beta_does_not_stand_in_for_a_damaged_one_of_its_version() {
        let mut image = Image::new();
        let old = system(&mut image, "26C5a");
        let new = system(&mut image, "26C62");
        let mut broken = new.clone();
        broken.object.truncate(100);
        // One whose root hash is no longer the signed one, nor a snapshot's.
        let mut changed = new.clone();
        let seal = new.root.seal.unwrap();
        let at = changed.object.windows(32).position(|w| w == seal).unwrap();
        changed.object[at] ^= 1;
        for damaged in [&broken, &changed] {
            let systems = [damaged, &old];
            let disk = |cryptex: &str| {
                let image = image.clone();
                disk(image, &systems, &[&old, &new], &new.hash, &plist(cryptex))
            };
            // The Cryptex1 of the damaged one, and of a security improvement.
            for cryptex in ["26C62", "26C762a"] {
                let started = chosen(disk(cryptex), false);
                assert!(started.is_err(), "{started:?}");
            }
            // The old one's own build is still a name.
            assert_eq!(chosen(disk("26C5a"), false).unwrap().0, old.hash);
        }
    }

    #[test]
    fn of_two_directories_with_one_root_and_neither_active_one_is_taken_and_told() {
        let mut image = Image::new();
        let old = system(&mut image, "26B123");
        let first = system(&mut image, "26B131");
        let second = again(&first, "26B131");
        assert_ne!(first.hash, second.hash);
        for (cryptex, active, told) in [
            ("26B131", &old, true),
            ("26B731131a", &old, true),
            ("26B131", &first, false),
            ("26B131", &second, false),
        ] {
            let systems = [&old, &first, &second];
            let (image, cryptex) = (image.clone(), plist(cryptex));
            let disk = disk(image, &systems, &[&old, &first], &active.hash, &cryptex);
            let (hash, found) = evidence(disk, false).unwrap();
            assert!([&first.hash, &second.hash].contains(&&hash));
            let notes = found.notes.join("\n");
            assert_eq!(notes.contains("names none of them"), told, "{notes}");
        }
    }

    #[test]
    fn a_version_two_directories_have_names_neither() {
        let one = |hash: &str, xid, version: Option<(&str, &str)>| Rooted {
            hash: hash.into(),
            xid,
            version: version.map(|(product, build)| Version {
                product: product.into(),
                build: build.into(),
            }),
        };
        let hash = |rooted: &[Rooted], cryptex: Option<(&str, &str)>, post_upgrade| {
            let cryptex = one("", 0, cryptex).version;
            installed_one(rooted, cryptex.as_ref(), None, post_upgrade, false)
                .map(|(one, _)| one.hash.clone())
        };
        let new = Some("NEW".to_string());
        let betas = [
            one("NEW", 9, Some(("27.3", "26C5b"))),
            one("OLD", 5, Some(("27.3", "26C5a"))),
        ];
        assert_eq!(hash(&betas, Some(("27.3", "26C5a")), false).unwrap(), "OLD");
        assert_eq!(hash(&betas, Some(("27.3", "26C999a")), false), None);
        assert_eq!(hash(&betas, Some(("27.2", "26B123")), false), None);
        assert_eq!(hash(&betas, None, false), None);
        assert_eq!(hash(&betas, None, true), new);
        // Versions that do not read are not the same one.
        let unread = [one("NEW", 9, None), one("OLD", 5, None)];
        assert_eq!(hash(&unread, None, false), None);
        assert_eq!(hash(&[], Some(("27.3", "26C5a")), true), None);
    }

    #[test]
    fn a_post_upgrade_start_has_iboots_boot_args_once() {
        let mut args = String::from("-v -post-upgrade-not");
        for arg in [POST_UPGRADE_BOOT_ARGS, POST_UPGRADE_BOOT_ARGS].concat() {
            add_boot_arg(&mut args, arg);
        }
        let expected = "-v -post-upgrade-not -bsdmgroot-ramdisk -post-upgrade";
        assert_eq!(args, expected);
    }

    /// The boot-args and the notes of a start from the volumes of `image`.
    fn pivot(image: Image, damage: Option<&[u8]>) -> (String, String) {
        let mut bytes = image.finish();
        if let Some(name) = damage {
            // The checksum of the tree this name is in no longer holds.
            let at = bytes.windows(name.len()).position(|w| w == name).unwrap();
            bytes[at] ^= 1;
        }
        let mut container = Container::open(Memory(bytes), 0).unwrap();
        let set = BootSet {
            volume_group: uuid_text(&GROUP),
            boot_hash: "AB".repeat(48),
            objects: Vec::new(),
        };
        let mut args = String::from("-v");
        let notes = skip_pivot(&mut container, &set, &mut args);
        (args, notes.join("\n"))
    }

    fn volume(image: &mut Image, role: u16, path: &str, bytes: &[u8]) {
        let files = image.files(&[(path, bytes)], false);
        image.volume(role, GROUP, files, &[]);
    }

    #[test]
    fn a_pending_migration_starts_the_installed_system_without_the_base_system() {
        let group = uuid_text(&GROUP);
        let base = format!("{group}/boot/{}/{BASE_SYSTEM_IMAGE}", "AB".repeat(48));
        let start = |role, path: &str, damage: Option<&[u8]>| {
            let mut image = Image::new();
            volume(&mut image, role, path, b"");
            volume(&mut image, APFS_VOL_ROLE_RECOVERY, &base, b"image");
            pivot(image, damage)
        };
        let cookie = format!("{group}/{}", preboot::TEMPLATE_MIGRATION_COOKIE);
        let (args, notes) = start(APFS_VOL_ROLE_PREBOOT, &cookie, None);
        assert_eq!(args, "-v -nobsdmgroot");
        assert!(notes.contains(&cookie), "{notes}");
        // Another group's cookie, and none.
        for path in [cookie.replace(&group, "other"), format!("{group}/var/db/x")] {
            let (args, notes) = start(APFS_VOL_ROLE_PREBOOT, &path, None);
            assert_eq!((args.as_str(), notes.as_str()), ("-v", ""));
        }
        // No Preboot volume, and one that does not read.
        let damaged = Some(&b".com.apple.templatemigration"[..]);
        for (role, damage) in [
            (APFS_VOL_ROLE_SYSTEM, None),
            (APFS_VOL_ROLE_PREBOOT, damaged),
        ] {
            let (args, notes) = start(role, &cookie, damage);
            assert_eq!(args, "-v");
            assert!(notes.contains("could not be read"), "{notes}");
        }
    }

    #[test]
    fn a_missing_or_empty_base_system_image_is_not_pivoted_through() {
        let group = uuid_text(&GROUP);
        let base = format!("{group}/boot/{}/{BASE_SYSTEM_IMAGE}", "AB".repeat(48));
        let start = |role, path: &str, bytes: &[u8], damage: Option<&[u8]>| {
            let mut image = Image::new();
            volume(&mut image, APFS_VOL_ROLE_PREBOOT, "x", b"");
            volume(&mut image, role, path, bytes);
            pivot(image, damage)
        };
        let recovery = APFS_VOL_ROLE_RECOVERY;
        assert_eq!(
            start(recovery, &base, b"image", None),
            ("-v".into(), String::new())
        );
        let other = base.replace("ABAB", "ACAB");
        for (path, bytes, why) in [
            (&base, &b""[..], "is empty"),
            (&other, &b"image"[..], "has no"),
        ] {
            let (args, notes) = start(recovery, path, bytes, None);
            assert_eq!(args, "-v -nobsdmgroot");
            assert!(notes.contains(why) && notes.contains(&base), "{notes}");
        }
        // What does not show the image is no good starts as ever.
        let beneath = format!("{base}/x");
        let name = Some(&b"arm64eBaseSystem.dmg"[..]);
        for (role, path, damage) in [
            (APFS_VOL_ROLE_SYSTEM, &base, None),
            (recovery, &beneath, None),
            (recovery, &base, name),
        ] {
            let (args, notes) = start(role, path, b"image", damage);
            assert_eq!(args, "-v");
            assert!(notes.contains(&base), "{notes}");
        }
    }

    #[test]
    fn reads_root_hash_records_as_apfs_prepare_cryptex_writes_them() {
        let hash: Vec<u8> = (0..32).collect();
        let mut record = vec![0u8; 208];
        for (at, word) in [(0, 2u32), (8, 1), (12, 32)] {
            record[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        record[16..48].copy_from_slice(&hash);
        let (kind, bytes) = root_hash_record(&record).unwrap();
        assert_eq!((kind, bytes), (Hash::Sha256, hash.as_slice()));
        let mut wrong = record.clone();
        wrong[0] = 3;
        assert!(root_hash_record(&wrong).is_err());
        let mut short = record;
        short[12] = 48;
        assert!(root_hash_record(&short).is_err());
    }

    #[test]
    fn reads_strings_from_xml_property_lists() {
        let text = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n\
            \t<key>ProductBuildVersion</key>\n\t<string>26A434</string>\n\
            \t<key>ProductName</key>\n\t<string>mac&amp;OS &lt;x&gt;</string>\n\
            \t<key>Count</key>\n\t<integer>3</integer>\n</dict>\n</plist>\n";
        assert_eq!(
            plist_string(text, "ProductBuildVersion")
                .unwrap()
                .as_deref(),
            Some("26A434")
        );
        assert_eq!(
            plist_string(text, "ProductName").unwrap().as_deref(),
            Some("mac&OS <x>")
        );
        assert_eq!(plist_string(text, "ProductVersion").unwrap(), None);
        assert!(plist_string(text, "Count").is_err());
        assert!(plist_string("bplist00", "ProductVersion").is_err());
    }
}
