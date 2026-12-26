//! The boot of a staged macOS update: the objects macOS left on its
//! container's Update volume (APFS role 0xc0), built into a boot bundle in
//! `no_std`, so `stela.efi` boots it when NVRAM's `boot-command` is
//! `upgrade` and `stela-dev boot prepare --disk --upgrade` writes the same one.
//!
//! The 26A434 J473 LLB upgrade (image offset 0x448c) mounts the Update
//! volume at `/boot` and runs `/boot/iBEC`; that iBEC (iBoot 0x5634) loads
//! every file of `/boot/iboot_firmware`, then `/boot/sep-firmware`,
//! `/boot/devicetree`, `/boot/ramdisk`, `/boot/iBootData` and
//! `/boot/kernelcache`, and boots the ramdisk (`rd=md0`). Stela takes
//! iBEC's place: its object and iBootData must exist, as iBoot requires,
//! but are not run. Each object is an Image4 file identified by payload
//! type; the firmware directory holds the SPTM (`sptm`), TXM (`trxm`) and a
//! trust cache (`rtsc` or `trst`) with coprocessor firmware Stela's own
//! device models replace. One manifest covers all of them, recording each
//! by digest, as one APTicket covers a restore; its signature is checked
//! only when a SEP [`PolicyAuthority`] is given. A step that fails is named
//! as LLB and iBoot name it in `ota-result`/`ota-failure-reason`.
use crate::Result;
use crate::Within;
use crate::{
    apple_device_tree::DeviceTree,
    boot_bundle::{self, Bundle, Input, Inputs, Options, OwnedRamdisk, Source, Target},
    boot_policy::OsEnvironment,
    boot_selection::{BootVolume, VolumeType, uuid_text},
    im4m, im4p,
    installed::{COMPONENT_LIMIT, KERNEL_LIMIT, plist_string},
    kernel_collection::KernelCollection,
    local_policy::PolicyAuthority,
    root_selection::Root,
};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use stela_contracts::refuse;
use {
    stela_formats::apfs, stela_formats::apfs::ApfsError, stela_formats::apfs::Container,
    stela_formats::apfs::FileKind, stela_formats::apfs::Volume,
    stela_formats::apfs::volume::ROOT_DIR_INO_NUM, stela_formats::builds, stela_formats::img4,
    stela_formats::payload::ReadAt, stela_formats::preboot, stela_formats::sha256,
};

/// The variant recorded for a bundle read from an Update volume.
pub const UPDATE_VARIANT: &str = "macOS update (Update volume)";
/// iBoot's boot-args for its upgrade ramdisk.
pub const BOOT_ARGS: &[&str] = &["rd=md0", "-progress", "-restore"];
pub const ENVIRONMENT: OsEnvironment = OsEnvironment::Upgrade;

/// LLB's `ota-result` when the upgrade partition or iBEC fails.
pub const LLB_FAILURE: &str = "failed to execute upgrade command from iBoot";
/// iBEC's `ota-result` when an object fails.
pub const IBEC_FAILURE: &str = "failed to execute upgrade command from new iBEC";
const FIRMWARE_DIRECTORY: &str = "iboot_firmware";
const PEEK_BYTES: usize = 64;

/// An object Stela needs, by name, Image4 type and failure step.
struct Needed {
    file: &'static str,
    /// The Image4 types iBoot takes for it, the first its usual one.
    payload_types: &'static [[u8; 4]],
    step: &'static str,
    result: &'static str,
    /// Whether an update may leave it out: Stela takes iBEC's place and
    /// needs only what the kernel boots with.
    optional: bool,
}

const ROOT_OBJECTS: [Needed; 6] = [
    Needed {
        file: "iBEC",
        payload_types: &[*b"ibec"],
        step: "load upgrade iBEC",
        result: LLB_FAILURE,
        optional: false,
    },
    Needed {
        file: "sep-firmware",
        // An update stages the restore SEP firmware (`rsep`), which its
        // ramdisk's kernel asks the SEP ROM to boot, as a restore does.
        payload_types: &SEP_TYPES,
        step: "sepfw",
        result: IBEC_FAILURE,
        optional: false,
    },
    Needed {
        file: "devicetree",
        payload_types: &DEVICE_TREE_TYPES,
        step: "devicetree",
        result: IBEC_FAILURE,
        optional: false,
    },
    Needed {
        file: "ramdisk",
        payload_types: &[*b"rdsk"],
        step: "ramdisk",
        result: IBEC_FAILURE,
        optional: false,
    },
    Needed {
        file: "iBootData",
        payload_types: &[*b"ibdt"],
        step: "iBootData",
        result: IBEC_FAILURE,
        // 26B123 -> 26B131 stages none; only iBoot reads it.
        optional: true,
    },
    Needed {
        file: "kernelcache",
        payload_types: &KERNEL_TYPES,
        step: "kernelcache",
        result: IBEC_FAILURE,
        optional: false,
    },
];
// A software update stages the restore variants of the objects its ramdisk
// boots with, each personalized under its Restore* tag. The update brain's
// tag table (26B131 UpdateBrainLibrary __cstring 0x3119c5..0x312f75) maps
// RestoreDeviceTree to `rdtr`, RestoreKernelCache to `rkrn`, RestoreSEP to
// `rsep`, Ap,RestoreSecurePageTableMonitor to `rspt` and
// Ap,RestoreTrustedExecutionMonitor to `rtrx`. Each list puts the usual
// type first.
const DEVICE_TREE_TYPES: [[u8; 4]; 2] = [*b"dtre", *b"rdtr"];
const KERNEL_TYPES: [[u8; 4]; 2] = [*b"krnl", *b"rkrn"];
const SEP_TYPES: [[u8; 4]; 2] = [*b"sepi", *b"rsep"];
const SPTM_TYPES: [[u8; 4]; 2] = [*b"sptm", *b"rspt"];
const TXM_TYPES: [[u8; 4]; 2] = [*b"trxm", *b"rtrx"];
const TRUST_CACHE_TYPES: [[u8; 4]; 2] = [*b"rtsc", *b"trst"];

/// Why an upgrade boot cannot run, named as LLB and iBoot record it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// `ota-result`.
    pub result: &'static str,
    /// `ota-failure-reason`: the step.
    pub step: &'static str,
    pub detail: String,
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}: {} ({})", self.result, self.step, self.detail)
    }
}

/// One file on the Update volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub path: String,
    /// The Image4 payload type; `None` when the file is not one.
    pub payload_type: Option<[u8; 4]>,
    pub bytes: u64,
    pub oid: u64,
}

/// The update staged on a container's Update volume.
#[derive(Debug, Clone)]
pub struct Update {
    pub volume: Volume,
    /// The root objects, in iBoot's order; an optional one may be absent.
    pub root: Vec<Staged>,
    /// The SPTM the update boots. Of two staged variants it is the restore
    /// one, until [`prepare`] finds that the update's manifest records only
    /// the other.
    pub sptm: Staged,
    /// The other SPTM variant, when the update staged both; not booted.
    pub sptm_set_aside: Option<Staged>,
    /// The TXM the update boots, chosen as [`Update::sptm`] is.
    pub txm: Staged,
    /// The other TXM variant, when the update staged both; not booted.
    pub txm_set_aside: Option<Staged>,
    /// Trust caches, the first the static one.
    pub trust_caches: Vec<Staged>,
    /// Coprocessor firmware iBoot loads that Stela's models replace.
    pub other_firmware: Vec<Staged>,
}

impl Update {
    /// The root object staged as `/{file}`, whichever of its types it is.
    pub fn object(&self, file: &str) -> &Staged {
        root_object(&self.root, file)
    }

    /// The root object staged as `/{file}`, if the update staged one.
    pub fn find(&self, file: &str) -> Option<&Staged> {
        find_root(&self.root, file)
    }

    /// The SEP firmware, `sepi` or the restore `rsep` an update stages.
    pub fn sep_firmware(&self) -> &Staged {
        self.object("sep-firmware")
    }
}

fn find_root<'a>(root: &'a [Staged], file: &str) -> Option<&'a Staged> {
    root.iter().find(|s| s.path.strip_prefix('/') == Some(file))
}

fn root_object<'a>(root: &'a [Staged], file: &str) -> &'a Staged {
    find_root(root, file).expect("the layout required it")
}

/// Every file on the Update volume with its Image4 type, for a failure's
/// detail: one failed boot names all that an update staged.
fn inventory(root: &[Staged], firmware: Option<&[Staged]>) -> String {
    let mut out = String::new();
    for staged in root.iter().chain(firmware.unwrap_or_default()) {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&staged.path);
        out.push(' ');
        match staged.payload_type {
            Some(kind) => out.push_str(&String::from_utf8_lossy(&kind)),
            None => out.push('-'),
        }
    }
    out
}

/// The kext whose `link_version__` the AP compares with the display
/// coprocessor's, and that file-local variable's symbol. Release kernels keep
/// it (26B123 and 26C62; [`builds::Build::dcp_link_version`]).
const LINK_KEXT: &str = "com.apple.iokit.IOMobileGraphicsFamily-DCP";
const LINK_VERSION: &str = "__ZL14link_version__";
/// The step that refuses an update for its display link. iBoot has none: its
/// coprocessor's firmware comes with the update.
const LINK_STEP: &str = "dcp-link";

/// The display coprocessor link version the update's kernel expects, when
/// Stambha's display model speaks it. The kernel panics on any other ("link
/// version mismatch"), after its ramdisk has begun, so an update of another
/// is refused while the disk is still untouched. Only the version is
/// compared: a kernel that kept it and changed the display's methods is not
/// told apart.
fn dcp_link(kernel: &[u8]) -> Result<u32, Failure> {
    let refused = |why: String| {
        let mut known: Vec<u32> = builds::RECOVERED
            .iter()
            .map(|build| build.dcp_link_version)
            .collect();
        known.dedup();
        Failure {
            result: IBEC_FAILURE,
            step: LINK_STEP,
            detail: format!("{why}; this Stambha knows {known:?}, and a newer one may know it"),
        }
    };
    let version = KernelCollection::parse(kernel)
        .and_then(|collection| collection.variable(kernel, LINK_KEXT, LINK_VERSION))
        .map_err(|error| {
            refused(format!(
                "the update's display coprocessor link is not known ({error})"
            ))
        })?;
    if !builds::RECOVERED
        .iter()
        .any(|build| build.dcp_link_version == version)
    {
        return Err(refused(format!(
            "the update's display coprocessor link is version {version}"
        )));
    }
    Ok(version)
}

/// Whether a Cryptex1 ticket of this machine is named for `target`'s
/// development board. A Preboot volume that does not read names none, and is
/// no reason to refuse the update: `gaps` has why.
fn runs_as_development<R: ReadAt>(
    container: &mut Container<R>,
    ecid: Option<u64>,
    target: &str,
    gaps: &mut Vec<String>,
) -> bool {
    match preboot::cryptex1_ticket_boards(container, ecid) {
        Ok(boards) => boards.iter().any(|board| *board == format!("{target}dev")),
        Err(error) => {
            gaps.push(format!(
                "the Cryptex1 tickets could not be read: {error}; the update runs as the \
                 production board"
            ));
            false
        }
    }
}

/// The product version and build an update installs, from the
/// `SystemVersion.plist` of its proposed Cryptex1
/// ([`preboot::proposed_system_versions`]): the boot bundle admits a build,
/// and picks its protocol values, by name. Without exactly one that names
/// both, or when the build it names would be served another display link than
/// `link`, its kernel's, the newest build of that link stands in and the
/// second value says why, so that a staged update is not refused for what
/// macOS wrote beside it.
fn target_version(proposed: &[(String, Vec<u8>)], link: u32) -> ((String, String), Option<String>) {
    let stand_in = |why: String| {
        let known = builds::RECOVERED
            .iter()
            .find(|build| build.dcp_link_version == link)
            .unwrap_or(builds::DEFAULT);
        (
            (known.version.to_string(), known.build.to_string()),
            Some(format!(
                "{why}; the update boots with the protocol values of {} ({}), whose display \
                 coprocessor link is its kernel's",
                known.build, known.version
            )),
        )
    };
    let [(path, bytes)] = proposed else {
        return stand_in(format!(
            "Preboot has {} readable proposed Cryptex1 SystemVersion.plist files, not one",
            proposed.len()
        ));
    };
    let Ok(text) = core::str::from_utf8(bytes) else {
        return stand_in(format!("{path} is not UTF-8"));
    };
    let field = |key: &str| {
        let value = plist_string(text, key).ok().flatten();
        value.filter(|value| !value.is_empty())
    };
    let (Some(version), Some(build)) = (field("ProductVersion"), field("ProductBuildVersion"))
    else {
        return stand_in(format!(
            "{path} names no ProductVersion and ProductBuildVersion"
        ));
    };
    match builds::find(&build) {
        Ok(values) if values.dcp_link_version != link => stand_in(format!(
            "{path} names {build}, which would be served link {}",
            values.dcp_link_version
        )),
        // A build of another macOS version is refused by the bundle.
        _ => ((version, build), None),
    }
}

/// The manifest tag an object was personalized under: its payload type.
fn tag(staged: &Staged) -> String {
    staged
        .payload_type
        .map(|kind| String::from_utf8_lossy(&kind).into_owned())
        .unwrap_or_default()
}

#[derive(Debug)]
struct Parts {
    root: Vec<Staged>,
    sptm: Staged,
    sptm_set_aside: Option<Staged>,
    txm: Staged,
    txm_set_aside: Option<Staged>,
    trust_caches: Vec<Staged>,
    other_firmware: Vec<Staged>,
}

fn listing<R: ReadAt>(
    volume: &Volume,
    device: &mut apfs::Device<R>,
    directory: u64,
    prefix: &str,
) -> apfs::Result<Vec<Staged>> {
    let mut staged = Vec::new();
    for entry in volume.entries(device, directory)? {
        if entry.kind != FileKind::Regular {
            continue;
        }
        let inode = volume.inode(device, entry.oid)?;
        let mut payload_type = None;
        if inode.size >= PEEK_BYTES as u64 {
            let mut bytes = [0u8; PEEK_BYTES];
            volume.read_at(device, &inode, 0, &mut bytes)?;
            payload_type = img4::peek_payload_type(&bytes).ok();
        }
        staged.push(Staged {
            path: format!("{prefix}/{}", entry.name),
            payload_type,
            bytes: inode.size,
            oid: inode.oid,
        });
    }
    Ok(staged)
}

fn firmware_failure(detail: String) -> Failure {
    Failure {
        result: IBEC_FAILURE,
        step: "firmware",
        detail,
    }
}

/// Check the files iBoot loads, in its order, naming the first that fails
/// and, after it, everything the Update volume holds.
fn classify(root: &[Staged], firmware: Option<&[Staged]>) -> Result<Parts, Failure> {
    classify_staged(root, firmware).map_err(|mut failure| {
        failure.detail = format!(
            "{}; the Update volume holds {}",
            failure.detail,
            inventory(root, firmware)
        );
        failure
    })
}

fn classify_staged(root: &[Staged], firmware: Option<&[Staged]>) -> Result<Parts, Failure> {
    let mut found = Vec::new();
    for need in &ROOT_OBJECTS {
        let path = format!("/{}", need.file);
        let Some(staged) = root.iter().find(|s| s.path == path) else {
            if need.optional {
                continue;
            }
            return Err(Failure {
                result: need.result,
                step: need.step,
                detail: format!("the Update volume has no {path}"),
            });
        };
        match staged.payload_type {
            Some(kind) if need.payload_types.contains(&kind) => found.push(staged.clone()),
            other => {
                return Err(Failure {
                    result: need.result,
                    step: need.step,
                    detail: match other {
                        Some(kind) => format!(
                            "{path} is a `{}` object, not `{}`",
                            String::from_utf8_lossy(&kind),
                            String::from_utf8_lossy(&need.payload_types[0])
                        ),
                        None => format!("{path} is not an Image4 object"),
                    },
                });
            }
        }
    }
    let firmware = firmware.ok_or_else(|| {
        firmware_failure(format!("the Update volume has no /{FIRMWARE_DIRECTORY}"))
    })?;
    // At most one object of each variant; when both are staged, the restore
    // one (last in `kinds`) comes first and the other is kept beside it for
    // [`choose_variant`].
    let single = |kinds: &[[u8; 4]]| -> Result<(Staged, Option<Staged>), Failure> {
        let mut staged = Vec::new();
        for kind in kinds.iter().rev() {
            let mut it = firmware.iter().filter(|s| s.payload_type == Some(*kind));
            match (it.next(), it.next()) {
                (None, _) => {}
                (Some(one), None) => staged.push(one.clone()),
                _ => {
                    return Err(firmware_failure(format!(
                        "/{FIRMWARE_DIRECTORY} has several `{}` objects",
                        String::from_utf8_lossy(kind)
                    )));
                }
            }
        }
        let mut staged = staged.into_iter();
        let first = staged.next().ok_or_else(|| {
            firmware_failure(format!(
                "/{FIRMWARE_DIRECTORY} has no `{}` object",
                String::from_utf8_lossy(&kinds[0])
            ))
        })?;
        Ok((first, staged.next()))
    };
    let (sptm, sptm_set_aside) = single(&SPTM_TYPES)?;
    let (txm, txm_set_aside) = single(&TXM_TYPES)?;
    let mut trust_caches = Vec::new();
    for kind in TRUST_CACHE_TYPES {
        trust_caches.extend(
            firmware
                .iter()
                .filter(|s| s.payload_type == Some(kind))
                .cloned(),
        );
    }
    if trust_caches.is_empty() {
        return Err(firmware_failure(format!(
            "/{FIRMWARE_DIRECTORY} has no trust cache (`rtsc` or `trst`)"
        )));
    }
    let mut other_firmware = Vec::new();
    for staged in firmware {
        match staged.payload_type {
            Some(kind)
                if SPTM_TYPES.contains(&kind)
                    || TXM_TYPES.contains(&kind)
                    || TRUST_CACHE_TYPES.contains(&kind) => {}
            Some(_) => other_firmware.push(staged.clone()),
            None => {
                return Err(firmware_failure(format!(
                    "{} is not an Image4 object",
                    staged.path
                )));
            }
        }
    }
    Ok(Parts {
        root: found,
        sptm,
        sptm_set_aside,
        txm,
        txm_set_aside,
        trust_caches,
        other_firmware,
    })
}

/// The update staged on `container`'s Update volume, or the failure LLB and
/// iBoot would record. A missing volume, file or directory is a [`Failure`];
/// a disk that cannot be read is an error.
pub fn find<R: ReadAt>(container: &mut Container<R>) -> Result<Result<Update, Failure>, ApfsError> {
    let volume = match container.volume_with_role(apfs::volume::APFS_VOL_ROLE_UPDATE) {
        Ok(volume) => volume,
        Err(ApfsError::NotFound(_)) => {
            return Ok(Err(Failure {
                result: LLB_FAILURE,
                step: "mount upgrade partition",
                detail: "the container has no Update volume".into(),
            }));
        }
        Err(error) => return Err(error),
    };
    let device = &mut container.device;
    let root = listing(&volume, device, ROOT_DIR_INO_NUM, "")?;
    let firmware = match volume.child(device, ROOT_DIR_INO_NUM, FIRMWARE_DIRECTORY) {
        Ok(entry) if entry.kind == FileKind::Directory => Some(listing(
            &volume,
            device,
            entry.oid,
            &format!("/{FIRMWARE_DIRECTORY}"),
        )?),
        Ok(_) | Err(ApfsError::NotFound(_)) => None,
        Err(error) => return Err(error),
    };
    Ok(classify(&root, firmware.as_deref()).map(|parts| Update {
        volume,
        root: parts.root,
        sptm: parts.sptm,
        sptm_set_aside: parts.sptm_set_aside,
        txm: parts.txm,
        txm_set_aside: parts.txm_set_aside,
        trust_caches: parts.trust_caches,
        other_firmware: parts.other_firmware,
    }))
}

/// The installed boot's limits apply to an update's objects too.
const RAMDISK_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

/// A boot bundle built from an Update volume, with where its objects came
/// from on the disk.
pub struct Staged2 {
    pub bundle: Bundle,
    pub volume: Volume,
    pub update: Update,
}

struct Reader<'a, R: ReadAt> {
    container: &'a mut Container<R>,
    volume: Volume,
}

struct Decoded {
    bytes: Vec<u8>,
    source: Source,
    /// SHA-384 of the object's `IM4P`, the manifest's `DGST` for it.
    im4p_sha384: [u8; 48],
}

impl Decoded {
    fn input(&self) -> Input<'_> {
        Input {
            bytes: &self.bytes,
            source: self.source.clone(),
        }
    }
}

impl<R: ReadAt> Reader<'_, R> {
    fn file(&mut self, staged: &Staged) -> Result<Vec<u8>> {
        let inode = self
            .volume
            .inode(&mut self.container.device, staged.oid)
            .within(|| refuse!("{path}", path = staged.path.as_str()))?;
        self.volume
            .read(&mut self.container.device, &inode)
            .within(|| refuse!("{path}", path = staged.path.as_str()))
    }

    /// Decode a staged object, with the SHA-384 of its `IM4P`.
    fn decode(&mut self, staged: &Staged, component: &str, limit: u64) -> Result<Decoded> {
        let file = self.file(staged)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = staged.path.as_str()))?;
        let im4p_sha384 = im4m::sha384(parts.payload);
        let im4p = im4p::parse(parts.payload)?;
        let (bytes, _) = im4p.decode_payload(limit)?;
        Ok(Decoded {
            source: Source {
                component: component.into(),
                member: staged.path.clone(),
                container_sha256: sha256(&file),
                payload_type: im4p.payload_type,
                description: im4p.description,
                decoded_bytes: bytes.len() as u64,
                decoded_sha256: sha256(&bytes),
            },
            bytes,
            im4p_sha384,
        })
    }

    /// The SHA-384 of a staged object's `IM4P`, without decoding it.
    fn im4p_sha384(&mut self, staged: &Staged) -> Result<[u8; 48]> {
        let file = self.file(staged)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = staged.path.as_str()))?;
        Ok(im4m::sha384(parts.payload))
    }

    /// Keep an object as its encoded `IM4P` (the SEP firmware), with its hash.
    fn encoded(&mut self, staged: &Staged, component: &str) -> Result<Decoded> {
        let file = self.file(staged)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = staged.path.as_str()))?;
        Ok(Decoded {
            im4p_sha384: im4m::sha384(parts.payload),
            source: Source {
                component: component.into(),
                member: staged.path.clone(),
                container_sha256: sha256(&file),
                payload_type: "opaque".into(),
                description: String::new(),
                decoded_bytes: parts.payload.len() as u64,
                decoded_sha256: sha256(parts.payload),
            },
            bytes: parts.payload.to_vec(),
        })
    }

    /// The manifest the objects carry (the kernel's `IMG4` tail), and its
    /// `DGST` for a payload type when present.
    fn manifest(&mut self, staged: &Staged) -> Result<Option<Vec<u8>>> {
        let file = self.file(staged)?;
        let parts = img4::parse(&file).within(|| refuse!("{path}", path = staged.path.as_str()))?;
        Ok(parts.manifest.map(<[u8]>::to_vec))
    }
}

/// The `DGST` the manifest records for the object personalized under `tag`.
fn recorded_digest<'a>(manifest: &'a im4m::Manifest, tag: &str) -> Option<&'a im4m::Value> {
    manifest
        .object(tag)
        .and_then(|o| o.properties.iter().find(|p| p.name == "DGST"))
        .map(|p| &p.value)
}

/// Of an SPTM or TXM, the variant the update boots and the one set aside.
/// `taken` is the restore variant when `set_aside` holds the other: the
/// update's ramdisk boots as a restore does, with the `rspt` and `rtrx`
/// the update brain personalizes ([`SPTM_TYPES`], [`TXM_TYPES`]).
/// With a manifest, the one booted is the one it records with that
/// object's digest (`digest`, the SHA-384 of its `IM4P`), so a restore
/// object left from an earlier staging does not displace this update's
/// own; when neither matches, the restore one stays and its digest check
/// refuses the boot.
fn choose_variant(
    taken: Staged,
    set_aside: Option<Staged>,
    manifest: Option<&im4m::Manifest>,
    mut digest: impl FnMut(&Staged) -> Result<[u8; 48]>,
) -> Result<(Staged, Option<Staged>)> {
    let (Some(manifest), Some(other)) = (manifest, &set_aside) else {
        return Ok((taken, set_aside));
    };
    let mut recorded = |staged: &Staged| -> Result<bool> {
        Ok(match recorded_digest(manifest, &tag(staged)) {
            Some(im4m::Value::Data(d)) => d.as_slice() == digest(staged)?.as_slice(),
            _ => false,
        })
    };
    if !recorded(&taken)? && recorded(other)? {
        let other = other.clone();
        return Ok((other, Some(taken)));
    }
    Ok((taken, set_aside))
}

/// The gap a set-aside variant leaves: which one boots instead, and why.
fn set_aside_note(taken: &Staged, set_aside: &Staged, manifest: bool) -> String {
    let why = match manifest {
        true => "the one the update manifest records",
        false => "the restore one, as there is no update manifest to choose by",
    };
    format!(
        "{} (`{}`) is set aside: the update boots {} (`{}`), {why}",
        set_aside.path,
        tag(set_aside),
        taken.path,
        tag(taken)
    )
}

fn check_digest(manifest: Option<&im4m::Manifest>, tag: &str, decoded: &Decoded) -> Result<()> {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    match recorded_digest(manifest, tag) {
        Some(im4m::Value::Data(d)) if d.as_slice() == decoded.im4p_sha384.as_slice() => Ok(()),
        Some(im4m::Value::Data(_)) => Err(refuse!(
            "the update manifest's {tag} digest is not the staged object's",
            tag
        )
        .into()),
        Some(_) => Err(refuse!("the update manifest's {tag} digest is not data", tag).into()),
        None => Err(refuse!("the update manifest records no {tag} object", tag).into()),
    }
}

/// Build the boot bundle of the update staged on `container`, as its objects
/// name, with `options`; `found` is [`find`]'s result. The manifest's
/// signature is checked only when `authority` is given.
pub fn prepare<R: ReadAt>(
    container: &mut Container<R>,
    mut found: Update,
    authority: Option<&dyn PolicyAuthority>,
    options: &Options,
) -> Result<Staged2> {
    let volume = found.volume.clone();
    let mut reader = Reader {
        container,
        volume: volume.clone(),
    };
    let kernel = reader.decode(
        found.object("kernelcache"),
        "Update KernelCache",
        KERNEL_LIMIT,
    )?;
    let manifest_bytes = reader.manifest(found.object("kernelcache"))?;
    let manifest = manifest_bytes.as_deref().map(im4m::parse).transpose()?;
    if let (Some(bytes), Some(authority)) = (&manifest_bytes, authority) {
        authority.verify(bytes)?;
    }
    (found.sptm, found.sptm_set_aside) = choose_variant(
        found.sptm,
        found.sptm_set_aside,
        manifest.as_ref(),
        |staged| reader.im4p_sha384(staged),
    )?;
    (found.txm, found.txm_set_aside) = choose_variant(
        found.txm,
        found.txm_set_aside,
        manifest.as_ref(),
        |staged| reader.im4p_sha384(staged),
    )?;
    let sptm = reader.decode(&found.sptm, "Update SPTM", COMPONENT_LIMIT)?;
    let txm = reader.decode(&found.txm, "Update TXM", COMPONENT_LIMIT)?;
    let device_tree = reader.decode(
        found.object("devicetree"),
        "Update DeviceTree",
        COMPONENT_LIMIT,
    )?;
    let mut trust_caches = Vec::new();
    for staged in &found.trust_caches {
        trust_caches.push(reader.decode(staged, "Update TrustCache", COMPONENT_LIMIT)?);
    }
    let sep = reader.encoded(found.sep_firmware(), "Update SEP")?;
    let ramdisk = reader.decode(found.object("ramdisk"), "Update RamDisk", RAMDISK_LIMIT)?;
    // iBoot requires these, but Stela takes iBEC's place and runs neither.
    reader.file(found.object("iBEC"))?;
    if let Some(data) = found.find("iBootData") {
        reader.file(data)?;
    }
    // Each digest is the manifest's entry for the tag the object was
    // personalized under, `rkrn` for an update's restore kernel.
    for (staged, decoded) in [
        (found.object("kernelcache"), &kernel),
        (&found.sptm, &sptm),
        (&found.txm, &txm),
        (found.object("devicetree"), &device_tree),
    ] {
        check_digest(manifest.as_ref(), &tag(staged), decoded).map_err(|error| {
            let failure = Failure {
                result: IBEC_FAILURE,
                step: "load upgrade local policy",
                detail: error.to_string(),
            };
            refuse!("{failure}", %failure)
        })?;
    }
    let link = dcp_link(&kernel.bytes).map_err(|failure| refuse!("{failure}", %failure))?;
    let tree = DeviceTree::parse(&device_tree.bytes)
        .map_err(|error| refuse!("update DeviceTree: {error}", %error))?;
    let product_type = tree
        .property("/", "model")
        .and_then(|p| p.as_str())
        .ok_or(refuse!("the update DeviceTree has no model"))?
        .to_string();
    let target_type = tree
        .property("/", "target-type")
        .and_then(|p| p.as_str())
        .ok_or(refuse!("the update DeviceTree has no target-type"))?
        .to_string();
    let id = |key: &str| match manifest.as_ref().and_then(|m| m.property(key)) {
        Some(im4m::Value::Integer(v)) => u32::try_from(*v).ok(),
        _ => None,
    };
    // A development install's update runs as its development board: the
    // update ramdisk's restored_update hides FDR failures only for a
    // hw-model ending in DEV (26B131 0x10014b730), and a development restore
    // left FDR unprovisioned. The name of this machine's Cryptex1 ticket
    // tells, even when a copy also names it after the production board.
    let target = target_type.to_ascii_lowercase();
    let mut gaps = Vec::new();
    let development = runs_as_development(reader.container, options.ecid, &target, &mut gaps);
    // A Preboot volume that does not read names none either.
    let proposed = preboot::proposed_system_versions(reader.container).unwrap_or_default();
    let ((product_version, product_build), version_gap) = target_version(&proposed, link);
    gaps.extend(version_gap);
    let extra: Vec<Input> = trust_caches.iter().skip(1).map(Decoded::input).collect();
    let inputs = Inputs {
        target: Target {
            product_type,
            device_class: format!("{target}{}", if development { "dev" } else { "ap" }),
            product_version,
            product_build,
            variant: UPDATE_VARIANT.into(),
            chip_id: id("CHIP"),
            board_id: id("BORD"),
        },
        kernel_collection: kernel.input().into(),
        auxiliary_collection: None,
        sptm: sptm.input(),
        txm: txm.input(),
        device_tree: device_tree.input(),
        static_trust_cache: trust_caches[0].input(),
        sep_firmware: Some(sep.input()),
        sfr_manifest: None,
        boot_manifest: manifest_bytes.as_ref().map(|bytes| Input {
            bytes,
            source: Source {
                component: "Update manifest".into(),
                member: found.object("kernelcache").path.clone(),
                container_sha256: sha256(bytes),
                payload_type: "im4m".into(),
                description: "the staged kernel's manifest".into(),
                decoded_bytes: bytes.len() as u64,
                decoded_sha256: sha256(bytes),
            },
        }),
        cryptex1_manifest: None,
        extra_trust_caches: extra,
        ramdisk: None,
        root_hash: None,
        pivot_root_hash: None,
        firmware_version: None,
        // As for the installed system: the engine reads the board's flash.
        board_firmware: Vec::new(),
    };
    let mut options = options.placed_at(inputs.dram_base()?);
    options.root = Some(Root::Ramdisk);
    // LLB's Update-volume dispatch records 3 before loading /boot/iBEC;
    // it does not use the host-received iBEC origin (7).
    options.boot_command = Some(crate::handoff::BootCommand::Upgrade);
    let owned = OwnedRamdisk {
        bytes: ramdisk.bytes,
        source: ramdisk.source,
    };
    let mut bundle = boot_bundle::prepare_owned(&inputs, owned, &options)?;
    bundle.manifest.unresolved.extend(gaps);
    if manifest_bytes.is_none() {
        bundle
            .manifest
            .unresolved
            .push("the staged objects carry no manifest; their digests are unchecked".into());
    } else if authority.is_none() {
        bundle
            .manifest
            .unresolved
            .push("the update manifest's signature is not verified; no SEP PolicyAuthority".into());
    }
    for (taken, set_aside) in [
        (&found.sptm, &found.sptm_set_aside),
        (&found.txm, &found.txm_set_aside),
    ] {
        if let Some(set_aside) = set_aside {
            bundle
                .manifest
                .unresolved
                .push(set_aside_note(taken, set_aside, manifest.is_some()));
        }
    }
    for staged in &found.other_firmware {
        bundle.manifest.unresolved.push(format!(
            "{} is coprocessor firmware iBoot loads; Stambha's own device model serves it",
            staged.path
        ));
    }
    Ok(Staged2 {
        bundle,
        volume,
        update: found,
    })
}

/// Build the update bundle on `source`, a disk or one APFS container, with
/// the boot volume's container when `volume` names one.
pub fn prepare_disk<R: ReadAt>(
    source: &mut R,
    volume: Option<BootVolume>,
    authority: Option<&dyn PolicyAuthority>,
    options: &Options,
) -> Result<(u64, Staged2)> {
    let mut partitions = apfs::container_partitions(source)?;
    if let Some(volume) = &volume {
        if volume.kind != VolumeType::Apfs {
            return Err(refuse!("NVRAM boots a {kind} partition, not an APFS container", kind = ?volume.kind).into());
        }
        partitions.retain(|(_, guid)| guid.is_none_or(|g| g.0 == volume.partition));
        if partitions.is_empty() {
            return Err(refuse!(
                "NVRAM boots partition {partition}, which this disk does not have",
                partition = uuid_text(&volume.partition)
            )
            .into());
        }
    }
    let mut found = Vec::new();
    let mut failures = Vec::new();
    for (offset, _) in partitions {
        let mut container = match Container::open(&mut *source, offset) {
            Ok(container) => container,
            Err(error) => {
                failures.push(format!("container at {offset:#x}: {error}"));
                continue;
            }
        };
        match find(&mut container).within(|| refuse!("container at {offset:#x}", offset))? {
            Ok(update) => {
                let staged = prepare(&mut container, update, authority, options)?;
                found.push((offset, staged));
            }
            Err(failure) => failures.push(format!("container at {offset:#x}: {failure}")),
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(refuse!(
            "no Update volume holds a staged update: {failures}",
            failures = failures.join("; ")
        )
        .into()),
        count => Err(refuse!(
            "{count} containers hold a staged update; NVRAM's boot-volume must name one",
            count
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apfs_image::Image;
    use crate::installed::tests::Memory;
    use stela_formats::apfs::volume::APFS_VOL_ROLE_PREBOOT;

    fn staged(path: &str, kind: Option<&[u8; 4]>) -> Staged {
        Staged {
            path: path.into(),
            payload_type: kind.copied(),
            bytes: 1 << 20,
            oid: 1,
        }
    }

    fn full_root() -> Vec<Staged> {
        vec![
            staged("/iBEC", Some(b"ibec")),
            staged("/sep-firmware", Some(b"sepi")),
            staged("/devicetree", Some(b"dtre")),
            staged("/ramdisk", Some(b"rdsk")),
            staged("/iBootData", Some(b"ibdt")),
            staged("/kernelcache", Some(b"krnl")),
        ]
    }

    fn full_firmware() -> Vec<Staged> {
        vec![
            staged("/iboot_firmware/sptm", Some(b"sptm")),
            staged("/iboot_firmware/txm", Some(b"trxm")),
            staged("/iboot_firmware/trustcache", Some(b"trst")),
            staged("/iboot_firmware/ anef", Some(b"anef")),
        ]
    }

    #[test]
    fn a_complete_update_volume_classifies_with_firmware_set_aside() {
        let parts = classify(&full_root(), Some(&full_firmware())).unwrap();
        assert_eq!(parts.root.len(), 6);
        assert_eq!(parts.sptm.payload_type, Some(*b"sptm"));
        assert_eq!(parts.trust_caches.len(), 1);
        // The ANE firmware iBoot would load is set aside for Stela's model.
        assert_eq!(parts.other_firmware.len(), 1);
        assert_eq!(parts.other_firmware[0].payload_type, Some(*b"anef"));
    }

    #[test]
    fn an_update_staging_the_restore_sep_firmware_classifies() {
        // A software update stages `rsep` (MacUpdateBrain 26B131).
        let mut root = full_root();
        root[1] = staged("/sep-firmware", Some(b"rsep"));
        let parts = classify(&root, Some(&full_firmware())).unwrap();
        assert_eq!(parts.root[1].payload_type, Some(*b"rsep"));
        // Any other type still fails at sepfw.
        root[1] = staged("/sep-firmware", Some(b"ibss"));
        let failure = classify(&root, Some(&full_firmware())).unwrap_err();
        assert_eq!((failure.result, failure.step), (IBEC_FAILURE, "sepfw"));
        assert!(failure.detail.contains("not `sepi`"));
    }

    #[test]
    fn an_update_staging_restore_objects_throughout_classifies() {
        // A software update personalizes its ramdisk's objects under their
        // Restore* tags (MacUpdateBrain 26B131: `/devicetree` is
        // `rdtr`).
        let mut root = full_root();
        root[1] = staged("/sep-firmware", Some(b"rsep"));
        root[2] = staged("/devicetree", Some(b"rdtr"));
        root[5] = staged("/kernelcache", Some(b"rkrn"));
        let mut firmware = full_firmware();
        firmware[0] = staged("/iboot_firmware/sptm", Some(b"rspt"));
        firmware[1] = staged("/iboot_firmware/txm", Some(b"rtrx"));
        firmware[2] = staged("/iboot_firmware/trustcache", Some(b"rtsc"));
        let parts = classify(&root, Some(&firmware)).unwrap();
        assert_eq!(parts.root[2].payload_type, Some(*b"rdtr"));
        assert_eq!(parts.root[5].payload_type, Some(*b"rkrn"));
        assert_eq!(parts.sptm.payload_type, Some(*b"rspt"));
        assert_eq!(parts.txm.payload_type, Some(*b"rtrx"));
        assert_eq!(parts.trust_caches.len(), 1);
        // The restore SPTM and TXM are not set aside as coprocessor firmware.
        assert_eq!(parts.other_firmware.len(), 1);
        // Lookups go by file, and each digest by the tag it was staged as.
        let kernel = root_object(&parts.root, "kernelcache");
        assert_eq!(kernel.path, "/kernelcache");
        assert_eq!(tag(kernel), "rkrn");
        assert_eq!(tag(root_object(&parts.root, "devicetree")), "rdtr");
        assert_eq!(tag(&parts.sptm), "rspt");

        // Some other type still fails at its step, naming the usual type.
        root[2] = staged("/devicetree", Some(b"logo"));
        let failure = classify(&root, Some(&firmware)).unwrap_err();
        assert_eq!((failure.result, failure.step), (IBEC_FAILURE, "devicetree"));
        assert!(failure.detail.contains("`logo` object, not `dtre`"));
        // With both the usual and the restore SPTM staged, the restore one
        // comes first and the usual one is kept for `choose_variant`, not
        // taken as coprocessor firmware; two of one type is ambiguous.
        let mut firmware = full_firmware();
        firmware.push(staged("/iboot_firmware/rsptm", Some(b"rspt")));
        let parts = classify(&full_root(), Some(&firmware)).unwrap();
        assert_eq!(parts.sptm.path, "/iboot_firmware/rsptm");
        assert_eq!(
            parts.sptm_set_aside.map(|s| s.path).as_deref(),
            Some("/iboot_firmware/sptm")
        );
        assert_eq!(parts.txm_set_aside, None);
        assert_eq!(parts.other_firmware.len(), 1);
        firmware.push(staged("/iboot_firmware/rsptm2", Some(b"rspt")));
        let failure = classify(&full_root(), Some(&firmware)).unwrap_err();
        assert!(failure.detail.contains("several `rspt` objects"));
        // No SPTM of either type names the usual one.
        let mut firmware = full_firmware();
        firmware.remove(0);
        let failure = classify(&full_root(), Some(&firmware)).unwrap_err();
        assert!(failure.detail.contains("no `sptm` object"));
    }

    #[test]
    fn of_two_staged_sptm_variants_the_update_boots_the_one_its_manifest_records() {
        use crate::im4m::tests::{der, entry, manifest};
        let usual = staged("/iboot_firmware/sptm", Some(b"sptm"));
        let restore = staged("/iboot_firmware/rsptm", Some(b"rspt"));
        // The staged objects' IM4P digests: 1s for the usual one.
        fn digest(staged: &Staged) -> Result<[u8; 48]> {
            Ok([if staged.payload_type == Some(*b"sptm") {
                1
            } else {
                2
            }; 48])
        }
        // A manifest recording each tag with a digest of `fill`s.
        let recording = |objects: &[(&str, u8)]| {
            let objects: Vec<_> = objects
                .iter()
                .map(|(tag, fill)| {
                    entry(
                        tag,
                        &der(&[0x31], &entry("DGST", &der(&[0x04], &[*fill; 48]))),
                    )
                })
                .collect();
            im4m::parse(&manifest(&[], &objects)).unwrap()
        };
        let choose = |manifest: Option<&im4m::Manifest>| {
            let (taken, set_aside) =
                choose_variant(restore.clone(), Some(usual.clone()), manifest, digest).unwrap();
            (taken.path, set_aside.unwrap().path)
        };
        let (usual_path, restore_path) = (usual.path.clone(), restore.path.clone());
        // A restore SPTM left from an earlier staging, beside a manifest that
        // records this update's usual one: the usual one boots.
        let named_usual = recording(&[("sptm", 1)]);
        assert_eq!(
            choose(Some(&named_usual)),
            (usual_path.clone(), restore_path.clone())
        );
        // So it does when the manifest records the restore one with
        // another digest.
        let stale_restore = recording(&[("sptm", 1), ("rspt", 9)]);
        assert_eq!(
            choose(Some(&stale_restore)),
            (usual_path.clone(), restore_path.clone())
        );
        // Both recorded: the restore one, as a restore boots.
        let both = recording(&[("sptm", 1), ("rspt", 2)]);
        assert_eq!(
            choose(Some(&both)),
            (restore_path.clone(), usual_path.clone())
        );
        // Neither recorded: the restore one stays, for its digest check
        // to refuse.
        let neither = recording(&[("trxm", 1)]);
        assert_eq!(
            choose(Some(&neither)),
            (restore_path.clone(), usual_path.clone())
        );
        // No manifest: the restore one, with the usual one's set-aside
        // recorded.
        assert_eq!(choose(None), (restore_path.clone(), usual_path.clone()));
        assert_eq!(
            set_aside_note(&restore, &usual, false),
            "/iboot_firmware/sptm (`sptm`) is set aside: the update boots \
             /iboot_firmware/rsptm (`rspt`), the restore one, as there is no \
             update manifest to choose by"
        );
        assert_eq!(
            set_aside_note(&usual, &restore, true),
            "/iboot_firmware/rsptm (`rspt`) is set aside: the update boots \
             /iboot_firmware/sptm (`sptm`), the one the update manifest records"
        );
        // One variant alone is taken without reading either digest.
        let (taken, set_aside) = choose_variant(usual.clone(), None, Some(&named_usual), |_| {
            panic!("a digest was read")
        })
        .unwrap();
        assert_eq!((taken, set_aside), (usual, None));
    }

    fn system_version(version: &str, build: &str) -> Vec<u8> {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
             \t<key>ProductBuildVersion</key>\n\t<string>{build}</string>\n\
             \t<key>ProductVersion</key>\n\t<string>{version}</string>\n</dict>\n</plist>\n"
        )
        .into_bytes()
    }

    fn proposed(bytes: Vec<u8>) -> (String, Vec<u8>) {
        ("G/cryptex1/proposed/SystemVersion.plist".into(), bytes)
    }

    #[test]
    fn an_update_boots_as_the_build_its_proposed_cryptex1_names() {
        // Without a name the bundle refused "macOS build  is not supported".
        assert!(builds::find("").is_err());
        let ((version, build), gap) =
            target_version(&[proposed(system_version("27.2.1", "26B131"))], 213);
        assert_eq!(
            (version.as_str(), build.as_str(), gap),
            ("27.2.1", "26B131", None)
        );
        // The bundle admits it with its nearest build's values.
        assert_eq!(builds::find(&build).unwrap().build, "26B123");
        // Another macOS version stays named, for the bundle to refuse.
        let other = target_version(&[proposed(system_version("28.0", "27A100"))], 214);
        assert_eq!(other.0.1, "27A100");
        assert!(builds::find(&other.0.1).is_err());
    }

    #[test]
    fn without_one_readable_proposed_cryptex1_the_kernels_link_picks_the_build() {
        let truncated = b"<plist><dict><key>ProductVersion</key><string>27.2".to_vec();
        for (files, why) in [
            (vec![], "0 readable proposed"),
            (
                vec![
                    proposed(system_version("27.2.1", "26B131")),
                    proposed(system_version("27.3", "26C62")),
                ],
                "2 readable proposed",
            ),
            (vec![proposed(Vec::new())], "names no ProductVersion"),
            (
                vec![proposed(b"bplist00".to_vec())],
                "names no ProductVersion",
            ),
            (vec![proposed(truncated)], "names no ProductVersion"),
            (
                vec![proposed(system_version("27.2.1", ""))],
                "names no ProductVersion",
            ),
            (vec![proposed(vec![0xff, 0xfe])], "is not UTF-8"),
        ] {
            for (link, stands_in) in [(214, "26C62"), (213, "26B123"), (211, "26A434")] {
                let ((_, build), gap) = target_version(&files, link);
                assert_eq!(build, stands_in);
                assert_eq!(builds::find(&build).unwrap().dcp_link_version, link);
                let gap = gap.unwrap();
                assert!(gap.contains(why), "{gap}");
                assert!(
                    gap.contains(&format!("protocol values of {stands_in}")),
                    "{gap}"
                );
            }
        }
        // So does the link of a build whose nearest one has another.
        let early = [proposed(system_version("27.3", "26C50"))];
        let ((_, build), gap) = target_version(&early, 214);
        assert_eq!(build, "26C62");
        assert!(gap.unwrap().contains("names 26C50"));
    }

    #[test]
    fn an_update_beside_a_preboot_volume_that_does_not_read_runs_as_the_production_board() {
        let ticket = "group/cryptex1/current/apticket.j473dev.1A2B.im4m";
        let runs = |damaged: bool| {
            let mut image = Image::new();
            let files = image.files(&[(ticket, b"ticket")], false);
            image.volume(APFS_VOL_ROLE_PREBOOT, [0x11; 16], files, &[]);
            let mut bytes = image.finish();
            if damaged {
                // The checksum of the tree this name is in no longer holds.
                let name = b"apticket.j473dev";
                let at = bytes.windows(name.len()).position(|w| w == name).unwrap();
                bytes[at] ^= 1;
            }
            let mut container = Container::open(Memory(bytes), 0).unwrap();
            let boards = preboot::cryptex1_ticket_boards(&mut container, None);
            assert_eq!(boards.is_err(), damaged);
            let mut gaps = Vec::new();
            let development = runs_as_development(&mut container, None, "j473", &mut gaps);
            (development, gaps.join("\n"))
        };
        assert_eq!(runs(false), (true, String::new()));
        let (development, gaps) = runs(true);
        assert!(!development);
        assert!(
            gaps.contains("the Cryptex1 tickets could not be read"),
            "{gaps}"
        );
    }

    #[test]
    fn an_update_whose_kernel_expects_an_unknown_display_link_is_refused() {
        use crate::kernel_collection::tests::kext_fixture;
        for link in [211, 213, 214] {
            let kernel = kext_fixture(LINK_KEXT, &[LINK_VERSION], link);
            assert_eq!(dcp_link(&kernel).unwrap(), link);
        }
        for (kernel, why) in [
            (
                kext_fixture(LINK_KEXT, &[LINK_VERSION], 299),
                "link is version 299; this Stambha knows [214, 213, 211]",
            ),
            (
                kext_fixture(LINK_KEXT, &["_other"], 214),
                "link is not known",
            ),
            (
                kext_fixture("com.example.kext", &[LINK_VERSION], 214),
                "link is not known",
            ),
            (b"not a kernelcache".to_vec(), "link is not known"),
            (Vec::new(), "link is not known"),
        ] {
            let failure = dcp_link(&kernel).unwrap_err();
            assert_eq!((failure.result, failure.step), (IBEC_FAILURE, LINK_STEP));
            assert!(failure.detail.contains(why), "{}", failure.detail);
            assert!(failure.detail.contains("this Stambha knows"));
        }
    }

    /// The kernelcache of 26C62 itself (`~/re`, never in the repository).
    #[test]
    fn the_link_version_of_26c62s_kernelcache_is_the_recorded_one() {
        let path = std::env::var_os("HOME")
            .map(|home| std::path::Path::new(&home).join("re/kc-26C62/kernelcache.img"));
        let Some(kernel) = path.and_then(|path| std::fs::read(path).ok()) else {
            std::eprintln!("SKIPPED: ~/re/kc-26C62/kernelcache.img is absent");
            return;
        };
        let expected = builds::find("26C62").unwrap().dcp_link_version;
        assert_eq!(dcp_link(&kernel).unwrap(), expected);
    }

    #[test]
    fn an_update_staging_no_iboot_data_classifies() {
        // 26B123 -> 26B131 stages no /iBootData, which only iBoot
        // reads.
        let mut root = full_root();
        root.retain(|s| s.path != "/iBootData");
        let parts = classify(&root, Some(&full_firmware())).unwrap();
        assert_eq!(parts.root.len(), 5);
        assert!(find_root(&parts.root, "iBootData").is_none());
        assert_eq!(root_object(&parts.root, "kernelcache").path, "/kernelcache");
        // A wrong-typed one, when staged, still fails at its step.
        let mut root = full_root();
        root[4].payload_type = Some(*b"logo");
        let failure = classify(&root, Some(&full_firmware())).unwrap_err();
        assert_eq!((failure.result, failure.step), (IBEC_FAILURE, "iBootData"));
    }

    #[test]
    fn a_failure_lists_everything_the_update_volume_holds() {
        let mut root = full_root();
        root.retain(|s| s.path != "/kernelcache");
        root.push(staged("/restore.log", None));
        let failure = classify(&root, Some(&full_firmware())).unwrap_err();
        assert_eq!(
            (failure.result, failure.step),
            (IBEC_FAILURE, "kernelcache")
        );
        assert!(
            failure
                .detail
                .starts_with("the Update volume has no /kernelcache; ")
        );
        assert!(
            failure
                .detail
                .contains("the Update volume holds /iBEC ibec, ")
        );
        assert!(failure.detail.contains("/restore.log -"));
        assert!(failure.detail.ends_with("/iboot_firmware/ anef anef"));
        // No firmware directory: the root alone.
        let failure = classify(&full_root(), None).unwrap_err();
        assert!(failure.detail.ends_with("/kernelcache krnl"));
    }

    #[test]
    fn classify_names_the_first_failing_step_as_iboot_does() {
        // A missing root object fails at its own step.
        let mut root = full_root();
        root.retain(|s| s.path != "/ramdisk");
        let failure = classify(&root, Some(&full_firmware())).unwrap_err();
        assert_eq!((failure.result, failure.step), (IBEC_FAILURE, "ramdisk"));

        // A root object of the wrong type fails there too.
        let mut root = full_root();
        root[0].payload_type = Some(*b"krnl");
        let failure = classify(&root, Some(&full_firmware())).unwrap_err();
        assert_eq!(
            (failure.result, failure.step),
            (LLB_FAILURE, "load upgrade iBEC")
        );

        // No firmware directory, or no trust cache in it.
        let failure = classify(&full_root(), None).unwrap_err();
        assert_eq!((failure.result, failure.step), (IBEC_FAILURE, "firmware"));
        let mut firmware = full_firmware();
        firmware.retain(|s| s.payload_type != Some(*b"trst"));
        let failure = classify(&full_root(), Some(&firmware)).unwrap_err();
        assert!(failure.detail.contains("trust cache"));
    }
}
