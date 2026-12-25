//! Host-device resources from the selected boot volume and native UEFI before EBS. Unlike
//! a Vec/Arc in the loader heap, this fixed wire representation survives engine
//! relocation. Only immutable bytes in reserved LOADER_DATA pages cross it.
use crate::Result;
use crate::{file_kind, firmware, handoff::Region, layout, output, paging::PAGE};
use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
pub use stela_boot_core::host_resources::Resources;
use stela_boot_core::host_resources::{find_name, report};
use stela_contracts::refuse;
use stela_drivers::firmware::Catalog;
use stela_loader::host_firmware::{self as manifest, MAX_MANIFEST_BYTES, Manifest, bundle::Held};
use uefi::{
    CString16,
    proto::media::file::{
        Directory, File as _, FileAttribute, FileHandle, FileInfo, FileMode, RegularFile,
    },
};
mod bundle;
mod smbios;
mod wifi;
use stela_drivers::net::wifi::intel::platform::VARIABLE_DESCRIPTORS;

/// The bytes of RAM the SMBIOS table says are installed, 0 where it does not
/// say, in the loader once [`read`] captured it.
static INSTALLED: AtomicU64 = AtomicU64::new(0);

/// The bytes of RAM installed as the firmware's SMBIOS table says, in the
/// loader after [`read`]; the engine has them in the handoff.
pub(crate) fn installed_ram() -> Option<u64> {
    match INSTALLED.load(Ordering::Relaxed) {
        0 => None,
        bytes => Some(bytes),
    }
}

/// At most 4096 siblings per path component; no unbounded directory scans or
/// variable-length firmware metadata allocations.
const MAX_DIRECTORY_ENTRIES: usize = 4096;
#[repr(align(8))]
struct InfoBuffer([u8; 1024]);

/// # Safety
/// This loader still owns every immutable reserved page and its identity
/// alias remains mapped for the resulting catalog's lifetime.
/// The standalone caller runs before EBS, so this emits no phase receipt.
pub unsafe fn identity_catalog(resources: &Resources) -> Result<Option<Arc<Catalog>>> {
    // SAFETY: caller supplied the permanent identity mapping contract.
    unsafe { resources.catalog(|physical| physical, None, output::arguments) }
}

/// The bundle's record (`bundle::held_record`) the engine took from the
/// handoff: its address and length, 0 without one.
static RECORD: (AtomicU64, AtomicUsize) = (AtomicU64::new(0), AtomicUsize::new(0));

/// What became of the USB bundle's file with `sha256` before the
/// firmware's exit, by the record the loader handed off.
pub fn bundle_held(sha256: &str) -> Held {
    let (address, length) = (
        RECORD.0.load(Ordering::Acquire),
        RECORD.1.load(Ordering::Acquire),
    );
    // SAFETY: `after_ebs` stored the record's permanent mapped alias, its
    // reserved pages never written again.
    let record = (address != 0)
        .then(|| unsafe { core::slice::from_raw_parts(address as *const u8, length) });
    manifest::bundle::held(record, sha256)
}

/// # Safety
/// The loader supplied this validated wire handoff. Its LOADER_DATA pages
/// are reserved, and the engine maps them in its permanent shared physmap.
pub unsafe fn after_ebs(resources: &Resources) -> Result<Option<Arc<Catalog>>> {
    let started = output::now();
    // SAFETY: the caller's handoff and permanent physmap.
    match unsafe { resources.bundle_record(layout::physical) } {
        Ok(Some(record)) => {
            RECORD.1.store(record.len(), Ordering::Release);
            RECORD.0.store(record.as_ptr() as u64, Ordering::Release);
        }
        Ok(None) => {}
        Err(error) => output::arguments(format_args!(
            "HOST FIRMWARE BUNDLE record unreadable after the exit ({error}): a GPU that lacks \
             files is told the USB lacks them\n"
        )),
    }
    // SAFETY: the caller's validated loader handoff and permanent physmap.
    let catalog =
        unsafe { resources.catalog(layout::physical, Some("after-ebs"), output::arguments) }?;
    if let Some(catalog) = &catalog {
        let (images, bytes) = catalog.inventory();
        output::arguments(format_args!(
            "HOST FIRMWARE phase=after-ebs images={images} bytes={bytes} catalog_ms={}\n",
            output::millis_since(started)
        ));
    }
    Ok(catalog)
}

/// The names in `directory`, from where its handle stands: a fresh one's
/// are all of them.
fn names(directory: &mut Directory) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut buffer = InfoBuffer([0; 1024]);
    while let Some(info) = directory.read_entry(&mut buffer.0).map_err(|error| {
        refuse!(
            "cannot enumerate bounded host firmware path",
            status = ?error.status()
        )
    })? {
        if names.len() == MAX_DIRECTORY_ENTRIES {
            return Err(refuse!("host firmware directory has too many entries"));
        }
        names.push(info.file_name().to_string());
    }
    Ok(names)
}

/// `part` in `directory`, whose `names` were listed: a name is matched
/// without case, and only when exactly one matches (`find_name`).
fn open_listed(
    directory: &mut Directory,
    names: &[String],
    part: &str,
) -> Result<Option<FileHandle>> {
    let Some(name) = find_name(names, part)? else {
        return Ok(None);
    };
    let name = CString16::try_from(name).map_err(|_| refuse!("host firmware path is not UCS-2"))?;
    directory
        .open(&name, FileMode::Read, FileAttribute::empty())
        .map(Some)
        .map_err(|_| refuse!("cannot open present host firmware path"))
}

fn regular(handle: FileHandle) -> Result<RegularFile> {
    file_kind::regular(handle)
        .map_err(|answers| refuse!("host firmware file is a directory", %answers))
}

/// A directory listed once for the many files opened in it: listing it
/// again for each of the bundle's files walked its 500 entries each time.
struct Listed {
    directory: Directory,
    names: Vec<String>,
}

impl Listed {
    /// The directory at `relative`, `root` itself for none, each component
    /// resolved as [`open`] resolves it; `None` without it.
    fn open(root: &mut Directory, relative: &str) -> Result<Option<Self>> {
        let path = CString16::try_from("\\").map_err(|_| refuse!("invalid firmware root"))?;
        let mut handle = root
            .open(&path, FileMode::Read, FileAttribute::empty())
            .map_err(|error| refuse!("cannot open host firmware root", status = ?error.status()))?;
        let parts = (!relative.is_empty()).then(|| relative.split('/'));
        for part in parts.into_iter().flatten() {
            let mut parent = Self::list(handle)?;
            let Some(child) = open_listed(&mut parent.directory, &parent.names, part)? else {
                return Ok(None);
            };
            handle = child;
        }
        Self::list(handle).map(Some)
    }

    fn list(handle: FileHandle) -> Result<Self> {
        let mut directory = file_kind::directory(handle)
            .map_err(|answers| refuse!("host firmware parent is not a directory", %answers))?;
        let names = names(&mut directory)?;
        Ok(Self { directory, names })
    }

    /// Whether it lists exactly one `name`.
    fn has(&self, name: &str) -> bool {
        matches!(find_name(&self.names, name), Ok(Some(_)))
    }

    /// The regular file `name` in it, `None` without one.
    fn file(&mut self, name: &str) -> Result<Option<RegularFile>> {
        open_listed(&mut self.directory, &self.names, name)?
            .map(regular)
            .transpose()
    }
}

/// Resolve each component by enumerating its directory once. UEFI/FAT
/// case-insensitive matching is accepted only when exactly one entry matches;
/// a second case alias is refused even on firmware with a case-sensitive driver.
fn open(root: &mut Directory, relative: &str) -> Result<Option<RegularFile>> {
    let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
    match Listed::open(root, parent)? {
        Some(mut parent) => parent.file(name),
        None => Ok(None),
    }
}

fn read_file(mut file: RegularFile, expected: Option<usize>, limit: usize) -> Result<Region> {
    let mut info = InfoBuffer([0; 1024]);
    let size = file
        .get_info::<FileInfo>(&mut info.0)
        .map_err(|_| refuse!("cannot read bounded host firmware file metadata"))?
        .file_size();
    let length = usize::try_from(size).map_err(|_| refuse!("host firmware file size overflow"))?;
    if length == 0 || length > limit || expected.is_some_and(|n| n != length) {
        return Err(refuse!(
            "host firmware file length is outside its manifest/resource budget"
        ));
    }
    // Size and manifest-wide budgets are checked before this allocation.
    let physical = firmware::pages(length.div_ceil(PAGE))?;
    // SAFETY: fresh reserved LOADER_DATA pages, exclusively written here before
    // any immutable view is published. They are never freed or given to a guest.
    let buffer = unsafe { core::slice::from_raw_parts_mut(physical as *mut u8, length) };
    let mut done = 0;
    while done < length {
        let count = file
            .read(&mut buffer[done..])
            .map_err(|_| refuse!("cannot read host firmware file"))?;
        if count == 0 {
            return Err(refuse!("host firmware file truncated during read"));
        }
        done += count;
    }
    let mut extra = [0];
    if file
        .read(&mut extra)
        .map_err(|_| refuse!("cannot finish host firmware file"))?
        != 0
    {
        return Err(refuse!("host firmware file grew during read"));
    }
    Ok(Region {
        physical: physical as u64,
        bytes: size,
    })
}

/// Absence alone is optional. Any unreadable/malformed present manifest or
/// missing/corrupt resource is a boot refusal, with no alternate-volume search.
/// `skip_late_nvidia` is `stela_boot_core::options::SKIP_LATE_NVIDIA`.
pub fn read(root: &mut Directory, skip_late_nvidia: bool) -> Result<Resources> {
    let smbios = smbios::capture();
    let mut wifi =
        [stela_boot_core::host_resources::wifi::Capture::default(); VARIABLE_DESCRIPTORS.len()];
    for (slot, descriptor) in wifi.iter_mut().zip(&VARIABLE_DESCRIPTORS) {
        *slot = wifi::capture(descriptor.variable)?;
    }
    let exact = match open(root, manifest::MANIFEST_PATH)? {
        Some(file) => Some(read_file(file, None, MAX_MANIFEST_BYTES)?),
        None => None,
    };
    let exact_bytes = exact.map(|region| {
        // SAFETY: read_file reserved these pages and completed all writes.
        unsafe { core::slice::from_raw_parts(region.physical as *const u8, region.bytes as usize) }
    });
    let parsed = exact_bytes
        .map(Manifest::parse)
        .transpose()
        .map_err(|error| report(error, output::arguments))?;
    // The bundle's files share the handoff with the older manifest's and
    // the firmware observations the catalog adds (`Resources::catalog`).
    let older = parsed.iter().flat_map(|parsed| &parsed.images);
    let observed =
        wifi.iter().map(|capture| capture.region.bytes).sum::<u64>() + smbios.region.bytes;
    let room = manifest::bundle::Room {
        images: manifest::MAX_IMAGES.saturating_sub(older.clone().count() + wifi.len() + 1),
        bytes: manifest::MAX_TOTAL_BYTES
            .saturating_sub(older.map(|image| image.length).sum::<usize>())
            .saturating_sub(observed as usize),
    };
    let bundled = bundle::read(root, room, skip_late_nvidia);
    if exact.is_none() && bundled.is_none() {
        output::arguments(format_args!("HOST FIRMWARE manifest=absent\n"));
        let resources = Resources {
            wifi,
            smbios,
            ..Resources::absent()
        };
        // SAFETY: freshly captured immutable permanent pages, identity mapped.
        let _ = unsafe {
            resources.catalog(|physical| physical, Some("before-ebs"), output::arguments)
        }?;
        return Ok(resources);
    }
    // Parse/identity checks and the total budget precede every image allocation.
    let started = output::now();
    let mut regions = alloc::vec::Vec::new();
    for image in parsed.iter().flat_map(|parsed| &parsed.images) {
        let path = format!("{}/{}", manifest::DIRECTORY, image.path);
        let file = open(root, &path)?.ok_or(refuse!(
            "host firmware manifest names a file missing from this USB: on a computer with \
             internet, plug in this USB and run `stambha repair`"
        ))?;
        regions.push(read_file(
            file,
            Some(image.length),
            manifest::MAX_IMAGE_BYTES,
        )?);
    }
    let read_ms = output::millis_since(started);
    // Without a bundle, the older manifest is handed off as it was read.
    let region = match (&bundled, exact) {
        (None, Some(region)) => region,
        _ => {
            let (objects, bundle_regions) = bundled
                .as_ref()
                .map(|bundled| (bundled.objects(), bundled.regions.as_slice()))
                .unwrap_or_default();
            regions.extend_from_slice(bundle_regions);
            let handoff = manifest::bundle::handoff_manifest(parsed.as_ref(), &objects)
                .map_err(|error| report(error, output::arguments))?;
            let physical = firmware::pages(handoff.len().div_ceil(PAGE))?;
            // SAFETY: fresh reserved LOADER_DATA pages, written once here
            // before any immutable view is published.
            unsafe {
                core::ptr::copy_nonoverlapping(handoff.as_ptr(), physical as *mut u8, handoff.len())
            };
            Region {
                physical: physical as u64,
                bytes: handoff.len() as u64,
            }
        }
    };
    if regions.len() > manifest::MAX_IMAGES {
        return Err(refuse!(
            "host firmware resources exceed the handoff's slots"
        ));
    }
    let mut resources = Resources {
        present: true,
        manifest: region,
        count: regions.len(),
        wifi,
        smbios,
        bundle: bundled
            .as_ref()
            .map_or(Region::default(), |bundled| bundled.record),
        ..Resources::absent()
    };
    resources.images[..regions.len()].copy_from_slice(&regions);
    let started = output::now();
    // SAFETY: only this loader owns these permanent pages; identity alias is
    // currently mapped by firmware. Drop metadata before engine relocation.
    let catalog =
        unsafe { resources.catalog(|physical| physical, Some("before-ebs"), output::arguments) }?
            .ok_or(refuse!("missing host firmware catalog"))?;
    let (images, total) = catalog.inventory();
    output::arguments(format_args!(
        "HOST FIRMWARE phase=before-ebs images={images} bytes={total} read_ms={read_ms} \
         catalog_ms={}\n",
        output::millis_since(started)
    ));
    Ok(resources)
}
