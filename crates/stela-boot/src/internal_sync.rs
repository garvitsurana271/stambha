//! Discover, verify, and synchronize Stambha's self-hosted internal `STELA-SYS`
//! FAT32 partition from a USB stick during boot-menu startup without erasing
//! warm translation caches or internal boot logs.

use crate::Result;
use crate::{
    console::{Framebuffer, font},
    file_kind, output,
    ui::{self, Canvas},
};
use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::fmt::Write as _;
use stela_boot_core::{
    internal_sync::{filter_choices_for_internal, stale_packs_to_prune, store_sizes_for_volume},
    options::WIFI_SAVED,
};
use stela_contracts::refuse;
use stela_crypto::{Sha256, digest::Digest};
use stela_engine::translations::translator_id;
use stela_loader::{
    host_firmware::bundle::{self, Bundle},
    mount_interface::{BOOT_LOG_FILE, CHOICES_FILE, DISK_FILE},
};
use stela_runtime::pc::{boot_log::LOG_BYTES, disk_plan};
use uefi::{
    CStr16, CString16, Handle, boot, cstr16,
    fs::{FileSystem, Path},
    proto::{
        device_path::{DevicePath, DevicePathNodeEnum},
        loaded_image::LoadedImage,
        media::{
            file::{Directory, File as _, FileAttribute, FileInfo, FileMode, FileSystemInfo},
            fs::SimpleFileSystem,
        },
    },
};

const LOADER_FILE: &CStr16 = cstr16!("\\EFI\\BOOT\\BOOTX64.EFI");
const OPTIONS_FILE: &CStr16 = cstr16!("\\EFI\\stela\\stela.cfg");
const FIRMWARE_MANIFEST: &CStr16 = cstr16!("\\stela\\firmware\\bundle.json");
const STORE_DIR: &CStr16 = cstr16!("\\stela\\store");
const STORE_CFG: &CStr16 = cstr16!("\\stela\\store\\store.cfg");
const STORE_SPARE: &CStr16 = cstr16!("\\stela\\store\\spare.bin");
const STORE_PIPELINE: &CStr16 = cstr16!("\\stela\\store\\pipeline.bin");
const INTERNAL_LOG_COPY: &CStr16 = cstr16!("\\EFI\\stela\\internal.log");
const CHUNK_BYTES: usize = 4 << 20;

#[repr(align(8))]
struct InfoBuf([u8; 512]);

/// What USB-to-internal action is offered on the startup menu when booted
/// from a USB stick.
#[derive(Clone, Copy)]
pub(crate) enum SyncAction {
    /// No internal `STELA-SYS` partition exists yet: open the free-space picker.
    CreatePartition,
    /// A freshly formatted `STELA-SYS` partition exists without a loader yet.
    Setup(Handle),
    /// An existing `STELA-SYS` partition differs from the USB stick's loader,
    /// configs, firmware bundle, or store layout.
    Update(Handle),
    /// Copy internal `STELA-SYS:\EFI\stela\boot.log` onto the USB stick so
    /// `stambha boot-log` can inspect internal boots.
    CopyLog(Handle),
}

impl SyncAction {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::CreatePartition => "Install internal Stambha",
            Self::Setup(_) => "Setup internal Stambha from USB",
            Self::Update(_) => "Update internal Stambha from USB",
            Self::CopyLog(_) => "Copy internal boot.log to USB",
        }
    }
}

fn device_path(handle: Handle) -> Option<boot::ScopedProtocol<DevicePath>> {
    // SAFETY: read-only protocol lookup while boot services own the handle.
    unsafe {
        boot::open_protocol::<DevicePath>(
            boot::OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            boot::OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()
}

fn is_usb_handle(handle: Handle) -> bool {
    let Some(path) = device_path(handle) else {
        return false;
    };
    path.node_iter().any(|node| {
        matches!(
            node.as_enum(),
            Ok(DevicePathNodeEnum::MessagingUsb(_)
                | DevicePathNodeEnum::MessagingUsbWwid(_)
                | DevicePathNodeEnum::MessagingUsbClass(_))
        )
    })
}

fn boot_device() -> Option<Handle> {
    boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle())
        .ok()
        .and_then(|image| image.device())
}

pub(crate) fn booted_from_usb() -> bool {
    boot_device().is_some_and(is_usb_handle)
}

fn find_stela_sys_handle() -> Option<Handle> {
    let guids = crate::installer::stela_sys_guids();
    if guids.is_empty() {
        return None;
    }
    let started = boot_device();
    for handle in boot::find_handles::<SimpleFileSystem>().ok()? {
        if Some(handle) == started || is_usb_handle(handle) {
            continue;
        }
        if crate::engine::translations::partition(handle).is_some_and(|guid| guids.contains(&guid))
        {
            return Some(handle);
        }
    }
    None
}

fn volume_bytes(protocol: &mut SimpleFileSystem) -> u64 {
    let Ok(mut root) = protocol.open_volume() else {
        return disk_plan::STELA_SYS_DEFAULT_BYTES;
    };
    let mut buf = InfoBuf([0; 512]);
    root.get_info::<FileSystemInfo>(&mut buf.0)
        .map(|info| info.volume_size())
        .unwrap_or(disk_plan::STELA_SYS_DEFAULT_BYTES)
}

fn open_fs(handle: Handle) -> Option<(FileSystem, u64)> {
    let mut protocol = boot::open_protocol_exclusive::<SimpleFileSystem>(handle).ok()?;
    let bytes = volume_bytes(&mut protocol);
    Some((FileSystem::new(protocol), bytes))
}

fn hash_file(fs: &mut FileSystem, path: &CStr16) -> Option<[u8; 32]> {
    let bytes = fs.read(Path::new(path)).ok()?;
    Some(Sha256::digest(&bytes).into())
}

fn path16(text: &str) -> Result<CString16> {
    let slashed = text.replace('/', "\\");
    let rooted = if slashed.starts_with('\\') {
        slashed
    } else {
        format!("\\{slashed}")
    };
    CString16::try_from(rooted.as_str()).map_err(|_| refuse!("path is not UCS-2"))
}

fn filtered_usb_choices(usb: &mut FileSystem) -> Option<Vec<u8>> {
    let path = path16(CHOICES_FILE).ok()?;
    let raw = usb.read(Path::new(&path)).ok()?;
    let text = core::str::from_utf8(&raw).ok()?;
    filter_choices_for_internal(text).map(String::into_bytes)
}

fn usb_data_handle(usb: &mut FileSystem, internal: Option<Handle>) -> Option<Handle> {
    if matches!(usb.try_exists(Path::new(FIRMWARE_MANIFEST)), Ok(true)) {
        return None;
    }
    let started = boot_device();
    for handle in boot::find_handles::<SimpleFileSystem>().ok()? {
        if Some(handle) == started || Some(handle) == internal || !is_usb_handle(handle) {
            continue;
        }
        let Ok(protocol) = boot::open_protocol_exclusive::<SimpleFileSystem>(handle) else {
            continue;
        };
        let mut candidate = FileSystem::new(protocol);
        if matches!(candidate.try_exists(Path::new(FIRMWARE_MANIFEST)), Ok(true)) {
            return Some(handle);
        }
    }
    None
}

fn needs_config_or_binary_update(
    usb: &mut FileSystem,
    usb_data: Option<Handle>,
    dst: &mut FileSystem,
    dst_bytes: u64,
) -> bool {
    if hash_file(usb, LOADER_FILE) != hash_file(dst, LOADER_FILE) {
        return true;
    }
    if hash_file(usb, OPTIONS_FILE) != hash_file(dst, OPTIONS_FILE) {
        return true;
    }
    if let Some(filtered) = filtered_usb_choices(usb) {
        let expected: [u8; 32] = Sha256::digest(&filtered).into();
        let path = path16(CHOICES_FILE).expect("static path");
        if hash_file(dst, &path) != Some(expected) {
            return true;
        }
    }
    for rel in [DISK_FILE, WIFI_SAVED] {
        let Ok(path) = path16(rel) else { continue };
        if let Some(usb_hash) = hash_file(usb, &path)
            && hash_file(dst, &path) != Some(usb_hash)
        {
            return true;
        }
    }
    let usb_manifest = match usb_data {
        Some(handle) => {
            open_fs(handle).and_then(|(mut fs, _)| hash_file(&mut fs, FIRMWARE_MANIFEST))
        }
        None => hash_file(usb, FIRMWARE_MANIFEST),
    };
    if let Some(manifest_hash) = usb_manifest
        && hash_file(dst, FIRMWARE_MANIFEST) != Some(manifest_hash)
    {
        return true;
    }
    if let Some((pack_bytes, pipeline_bytes)) = store_sizes_for_volume(dst_bytes) {
        let expected_cfg = format!("bytes {pack_bytes}\n");
        let cfg_matches = dst
            .read(Path::new(STORE_CFG))
            .ok()
            .is_some_and(|raw| raw == expected_cfg.as_bytes());
        let spare_ok = dst
            .metadata(Path::new(STORE_SPARE))
            .ok()
            .is_some_and(|info| info.file_size() >= pack_bytes);
        let pipe_ok = dst
            .metadata(Path::new(STORE_PIPELINE))
            .ok()
            .is_some_and(|info| info.file_size() >= pipeline_bytes);
        if !cfg_matches || !spare_ok || !pipe_ok {
            return true;
        }
    }
    false
}

/// Detect which USB-to-internal actions should be offered when booted from USB.
pub(crate) fn detect(usb: &mut FileSystem) -> Vec<SyncAction> {
    let mut actions = Vec::new();
    if !booted_from_usb() {
        return actions;
    }
    let Some(handle) = find_stela_sys_handle() else {
        actions.push(SyncAction::CreatePartition);
        return actions;
    };
    let usb_data = usb_data_handle(usb, Some(handle));
    let Some((mut dst, dst_bytes)) = open_fs(handle) else {
        return actions;
    };
    if !matches!(dst.try_exists(Path::new(LOADER_FILE)), Ok(true)) {
        actions.push(SyncAction::Setup(handle));
    } else if needs_config_or_binary_update(usb, usb_data, &mut dst, dst_bytes) {
        actions.push(SyncAction::Update(handle));
    }
    if let Ok(log_path) = path16(BOOT_LOG_FILE)
        && matches!(dst.try_exists(Path::new(&log_path)), Ok(true))
    {
        actions.push(SyncAction::CopyLog(handle));
    }
    actions
}

/// Copy `STELA-SYS:\EFI\stela\boot.log` onto the USB stick at
/// `\EFI\stela\internal.log` with SHA-256 read-back verification.
pub(crate) fn copy_internal_log(usb: &mut FileSystem, handle: Handle) -> Result<()> {
    draw_status(
        "Copying internal boot.log to USB",
        "Reading STELA-SYS:\\EFI\\stela\\boot.log",
    );
    let (mut src, _) = open_fs(handle).ok_or(refuse!("cannot open internal STELA-SYS"))?;
    let src_path = path16(BOOT_LOG_FILE)?;
    let bytes = src
        .read(Path::new(&src_path))
        .map_err(|_| refuse!("cannot read internal \\EFI\\stela\\boot.log"))?;
    drop(src);
    draw_status(
        "Copying internal boot.log to USB",
        &format!(
            "Writing \\EFI\\stela\\internal.log ({} KiB)",
            bytes.len() >> 10
        ),
    );
    write_verified(usb, INTERNAL_LOG_COPY, &bytes)?;
    output::arguments(format_args!(
        "INTERNAL SYNC copied \\EFI\\stela\\boot.log -> USB \\EFI\\stela\\internal.log ({} bytes)\n",
        bytes.len()
    ));
    Ok(())
}

fn ensure_parent(fs: &mut FileSystem, path: &CStr16) -> Result<()> {
    if let Some(parent) = Path::new(path).parent()
        && !parent.to_cstr16().is_empty()
    {
        fs.create_dir_all(parent)
            .map_err(|_| refuse!("cannot create directory on internal STELA-SYS"))?;
    }
    Ok(())
}

fn write_verified(fs: &mut FileSystem, path: &CStr16, bytes: &[u8]) -> Result<()> {
    ensure_parent(fs, path)?;
    fs.write(Path::new(path), bytes)
        .map_err(|_| refuse!("cannot write file to internal STELA-SYS"))?;
    let read_back = fs
        .read(Path::new(path))
        .map_err(|_| refuse!("cannot read back file on internal STELA-SYS"))?;
    if Sha256::digest(&read_back) != Sha256::digest(bytes) {
        return Err(refuse!("read-back digest mismatch on internal STELA-SYS"));
    }
    Ok(())
}

fn stream_zeroes(handle: Handle, rel: &CStr16, target_bytes: u64, message: &str) -> Result<()> {
    let mut protocol = boot::open_protocol_exclusive::<SimpleFileSystem>(handle)
        .map_err(|_| refuse!("cannot reopen internal STELA-SYS for preallocation"))?;
    let mut root = protocol
        .open_volume()
        .map_err(|_| refuse!("cannot open internal STELA-SYS root"))?;
    let existing = root
        .open(rel, FileMode::Read, FileAttribute::empty())
        .ok()
        .and_then(|h| file_kind::regular(h).ok())
        .and_then(|mut f| f.get_boxed_info::<FileInfo>().ok().map(|i| i.file_size()))
        .unwrap_or(0);
    if existing >= target_bytes {
        return Ok(());
    }
    let handle = root
        .open(rel, FileMode::CreateReadWrite, FileAttribute::empty())
        .map_err(|_| refuse!("cannot create store file on internal STELA-SYS"))?;
    let mut file =
        file_kind::regular(handle).map_err(|_| refuse!("store target is not a regular file"))?;
    if existing > 0 {
        let _ = file.set_position(existing);
    }
    let zeroes = vec![0u8; CHUNK_BYTES];
    let mut written = existing;
    while written < target_bytes {
        let chunk = ((target_bytes - written) as usize).min(CHUNK_BYTES);
        file.write(&zeroes[..chunk])
            .map_err(|_| refuse!("error writing store file on internal STELA-SYS"))?;
        written += chunk as u64;
        if written % (256 << 20) == 0 || written == target_bytes {
            draw_status(
                message,
                &format!("{} / {} MiB", written >> 20, target_bytes >> 20),
            );
        }
    }
    let _ = file.flush();
    let final_size = file
        .get_boxed_info::<FileInfo>()
        .map(|i| i.file_size())
        .unwrap_or(0);
    if final_size < target_bytes {
        return Err(refuse!(
            "preallocated internal file is shorter than expected"
        ));
    }
    Ok(())
}

fn active_pack_name() -> String {
    let digest = translator_id();
    let mut hex = String::with_capacity(8);
    for byte in &digest.0[..4] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{hex}.pak")
}

fn time_rank(info: &FileInfo) -> u64 {
    let t = info.modification_time();
    ((t.year() as u64) << 40)
        | ((t.month() as u64) << 32)
        | ((t.day() as u64) << 24)
        | ((t.hour() as u64) << 16)
        | ((t.minute() as u64) << 8)
        | (t.second() as u64)
}

fn copy_initial_pack_if_empty(
    src_data: Option<Handle>,
    dst_handle: Handle,
    active_name: &str,
    pack_bytes: u64,
) -> Result<()> {
    let Some(src_handle) = src_data else {
        return Ok(());
    };
    let dst_pack_rel = path16(&format!("\\stela\\store\\{active_name}"))?;
    let has_any_pak = {
        let (mut dst, _) = open_fs(dst_handle).ok_or(refuse!("cannot open internal STELA-SYS"))?;
        dst.read_dir(Path::new(STORE_DIR))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .any(|info| {
                let name = info.file_name().to_string();
                name.to_ascii_lowercase().ends_with(".pak")
            })
    };
    if has_any_pak {
        return Ok(());
    }
    let mut p = boot::open_protocol_exclusive::<SimpleFileSystem>(src_handle)
        .map_err(|_| refuse!("cannot open USB data partition"))?;
    let mut r = p
        .open_volume()
        .map_err(|_| refuse!("cannot open USB data root"))?;
    if let Err(err) = copy_regular_file_if_present(&mut r, &dst_pack_rel, dst_handle, pack_bytes) {
        if let Some((mut dst, _)) = open_fs(dst_handle) {
            let _ = dst.remove_file(Path::new(&dst_pack_rel));
        }
        return Err(err);
    }
    Ok(())
}

fn copy_regular_file_if_present(
    src_root: &mut Directory,
    rel: &CStr16,
    dst_handle: Handle,
    max_bytes: u64,
) -> Result<bool> {
    let Ok(handle) = src_root.open(rel, FileMode::Read, FileAttribute::empty()) else {
        return Ok(false);
    };
    let Ok(mut src) = file_kind::regular(handle) else {
        return Ok(false);
    };
    let size = src
        .get_boxed_info::<FileInfo>()
        .map(|i| i.file_size())
        .unwrap_or(0);
    if size == 0 || size > max_bytes {
        return Ok(false);
    }
    let mut dst_proto = boot::open_protocol_exclusive::<SimpleFileSystem>(dst_handle)
        .map_err(|_| refuse!("cannot reopen internal STELA-SYS"))?;
    let mut dst_root = dst_proto
        .open_volume()
        .map_err(|_| refuse!("cannot open internal STELA-SYS root"))?;
    let dst_file_handle = dst_root
        .open(rel, FileMode::CreateReadWrite, FileAttribute::empty())
        .map_err(|_| refuse!("cannot create warm pack on internal STELA-SYS"))?;
    let mut dst = file_kind::regular(dst_file_handle)
        .map_err(|_| refuse!("internal pack is not a regular file"))?;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut copied = 0u64;
    let mut hasher = Sha256::new();
    while copied < size {
        let want = ((size - copied) as usize).min(CHUNK_BYTES);
        let n = src
            .read(&mut buf[..want])
            .map_err(|_| refuse!("error reading USB pack"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dst.write(&buf[..n])
            .map_err(|_| refuse!("error writing warm pack to NVMe"))?;
        copied += n as u64;
        if copied % (256 << 20) == 0 || copied == size {
            draw_status(
                "Copying warm translation cache to NVMe",
                &format!("{} / {} MiB", copied >> 20, size >> 20),
            );
        }
    }
    let _ = dst.flush();
    if copied != size {
        return Err(refuse!("incomplete USB warm pack copy"));
    }
    let src_digest = hasher.finalize();
    let _ = dst.set_position(0);
    let mut check = Sha256::new();
    let mut checked = 0u64;
    while checked < size {
        let want = ((size - checked) as usize).min(CHUNK_BYTES);
        let n = dst
            .read(&mut buf[..want])
            .map_err(|_| refuse!("error reading back warm pack on NVMe"))?;
        if n == 0 {
            break;
        }
        check.update(&buf[..n]);
        checked += n as u64;
    }
    if checked != size || check.finalize() != src_digest {
        return Err(refuse!(
            "warm pack read-back digest mismatch on internal STELA-SYS"
        ));
    }
    Ok(true)
}

fn draw_status(title: &str, detail: &str) {
    let Some((screen, font)) = Framebuffer::from_firmware().zip(font::console()) else {
        return;
    };
    let mut canvas = Canvas::new(screen, font);
    let (width, height) = canvas.size();
    canvas.fill(0, 0, width, height, ui::BACKGROUND);
    canvas.text_centred(width / 2, height / 2 - 16, title, 1, ui::TEXT);
    canvas.text_centred(width / 2, height / 2 + 16, detail, 1, ui::DIM);
    canvas.show();
}

fn sync_firmware_bundle(
    usb: &mut FileSystem,
    usb_data: Option<Handle>,
    dst: &mut FileSystem,
) -> Result<()> {
    let mut src_fs = usb_data.and_then(|h| open_fs(h).map(|(fs, _)| fs));
    let src = match src_fs.as_mut() {
        Some(fs) => fs,
        None => usb,
    };
    let Ok(manifest_bytes) = src.read(Path::new(FIRMWARE_MANIFEST)) else {
        return Ok(());
    };
    let bundle = Bundle::parse(&manifest_bytes)
        .map_err(|_| refuse!("USB host firmware manifest is invalid"))?;
    let mut copied = 0usize;
    let total = bundle.objects.len() + bundle.notices.len();
    for (rel, expected_sha) in bundle
        .objects
        .iter()
        .map(|o| (o.path, o.sha256))
        .chain(bundle.notices.iter().map(|n| (n.path, n.sha256)))
    {
        let full = path16(&format!("{}/{}", bundle::DIRECTORY, rel))?;
        let matches = dst.read(Path::new(&full)).ok().is_some_and(|existing| {
            let got: [u8; 32] = Sha256::digest(&existing).into();
            got.iter()
                .zip(expected_sha.as_bytes().chunks(2))
                .all(|(b, h)| {
                    core::str::from_utf8(h)
                        .ok()
                        .and_then(|s| u8::from_str_radix(s, 16).ok())
                        == Some(*b)
                })
        });
        if !matches {
            let bytes = src
                .read(Path::new(&full))
                .map_err(|_| refuse!("missing firmware object on USB"))?;
            write_verified(dst, &full, &bytes)?;
        }
        copied += 1;
        if copied % 16 == 0 || copied == total {
            draw_status(
                "Syncing firmware bundle to internal NVMe",
                &format!("{copied} / {total} files"),
            );
        }
    }
    write_verified(dst, FIRMWARE_MANIFEST, &manifest_bytes)?;
    Ok(())
}

/// Synchronize boot loader, configs (without `Install macOS`), firmware
/// bundle, and translation store from USB to internal `STELA-SYS`, pruning
/// stale `.pak` files and preserving `boot.log`.
pub(crate) fn apply(usb: &mut FileSystem, handle: Handle) -> Result<()> {
    let usb_data = usb_data_handle(usb, Some(handle));
    let (mut dst, dst_bytes) = open_fs(handle).ok_or(refuse!("cannot open internal STELA-SYS"))?;

    draw_status("Updating internal Stambha from USB", "Copying BOOTX64.EFI");
    let loader = usb
        .read(Path::new(LOADER_FILE))
        .map_err(|_| refuse!("USB has no \\EFI\\BOOT\\BOOTX64.EFI"))?;
    write_verified(&mut dst, LOADER_FILE, &loader)?;

    draw_status("Updating internal Stambha from USB", "Copying configs");
    let options = usb
        .read(Path::new(OPTIONS_FILE))
        .map_err(|_| refuse!("USB has no \\EFI\\stela\\stela.cfg"))?;
    write_verified(&mut dst, OPTIONS_FILE, &options)?;

    if let Some(filtered) = filtered_usb_choices(usb) {
        let path = path16(CHOICES_FILE)?;
        write_verified(&mut dst, &path, &filtered)?;
    }
    for rel in [DISK_FILE, WIFI_SAVED] {
        let path = path16(rel)?;
        if let Ok(bytes) = usb.read(Path::new(&path)) {
            write_verified(&mut dst, &path, &bytes)?;
        }
    }

    sync_firmware_bundle(usb, usb_data, &mut dst)?;

    // Ensure \EFI\stela\boot.log exists so booting internally records logs,
    // while never overwriting an existing internal boot.log.
    let log_path = path16(BOOT_LOG_FILE)?;
    let needs_log = !matches!(dst.try_exists(Path::new(&log_path)), Ok(true));

    let active_pack = active_pack_name();
    let store_sizes = store_sizes_for_volume(dst_bytes);
    if let Some((pack_bytes, _)) = store_sizes {
        let cfg = format!("bytes {pack_bytes}\n");
        write_verified(&mut dst, STORE_CFG, cfg.as_bytes())?;

        // Prune stale `.pak` files before preallocating/copying so old packs
        // never exhaust the internal partition.
        if let Ok(entries) = dst.read_dir(Path::new(STORE_DIR)) {
            let mut found: Vec<(String, u64)> = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string();
                if name.to_ascii_lowercase().ends_with(".pak") {
                    found.push((name, time_rank(&entry)));
                }
            }
            let refs: Vec<(&str, u64)> = found.iter().map(|(n, r)| (n.as_str(), *r)).collect();
            for stale in stale_packs_to_prune(&refs, Some(&active_pack)) {
                let path = path16(&format!("\\stela\\store\\{stale}"))?;
                let _ = dst.remove_file(Path::new(&path));
                output::arguments(format_args!(
                    "INTERNAL SYNC pruned stale pack \\stela\\store\\{stale}\n"
                ));
            }
        }
    }
    drop(dst);

    if needs_log {
        stream_zeroes(
            handle,
            &log_path,
            LOG_BYTES,
            "Initializing internal boot.log",
        )?;
    }
    if let Some((pack_bytes, pipeline_bytes)) = store_sizes {
        copy_initial_pack_if_empty(usb_data, handle, &active_pack, pack_bytes)?;
        stream_zeroes(
            handle,
            STORE_PIPELINE,
            pipeline_bytes,
            "Preparing internal pipeline cache",
        )?;
        stream_zeroes(
            handle,
            STORE_SPARE,
            pack_bytes,
            "Preparing internal translation spare",
        )?;
    }
    output::arguments(format_args!(
        "INTERNAL SYNC complete: STELA-SYS updated from USB ({} MiB partition)\n",
        dst_bytes >> 20
    ));
    Ok(())
}
