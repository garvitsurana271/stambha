//! An installed system's boot objects on its container's Preboot volume.
//!
//! Apple-silicon iBoot boots `Preboot/<volume-group>/boot/<nsih>/`, where
//! `nsih` is the SHA-384 next-stage manifest hash its LocalPolicy names, and
//! finds iBoot, the DeviceTree and firmware under `usr/standalone/firmware/`
//! and the kernel collection under
//! `System/Library/Caches/com.apple.kernelcaches/` (Asahi Linux docs
//! `fw/boot.md` and asahi-installer `src/osenum.py`, commits `0d1f891` and
//! `e93743d`). Reading the LocalPolicy is paused, so this module lists every
//! candidate directory with its objects and the seal of its volume group's
//! System volume; `stela_loader::installed` chooses among them by evidence.
//!
//! Inside a boot directory, objects are identified by their Image4 payload
//! type (`krnl`, `dtre`, `sptm`, `trxm`, `trst`, `isys`, …) rather than by
//! file name, so no undocumented name is assumed. The same listing
//! ([`boot_sets`]) reads the recoveryOS volumes, which lay out their boot
//! directories alike (`stela_loader::recovery`).
use crate::{
    apfs::{
        ApfsError, Container, FileKind, ISC_PARTITION_TYPE, Volume,
        btree::Seal,
        typed_partitions, uuid_text,
        volume::{APFS_VOL_ROLE_PREBOOT, APFS_VOL_ROLE_SYSTEM, Inode},
    },
    img4,
    payload::{ReadAt, gpt},
};
use alloc::{format, string::String, vec, vec::Vec};

/// Directories of a boot directory that hold boot objects.
pub const OBJECT_DIRECTORIES: [&str; 2] = [
    "usr/standalone",
    "System/Library/Caches/com.apple.kernelcaches",
];
/// `System/Library/CoreServices/SystemVersion.plist` under the volume
/// group's Preboot directory (asahi-installer `src/osenum.py`).
pub const SYSTEM_VERSION: &str = "System/Library/CoreServices/SystemVersion.plist";
/// The same under the volume group's Cryptex1 (26A434 `ramrod_splat_install`
/// copies the System volume's there), where a system with one keeps it and
/// [`SYSTEM_VERSION`] does not exist: an update of the Cryptex1 replaces it,
/// so it names the version that runs.
pub const CRYPTEX_SYSTEM_VERSION: &str = "cryptex1/current/SystemVersion.plist";
/// Where the volume group keeps its active Cryptex1.
const CRYPTEX_CURRENT: &str = "cryptex1/current";
/// The `SystemVersion.plist` of the Cryptex1 a prepared software update
/// proposes, which the update installs (26B123 to 26B131:
/// `ramrod_splat_cleanup` removes `<group>/cryptex1/proposed` when an apply
/// is abandoned).
const CRYPTEX_PROPOSED_SYSTEM_VERSION: &str = "cryptex1/proposed/SystemVersion.plist";
/// The largest `SystemVersion.plist` this reads.
pub const SYSTEM_VERSION_LIMIT: u64 = 64 * 1024;
/// A manifest is some ten kilobytes; more behind a payload is damage.
const MANIFEST_LIMIT: u64 = 1024 * 1024;
/// The SEP firmware on the iBootSystemContainer's iSCPreboot volume, which
/// `seputil` loads at boot.
const SEP_FIRMWARE: &str = "SFR/current/sep-firmware.img4";
/// The largest SEP firmware this reads.
const SEP_FIRMWARE_LIMIT: u64 = 64 * 1024 * 1024;
/// The manifest that admitted the system firmware the machine runs (the
/// SFR ticket), on the same volume: libbootpolicy's default SFR manifest
/// path (26B123 `_bootpolicy_default_sfr_manifest_path_value`).
const SFR_MANIFEST: &str = "SFR/current/apticket.der";
/// The largest SFR manifest this reads.
const SFR_MANIFEST_LIMIT: u64 = 1024 * 1024;
/// A SHA-384 in hexadecimal.
const BOOT_HASH_CHARACTERS: usize = 96;
const PEEK_BYTES: usize = 64;
const ACTIVE: &str = "active";
/// The hash and a line ending, with room for padding.
const ACTIVE_LIMIT: u64 = 256;
const LOCAL_POLICY: &str = "LocalPolicy";
const IMG4_SUFFIX: &str = ".img4";
const RECOVERY_POLICY_SUFFIX: &str = ".recovery.img4";
/// LocalPolicy files are a signed manifest of a few kilobytes.
const LOCAL_POLICY_LIMIT: u64 = 1024 * 1024;
const MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrebootError {
    Apfs(ApfsError),
    /// No installed system's boot directory exists.
    NoBootDirectory,
    /// A required boot object is missing or appears more than once.
    Object(String),
    /// The volume group has no System volume, or several.
    System(String),
}

impl core::fmt::Display for PrebootError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Apfs(error) => write!(f, "{error}"),
            Self::NoBootDirectory => write!(f, "no Preboot volume group has a boot directory"),
            Self::Object(what) | Self::System(what) => write!(f, "{what}"),
        }
    }
}

impl core::error::Error for PrebootError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Apfs(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ApfsError> for PrebootError {
    fn from(error: ApfsError) -> Self {
        Self::Apfs(error)
    }
}

pub type Result<T> = core::result::Result<T, PrebootError>;

/// One Image4 object in a boot directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// The path from the Preboot volume root.
    pub path: String,
    pub payload_type: [u8; 4],
    pub bytes: u64,
    pub oid: u64,
}

/// A boot directory and the objects in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSet {
    pub volume_group: String,
    pub boot_hash: String,
    pub objects: Vec<Object>,
}

impl BootSet {
    /// `<volume-group>/boot/<boot-hash>`.
    pub fn directory(&self) -> String {
        format!("{}/boot/{}", self.volume_group, self.boot_hash)
    }

    /// The single object of this payload type; `None` when absent and an
    /// error when several exist.
    pub fn object(&self, payload_type: &[u8; 4]) -> Result<Option<&Object>> {
        let mut found = self
            .objects
            .iter()
            .filter(|o| &o.payload_type == payload_type);
        let first = found.next();
        if found.next().is_some() {
            return Err(PrebootError::Object(format!(
                "several `{}` objects in {}",
                String::from_utf8_lossy(payload_type),
                self.directory()
            )));
        }
        Ok(first)
    }

    /// The single object of this payload type, which must exist.
    pub fn require(&self, payload_type: &[u8; 4]) -> Result<&Object> {
        self.object(payload_type)?.ok_or_else(|| {
            PrebootError::Object(format!(
                "no `{}` object in {}",
                String::from_utf8_lossy(payload_type),
                self.directory()
            ))
        })
    }
}

fn is_boot_hash(name: &str) -> bool {
    name.len() == BOOT_HASH_CHARACTERS && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The volume groups of the container's System volumes.
pub fn system_groups<R: ReadAt>(container: &mut Container<R>) -> Result<Vec<String>> {
    Ok(container
        .volumes()?
        .iter()
        .filter(|v| v.role == APFS_VOL_ROLE_SYSTEM)
        .map(|v| uuid_text(&v.volume_group))
        .collect())
}

/// Every top-level directory of `volume` with a `boot` directory, among
/// `groups` when it names any.
fn volume_groups<R: ReadAt>(
    container: &mut Container<R>,
    volume: &Volume,
    groups: &[String],
) -> Result<Vec<String>> {
    let device = &mut container.device;
    let root = volume.entries(device, crate::apfs::volume::ROOT_DIR_INO_NUM)?;
    Ok(root
        .into_iter()
        .filter(|entry| entry.kind == FileKind::Directory)
        .filter(|entry| {
            groups.is_empty() || groups.iter().any(|s| s.eq_ignore_ascii_case(&entry.name))
        })
        .filter(|entry| volume.child(device, entry.oid, "boot").is_ok())
        .map(|entry| entry.name)
        .collect())
}

fn collect<R: ReadAt>(
    volume: &Volume,
    device: &mut crate::apfs::Device<R>,
    directory: &Inode,
    path: &str,
    depth: usize,
    objects: &mut Vec<Object>,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(PrebootError::Object(format!("{path} nests too deeply")));
    }
    for entry in volume.entries(device, directory.oid)? {
        let child_path = format!("{path}/{}", entry.name);
        let inode = volume.inode(device, entry.oid)?;
        match inode.kind {
            FileKind::Directory => {
                collect(volume, device, &inode, &child_path, depth + 1, objects)?
            }
            FileKind::Regular if inode.size >= PEEK_BYTES as u64 => {
                let mut prefix = [0u8; PEEK_BYTES];
                volume.read_at(device, &inode, 0, &mut prefix)?;
                if let Ok(payload_type) = img4::peek_payload_type(&prefix) {
                    objects.push(Object {
                        path: child_path,
                        payload_type,
                        bytes: inode.size,
                        oid: inode.oid,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Every boot directory of the Preboot volume's System volume groups, with
/// its objects, and the Preboot volume itself.
pub fn candidates<R: ReadAt>(container: &mut Container<R>) -> Result<(Volume, Vec<BootSet>)> {
    let preboot = container.volume_with_role(APFS_VOL_ROLE_PREBOOT)?;
    let groups = system_groups(container)?;
    let sets = boot_sets(container, &preboot, &groups)?;
    if sets.is_empty() {
        return Err(PrebootError::NoBootDirectory);
    }
    Ok((preboot, sets))
}

/// Every `<group>/boot/<hash>/` directory of `volume`, with its Image4
/// objects, for the top-level directories `groups` names (every one with a
/// `boot` directory when it names none). A Preboot volume, a container's
/// paired Recovery volume and the RecoveryOSContainer's volume share this
/// layout (Asahi Linux docs `platform/stock-partition-layout.md`, commit
/// `0d1f891`).
pub fn boot_sets<R: ReadAt>(
    container: &mut Container<R>,
    volume: &Volume,
    groups: &[String],
) -> Result<Vec<BootSet>> {
    let mut sets = Vec::new();
    for group in volume_groups(container, volume, groups)? {
        let device = &mut container.device;
        let boot = volume.lookup(device, &format!("{group}/boot"), true)?;
        for entry in volume.entries(device, boot.oid)? {
            if entry.kind != FileKind::Directory || !is_boot_hash(&entry.name) {
                continue;
            }
            let mut objects = Vec::new();
            for directory in OBJECT_DIRECTORIES {
                let path = format!("{group}/boot/{}/{directory}", entry.name);
                let Ok(inode) = volume.lookup(device, &path, true) else {
                    continue;
                };
                if inode.kind == FileKind::Directory {
                    collect(volume, device, &inode, &path, 0, &mut objects)?;
                }
            }
            sets.push(BootSet {
                volume_group: group.clone(),
                boot_hash: entry.name,
                objects,
            });
        }
    }
    Ok(sets)
}

/// The boot directory `<group>/boot/active` names: the 26A434 J473 LLB
/// (0xd3a80) opens `<group>/boot/<nsih>` and, when that fails, reads the
/// 96 hexadecimal characters of `<group>/boot/active` and opens the
/// directory they name. `None` when the file is absent.
pub fn active<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
) -> Result<Option<String>> {
    let path = format!("{group}/boot/{ACTIVE}");
    let device = &mut container.device;
    let Ok(inode) = preboot.lookup(device, &path, true) else {
        return Ok(None);
    };
    if inode.kind != FileKind::Regular || inode.size > ACTIVE_LIMIT {
        return Err(PrebootError::Object(format!(
            "{path} is not a boot hash file"
        )));
    }
    active_text(&preboot.read(device, &inode)?)
        .map(Some)
        .ok_or_else(|| {
            PrebootError::Object(format!("{path} does not hold a 96-character boot hash"))
        })
}

/// The boot hash an `active` file holds, ignoring surrounding whitespace
/// and NULs.
fn active_text(bytes: &[u8]) -> Option<String> {
    let text = core::str::from_utf8(bytes)
        .ok()?
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    is_boot_hash(text).then(|| text.into())
}

/// Every LocalPolicy of the volume group: the `<name>.img4` files of
/// `<group>/LocalPolicy/` other than `<name>.recovery.img4`, with their
/// bytes (LLB's `%s/%s/LocalPolicy`, `%s/%s.img4` and `%s/%s.recovery.img4`).
pub fn local_policies<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
) -> Result<Vec<(String, Vec<u8>)>> {
    let path = format!("{group}/{LOCAL_POLICY}");
    let device = &mut container.device;
    let Ok(directory) = preboot.lookup(device, &path, true) else {
        return Ok(Vec::new());
    };
    let mut policies = Vec::new();
    for entry in preboot.entries(device, directory.oid)? {
        if entry.kind != FileKind::Regular
            || !entry.name.ends_with(IMG4_SUFFIX)
            || entry.name.ends_with(RECOVERY_POLICY_SUFFIX)
        {
            continue;
        }
        let inode = preboot.inode(device, entry.oid)?;
        if inode.size > LOCAL_POLICY_LIMIT {
            return Err(PrebootError::Object(format!(
                "{path}/{} is larger than a LocalPolicy",
                entry.name
            )));
        }
        policies.push((
            format!("{path}/{}", entry.name),
            preboot.read(device, &inode)?,
        ));
    }
    Ok(policies)
}

/// Which board's name a machine's Cryptex1 ticket is taken under when it is
/// there under more than one: restored names it after the board it installed
/// as, and a copy may give the same ticket a production board's name so
/// that the system can start as that board (libignition finds the ticket by
/// the booted `hw.target`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TicketBoard {
    /// A development board's name (`<target>dev`) first: the board a
    /// development restore installed the system as, which it starts as.
    #[default]
    Installed,
    /// A production board's name (`<target>ap`) first (`--production-board`).
    Production,
}

impl TicketBoard {
    fn suffix(self) -> &'static str {
        match self {
            Self::Installed => "dev",
            Self::Production => "ap",
        }
    }
}

/// The one of `names` that is the Cryptex1 ticket personalized for `ecid`,
/// `apticket.<board>.<ECID>.im4m`. restored writes the ECID in upper-case
/// hexadecimal without leading zeros (26A434 `ramrod_splat_write_personalized_ticket`
/// names ECID 0xe9c9c9e095a32 `apticket.j775dev.E9C9C9E095A32.im4m`), and
/// libignition looks for the same name. Of several boards' names, `board`'s
/// comes first, then the first in byte order: never the directory's order.
fn cryptex1_ticket_name<'a>(
    names: impl Iterator<Item = &'a str>,
    ecid: u64,
    board: TicketBoard,
) -> Option<&'a str> {
    let suffix = format!(".{ecid:X}.im4m");
    let mut found: Vec<&str> = names
        .filter(|name| name.starts_with("apticket.") && name.ends_with(&suffix))
        .collect();
    found.sort_unstable();
    found
        .iter()
        .copied()
        .find(|name| cryptex1_ticket_model(name).is_some_and(|m| m.ends_with(board.suffix())))
        .or_else(|| found.first().copied())
}

/// The ECID a personalized Cryptex1 ticket's name carries
/// (`apticket.<board>.<ECID>.im4m`); `None` for any other name.
fn cryptex1_ticket_ecid(name: &str) -> Option<u64> {
    let name = name.strip_prefix("apticket.")?.strip_suffix(".im4m")?;
    let (board, ecid) = name.split_once('.')?;
    if board.is_empty() || ecid.is_empty() || ecid.len() > 16 {
        return None;
    }
    let ecid = u64::from_str_radix(ecid, 16).ok()?;
    (ecid != 0).then_some(ecid)
}

/// The ECIDs the volume group's personalized Cryptex1 tickets are named
/// for: the machine the system was installed as, which restored names the
/// ticket after. Empty when the group has no `cryptex1/current`.
pub fn cryptex1_ticket_ecids<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
) -> Result<Vec<u64>> {
    let path = format!("{group}/{CRYPTEX_CURRENT}");
    let device = &mut container.device;
    let Ok(directory) = preboot.lookup(device, &path, true) else {
        return Ok(Vec::new());
    };
    let mut ecids: Vec<u64> = preboot
        .entries(device, directory.oid)?
        .iter()
        .filter(|entry| entry.kind == FileKind::Regular)
        .filter_map(|entry| cryptex1_ticket_ecid(&entry.name))
        .collect();
    ecids.sort_unstable();
    ecids.dedup();
    Ok(ecids)
}

/// The hardware model a Cryptex1 ticket at `path` was written for, lower case:
/// restored names `apticket.<model>[.<ECID>].im4m` after `HW.target`, and
/// libignition finds them by the booted system's.
pub fn cryptex1_ticket_model(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let name = name.strip_prefix("apticket.")?.strip_suffix(".im4m")?;
    name.split('.').next()
}

/// The machine's personalized Cryptex1 manifest and its path, from the volume
/// group's `cryptex1/current`; `None` when the group has none.
///
/// A production board's name is taken only while it holds the development
/// board's ticket byte for byte: it is a copy, and an update rewrites the
/// ticket itself. Until the copy is there again, or when it cannot be read,
/// the system starts as its development board.
pub fn cryptex1_ticket<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    group: &str,
    ecid: u64,
    board: TicketBoard,
) -> Result<Option<(String, Vec<u8>)>> {
    let directory_path = format!("{group}/{CRYPTEX_CURRENT}");
    let device = &mut container.device;
    let Ok(directory) = preboot.lookup(device, &directory_path, true) else {
        return Ok(None);
    };
    let entries = preboot.entries(device, directory.oid)?;
    let names: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.kind == FileKind::Regular)
        .map(|entry| entry.name.as_str())
        .collect();
    let ticket = take_cryptex1_ticket(&names, ecid, board, |name| {
        let path = format!("{directory_path}/{name}");
        let inode = preboot.lookup(device, &path, true)?;
        if inode.size > LOCAL_POLICY_LIMIT {
            return Err(PrebootError::Object(format!(
                "{path} is larger than a manifest"
            )));
        }
        Ok(preboot.read(device, &inode)?)
    })?;
    Ok(ticket.map(|(name, bytes)| (format!("{directory_path}/{name}"), bytes)))
}

/// [`cryptex1_ticket`]'s choice among a directory's files `names`, `read`
/// giving the bytes of one.
fn take_cryptex1_ticket<'a>(
    names: &[&'a str],
    ecid: u64,
    board: TicketBoard,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Option<(&'a str, Vec<u8>)>> {
    let named = |board| cryptex1_ticket_name(names.iter().copied(), ecid, board);
    let Some(name) = named(board) else {
        return Ok(None);
    };
    let original = named(TicketBoard::Installed)
        .filter(|original| *original != name)
        .filter(|original| cryptex1_ticket_model(original).is_some_and(|m| m.ends_with("dev")));
    let Some(original) = original else {
        return Ok(Some((name, read(name)?)));
    };
    let ticket = read(original)?;
    let holds = read(name).is_ok_and(|copy| copy == ticket);
    Ok(Some((if holds { name } else { original }, ticket)))
}

/// The boards the container's personalized Cryptex1 tickets are named for
/// (`apticket.<board>.<ECID>.im4m` in any volume group's `cryptex1/current`),
/// lower case, sorted, each once: the board a restore installed the system
/// as, and any a copy adds. With `ecid`, only that machine's tickets count
/// when there are any: a group may keep another's, and a stick made again has
/// another ECID than the one that installed. A group that cannot be read has none, and
/// neither has a container without a Preboot volume.
pub fn cryptex1_ticket_boards<R: ReadAt>(
    container: &mut Container<R>,
    ecid: Option<u64>,
) -> Result<Vec<String>> {
    let Ok(preboot) = container.volume_with_role(APFS_VOL_ROLE_PREBOOT) else {
        return Ok(Vec::new());
    };
    let device = &mut container.device;
    let root = preboot.entries(device, crate::apfs::volume::ROOT_DIR_INO_NUM)?;
    let mut names = Vec::new();
    for group in root
        .iter()
        .filter(|entry| entry.kind == FileKind::Directory)
    {
        let path = format!("{}/{CRYPTEX_CURRENT}", group.name);
        let Ok(directory) = preboot.lookup(device, &path, true) else {
            continue;
        };
        let Ok(entries) = preboot.entries(device, directory.oid) else {
            continue;
        };
        let files = entries
            .iter()
            .filter(|entry| entry.kind == FileKind::Regular);
        names.extend(files.map(|entry| entry.name.clone()));
    }
    Ok(personalized_boards(&names, ecid))
}

/// [`cryptex1_ticket_boards`] of the files `names`.
fn personalized_boards(names: &[String], ecid: Option<u64>) -> Vec<String> {
    let boards = |ecid: Option<u64>| -> Vec<String> {
        let own = |name: &&String| {
            cryptex1_ticket_ecid(name).is_some_and(|own| ecid.is_none_or(|ecid| ecid == own))
        };
        let models = names
            .iter()
            .filter(own)
            .filter_map(|name| cryptex1_ticket_model(name));
        models.map(str::to_ascii_lowercase).collect()
    };
    let mut found = boards(ecid);
    if found.is_empty() {
        found = boards(None);
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// The `SystemVersion.plist` of every volume group's proposed Cryptex1, with
/// its path: the version a prepared software update installs. Empty without a
/// Preboot volume or a prepared update.
pub fn proposed_system_versions<R: ReadAt>(
    container: &mut Container<R>,
) -> Result<Vec<(String, Vec<u8>)>> {
    group_files(
        container,
        CRYPTEX_PROPOSED_SYSTEM_VERSION,
        SYSTEM_VERSION_LIMIT,
    )
}

/// The file at `path` under each System volume group's Preboot directory,
/// with its full path. One that is absent, not a file, larger than `limit` or
/// not read is left out.
fn group_files<R: ReadAt>(
    container: &mut Container<R>,
    path: &str,
    limit: u64,
) -> Result<Vec<(String, Vec<u8>)>> {
    let preboot = match container.volume_with_role(APFS_VOL_ROLE_PREBOOT) {
        Err(ApfsError::NotFound(_)) => return Ok(Vec::new()),
        volume => volume?,
    };
    let groups = system_groups(container)?;
    let groups = volume_groups(container, &preboot, &groups)?;
    let device = &mut container.device;
    let mut found = Vec::new();
    for group in groups {
        let path = format!("{group}/{path}");
        let Ok(inode) = preboot.lookup(device, &path, true) else {
            continue;
        };
        if inode.kind != FileKind::Regular || inode.size.max(inode.logical_size()) > limit {
            continue;
        }
        if let Ok(bytes) = preboot.read(device, &inode) {
            found.push((path, bytes));
        }
    }
    Ok(found)
}

/// The SEP firmware image of the machine's iBootSystemContainer, with its
/// path; `None` when `source` has no such partition or it has no image.
pub fn sep_firmware<R: ReadAt>(source: &mut R) -> Result<Option<(String, Vec<u8>)>> {
    isc_file(source, SEP_FIRMWARE, SEP_FIRMWARE_LIMIT)
}

/// The SFR manifest of the machine's iBootSystemContainer (an IM4M), with
/// its path; `None` when `source` has no such partition or it has none.
/// iBoot publishes its SHA-384 as `/chosen/secure-boot-hashes/
/// sfr-manifest-hash`.
pub fn sfr_manifest<R: ReadAt>(source: &mut R) -> Result<Option<(String, Vec<u8>)>> {
    isc_file(source, SFR_MANIFEST, SFR_MANIFEST_LIMIT)
}

/// The file at `path` on the first iBootSystemContainer Preboot volume that
/// holds it, with its full path; at most `limit` bytes.
fn isc_file<R: ReadAt>(
    source: &mut R,
    path: &str,
    limit: u64,
) -> Result<Option<(String, Vec<u8>)>> {
    let isc = gpt::Guid::parse(ISC_PARTITION_TYPE).expect("constant GUID");
    let partitions = typed_partitions(&mut *source, isc)?.unwrap_or_default();
    for (offset, _) in partitions {
        let mut container = Container::open(&mut *source, offset)?;
        let preboot = container.volume_with_role(APFS_VOL_ROLE_PREBOOT)?;
        let device = &mut container.device;
        let Ok(inode) = preboot.lookup(device, path, true) else {
            continue;
        };
        if inode.size > limit {
            return Err(PrebootError::Object(format!(
                "{path} is larger than {limit} bytes"
            )));
        }
        let full = format!("{}/{path}", preboot.name);
        return Ok(Some((full, preboot.read(device, &inode)?)));
    }
    Ok(None)
}

/// The name of the snapshot a sealed System volume roots from: iBoot builds
/// it from the root hash, in uppercase hexadecimal (26A434 J473 0x3582c).
/// `root_hash` is that hash in hexadecimal.
pub fn root_snapshot_name(root_hash: &str) -> String {
    format!("com.apple.os.update-{}", root_hash.to_ascii_uppercase())
}

/// The cookie of a software update's template migration, in a volume group's
/// directory of the Preboot volume. launchd (26C62) looks for it when macOS
/// was reached through the Recovery volume's BaseSystem image, and then runs
/// `templateMigrator` there in place of a normal start. A start that roots
/// from the System volume does not look there.
pub const TEMPLATE_MIGRATION_COOKIE: &str = "var/db/.com.apple.templatemigration";

/// Whether `group` has a pending template migration
/// ([`TEMPLATE_MIGRATION_COOKIE`]). What the cookie holds is not looked at.
pub fn template_migration_pending<R: ReadAt>(
    container: &mut Container<R>,
    group: &str,
) -> Result<bool> {
    let preboot = container.volume_with_role(APFS_VOL_ROLE_PREBOOT)?;
    let path = format!("{group}/{TEMPLATE_MIGRATION_COOKIE}");
    match preboot.lookup(&mut container.device, &path, false) {
        Ok(_) => Ok(true),
        Err(ApfsError::NotFound(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The volume group's one System volume.
fn system_volume<R: ReadAt>(container: &mut Container<R>, group: &str) -> Result<Volume> {
    let mut systems: Vec<Volume> = container
        .volumes()?
        .into_iter()
        .filter(|v| {
            v.role == APFS_VOL_ROLE_SYSTEM && uuid_text(&v.volume_group).eq_ignore_ascii_case(group)
        })
        .collect();
    match systems.len() {
        1 => Ok(systems.remove(0)),
        0 => Err(PrebootError::System(format!(
            "volume group {group} has no System volume"
        ))),
        count => Err(PrebootError::System(format!(
            "volume group {group} has {count} System volumes"
        ))),
    }
}

/// The volume group's System volume as the root snapshot `root_hash` names
/// ([`root_snapshot_name`]) keeps it, its `xid` the snapshot's; `None` when
/// the volume has no such snapshot.
pub fn root_snapshot<R: ReadAt>(
    container: &mut Container<R>,
    group: &str,
    root_hash: &str,
) -> Result<Option<Volume>> {
    let system = system_volume(container, group)?;
    let device = &mut container.device;
    let name = root_snapshot_name(root_hash);
    let snapshots = system.snapshots(device)?;
    match snapshots.iter().find(|snapshot| snapshot.name == name) {
        Some(snapshot) => Ok(Some(system.snapshot(device, snapshot)?)),
        None => Ok(None),
    }
}

/// The seal of the file system the volume group's System volume roots from:
/// the snapshot `root_hash` names, as a sealed live file system cannot be a
/// root and may have lost its seal since, or else `apfs_root_to_xid`'s. `None`
/// when that file system is not sealed.
pub fn system_seal<R: ReadAt>(
    container: &mut Container<R>,
    group: &str,
    root_hash: Option<&str>,
) -> Result<Option<Seal>> {
    let system = system_volume(container, group)?;
    let device = &mut container.device;
    let named = root_hash
        .map(|hash| system.snapshot_seal(device, &root_snapshot_name(hash)))
        .transpose()?
        .flatten();
    match named {
        Some(seal) => Ok(Some(seal)),
        None => Ok(system.root_seal(device)?),
    }
}

/// The `IM4M` an `IMG4` object carries, read without its payload; `None`
/// for a bare `IM4P` or an `IMG4` without one.
pub fn manifest<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    object: &Object,
) -> Result<Option<Vec<u8>>> {
    let device = &mut container.device;
    let inode = preboot.inode(device, object.oid)?;
    let mut prefix = [0u8; PEEK_BYTES];
    let mut stream = preboot.read_regular_prefix(device, &inode, &mut prefix)?;
    let malformed = |e: img4::Img4Error| PrebootError::Object(format!("{}: {e}", object.path));
    let Some(tail) = img4::tail_offset(&prefix).map_err(malformed)? else {
        return Ok(None);
    };
    let bytes = inode
        .size
        .checked_sub(tail as u64)
        .ok_or_else(|| PrebootError::Object(format!("{}: truncated IMG4", object.path)))?;
    if bytes > MANIFEST_LIMIT {
        return Err(PrebootError::Object(format!(
            "{}: {bytes} bytes follow its payload, more than a manifest has",
            object.path
        )));
    }
    let mut rest =
        vec![0u8; usize::try_from(bytes).map_err(|_| ApfsError::Malformed("object size"))?];
    stream.read_at(tail as u64, &mut rest)?;
    Ok(img4::tail_manifest(&rest)
        .map_err(malformed)?
        .map(<[u8]>::to_vec))
}

/// Read a boot object's prefix and keep its original APFS extent layout
/// while the caller reads further ranges from the same object.
pub fn open_regular<'a, R: ReadAt + 'a>(
    container: &'a mut Container<R>,
    preboot: &Volume,
    object: &Object,
    prefix: &mut [u8],
) -> Result<impl ReadAt<Error = ApfsError> + 'a> {
    let device = &mut container.device;
    let inode = preboot.inode(device, object.oid)?;
    Ok(preboot.read_regular_prefix(device, &inode, prefix)?)
}

/// Read a whole boot object.
pub fn read<R: ReadAt>(
    container: &mut Container<R>,
    preboot: &Volume,
    object: &Object,
) -> Result<Vec<u8>> {
    let inode = preboot.inode(&mut container.device, object.oid)?;
    Ok(preboot.read_regular(&mut container.device, &inode)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apfs::tests::fixture;

    #[test]
    fn a_personalized_ticket_names_its_ecid_and_no_other_name_does() {
        assert_eq!(
            cryptex1_ticket_ecid("apticket.j775dev.E9C9C9E095A32.im4m"),
            Some(0xe_9c9c_9e09_5a32)
        );
        assert_eq!(cryptex1_ticket_ecid("apticket.j473ap.1.im4m"), Some(1));
        // The ticket no machine personalized, other files, and no ECID.
        assert_eq!(cryptex1_ticket_ecid("apticket.j473ap.im4m"), None);
        assert_eq!(cryptex1_ticket_ecid("apticket.j473ap.0.im4m"), None);
        assert_eq!(cryptex1_ticket_ecid("apticket.j473ap.XYZ.im4m"), None);
        assert_eq!(
            cryptex1_ticket_ecid("apticket.j473ap.11112222333344445.im4m"),
            None
        );
        assert_eq!(cryptex1_ticket_ecid("root_hash.j473ap.12AB.im4m"), None);
        assert_eq!(cryptex1_ticket_ecid("apticket..12AB.im4m"), None);
    }

    #[test]
    fn an_active_file_names_one_boot_hash() {
        let hash = "0a".repeat(48);
        assert_eq!(
            active_text(format!("{hash}\n").as_bytes()),
            Some(hash.clone())
        );
        assert_eq!(
            active_text(format!("{hash}\0").as_bytes()),
            Some(hash.clone())
        );
        assert_eq!(active_text(&hash.as_bytes()[..94]), None);
        assert_eq!(active_text(&[0xff; 96]), None);
    }

    #[test]
    fn a_production_copy_is_started_from_only_while_it_matches_the_original() {
        const DEV: &str = "apticket.j473dev.12.im4m";
        const AP: &str = "apticket.j473ap.12.im4m";
        let taken = |names: &[&str], board, copy: Option<&'static str>| {
            let read = |name: &str| match (name, copy) {
                (DEV, _) => Ok(b"ticket".to_vec()),
                (AP, Some(copy)) => Ok(copy.as_bytes().to_vec()),
                _ => Err(PrebootError::Object("unreadable".into())),
            };
            let ticket = take_cryptex1_ticket(names, 0x12, board, read).ok()?;
            ticket.map(|(name, bytes)| (String::from(name), bytes))
        };
        let is = |name: &str, bytes: &str| Some((name.into(), bytes.as_bytes().to_vec()));
        let (both, production) = ([AP, DEV], TicketBoard::Production);
        assert_eq!(taken(&both, production, Some("ticket")), is(AP, "ticket"));
        // An update rewrote the development board's ticket, or the copy cannot
        // be read: the system starts as that board.
        assert_eq!(taken(&both, production, Some("older")), is(DEV, "ticket"));
        assert_eq!(taken(&both, production, None), is(DEV, "ticket"));
        // Not asked for, the copy is not even read.
        assert_eq!(
            taken(&both, TicketBoard::Installed, None),
            is(DEV, "ticket")
        );
        // A production install has its own ticket and no other.
        assert_eq!(taken(&[AP], production, Some("own")), is(AP, "own"));
        assert_eq!(taken(&[AP], production, None), None);
    }

    #[test]
    fn a_tickets_board_counts_for_the_machine_it_was_personalized_for() {
        let names = [
            "apticket.J473dev.12.im4m",
            "apticket.j473ap.13.im4m",
            "apticket.j474dev.im4m",
            "os.dmg",
        ]
        .map(String::from);
        assert_eq!(personalized_boards(&names, Some(0x12)), ["j473dev"]);
        assert_eq!(personalized_boards(&names, Some(0x13)), ["j473ap"]);
        // A stick made again has another ECID, and no ticket at all is none.
        for ecid in [None, Some(0x14)] {
            assert_eq!(personalized_boards(&names, ecid), ["j473ap", "j473dev"]);
        }
        assert!(personalized_boards(&names[2..], None).is_empty());
    }

    #[test]
    fn a_ticket_copied_under_a_second_board_is_taken_under_the_board_asked_for() {
        const ECID: u64 = 0x1234_5678_9abc_def0;
        // restored's name and a copy's, in either directory order.
        let names = [
            "apticket.j473dev.123456789ABCDEF0.im4m",
            "apticket.j473ap.123456789ABCDEF0.im4m",
            "apticket.j473dev.im4m",
        ];
        let mut reversed = names;
        reversed.reverse();
        for order in [names, reversed] {
            assert_eq!(
                cryptex1_ticket_name(order.into_iter(), ECID, TicketBoard::Installed),
                Some("apticket.j473dev.123456789ABCDEF0.im4m")
            );
            assert_eq!(
                cryptex1_ticket_name(order.into_iter(), ECID, TicketBoard::Production),
                Some("apticket.j473ap.123456789ABCDEF0.im4m")
            );
        }
        // Without the asked-for board's name, the one there is.
        let dev_only = ["apticket.j473dev.123456789ABCDEF0.im4m"];
        assert_eq!(
            cryptex1_ticket_name(dev_only.into_iter(), ECID, TicketBoard::Production),
            Some("apticket.j473dev.123456789ABCDEF0.im4m")
        );
        let ap_only = ["apticket.j473ap.123456789ABCDEF0.im4m"];
        assert_eq!(
            cryptex1_ticket_name(ap_only.into_iter(), ECID, TicketBoard::Installed),
            Some("apticket.j473ap.123456789ABCDEF0.im4m")
        );
    }

    #[test]
    fn the_cryptex1_ticket_is_the_one_personalized_for_the_machine() {
        let names = [
            "apticket.j473dev.im4m",
            "apticket.j473dev.C118E9349665ABB9.im4m",
            "apticket.j473dev.0000000000000001.im4m",
            "os.dmg",
        ];
        assert_eq!(
            cryptex1_ticket_name(
                names.into_iter(),
                0xc118_e934_9665_abb9,
                TicketBoard::Installed
            ),
            Some("apticket.j473dev.C118E9349665ABB9.im4m")
        );
        assert_eq!(
            cryptex1_ticket_name(names.into_iter(), 2, TicketBoard::Installed),
            None
        );
        // An ECID shorter than 16 digits is named without leading zeros.
        let names = [
            "apticket.j775dev.im4m",
            "apticket.j775dev.000E9C9C9E095A32.im4m",
            "apticket.j775dev.E9C9C9E095A32.im4m",
        ];
        assert_eq!(
            cryptex1_ticket_name(
                names.into_iter(),
                0xe_9c9c_9e09_5a32,
                TicketBoard::Installed
            ),
            Some("apticket.j775dev.E9C9C9E095A32.im4m")
        );
        assert_eq!(
            cryptex1_ticket_model("group/cryptex1/current/apticket.j473dev.C118E9349665ABB9.im4m"),
            Some("j473dev")
        );
        assert_eq!(
            cryptex1_ticket_model("apticket.j473ap.im4m"),
            Some("j473ap")
        );
        assert_eq!(cryptex1_ticket_model("os.dmg"), None);
    }

    #[test]
    fn the_sfr_files_are_read_from_the_iboot_system_containers_preboot_volume() -> Result<()> {
        use crate::apfs::tests::{on_gpt, on_typed_gpt};
        let unique = gpt::Guid::parse("A1B2C3D4-0000-1111-2222-333344445558").unwrap();
        // The paths on iSCPreboot: libbootpolicy's default SFR manifest
        // and the SEP firmware iBoot loads.
        assert_eq!(SFR_MANIFEST, "SFR/current/apticket.der");
        assert_eq!(SEP_FIRMWARE, "SFR/current/sep-firmware.img4");
        // The fixture's Preboot volume, as an iSCPreboot, holds neither.
        let mut isc = on_typed_gpt(&fixture().0, unique, ISC_PARTITION_TYPE);
        assert_eq!(sfr_manifest(&mut isc)?, None);
        assert_eq!(sep_firmware(&mut isc)?, None);
        // A file it holds is read whole, named under its volume ...
        let (path, bytes) = isc_file(&mut isc, "pattern.bin", SFR_MANIFEST_LIMIT)?.unwrap();
        assert_eq!(path, "Stela/pattern.bin");
        assert_eq!(bytes.len(), 300_000);
        assert_eq!(bytes[..3], [0, 7, 14]);
        // ... and refused past its limit.
        assert!(isc_file(&mut isc, "pattern.bin", 1000).is_err());
        // Only an iBootSystemContainer partition is searched.
        let mut main = on_gpt(&fixture().0, unique);
        assert_eq!(
            isc_file(&mut main, "pattern.bin", SFR_MANIFEST_LIMIT)?,
            None
        );
        Ok(())
    }

    #[test]
    fn a_volume_groups_file_is_read_up_to_its_limit() -> Result<()> {
        let mut container = Container::open(fixture(), 0)?;
        // The fixture has no prepared update.
        assert!(proposed_system_versions(&mut container)?.is_empty());
        let (_, sets) = candidates(&mut container)?;
        let object = sets[0].require(b"krnl")?;
        let group = &sets[0].volume_group;
        let path = object.path.strip_prefix(&format!("{group}/")).unwrap();
        let [(full, bytes)] = &group_files(&mut container, path, object.bytes)?[..] else {
            panic!("one file");
        };
        assert_eq!((full, bytes.len() as u64), (&object.path, object.bytes));
        // Too large, a directory, absent, or outside the group: left out.
        assert!(group_files(&mut container, path, object.bytes - 1)?.is_empty());
        for path in ["boot", "cryptex1", "", "boot/active/SystemVersion.plist"] {
            assert!(
                group_files(&mut container, path, u64::MAX)?.is_empty(),
                "{path}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_root_snapshot_is_read_as_it_was_and_a_prepared_updates_version_beside_it() -> Result<()> {
        use crate::apfs::tests::{Memory, image::Image};
        let group = [0x11; 16];
        let name = uuid_text(&group);
        let mut image = Image::new();
        let old = image.files(&[(SYSTEM_VERSION, b"old")], true);
        let new = image.files(&[(SYSTEM_VERSION, b"new")], true);
        let hash = |files: crate::apfs::tests::image::Files| hex::encode(files.seal.unwrap());
        let (first, second) = (
            root_snapshot_name(&hash(old)),
            root_snapshot_name(&hash(new)),
        );
        let live = image.files(&[], false);
        let other = "com.apple.os.update-MSUPrepareUpdate";
        // A software update names one for the boot directory too.
        let directory = root_snapshot_name(&"5E".repeat(48));
        let pending = format!("{second}.pending");
        let snapshots = [
            (first.as_str(), 5, old),
            (pending.as_str(), 8, live),
            (second.as_str(), 9, new),
            (directory.as_str(), 12, live),
            (other, 13, live),
        ];
        image.volume(APFS_VOL_ROLE_SYSTEM, group, live, &snapshots);
        let proposed = format!("{name}/{CRYPTEX_PROPOSED_SYSTEM_VERSION}");
        let stray = format!("other/{CRYPTEX_PROPOSED_SYSTEM_VERSION}");
        let marker = format!("{name}/boot/active");
        let files: [(&str, &[u8]); 3] = [(&proposed, b"plist"), (&stray, b"stray"), (&marker, b"")];
        let preboot = image.files(&files, false);
        image.volume(APFS_VOL_ROLE_PREBOOT, group, preboot, &[]);
        let mut container = Container::open(Memory(image.finish()), 0)?;
        for (files, xid, text) in [(old, 5, b"old"), (new, 9, b"new")] {
            let root = root_snapshot(&mut container, &name, &hash(files))?.unwrap();
            assert_eq!(root.xid, xid);
            let device = &mut container.device;
            let inode = root.lookup(device, SYSTEM_VERSION, true)?;
            assert_eq!(root.read(device, &inode)?, text);
            let seal = system_seal(&mut container, &name, Some(&hash(files)))?.unwrap();
            assert_eq!(seal.root, files.seal.unwrap());
        }
        assert!(root_snapshot(&mut container, &name, "00")?.is_none());
        assert!(root_snapshot(&mut container, "other", &hash(old)).is_err());
        assert_eq!(
            proposed_system_versions(&mut container)?,
            [(proposed, b"plist".to_vec())]
        );
        Ok(())
    }

    #[test]
    fn the_root_snapshot_is_named_for_the_root_hash_as_on_an_installed_disk() {
        assert_eq!(
            root_snapshot_name("9a91edbd"),
            "com.apple.os.update-9A91EDBD"
        );
    }

    #[test]
    fn lists_the_fixture_boot_directory_and_its_objects_by_payload_type() -> Result<()> {
        let mut container = Container::open(fixture(), 0)?;
        let (preboot, sets) = candidates(&mut container)?;
        let [set] = &sets[..] else {
            panic!("one boot directory expected, got {sets:?}");
        };
        assert_eq!(set.volume_group, "A304C51B-D22F-4CDD-829D-3E30CB5BD87B");
        assert_eq!(set.boot_hash.len(), 96);
        let kernel = set.require(b"krnl")?;
        assert!(kernel.path.ends_with("com.apple.kernelcaches/kernelcache"));
        for kind in [b"dtre", b"sptm", b"trxm", b"trst"] {
            set.require(kind)?;
        }
        assert_eq!(set.object(b"rdsk")?, None);
        let bytes = read(&mut container, &preboot, kernel)?;
        let parts = img4::parse(&bytes).expect("an IMG4");
        assert_eq!(img4::payload_type(parts.payload).unwrap(), *b"krnl");
        assert_eq!(
            manifest(&mut container, &preboot, kernel)?.as_deref(),
            parts.manifest
        );
        // The fixture names its directory by neither file.
        assert_eq!(active(&mut container, &preboot, &set.volume_group)?, None);
        assert!(local_policies(&mut container, &preboot, &set.volume_group)?.is_empty());
        // Nor does it have a Cryptex1 ticket under any board's name.
        assert!(cryptex1_ticket_boards(&mut container, None)?.is_empty());
        // The fixture has a Preboot volume only.
        assert!(matches!(
            system_seal(&mut container, &set.volume_group, None),
            Err(PrebootError::System(_))
        ));
        Ok(())
    }
}
