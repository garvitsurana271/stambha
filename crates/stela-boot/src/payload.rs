//! Install mode: find the restore payload on any volume and verify its
//! Erase subset, before boot services end. Nothing is written.
//!
//! `stela.cfg` turns this on with `--install-mode verify` and
//! `--install-build BUILD`. Without `--install-mode` the options pass
//! through to the mount unchanged.
//!
//! The firmware's names for a whole disk, which the boot choice and Install
//! macOS's disk picker find disks by, are read here too ([`disk_serial`],
//! [`disk_model`], [`device_path`]).
use crate::Refusal;
use crate::Result;
use crate::output;
use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use stela_contracts::refuse;
use uefi::{
    CString16, Handle,
    boot::{self, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol},
    proto::{
        device_path::{
            DevicePath,
            text::{AllowShortcuts, DisplayOnly},
        },
        media::{
            file::{Directory, File, FileAttribute, FileInfo, FileMode, RegularFile},
            fs::SimpleFileSystem,
        },
        unsafe_protocol,
    },
};
use {
    stela_formats::payload::CopyError, stela_formats::payload::Layout,
    stela_formats::payload::MANIFEST_FILE, stela_formats::payload::MemberRead,
    stela_formats::payload::PayloadError, stela_formats::payload::PayloadManifest,
    stela_formats::payload::PayloadSource, stela_formats::payload::ReadAt,
    stela_formats::payload::copy_verified, stela_formats::payload::images_directory,
    stela_formats::payload::slice_count, stela_formats::payload::slice_path,
    stela_formats::payload::zip::Archive, stela_formats::payload::zip::MemberStream,
};

/// The exit code after an install-mode run; the mount itself does not
/// start.
const VERIFIED: u32 = 0x12;
const COPY_BYTES: usize = 1024 * 1024;

/// Run install mode if `stela.cfg` asks for it, which ends in
/// [`output::terminate`]. Otherwise return the mount's own options, whose
/// words install mode's reading leaves alone
/// ([`stela_boot_core::install_mode::parse`]).
pub fn run(options: Vec<u8>) -> Result<Vec<u8>> {
    let text = core::str::from_utf8(&options).map_err(|_| refuse!("stela.cfg is not UTF-8"))?;
    let install = stela_boot_core::install_mode::parse(text)?;
    if !install.verify {
        return Ok(options);
    }
    let build = install
        .build
        .as_deref()
        .ok_or(refuse!("install mode needs --install-build"))?;
    let (mut source, payload_path) = Source::find(build)?;
    output::arguments(format_args!(
        "PAYLOAD build={} model={} layout={:?} members={} bytes={} volume={payload_path}\n",
        source.manifest.product_build,
        source.manifest.model,
        source.manifest.layout,
        source.manifest.members.len(),
        source.manifest.total_bytes()
    ));
    let subset = source.manifest.erase_subset().map_err(report)?;
    let mut buffer = vec![0u8; COPY_BYTES];
    for member in &subset.members {
        copy_verified(&mut source, member, &mut buffer, |_| Ok::<(), ()>(()))
            .map_err(copy_report)?;
        output::arguments(format_args!(
            "VERIFIED {} bytes={}\n",
            member.name, member.bytes
        ));
    }
    output::arguments(format_args!(
        "STAMBHA PAYLOAD VERIFIED members={} bytes={}; nothing was written\n",
        subset.members.len(),
        subset.total_bytes()
    ));
    output::terminate(VERIFIED)
}

fn report(error: PayloadError) -> Refusal {
    output::arguments(format_args!("payload refusal: {error}\n"));
    refuse!("install mode failed: {error}", %error)
}

fn copy_report<E: core::fmt::Debug>(error: CopyError<E>) -> Refusal {
    output::arguments(format_args!("payload refusal: {error}\n"));
    refuse!("install mode failed: {error}", %error)
}

fn path16(path: &str) -> Result<CString16> {
    CString16::try_from(path.replace('/', "\\").as_str()).map_err(|_| refuse!("path is not UCS-2"))
}

fn open_file(root: &mut Directory, path: &str) -> Result<RegularFile> {
    root.open(&path16(path)?, FileMode::Read, FileAttribute::empty())
        .map_err(|_| refuse!("cannot open a payload file"))
        .and_then(|handle| {
            crate::file_kind::regular(handle)
                .map_err(|answers| refuse!("a payload path is a directory", %answers))
        })
}

fn file_size(file: &mut RegularFile) -> Result<u64> {
    file.get_boxed_info::<FileInfo>()
        .map(|info| info.file_size())
        .map_err(|_| refuse!("cannot read a payload file's size"))
}

/// A whole file read at offsets, such as an IPSW.
struct UefiFile {
    file: RegularFile,
    length: u64,
}

impl ReadAt for UefiFile {
    type Error = Refusal;
    fn len(&self) -> u64 {
        self.length
    }
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<()> {
        self.file
            .set_position(offset)
            .map_err(|_| refuse!("cannot seek a payload file"))?;
        let mut done = 0;
        while done < buffer.len() {
            let count = self
                .file
                .read(&mut buffer[done..])
                .map_err(|_| refuse!("cannot read a payload file"))?;
            if count == 0 {
                return Err(refuse!("payload file ended early"));
            }
            done += count;
        }
        Ok(())
    }
}

enum Store {
    Split {
        root: Directory,
        directory: String,
        slice_bytes: u64,
    },
    Archive {
        file: UefiFile,
        archive: Archive,
    },
}

/// The payload on one volume, which stays open while it is read.
struct Source {
    manifest: PayloadManifest,
    store: Store,
    _volume: ScopedProtocol<SimpleFileSystem>,
}

impl Source {
    /// The first volume with this build's payload, and its device path.
    fn find(build: &str) -> Result<(Self, String)> {
        let directory = images_directory(build);
        let manifest_path = format!("{directory}/{MANIFEST_FILE}");
        let handles =
            boot::find_handles::<SimpleFileSystem>().map_err(|_| refuse!("no file systems"))?;
        for handle in handles {
            let Ok(mut volume) = boot::open_protocol_exclusive::<SimpleFileSystem>(handle) else {
                continue;
            };
            let Ok(mut root) = volume.open_volume() else {
                continue;
            };
            let Ok(mut file) = open_file(&mut root, &manifest_path) else {
                continue;
            };
            let length = file_size(&mut file)?;
            let mut bytes =
                vec![0u8; usize::try_from(length).map_err(|_| refuse!("manifest size"))?];
            let mut reader = UefiFile { file, length };
            reader.read_at(0, &mut bytes)?;
            let manifest = PayloadManifest::parse(&bytes).map_err(report)?;
            if manifest.product_build != build {
                return Err(refuse!("payload.json is for another build"));
            }
            let store = match &manifest.layout {
                Layout::Split { slice_bytes } => Store::Split {
                    root,
                    directory: directory.clone(),
                    slice_bytes: *slice_bytes,
                },
                Layout::Archive { path } => {
                    let mut file = open_file(&mut root, path)?;
                    let length = file_size(&mut file)?;
                    if length != manifest.source.bytes {
                        return Err(refuse!("the IPSW's size differs from payload.json"));
                    }
                    let mut file = UefiFile { file, length };
                    let archive = Archive::open(&mut file).map_err(report)?;
                    Store::Archive { file, archive }
                }
                Layout::Staged => return Err(refuse!("payload.json describes a staged copy")),
                Layout::Pieces { .. } | Layout::Remote { .. } => {
                    return Err(refuse!(
                        "payload.json describes an install image, which --install reads"
                    ));
                }
            };
            let path = device_path(handle).unwrap_or_default();
            return Ok((
                Self {
                    manifest,
                    store,
                    _volume: volume,
                },
                path,
            ));
        }
        Err(refuse!("no volume has the payload for --install-build"))
    }
}

/// A split member, read slice after slice.
struct Slices<'a> {
    root: &'a mut Directory,
    directory: &'a str,
    name: String,
    bytes: u64,
    slice_bytes: u64,
    index: u64,
    current: Option<(RegularFile, u64)>,
    done: u64,
}

impl MemberRead for Slices<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, PayloadError> {
        let failed = |what: Refusal| PayloadError::Io(what.to_string());
        loop {
            if self.done == self.bytes {
                return Ok(0);
            }
            if let Some((file, left)) = &mut self.current
                && *left > 0
            {
                let take = buffer.len().min(*left as usize);
                let count = file
                    .read(&mut buffer[..take])
                    .map_err(|_| failed(refuse!("cannot read a slice")))?;
                if count == 0 {
                    return Err(failed(refuse!("a slice ended early")));
                }
                *left -= count as u64;
                self.done += count as u64;
                return Ok(count);
            }
            if self.index >= slice_count(self.bytes, self.slice_bytes) {
                return Err(failed(refuse!("a member has too few slices")));
            }
            let path = format!("{}/{}", self.directory, slice_path(&self.name, self.index));
            let mut file = open_file(self.root, &path).map_err(failed)?;
            let expected = (self.bytes - self.index * self.slice_bytes).min(self.slice_bytes);
            if file_size(&mut file).map_err(failed)? != expected {
                return Err(failed(refuse!("a slice has the wrong size")));
            }
            self.current = Some((file, expected));
            self.index += 1;
        }
    }
}

enum Reader<'a> {
    Slices(Slices<'a>),
    Archive(MemberStream<'a, UefiFile>),
}

impl MemberRead for Reader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, PayloadError> {
        match self {
            Self::Slices(reader) => reader.read(buffer),
            Self::Archive(reader) => reader.read(buffer),
        }
    }
}

impl PayloadSource for Source {
    type Reader<'a>
        = Reader<'a>
    where
        Self: 'a;

    fn manifest(&self) -> &PayloadManifest {
        &self.manifest
    }

    fn open(&mut self, name: &str) -> Result<Reader<'_>, PayloadError> {
        let member = self
            .manifest
            .member(name)
            .ok_or(PayloadError::Manifest("member is not in the payload"))?
            .clone();
        match &mut self.store {
            Store::Split {
                root,
                directory,
                slice_bytes,
            } => Ok(Reader::Slices(Slices {
                root,
                directory,
                name: member.name,
                bytes: member.bytes,
                slice_bytes: *slice_bytes,
                index: 0,
                current: None,
                done: 0,
            })),
            Store::Archive { file, archive } => {
                let entry = archive
                    .find(name)
                    .ok_or(PayloadError::Archive("member is not in the IPSW"))?
                    .clone();
                if entry.bytes != member.bytes {
                    return Err(PayloadError::Verification {
                        member: member.name,
                        reason: "IPSW entry size differs from the manifest",
                    });
                }
                Ok(Reader::Archive(archive.open_member(file, &entry)?))
            }
        }
    }
}

/// The C `wcslen` that `uefi`'s device-path text conversion links against;
/// the UEFI target's builtins have none. UEFI wide characters are 16 bits.
///
/// # Safety
///
/// `text` must point to a NUL-terminated UCS-2 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wcslen(text: *const u16) -> usize {
    let mut length = 0;
    // SAFETY: the caller passes a NUL-terminated string.
    while unsafe { text.add(length).read() } != 0 {
        length += 1;
    }
    length
}

pub(crate) fn device_path(handle: Handle) -> Option<String> {
    // SAFETY: the path is only read, while no driver changes this handle.
    let path = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    path.to_string16(DisplayOnly(false), AllowShortcuts(false))
        .ok()
        .map(|text| text.to_string())
}

/// A page-aligned buffer, which every block device's IoAlign accepts.
pub(crate) struct Aligned {
    storage: Vec<u8>,
    start: usize,
    length: usize,
}

impl Aligned {
    pub(crate) fn new(length: usize) -> Self {
        let storage = vec![0u8; length + 4096];
        let start = storage.as_ptr().align_offset(4096);
        Self {
            storage,
            start,
            length,
        }
    }
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.start + self.length]
    }
}

/// The NVMe admin command that returns controller data, and the controller
/// data structure's serial number field.
const NVME_IDENTIFY: u8 = 0x06;
const NVME_IDENTIFY_CONTROLLER: u32 = 1;
const NVME_IDENTIFY_BYTES: usize = 4096;
const NVME_SERIAL: core::ops::Range<usize> = 4..24;
/// edk2 treats a zero timeout as already expired; its own admin commands
/// allow 5 seconds.
const NVME_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(5);
/// ATA IDENTIFY DEVICE words 10-19: the serial number, and words 27-46:
/// the model number, two characters per word with the first in the high
/// byte.
const ATA_IDENTIFY_BYTES: usize = 512;
const ATA_SERIAL: core::ops::Range<usize> = 10..20;
const ATA_MODEL: core::ops::Range<usize> = 27..47;
/// ATA IDENTIFY DEVICE word 217: the nominal media rotation rate.
const ATA_ROTATION: usize = 217;
/// NVMe Identify Controller bytes 24-63: the model number.
const NVME_MODEL: core::ops::Range<usize> = 24..64;

/// A fixed-width identify field as Stela's own NVMe driver reads it
/// (`stela_drivers::block::ascii`), so both name the disk alike; `None`
/// when blank.
fn identify_text(bytes: &[u8]) -> Option<String> {
    let text = stela_drivers::block::ascii(bytes);
    (!text.is_empty()).then_some(text)
}

/// A whole disk's serial number, from its NVMe controller, its ATA
/// IDENTIFY data, its USB device's serial number string or an SD card's or
/// eMMC's CID. Other buses, such as virtio, report none. Each is read as
/// Stela's own driver for that bus reads it after the firmware has exited,
/// which finds the disk by it. SCSI disks' unit serial numbers (VPD page
/// 0x80) are not read: no driver of Stela's reads them, so a disk named by
/// one could not be found again. Each read is stored to the USB before it
/// is issued, so a boot that stops in the search leaves the read it stopped
/// in on the stick, as the disk walk does.
pub(crate) fn disk_serial(handle: Handle, path: &str) -> Option<String> {
    let bus = crate::installer::bus(path);
    output::arguments(format_args!("SELECTION disk {bus} nvme\n"));
    output::flush_log();
    let nvme = nvme_identify(path).ok();
    output::arguments(format_args!("SELECTION disk {bus} disk info\n"));
    output::flush_log();
    let info = disk_info_identify(handle);
    output::arguments(format_args!("SELECTION disk {bus} ata pass thru\n"));
    output::flush_log();
    let ata = match info {
        Some(data) => Some(data),
        None => ata_pass_thru_identify(handle).ok(),
    };
    let mut serial = nvme
        .as_deref()
        .and_then(|data| identify_text(data.get(NVME_SERIAL)?))
        .or_else(|| {
            ata.as_deref().and_then(|data| {
                let text = stela_drivers::block::ata_string(data, ATA_SERIAL);
                (!text.is_empty()).then_some(text)
            })
        });
    // The USB source is read only for a disk whose own path leads to a
    // `UsbIo` node, once.
    if usb_path(handle) {
        serial = serial.or_else(|| {
            output::arguments(format_args!("SELECTION disk {bus} usb serial\n"));
            output::flush_log();
            usb_string(handle, |device| device.str_serial_number)
        });
    }
    serial.or_else(|| {
        output::arguments(format_args!("SELECTION disk {bus} card serial\n"));
        output::flush_log();
        card_serial(handle, path)
    })
}

/// An SD card's or eMMC's serial number, from the CID its firmware's SD/MMC
/// disk information gives, as Stela's SD/MMC driver names the card
/// (`chosen_disk::card_serial`); the device path's `SD` or `eMMC` node
/// tells which it is.
fn card_serial(handle: Handle, path: &str) -> Option<String> {
    use uefi::proto::media::disk_info::{DiskInfo, DiskInfoInterface};
    let sd = path.contains("/SD(");
    if !sd && !path.contains("/eMMC(") {
        return None;
    }
    // SAFETY: the CID is only read.
    let info = unsafe {
        boot::open_protocol::<DiskInfo>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    if info.interface() != DiskInfoInterface::SDMMC {
        return None;
    }
    let mut data = vec![0u8; ATA_IDENTIFY_BYTES];
    let bytes = info.identify(&mut data).ok()?;
    stela_boot_core::chosen_disk::card_serial(sd, data.get(..bytes)?)
}

/// A string of the USB device the disk belongs to, `index` naming it in
/// the device descriptor, in US English and trimmed as Stela's own USB
/// driver reads it (`stela_drivers::usb::xhci`), so both name the disk
/// alike. Read only through a `UsbIo` node the disk's own device path leads
/// to: a path it does not reach no USB protocol is asked of, whose reads
/// some firmware's USB controller wedges on.
fn usb_string(
    handle: Handle,
    index: impl FnOnce(&uefi::proto::usb::DeviceDescriptor) -> u8,
) -> Option<String> {
    use uefi::proto::usb::io::UsbIo;
    const LANGUAGE_EN_US: u16 = 0x0409;
    // SAFETY: the disk's device path, only read while it is open.
    let path = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    let mut remaining: &DevicePath = &path;
    let device = boot::locate_device_path::<UsbIo>(&mut remaining).ok()?;
    // SAFETY: descriptors are only read.
    let mut io = unsafe {
        boot::open_protocol::<UsbIo>(
            OpenProtocolParams {
                handle: device,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    let index = index(&io.device_descriptor().ok()?);
    if index == 0 {
        return None;
    }
    let text = io
        .string_descriptor(LANGUAGE_EN_US, index)
        .ok()?
        .to_string();
    let text = text.trim();
    (!text.is_empty()).then(|| text.into())
}

/// Whether the disk's own device path leads to a `UsbIo` node, the only
/// disks a USB string is read from.
fn usb_path(handle: Handle) -> bool {
    // SAFETY: the disk's device path, only read while it is open.
    let path = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok();
    let Some(path) = path else {
        return false;
    };
    let mut remaining: &DevicePath = &path;
    boot::locate_device_path::<uefi::proto::usb::io::UsbIo>(&mut remaining).is_ok()
}

/// The Identify Controller data of the NVMe controller `path` is on, or
/// why there is none, for the log ([`serial_sources`]).
fn nvme_identify(path: &str) -> core::result::Result<Vec<u8>, String> {
    use uefi::proto::nvme::{NvmeQueueType, NvmeRequestBuilder, pass_thru::NvmePassThru};
    let controllers = boot::find_handles::<NvmePassThru>()
        .map_err(|error| format!("no NVMe pass-through: {:?}", error.status()))?;
    for controller in controllers {
        let Some(prefix) = device_path(controller) else {
            continue;
        };
        if !path.starts_with(format!("{prefix}/NVMe(").as_str()) {
            continue;
        }
        // SAFETY: an admin Identify command reads controller data only.
        let pass_thru = unsafe {
            boot::open_protocol::<NvmePassThru>(
                OpenProtocolParams {
                    handle: controller,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }
        .map_err(|error| format!("its NVMe pass-through: {:?}", error.status()))?;
        let request =
            NvmeRequestBuilder::new(pass_thru.io_align(), NVME_IDENTIFY, NvmeQueueType::ADMIN)
                .with_cdw10(NVME_IDENTIFY_CONTROLLER)
                .with_timeout(NVME_TIMEOUT)
                .with_transfer_buffer(NVME_IDENTIFY_BYTES)
                .map_err(|_| String::from("Identify's buffer cannot be laid out"))?
                .build();
        let response = pass_thru
            .controller()
            .execute_command(request)
            .map_err(|error| format!("Identify Controller: {:?}", error.status()))?;
        return response
            .transfer_buffer()
            .map(|data| data.to_vec())
            .ok_or(String::from("Identify Controller returned no data"));
    }
    Err(String::from(
        "its path has no NVMe node below an NVMe pass-through",
    ))
}

/// The firmware's disk information's IDENTIFY data, for an AHCI or IDE
/// disk, or a disk of an interface the UEFI specification does not name
/// whose data carries ATA's integrity word, as only ATA IDENTIFY data does.
fn disk_info_identify(handle: Handle) -> Option<Vec<u8>> {
    use uefi::proto::media::disk_info::{DiskInfo, DiskInfoInterface};
    // SAFETY: the identify data is only read.
    let info = unsafe {
        boot::open_protocol::<DiskInfo>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    let interface = info.interface();
    if !matches!(
        interface,
        DiskInfoInterface::AHCI | DiskInfoInterface::IDE | DiskInfoInterface::Unknown
    ) {
        return None;
    }
    let mut data = vec![0u8; ATA_IDENTIFY_BYTES];
    let bytes = info.identify(&mut data).ok()?;
    data.truncate(bytes);
    (interface != DiskInfoInterface::Unknown || stela_drivers::block::ata_identify_signed(&data))
        .then_some(data)
}

/// What the firmware offers a disk none of [`disk_serial`]'s sources gave a
/// serial number for, for the log: whether its device path reads as text
/// (the NVMe and USB sources find their controller by it), its disk
/// information's interface, which pass-through or USB protocol leads to
/// it, and what an IDENTIFY through each pass-through that does got: the
/// step that failed, or the serial field left blank.
pub(crate) fn serial_sources(handle: Handle, path: &str) -> String {
    use uefi::proto::{media::disk_info::DiskInfo, nvme::pass_thru::NvmePassThru, usb::io::UsbIo};
    // SAFETY: only the interface is read.
    let info = unsafe {
        boot::open_protocol::<DiskInfo>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .map_or_else(
        |_| String::from("none"),
        |info| format!("{:?}", info.interface()),
    );
    // SAFETY: the disk's device path, only read while it is open.
    let binary = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    };
    let leads = |found: fn(&mut &DevicePath) -> bool| match &binary {
        Ok(path) => {
            let mut remaining: &DevicePath = path;
            found(&mut remaining)
        }
        Err(_) => false,
    };
    let (ata, nvme) = (
        leads(|path| boot::locate_device_path::<AtaPassThru>(path).is_ok()),
        leads(|path| boot::locate_device_path::<NvmePassThru>(path).is_ok()),
    );
    let mut sources = format!(
        "path-text={} disk-info={info} ata-pass-thru={ata} nvme-pass-thru={nvme} usb-io={}",
        !path.is_empty(),
        leads(|path| boot::locate_device_path::<UsbIo>(path).is_ok()),
    );
    let outcome =
        |data: core::result::Result<Vec<u8>, String>, serial: fn(&[u8]) -> String| match data {
            Ok(data) if serial(&data).is_empty() => {
                format!("answered {} bytes, its serial blank", data.len())
            }
            Ok(data) => format!("answered {} bytes with a serial", data.len()),
            Err(why) => why,
        };
    if ata {
        let identify = outcome(ata_pass_thru_identify(handle), |data| {
            stela_drivers::block::ata_string(data, ATA_SERIAL)
        });
        sources.push_str(&format!(" ata-identify=\"{identify}\""));
    }
    if nvme {
        let identify = outcome(nvme_identify(path), |data| {
            data.get(NVME_SERIAL)
                .and_then(identify_text)
                .unwrap_or_default()
        });
        sources.push_str(&format!(" nvme-identify=\"{identify}\""));
    }
    sources
}

/// `EFI_ATA_PASS_THRU_PROTOCOL` (UEFI 2.10 section 13.13); the slots the
/// identify does not use are opaque pointer-sized fields, never invoked.
#[repr(C)]
#[unsafe_protocol("1d3de7f0-0807-424f-aa69-11a54e19a46f")]
struct AtaPassThru {
    mode: *const AtaPassThruMode,
    pass_thru: unsafe extern "efiapi" fn(
        *mut AtaPassThru,
        u16,
        u16,
        *mut AtaPassThruPacket,
        *mut core::ffi::c_void,
    ) -> uefi::Status,
    get_next_port_get_next_device_build_device_path: [usize; 3],
    get_device: unsafe extern "efiapi" fn(
        *mut AtaPassThru,
        *const core::ffi::c_void,
        *mut u16,
        *mut u16,
    ) -> uefi::Status,
    reset_port_reset_device: [usize; 2],
}

/// `EFI_ATA_PASS_THRU_MODE`.
#[repr(C)]
struct AtaPassThruMode {
    /// Bit 0 physical devices, bit 1 logical ones (a RAID volume), bit 2
    /// non-blocking I/O.
    attributes: u32,
    io_align: u32,
}

/// `EFI_ATA_PASS_THRU_COMMAND_PACKET`; its status and command blocks are
/// the 24-byte `EFI_ATA_STATUS_BLOCK` and `EFI_ATA_COMMAND_BLOCK`.
#[repr(C)]
struct AtaPassThruPacket {
    asb: *mut u8,
    acb: *const u8,
    timeout: u64,
    in_data_buffer: *mut u8,
    out_data_buffer: *const u8,
    in_transfer_length: u32,
    out_transfer_length: u32,
    protocol: u8,
    length: u8,
}

const _: () = {
    assert!(size_of::<AtaPassThru>() == 64);
    assert!(core::mem::offset_of!(AtaPassThru, get_device) == 40);
    assert!(size_of::<AtaPassThruPacket>() == 56);
};

/// What the disk answers ATA IDENTIFY DEVICE through the ATA pass-through
/// of the controller its device path leads through, the port and port
/// multiplier port the controller names for the rest of that path
/// (`GetDevice`), as edk2's ATA bus driver asks it; or the step that
/// failed, for the log ([`serial_sources`]).
fn ata_pass_thru_identify(handle: Handle) -> core::result::Result<Vec<u8>, String> {
    /// `EFI_ATA_PASS_THRU_PROTOCOL_PIO_DATA_IN`.
    const PIO_DATA_IN: u8 = 0x04;
    /// `EFI_ATA_PASS_THRU_LENGTH_BYTES | EFI_ATA_PASS_THRU_LENGTH_SECTOR_COUNT`.
    const LENGTH: u8 = 0x80 | 0x20;
    /// `ATA_CMD_IDENTIFY_DRIVE`.
    const IDENTIFY_DEVICE: u8 = 0xec;
    /// Five seconds, in the 100 ns units the packet counts.
    const TIMEOUT: u64 = 50_000_000;
    /// `EFI_ATA_COMMAND_BLOCK` offsets of the command and device fields.
    const ACB_COMMAND: usize = 2;
    const ACB_DEVICE_HEAD: usize = 7;
    // SAFETY: the disk's device path, only read while it is open.
    let path = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .map_err(|_| String::from("no device path"))?;
    let mut remaining: &DevicePath = &path;
    let controller = boot::locate_device_path::<AtaPassThru>(&mut remaining)
        .map_err(|_| String::from("no ATA pass-through leads to it"))?;
    // SAFETY: the controller's protocol, used only by this read.
    let mut ata = unsafe {
        boot::open_protocol::<AtaPassThru>(
            OpenProtocolParams {
                handle: controller,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .map_err(|error| format!("its ATA pass-through: {:?}", error.status()))?;
    let ata: *mut AtaPassThru = &mut *ata;
    // SAFETY: the firmware's mode structure, when it gives one. The buffers
    // below are page aligned.
    let mode =
        unsafe { (*ata).mode.as_ref() }.ok_or(String::from("its ATA pass-through has no mode"))?;
    let attributes = mode.attributes;
    if mode.io_align > 4096 {
        return Err(format!("IoAlign {}", mode.io_align));
    }
    let (mut port, mut multiplier) = (0u16, 0u16);
    // SAFETY: the firmware's protocol; the node is the rest of the disk's
    // path, which outlives the call.
    let found = unsafe {
        ((*ata).get_device)(
            ata,
            remaining.as_ffi_ptr().cast(),
            &mut port,
            &mut multiplier,
        )
    };
    if found.is_error() {
        return Err(format!("GetDevice {found:?}, attributes {attributes:#x}"));
    }
    // edk2's ATA bus driver: the device bits, and the second device of an
    // IDE channel (port multiplier port 1) in bit 4.
    let mut acb = Aligned::new(24);
    acb.bytes()[ACB_COMMAND] = IDENTIFY_DEVICE;
    acb.bytes()[ACB_DEVICE_HEAD] = 0xe0 | if multiplier == 1 { 0x10 } else { 0 };
    let mut asb = Aligned::new(24);
    let mut data = Aligned::new(ATA_IDENTIFY_BYTES);
    let mut packet = AtaPassThruPacket {
        asb: asb.bytes().as_mut_ptr(),
        acb: acb.bytes().as_ptr(),
        timeout: TIMEOUT,
        in_data_buffer: data.bytes().as_mut_ptr(),
        out_data_buffer: core::ptr::null(),
        in_transfer_length: ATA_IDENTIFY_BYTES as u32,
        out_transfer_length: 0,
        protocol: PIO_DATA_IN,
        length: LENGTH,
    };
    // SAFETY: a blocking IDENTIFY DEVICE, which only reads the disk's
    // identity into `data`; every buffer is page aligned, as any IoAlign
    // asks, and outlives the call.
    let status =
        unsafe { ((*ata).pass_thru)(ata, port, multiplier, &mut packet, core::ptr::null_mut()) };
    if status.is_error() {
        // `EFI_ATA_STATUS_BLOCK`'s status and error registers.
        let asb = asb.bytes();
        return Err(format!(
            "PassThru {status:?} at port {port} multiplier {multiplier:#x}, ATA status {:#04x} \
             error {:#04x}, attributes {attributes:#x}",
            asb[2], asb[3]
        ));
    }
    let bytes = (packet.in_transfer_length as usize).min(ATA_IDENTIFY_BYTES);
    Ok(data.bytes()[..bytes].to_vec())
}

/// A whole disk's serial number, model name and nominal rotation rate, read
/// from the same sources the firmware and Stela's own drivers read after
/// boot: the NVMe controller's identify data, its ATA IDENTIFY data, and
/// then the USB device's serial number and product strings, each only for a
/// disk its own identify left unnamed; a disk the NVMe and ATA sources name
/// is never asked of the USB protocol, and neither is a disk its own device
/// path does not lead to a `UsbIo` node, which some firmware's USB
/// controller wedges on. Each read stores its own line before it is issued,
/// so a boot that stops in one leaves it on the USB as the last line stored.
pub(crate) fn disk_identity(
    handle: Handle,
    path: &str,
    bus: &'static str,
) -> (
    Option<String>,
    Option<String>,
    stela_drivers::block::Rotation,
) {
    output::arguments(format_args!("INSTALLER disk id {bus} nvme\n"));
    output::flush_log();
    let nvme = nvme_identify(path).ok();
    output::arguments(format_args!("INSTALLER disk id {bus} disk info\n"));
    output::flush_log();
    let info = disk_info_identify(handle);
    output::arguments(format_args!("INSTALLER disk id {bus} ata pass thru\n"));
    output::flush_log();
    let ata = match info {
        Some(data) => Some(data),
        None => ata_pass_thru_identify(handle).ok(),
    };
    let mut serial = nvme
        .as_deref()
        .and_then(|data| identify_text(data.get(NVME_SERIAL)?))
        .or_else(|| {
            ata.as_deref().and_then(|data| {
                let text = stela_drivers::block::ata_string(data, ATA_SERIAL);
                (!text.is_empty()).then_some(text)
            })
        });
    let mut model = nvme
        .as_deref()
        .and_then(|data| identify_text(data.get(NVME_MODEL)?))
        .or_else(|| {
            ata.as_deref().and_then(|data| {
                let text = stela_drivers::block::ata_string(data, ATA_MODEL);
                (!text.is_empty()).then_some(text)
            })
        });
    // The USB sources are read only for a disk whose own path leads to a
    // `UsbIo` node, each read once.
    if usb_path(handle) {
        serial = serial.or_else(|| {
            output::arguments(format_args!("INSTALLER disk id {bus} usb serial\n"));
            output::flush_log();
            usb_string(handle, |device| device.str_serial_number)
        });
        model = model.or_else(|| {
            output::arguments(format_args!("INSTALLER disk id {bus} usb product\n"));
            output::flush_log();
            usb_string(handle, |device| device.str_product)
        });
    }
    let rotation = ata
        .as_deref()
        .and_then(|data| {
            data.get(2 * ATA_ROTATION..2 * ATA_ROTATION + 2)?
                .first_chunk()
                .copied()
        })
        .map_or(stela_drivers::block::Rotation::Unreported, |word| {
            stela_drivers::block::Rotation::from_nominal(u16::from_le_bytes(word))
        });
    (serial, model, rotation)
}
