//! Install macOS's disk picker, before boot services end: full-screen pages
//! on the firmware's framebuffer where the user chooses the PC disk macOS
//! is installed on and the space it takes, as a Linux installer's
//! partitioner does. Each disk shows its partitions as a bar; macOS can
//! take free space beside them or a Stela partition already there, and the
//! new partition's size is set. No partition is deleted and no disk erased:
//! this build has no key for either.
//!
//! The picker writes nothing to any disk: it reads the disks through the
//! firmware and, when the last page confirms a choice, makes a plan of the
//! change (`pc::disk_plan`), or of a check of it that writes nothing
//! (Check only, `disk_plan::Mode::Check`). Stela's own drivers make that
//! change after the firmware has exited, before the engine looks the
//! partition up: the disk's GPT gains the partition (the Stela Apple region
//! type, `payload::gpt`), which holds the Mac's internal SSD and, in its
//! tail, the machine state (`pc::machine_state`); its first MiB and that
//! tail are zeroed, so the restore and the NOR start blank. The caller
//! records the choice (`mount_interface::DISK_FILE`), but not a check's,
//! and hands the plan on. A boot that stops before the plan is applied
//! leaves the disk as it was.
//!
//! Disks are listed as the engine finds them after boot (`pc::storage`): by
//! serial number, or, for a disk the firmware reports no serial for, by its
//! GPT's disk GUID (`storage::DiskKey`), so one with neither cannot be
//! chosen, and the USB Stela started from is left out. Filesystems are
//! never resized, and another system's space is never taken: free space is
//! made in that system, as Windows' Disk Management shrinks a volume.
use crate::Refusal;
use crate::Result;
use crate::{
    choice::{self, Press, Wait},
    console::{Framebuffer, font},
    output,
    payload::{Aligned, device_path, disk_identity, serial_sources},
    ui::{self, Canvas},
};
use alloc::string::ToString;
use alloc::{format, string::String, vec, vec::Vec};
use stela_boot_core::screen::{disk_size as size, window};
use stela_boot_core::{chosen_disk, disk_speed};
use stela_contracts::refuse;
use stela_crypto::Sha256;
use stela_crypto::digest::Digest;
use uefi::{
    Handle,
    boot::{self, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol},
    proto::{loaded_image::LoadedImage, media::block::BlockIO},
};
use {
    stela_formats::payload::gpt, stela_formats::payload::gpt::Found,
    stela_formats::payload::gpt::Guid, stela_formats::payload::gpt::Role,
    stela_formats::payload::gpt::Table, stela_runtime::pc::disk_plan,
    stela_runtime::pc::disk_plan::Plan, stela_runtime::pc::machine_state,
    stela_runtime::pc::storage,
};

const MIB: u64 = 1 << 20;
const GB: u64 = 1_000_000_000;
/// The least partition macOS is given, which a plan of less is refused for.
const MIN_BYTES: u64 = disk_plan::MIN_BYTES;
const _: () = assert!(MIN_BYTES == gpt::DEFAULT_MIN_APPLE_BYTES + machine_state::MINIMUM_BYTES);
/// The messages name the system's minimum, in decimal GB as disks are sold.
const _: () = assert!(gpt::DEFAULT_MIN_APPLE_BYTES == 60 * GB);
/// The new partition's GPT name, which partitions made before the rename
/// carry too, so it stays as it was (`disk_writes` writes the same).
const NAME: &str = "Stela macOS";
/// What the picker calls a macOS partition.
const LABEL: &str = "Stambha macOS";

/// One disk of this PC.
struct Disk {
    io: ScopedProtocol<BlockIO>,
    media: u32,
    geometry: gpt::Disk,
    serial: Option<String>,
    model: String,
    bus: &'static str,
    /// Its GPT; `None` on a blank disk or one with another scheme.
    table: Option<Table>,
    /// The blocks its GPT's headers give partitions, `first` to `end`;
    /// `None` without a table. Another tool may give fewer than the
    /// geometry's: Linux's fdisk starts them at 1 MiB.
    usable: Option<(u64, u64)>,
    /// Data without a GPT, which only erasing the disk replaces.
    foreign: bool,
    /// Why it cannot take macOS, when it cannot.
    refusal: Option<&'static str>,
    /// Its nominal rotation rate, as it reports it.
    rotation: stela_drivers::block::Rotation,
    /// How fast it answered reads, once the picker measured it.
    speed: Option<disk_speed::Speed>,
    /// Why macOS may run too slowly on it, which does not refuse it
    /// (`disk_speed::caution`).
    caution: Option<String>,
}

impl Disk {
    fn bytes(&self) -> u64 {
        self.geometry
            .blocks
            .saturating_mul(self.geometry.block_bytes)
    }

    /// A MiB in blocks, at least one; one on a disk that reports no block
    /// size, which the picker refuses (`chosen_disk::size_refusal`).
    fn mib_blocks(&self) -> u64 {
        MIB.checked_div(self.geometry.block_bytes)
            .unwrap_or(1)
            .max(1)
    }

    /// The disk as the picker judges it, `controller` why Stela's drivers
    /// cannot reach it.
    fn candidate(&self, controller: Option<&'static str>) -> chosen_disk::Candidate<'_> {
        chosen_disk::Candidate {
            serial: self.serial.as_deref(),
            disk_guid: self.table.as_ref().map(|table| table.disk_guid),
            bytes: self.bytes(),
            size: chosen_disk::size_refusal(self.geometry),
            controller,
        }
    }

    /// What the plan and the USB's record name it by
    /// (`chosen_disk::disk_key`): its serial, or its GPT's disk GUID.
    fn key(&self) -> Option<String> {
        self.candidate(None).key()
    }

    fn partition(&self, index: usize) -> &gpt::Partition {
        &self
            .table
            .as_ref()
            .expect("a partition is in the table")
            .partitions[index]
    }

    fn read(&mut self, lba: u64, blocks: u64) -> Result<Vec<u8>> {
        let mut buffer = Aligned::new((blocks * self.geometry.block_bytes) as usize);
        self.io
            .read_blocks(self.media, lba, buffer.bytes())
            .map_err(|_| refuse!("the disk cannot be read"))?;
        Ok(buffer.bytes().to_vec())
    }

    /// How fast the disk answers reads (`disk_speed::measure`): read only,
    /// about 1.5 s at most unless one read takes longer. `None` before the
    /// counter's rate is known or when a read fails.
    fn measure(&mut self) -> Option<disk_speed::Speed> {
        let per_micro = output::counter_hz() / 1_000_000;
        if per_micro == 0 {
            return None;
        }
        let block_bytes = self.geometry.block_bytes;
        let mut buffer = Aligned::new(disk_speed::SEQUENTIAL_BYTES as usize);
        let (io, media) = (&mut self.io, self.media);
        disk_speed::measure(
            self.geometry.blocks,
            block_bytes,
            output::now(),
            |lba, blocks| {
                let bytes = usize::try_from(blocks * block_bytes).unwrap_or(usize::MAX);
                buffer
                    .bytes()
                    .get_mut(..bytes)
                    .is_some_and(|part| io.read_blocks(media, lba, part).is_ok())
            },
            || output::now() / per_micro,
        )
    }

    /// The disk's partition table blocks at both its ends as they are now
    /// (`disk_plan::Ends`), which Stela's own driver must read too before
    /// the plan writes anything.
    fn ends(&mut self) -> Result<disk_plan::Ends> {
        let [head, tail] = disk_plan::Ends::spans(self.geometry)
            .ok_or(refuse!("the disk is too small for a partition table"))?;
        Ok(disk_plan::Ends {
            head: self.read(head.lba, head.blocks)?,
            tail: self.read(tail.lba, tail.blocks)?,
        })
    }

    /// The blocks the disk's GPT headers give partitions, `first` to `end`,
    /// from the primary's, or the backup's when the primary does not parse;
    /// `None` when neither does.
    fn header_usable(&mut self) -> Option<(u64, u64)> {
        let last = self.geometry.blocks.checked_sub(1)?;
        [1, last].into_iter().find_map(|lba| {
            let block = self.read(lba, 1).ok()?;
            let info = gpt::parse_header(self.geometry, lba, &block).ok()??;
            Some((info.first_usable, info.last_usable.checked_add(1)?))
        })
    }

    /// GUIDs for a new partition or table on this disk.
    fn entropy(&self) -> impl FnMut() -> Guid + use<> {
        let serial = self.key().unwrap_or_default();
        let mut seed = 0u64;
        move || {
            seed += 1;
            // SAFETY: RDTSC only reads the time-stamp counter.
            let time = unsafe { core::arch::x86_64::_rdtsc() };
            let digest = Sha256::new()
                .chain_update(serial.as_bytes())
                .chain_update(time.to_le_bytes())
                .chain_update(seed.to_le_bytes())
                .finalize();
            Guid::from_entropy(digest[..16].try_into().expect("16 bytes"))
        }
    }
}

/// What a stretch of a disk holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Content {
    /// Partition `n` of the disk's table.
    Partition(usize),
    Free,
    /// Data of another partition scheme.
    Foreign,
}

/// A stretch of a disk, in blocks from `first` to before `end`.
#[derive(Clone, Copy)]
struct Segment {
    first: u64,
    end: u64,
    content: Content,
}

/// Where macOS goes.
#[derive(Clone, Copy)]
enum Place {
    /// Free space from `first` to before `end`, aligned to MiB.
    Free { first: u64, end: u64 },
    /// A Stela partition already there.
    Reuse(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Disks,
    Partitions,
    Size,
    Confirm,
}

/// What a key press leads to.
enum Step {
    Stay,
    Leave,
    /// The last page confirmed the choice, to install or only to check.
    Confirm(disk_plan::Mode),
}

/// The confirmation's buttons, left to right.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    /// Check only: Stela's own driver reads the disk and checks the plan,
    /// and the boot stops having written nothing.
    Check,
    Back,
    Install,
}

struct Picker {
    disks: Vec<Disk>,
    page: Page,
    disk: usize,
    /// The highlighted row of the partitions page.
    row: usize,
    place: Option<Place>,
    /// The new partition's size.
    size: u64,
    /// The confirmation's button with the focus.
    focus: Focus,
    notice: Option<Refusal>,
}

/// Choose the partition macOS is installed on; the plan that makes it, new
/// if need be, and blank. `None` when the user leaves, or without a
/// framebuffer or keyboard to choose with.
pub fn choose() -> Option<Plan> {
    let Some((screen, font)) = Framebuffer::from_firmware().zip(font::console()) else {
        output::arguments(format_args!(
            "INSTALLER refused: no framebuffer to draw on\n"
        ));
        return None;
    };
    let mut canvas = Canvas::new(screen, font);
    let mut disks = disks();
    // Each disk that can be chosen answers a second or two of reads, so
    // the list can say which are too slow for macOS to start on.
    if disks.iter().any(|disk| disk.refusal.is_none()) {
        let (width, height) = canvas.size();
        canvas.backdrop();
        canvas.text_centred(
            width / 2,
            height / 2,
            "Checking the disks' speed",
            1,
            ui::DIM,
        );
        canvas.show();
    }
    for disk in disks.iter_mut().filter(|disk| disk.refusal.is_none()) {
        disk.speed = disk.measure();
        disk.caution = disk_speed::caution(disk.rotation, disk.speed);
    }
    let mut picker = Picker {
        disks,
        page: Page::Disks,
        disk: 0,
        row: 0,
        place: None,
        size: 0,
        focus: Focus::Back,
        notice: None,
    };
    for disk in &picker.disks {
        // `named_by`: what Stela's drivers find the disk by once the
        // firmware has exited, its serial or its GPT's disk GUID.
        output::arguments(format_args!(
            "INSTALLER disk {} {} serial={} bytes={} rotation={} random_us={} \
             sequential_kib_s={} table={} refusal={:?} named_by={}\n",
            disk.bus,
            disk.model,
            stela_contracts::masked::Tail(disk.serial.as_deref().unwrap_or_default()),
            disk.bytes(),
            disk.rotation,
            disk.speed.map_or(0, |speed| speed.random_us),
            disk.speed.map_or(0, |speed| speed.sequential_kib_s),
            disk.table.as_ref().map_or(0, |t| t.partitions.len()),
            disk.refusal,
            disk.candidate(None).named_by()
        ));
    }
    loop {
        picker.draw(&mut canvas);
        canvas.show();
        let press = match choice::key(None) {
            Wait::Key(press) => press,
            Wait::NoInput => return None,
            Wait::Nothing | Wait::Timeout => continue,
        };
        picker.notice = None;
        match picker.press(press) {
            Step::Stay => {}
            Step::Leave => return None,
            Step::Confirm(mode) => match picker.plan(mode) {
                Ok(plan) => return Some(plan),
                Err(error) => {
                    output::arguments(format_args!("INSTALLER plan refused: {error}\n"));
                    picker.notice = Some(error);
                }
            },
        }
    }
}

impl Picker {
    fn chosen(&self) -> &Disk {
        &self.disks[self.disk]
    }

    /// The chosen disk's partitions and free space.
    fn segments(&self) -> Vec<Segment> {
        segments_of(self.chosen())
    }

    /// A free segment's MiB-aligned span.
    fn aligned(&self, segment: Segment) -> (u64, u64) {
        let unit = self.chosen().mib_blocks();
        (
            segment.first.div_ceil(unit) * unit,
            segment.end / unit * unit,
        )
    }

    fn span_bytes(&self, (first, end): (u64, u64)) -> u64 {
        end.saturating_sub(first) * self.chosen().geometry.block_bytes
    }

    fn open_disk(&mut self) {
        self.place = None;
        self.page = Page::Partitions;
        let segments = self.segments();
        // The largest free space starts highlighted.
        self.row = (0..segments.len())
            .filter(|&n| segments[n].content == Content::Free)
            .max_by_key(|&n| self.span_bytes(self.aligned(segments[n])))
            .unwrap_or(0);
    }

    fn press(&mut self, press: Press) -> Step {
        match self.page {
            Page::Disks => self.press_disks(press),
            Page::Partitions => self.press_partitions(press),
            Page::Size => self.press_size(press),
            Page::Confirm => self.press_confirm(press),
        }
    }

    fn press_disks(&mut self, press: Press) -> Step {
        let count = self.disks.len();
        match press {
            Press::Escape => return Step::Leave,
            Press::Up if count > 0 => self.disk = (self.disk + count - 1) % count,
            Press::Down if count > 0 => self.disk = (self.disk + 1) % count,
            Press::Enter if count > 0 => match self.chosen().refusal {
                Some(refusal) => self.notice = Some(refusal.into()),
                None => self.open_disk(),
            },
            _ => {}
        }
        Step::Stay
    }

    fn press_partitions(&mut self, press: Press) -> Step {
        let segments = self.segments();
        let count = segments.len();
        self.row = self.row.min(count.saturating_sub(1));
        let segment = segments.get(self.row).copied();
        // No key deletes a partition or erases the disk.
        match press {
            Press::Escape => self.page = Page::Disks,
            Press::Up if count > 0 => self.row = (self.row + count - 1) % count,
            Press::Down if count > 0 => self.row = (self.row + 1) % count,
            Press::Enter => match segment {
                Some(Segment {
                    content: Content::Free,
                    ..
                }) if self.chosen().table.is_none() => {
                    self.notice = Some(refuse!(
                        "This disk has no partition table, and this build never writes a new one"
                    ));
                }
                Some(
                    segment @ Segment {
                        content: Content::Free,
                        ..
                    },
                ) => {
                    let (first, end) = self.aligned(segment);
                    let bytes = self.span_bytes((first, end));
                    if bytes < MIN_BYTES {
                        self.notice = Some(refuse!("macOS needs at least 60 GB"));
                    } else {
                        self.place = Some(Place::Free { first, end });
                        self.size = bytes / MIB * MIB;
                        self.page = Page::Size;
                    }
                }
                Some(Segment {
                    content: Content::Partition(n),
                    ..
                }) if self.chosen().partition(n).role() == Some(Role::AppleRegion) => {
                    self.place = Some(Place::Reuse(n));
                    self.focus = Focus::Back;
                    self.page = Page::Confirm;
                }
                Some(Segment {
                    content: Content::Partition(_),
                    ..
                }) => {
                    self.notice = Some(refuse!(
                        "Choose free space: this build never deletes a partition"
                    ));
                }
                Some(Segment {
                    content: Content::Foreign,
                    ..
                }) => {
                    self.notice = Some(refuse!(
                        "This disk has another partition scheme, and this build never erases a disk"
                    ));
                }
                None => {}
            },
            _ => {}
        }
        Step::Stay
    }

    /// The new partition's size limits and step.
    fn size_range(&self) -> (u64, u64, u64) {
        let Some(Place::Free { first, end }) = self.place else {
            return (0, 0, 0);
        };
        let most = self.span_bytes((first, end)) / MIB * MIB;
        // A round step: the power of two GB nearest a 32nd of the range.
        let step = ((most - MIN_BYTES) / 32 / GB).max(1).next_power_of_two() * GB;
        (MIN_BYTES, most, step)
    }

    fn press_size(&mut self, press: Press) -> Step {
        let (least, most, step) = self.size_range();
        match press {
            Press::Escape => self.page = Page::Partitions,
            Press::Left | Press::Down => {
                self.size = self.size.saturating_sub(step).max(least) / MIB * MIB
            }
            Press::Right | Press::Up => self.size = (self.size + step).min(most) / MIB * MIB,
            Press::Home => self.size = least,
            Press::End => self.size = most,
            Press::Enter => {
                self.focus = Focus::Back;
                self.page = Page::Confirm;
            }
            _ => {}
        }
        Step::Stay
    }

    /// Focus starts on Back; Left reaches Check only and Right Install, so
    /// the keys that installed before still do.
    fn press_confirm(&mut self, press: Press) -> Step {
        let back = match self.place {
            Some(Place::Free { .. }) => Page::Size,
            _ => Page::Partitions,
        };
        match press {
            Press::Escape => self.page = back,
            Press::Left => {
                self.focus = match self.focus {
                    Focus::Install => Focus::Back,
                    _ => Focus::Check,
                }
            }
            Press::Right => {
                self.focus = match self.focus {
                    Focus::Check => Focus::Back,
                    _ => Focus::Install,
                }
            }
            Press::Character('\t') => {
                self.focus = match self.focus {
                    Focus::Back => Focus::Install,
                    Focus::Install => Focus::Check,
                    Focus::Check => Focus::Back,
                }
            }
            Press::Enter => match self.focus {
                Focus::Back => self.page = back,
                Focus::Check => return Step::Confirm(disk_plan::Mode::Check),
                Focus::Install => return Step::Confirm(disk_plan::Mode::Install),
            },
            _ => {}
        }
        Step::Stay
    }

    /// The plan of the confirmed change, or of its check. Nothing is
    /// written here.
    fn plan(&mut self, mode: disk_plan::Mode) -> Result<Plan> {
        let place = match self.place.ok_or(refuse!("nothing was chosen"))? {
            Place::Reuse(n) => disk_plan::Place::Reuse(n),
            Place::Free { first, .. } => disk_plan::Place::Free {
                first_lba: first,
                bytes: self.size,
            },
        };
        let disk = &mut self.disks[self.disk];
        let ends = disk.ends()?;
        let key = disk.key().unwrap_or_default();
        let plan = disk_plan::plan(
            &disk_plan::Decision {
                serial: &key,
                geometry: disk.geometry,
                ends: &ends,
                table: disk.table.as_ref(),
                place,
                name: NAME,
                mode,
            },
            &mut disk.entropy(),
        )
        .map_err(|error| refuse!("{error}", %error))?;
        log(&plan, "chosen");
        Ok(plan)
    }
}

/// Log `plan`, which Stela's drivers apply, or only check, after the
/// firmware has exited.
fn log(plan: &Plan, how: &str) {
    output::arguments(format_args!(
        "INSTALLER plan for {}:{} ({how}, {}) first_lba={} blocks={} table_writes={}: nothing is \
         written now; Stambha's drivers {} after the firmware has exited\n",
        stela_contracts::masked::Tail(&plan.serial),
        plan.partition.guid,
        match plan.mode {
            disk_plan::Mode::Install => "install",
            disk_plan::Mode::Check => "check only",
        },
        plan.partition.first_lba,
        plan.partition.blocks,
        plan.table.len(),
        match plan.mode {
            disk_plan::Mode::Install => "write it",
            disk_plan::Mode::Check => "check it and write nothing",
        },
    ));
    let key = storage::DiskKey::of(&plan.serial);
    if matches!(key, storage::DiskKey::DiskGuid(_)) {
        output::arguments(format_args!(
            "INSTALLER the firmware reported no serial number for the chosen disk: Stambha's \
             drivers find it by its {key}, with the size and first blocks read now\n"
        ));
    }
}

/// Open `handle`'s block I/O, without taking it from its driver.
fn block_io(handle: Handle) -> Option<ScopedProtocol<BlockIO>> {
    // SAFETY: the protocol is only read: media, and blocks of whole disks.
    unsafe {
        boot::open_protocol::<BlockIO>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()
}

/// Where the firmware found the disk Stela started from: its controller's
/// PCI address and the path below it (`pci_io::disk_location`).
pub(crate) fn boot_disk_location() -> Option<String> {
    let image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?;
    let device = image.device()?;
    let location = crate::pci_io::disk_location(device)?;
    // The firmware's logical block size: Stela's driver must read the same
    // one, or the stick's GPT is not where it looks.
    Some(match block_io(device) {
        Some(io) => format!("{location} block={}", io.media().block_size()),
        None => location,
    })
}

/// The device path of the whole disk Stela started from.
fn boot_disk() -> Option<String> {
    let image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?;
    let path = device_path(image.device()?)?;
    Some(path.split("/HD(").next()?.into())
}

/// The bus a disk's device path names.
pub(crate) fn bus(path: &str) -> &'static str {
    [
        ("/NVMe(", "NVMe"),
        ("/Sata(", "SATA"),
        ("/USB(", "USB"),
        ("/Scsi(", "SCSI"),
        ("/eMMC(", "eMMC"),
        ("/SD(", "SD card"),
    ]
    .into_iter()
    .find(|(node, _)| path.contains(node))
    .map_or("Disk", |(_, bus)| bus)
}

/// Every writable whole disk of this PC but the one Stela started from.
fn disks() -> Vec<Disk> {
    let started = boot_disk();
    let Ok(handles) = boot::find_handles::<BlockIO>() else {
        return Vec::new();
    };
    let mut disks = Vec::new();
    let mut index = 0;
    for handle in handles {
        let Some(io) = block_io(handle) else {
            continue;
        };
        let media = io.media();
        if media.is_logical_partition() || !media.is_media_present() || media.is_read_only() {
            continue;
        }
        let path = device_path(handle).unwrap_or_default();
        if started.as_deref() == Some(path.as_str()) {
            continue;
        }
        // Stored before the disk's serial, geometry and table reads, so a
        // stop in the walk leaves the disk it was last on in the log.
        index += 1;
        output::arguments(format_args!("INSTALLER disk {index} {} read\n", bus(&path)));
        output::flush_log();
        let geometry = gpt::Disk {
            block_bytes: u64::from(media.block_size()),
            blocks: media.last_block().checked_add(1).unwrap_or(0),
        };
        // The disk's identity reads, each stored before it is issued, so a
        // walk that stops on one leaves the read it stopped in on the USB.
        let (serial, model, rotation) = disk_identity(handle, &path, bus(&path));
        let mut disk = Disk {
            media: media.media_id(),
            io,
            geometry,
            model: model.unwrap_or_else(|| format!("{} disk", bus(&path))),
            bus: bus(&path),
            serial,
            table: None,
            usable: None,
            foreign: false,
            refusal: None,
            rotation,
            speed: None,
            caution: disk_speed::caution(rotation, None),
        };
        // The identity reads are done and stored; a stop in the walk that
        // stores it but not the disk's table line is in the GPT's read.
        output::arguments(format_args!(
            "INSTALLER disk {index} {} table\n",
            bus(&path)
        ));
        output::flush_log();
        let found = gpt::read(geometry, |lba, blocks| {
            disk.read(lba, blocks)
                .map_err(|error| stela_formats::payload::PayloadError::Io(error.to_string()))
        });
        match found {
            Ok(Found::Table { table, .. }) => disk.table = Some(table),
            Ok(Found::Blank | Found::Interrupted) => {}
            Err(_) => disk.foreign = true,
        }
        // What a disk without a serial number offers, which says why, and
        // what names it instead.
        if disk.serial.is_none() {
            output::arguments(format_args!(
                "INSTALLER disk {} without a serial number: {}; {}\n",
                disk.bus,
                serial_sources(handle, &path),
                match disk.table.as_ref() {
                    Some(table) => format!(
                        "named by its {} instead",
                        storage::DiskKey::DiskGuid(table.disk_guid)
                    ),
                    None => String::from("no GPT disk GUID names it either"),
                }
            ));
        }
        output::arguments(format_args!(
            "INSTALLER disk {index} {} refusal\n",
            bus(&path)
        ));
        output::flush_log();
        // Why Stela's own drivers cannot reach the disk, if they cannot.
        disk.refusal = crate::pci_io::disk_controller(handle)
            .and_then(|function| stela_drivers::probe::disk_refusal(&function));
        if disk.table.is_some() {
            disk.usable = disk.header_usable();
        }
        disks.push(disk);
    }
    output::arguments(format_args!("INSTALLER walk {index} disks done\n"));
    output::flush_log();
    // Stela's own drivers must reach each disk, and find it again by a
    // serial number no other listed disk reports, or by a GPT disk GUID no
    // other listed disk holds.
    let candidates: Vec<_> = disks
        .iter()
        .map(|disk| disk.candidate(disk.refusal))
        .collect();
    let refusals: Vec<_> = (0..disks.len())
        .map(|index| chosen_disk::picker_refusal(&candidates, index, MIN_BYTES))
        .collect();
    for (disk, refusal) in disks.iter_mut().zip(refusals) {
        disk.refusal = refusal;
    }
    disks
}

/// Stela's macOS partitions on this PC's disks, each as the record names
/// one (`SERIAL:GUID`, the disk by its serial or its GPT's disk GUID), in
/// the disks' order. A disk the picker refuses is passed over: Stela could
/// not find it again by a serial or disk GUID of its own, or its drivers
/// cannot reach it.
pub fn installed() -> Vec<String> {
    let disks = disks();
    let mut found = Vec::new();
    for disk in &disks {
        let (None, Some(key), Some(table)) = (disk.refusal, disk.key(), disk.table.as_ref()) else {
            continue;
        };
        for partition in &table.partitions {
            if partition.role() == Some(Role::AppleRegion) {
                found.push(format!("{key}:{}", partition.unique_guid));
            }
        }
    }
    found
}

/// A partition type's name and colour.
fn kind(partition: &gpt::Partition) -> (&'static str, u32) {
    if let Some(role) = partition.role() {
        return match role {
            Role::AppleRegion => (LABEL, ui::BLUE),
            Role::Esp => ("EFI System", 0x7d818b),
            role => (role.name(), OTHER),
        };
    }
    const KNOWN: [(&str, &str, u32); 7] = [
        (
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
            "Windows data",
            0x7fb0f2,
        ),
        (
            "E3C9E316-0B5C-4DB8-817D-F92DF00215AE",
            "Microsoft reserved",
            0x5a5e68,
        ),
        (
            "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC",
            "Windows recovery",
            0x9196a1,
        ),
        (
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "Linux filesystem",
            0xf2a660,
        ),
        (
            "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F",
            "Linux swap",
            0xc4773a,
        ),
        (
            "7C3457EF-0000-11AA-AA11-00306543ECAC",
            "Apple APFS",
            0xb8bbc3,
        ),
        (
            "48465300-0000-11AA-AA11-00306543ECAC",
            "Apple HFS+",
            0xa0a4ad,
        ),
    ];
    KNOWN
        .into_iter()
        .find(|(guid, ..)| Guid::parse(guid) == Some(partition.type_guid))
        .map_or(("Other", OTHER), |(_, name, colour)| (name, colour))
}

/// A partition's colour and the data of another scheme's.
const OTHER: u32 = 0x6b6f78;
const ROW: usize = 36;

/// A segment of `disk`: its name, its type when the name is not that, and
/// colour.
fn segment_label(disk: &Disk, segment: Segment) -> (String, &'static str, u32) {
    match segment.content {
        Content::Partition(n) => {
            let partition = disk.partition(n);
            let (kind, colour) = kind(partition);
            match partition.name.trim() {
                "" => (String::from(kind), "", colour),
                name if name == kind => (String::from(kind), "", colour),
                name => (String::from(name), kind, colour),
            }
        }
        Content::Free => (String::from("Free space"), "", ui::LINE),
        Content::Foreign => (String::from("Unknown layout"), "", OTHER),
    }
}

impl Picker {
    fn draw(&self, canvas: &mut Canvas) {
        let (width, height) = canvas.size();
        canvas.backdrop();
        let top = canvas.header() + 16;
        let column = width.saturating_sub(32).min(720);
        let layout = Layout {
            left: (width - column) / 2,
            column,
            top,
            height,
        };
        match self.page {
            Page::Disks => self.draw_disks(canvas, &layout),
            Page::Partitions => self.draw_partitions(canvas, &layout),
            Page::Size => self.draw_size(canvas, &layout),
            Page::Confirm => self.draw_confirm(canvas, &layout),
        }
        if let Some(notice) = &self.notice {
            canvas.text_centred(width / 2, height - 76, &notice.to_string(), 1, ui::WARN);
        }
        let keys: &[(&str, &str)] = match self.page {
            Page::Partitions => &[("Enter", "Install in free space"), ("Esc", "Back")],
            Page::Confirm => &[
                ("Left", "Install check (dry run)"),
                ("Right", "Install"),
                ("Enter", "Choose"),
                ("Esc", "Back"),
            ],
            _ => &[],
        };
        let gap = 24;
        let total: usize = keys
            .iter()
            .map(|(key, label)| canvas.text_width(key, 1) + 8 + canvas.text_width(label, 1))
            .sum::<usize>()
            + gap * keys.len().saturating_sub(1);
        let mut x = width.saturating_sub(total) / 2;
        for (key, label) in keys {
            canvas.text(x, height - 40, key, 1, ui::ORANGE);
            x += canvas.text_width(key, 1) + 8;
            canvas.text(x, height - 40, label, 1, ui::DIM);
            x += canvas.text_width(label, 1) + gap;
        }
    }

    /// The page's title, and its size on the right.
    fn title(&self, canvas: &mut Canvas, layout: &Layout, title: &str, right: &str) {
        canvas.text(layout.left, layout.top, title, 1, ui::TEXT);
        canvas.text_right(layout.left + layout.column, layout.top, right, 1, ui::DIM);
    }

    /// A row raised and marked orange.
    fn selection(canvas: &mut Canvas, x: usize, y: usize, width: usize, height: usize) {
        canvas.panel(x, y, width, height, 8, ui::RAISED);
        canvas.panel(x + 6, y + 9, 3, height.saturating_sub(18), 1, ui::ORANGE);
    }

    fn draw_disks(&self, canvas: &mut Canvas, layout: &Layout) {
        self.title(canvas, layout, "Choose a disk", "");
        if self.disks.is_empty() {
            canvas.text(layout.left, layout.top + 40, "No disk found", 1, ui::DIM);
            return;
        }
        const CARD: usize = 92;
        const GAP: usize = 10;
        let top = layout.top + 36;
        let fits = (layout.height.saturating_sub(top + 96) / (CARD + GAP)).max(1);
        let first = window(self.disk, self.disks.len(), fits);
        for (row, n) in (first..self.disks.len()).take(fits).enumerate() {
            let disk = &self.disks[n];
            let y = top + row * (CARD + GAP);
            if n == self.disk {
                Self::selection(canvas, layout.left, y, layout.column, CARD);
            } else {
                canvas.panel(layout.left, y, layout.column, CARD, 8, ui::CARD);
            }
            let inner = layout.left + 20;
            let right = layout.left + layout.column - 20;
            let colour = if disk.refusal.is_some() {
                ui::DIM
            } else {
                ui::TEXT
            };
            canvas.text(inner, y + 14, &disk.model, 1, colour);
            canvas.text_right(right, y + 14, &size(disk.bytes()), 1, colour);
            let bar = Bar {
                x: inner,
                y: y + 42,
                width: right - inner,
                height: 10,
            };
            let segments = segments_of(disk);
            self.draw_bar(canvas, n, &segments, &bar, None, None);
            match (disk.refusal, &disk.caution) {
                (Some(refusal), _) => canvas.text(inner, y + 64, refusal, 1, ui::ORANGE),
                (None, None) => self.legend(canvas, n, &segments, inner, right, y + 64),
                // The caution takes the line's right end; the legend keeps
                // what fits before it.
                (None, Some(caution)) => {
                    canvas.text_right(right, y + 64, caution, 1, ui::ORANGE);
                    let end = right.saturating_sub(canvas.text_width(caution, 1) + 24);
                    if end > inner {
                        self.legend(canvas, n, &segments, inner, end, y + 64);
                    }
                }
            }
        }
    }

    /// Each partition of disk `n` as a swatch and its name, largest first,
    /// as many as fit between `x` and `right`.
    fn legend(
        &self,
        canvas: &mut Canvas,
        n: usize,
        segments: &[Segment],
        mut x: usize,
        right: usize,
        y: usize,
    ) {
        let disk = &self.disks[n];
        let mut names: Vec<(String, u32, u64)> = segments
            .iter()
            .filter_map(|segment| match segment.content {
                Content::Partition(p) => {
                    let partition = &disk.table.as_ref()?.partitions[p];
                    let (kind, colour) = kind(partition);
                    let name = match partition.name.trim() {
                        "" => kind,
                        name => name,
                    };
                    Some((String::from(name), colour, partition.blocks()))
                }
                Content::Foreign => Some((String::from("Unknown layout"), OTHER, 0)),
                Content::Free => None,
            })
            .collect();
        names.sort_by_key(|(.., blocks)| core::cmp::Reverse(*blocks));
        if names.is_empty() {
            canvas.text(x, y, "Empty", 1, ui::DIM);
        }
        for (index, (name, colour, _)) in names.iter().enumerate() {
            let width = 18 + canvas.text_width(name, 1);
            let more = names.len() - index;
            if x + width + 64 > right && more > 1 {
                canvas.text(x, y, &format!("+{more}"), 1, ui::DIM);
                break;
            }
            canvas.panel(x, y + 3, 10, 10, 3, *colour);
            canvas.text(x + 18, y, name, 1, ui::DIM);
            x += width + 20;
        }
    }

    /// Disk `n`'s `segments` as a bar, `highlight` outlined and `new` (a
    /// span of blocks) drawn as the partition macOS gets.
    fn draw_bar(
        &self,
        canvas: &mut Canvas,
        n: usize,
        segments: &[Segment],
        bar: &Bar,
        highlight: Option<usize>,
        new: Option<(u64, u64)>,
    ) {
        let disk = &self.disks[n];
        let blocks = disk.geometry.blocks.max(1);
        let x_of =
            |lba: u64| bar.x + (u128::from(lba) * bar.width as u128 / u128::from(blocks)) as usize;
        canvas.panel(bar.x, bar.y, bar.width, bar.height, 3, ui::LINE);
        let label = |canvas: &mut Canvas, x: usize, width: usize, name: &str| {
            if bar.height >= 30 && canvas.text_width(name, 1) + 16 < width {
                canvas.text(
                    x + 8,
                    bar.y + (bar.height - 16) / 2,
                    name,
                    1,
                    ui::BACKGROUND,
                );
            }
        };
        for (index, segment) in segments.iter().enumerate() {
            let (x, end) = (x_of(segment.first), x_of(segment.end));
            let width = end.saturating_sub(x).max(2);
            let colour = match segment.content {
                Content::Partition(p) => kind(&disk.table.as_ref().expect("table").partitions[p]).1,
                Content::Foreign => OTHER,
                Content::Free => ui::LINE,
            };
            if highlight == Some(index) {
                canvas.panel(
                    x,
                    bar.y.saturating_sub(3),
                    width,
                    bar.height + 6,
                    4,
                    ui::ORANGE,
                );
                canvas.panel(
                    x + 2,
                    bar.y - 1,
                    width.saturating_sub(4).max(1),
                    bar.height + 2,
                    3,
                    colour,
                );
            } else {
                canvas.fill(
                    x + 1,
                    bar.y,
                    width.saturating_sub(2).max(1),
                    bar.height,
                    colour,
                );
            }
            if segment.content != Content::Free {
                let (name, _, _) = segment_label(disk, *segment);
                label(canvas, x, width, &name);
            }
        }
        if let Some((first, end)) = new {
            let (x, right) = (x_of(first), x_of(end));
            let width = right.saturating_sub(x).max(2);
            canvas.fill(
                x + 1,
                bar.y,
                width.saturating_sub(2).max(1),
                bar.height,
                ui::BLUE,
            );
            label(canvas, x, width, "macOS");
        }
    }

    fn big_bar(&self, layout: &Layout) -> Bar {
        Bar {
            x: layout.left,
            y: layout.top + 36,
            width: layout.column,
            height: 36,
        }
    }

    fn draw_partitions(&self, canvas: &mut Canvas, layout: &Layout) {
        let disk = self.chosen();
        self.title(canvas, layout, &disk.model, &size(disk.bytes()));
        let segments = self.segments();
        let bar = self.big_bar(layout);
        self.draw_bar(canvas, self.disk, &segments, &bar, Some(self.row), None);
        let top = bar.y + bar.height + 24;
        let fits = (layout.height.saturating_sub(top + 120) / ROW).max(1);
        let first = window(self.row, segments.len(), fits);
        for (line, n) in (first..segments.len()).take(fits).enumerate() {
            let segment = segments[n];
            let y = top + line * ROW;
            let selected = n == self.row;
            if selected {
                Self::selection(canvas, layout.left, y, layout.column, ROW - 4);
            }
            let (name, kind, colour) = segment_label(disk, segment);
            let swatch = layout.left + 22;
            canvas.panel(swatch, y + 10, 12, 12, 3, colour);
            // Free space is an outline, not a colour of its own.
            if segment.content == Content::Free {
                let inside = if selected { ui::RAISED } else { ui::BACKGROUND };
                canvas.panel(swatch + 2, y + 12, 8, 8, 2, inside);
            }
            canvas.text(swatch + 24, y + 8, &name, 1, ui::TEXT);
            canvas.text(
                layout.left + layout.column * 11 / 20,
                y + 8,
                kind,
                1,
                ui::DIM,
            );
            let bytes = (segment.end - segment.first) * disk.geometry.block_bytes;
            canvas.text_right(
                layout.left + layout.column - 16,
                y + 8,
                &size(bytes),
                1,
                ui::TEXT,
            );
        }
        let y = top + fits.min(segments.len()) * ROW + 12;
        canvas.text(
            layout.left + 22,
            y,
            "Installs only in free space: never deletes a partition or erases a disk",
            1,
            ui::DIM,
        );
    }

    fn draw_size(&self, canvas: &mut Canvas, layout: &Layout) {
        let disk = self.chosen();
        self.title(canvas, layout, "Size for macOS", &disk.model);
        let bar = self.big_bar(layout);
        let block = disk.geometry.block_bytes;
        let new = match self.place {
            Some(Place::Free { first, .. }) => Some((first, first + self.size / block)),
            _ => None,
        };
        self.draw_bar(canvas, self.disk, &self.segments(), &bar, None, new);
        let (least, most, _) = self.size_range();
        let middle = layout.left + layout.column / 2;
        let y = bar.y + bar.height + 56;
        let shown = size(self.size);
        let half = canvas.text_width(&shown, 2) / 2;
        canvas.text_centred(middle, y, &shown, 2, ui::TEXT);
        canvas.text_right(middle - half - 24, y, "<", 2, ui::ORANGE);
        canvas.text(middle + half + 24, y, ">", 2, ui::ORANGE);
        let limits = format!("{} - {}", size(least), size(most));
        canvas.text_centred(middle, y + 48, &limits, 1, ui::DIM);
    }

    fn draw_confirm(&self, canvas: &mut Canvas, layout: &Layout) {
        // Only a Stela partition chosen again is erased.
        let destructive = matches!(self.place, Some(Place::Reuse(_)));
        let title = if destructive {
            "Erase and install macOS?"
        } else {
            "Install macOS?"
        };
        self.title(canvas, layout, title, "");
        let disk = self.chosen();
        let block = disk.geometry.block_bytes;
        let mut rows: Vec<(&str, String, u32)> = Vec::new();
        // Two disks of one model differ by size or serial number.
        let disk_line = format!("{}, {}", disk.model, size(disk.bytes()));
        rows.push(("Disk", disk_line, ui::TEXT));
        match (&disk.serial, &disk.table) {
            (Some(serial), _) => rows.push(("Serial", serial.clone(), ui::TEXT)),
            // What finds the disk again when it reports no serial.
            (None, Some(table)) => rows.push(("Disk GUID", table.disk_guid.to_string(), ui::TEXT)),
            (None, None) => {}
        }
        if let Some(caution) = &disk.caution {
            rows.push(("Speed", caution.clone(), ui::ORANGE));
        }
        rows.push((
            "macOS",
            match self.place {
                Some(Place::Reuse(n)) => {
                    format!("{}, replaced", size(disk.partition(n).blocks() * block))
                }
                _ => format!("New {} partition", size(self.size)),
            },
            ui::TEXT,
        ));
        let card = 24 + rows.len().min(9) * 28;
        let top = layout.top + 36;
        canvas.panel(layout.left, top, layout.column, card, 8, ui::CARD);
        for (index, (label, value, colour)) in rows.iter().take(9).enumerate() {
            let y = top + 16 + index * 28;
            canvas.text(layout.left + 20, y, label, 1, ui::DIM);
            canvas.text(layout.left + 120, y, value, 1, *colour);
        }
        let buttons = top + card + 32;
        let action = if destructive {
            "Erase and Install"
        } else {
            "Install"
        };
        let right = layout.left + layout.column;
        let action_width = canvas.text_width(action, 1) + 48;
        Self::button(
            canvas,
            right - action_width,
            buttons,
            action_width,
            action,
            self.focus == Focus::Install,
        );
        let back_width = canvas.text_width("Back", 1) + 48;
        Self::button(
            canvas,
            right - action_width - 12 - back_width,
            buttons,
            back_width,
            "Back",
            self.focus == Focus::Back,
        );
        let check = "Install check (dry run)";
        let check_width = canvas.text_width(check, 1) + 48;
        Self::button(
            canvas,
            layout.left,
            buttons,
            check_width,
            check,
            self.focus == Focus::Check,
        );
        canvas.text(
            layout.left,
            buttons + 56,
            "A dry run, changes nothing: it reads the disk and installs nothing",
            1,
            ui::DIM,
        );
    }

    fn button(canvas: &mut Canvas, x: usize, y: usize, width: usize, text: &str, focused: bool) {
        let (background, foreground) = if focused {
            (ui::ORANGE, ui::BACKGROUND)
        } else {
            (ui::RAISED, ui::TEXT)
        };
        canvas.panel(x, y, width, 36, 8, background);
        canvas.text(x + 24, y + 10, text, 1, foreground);
    }
}

/// `disk`'s partitions and the free space of a MiB or more between them;
/// none on a disk that reports no size or is too small for a GPT, which
/// the picker refuses.
fn segments_of(disk: &Disk) -> Vec<Segment> {
    let Some((first, end)) = disk.geometry.usable() else {
        return Vec::new();
    };
    if disk.foreign {
        return vec![Segment {
            first,
            end,
            content: Content::Foreign,
        }];
    }
    // Only the blocks the GPT's own headers give partitions, which may be
    // fewer than the geometry's: the plan's check refuses a partition
    // outside them.
    let (first, end) = disk
        .usable
        .map_or((first, end), |(low, high)| (first.max(low), end.min(high)));
    let mut kept: Vec<(usize, &gpt::Partition)> = match &disk.table {
        Some(table) => table.partitions.iter().enumerate().collect(),
        None => Vec::new(),
    };
    kept.sort_by_key(|(_, p)| p.first_lba);
    let mut segments = Vec::new();
    let mut at = first;
    for (n, partition) in kept {
        if partition.first_lba >= at + disk.mib_blocks() {
            segments.push(Segment {
                first: at,
                end: partition.first_lba,
                content: Content::Free,
            });
        }
        segments.push(Segment {
            first: partition.first_lba,
            end: partition.last_lba + 1,
            content: Content::Partition(n),
        });
        at = at.max(partition.last_lba + 1);
    }
    if end >= at + disk.mib_blocks() {
        segments.push(Segment {
            first: at,
            end,
            content: Content::Free,
        });
    }
    segments
}

struct Layout {
    left: usize,
    column: usize,
    /// The first row under the header.
    top: usize,
    height: usize,
}

struct Bar {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}
