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
//! serial number, so one without a serial cannot be chosen, and the USB
//! Stela started from is left out. Filesystems are never resized, and
//! another system's space is never taken: free space is made in that
//! system, as Windows' Disk Management shrinks a volume.
use crate::Refusal;
use crate::Result;
use crate::{
    choice::{self, Press, Wait},
    console::{Framebuffer, font},
    output,
    payload::{Aligned, device_path, disk_model, disk_rotation, disk_serial, serial_sources},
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
};

const MIB: u64 = 1 << 20;
const GB: u64 = 1_000_000_000;
/// The least partition macOS is given, which a plan of less is refused for.
const MIN_BYTES: u64 = disk_plan::MIN_BYTES;
const _: () = assert!(MIN_BYTES == gpt::DEFAULT_MIN_APPLE_BYTES + machine_state::MINIMUM_BYTES);
/// The messages name the system's minimum, in decimal GB as disks are sold.
const _: () = assert!(gpt::DEFAULT_MIN_APPLE_BYTES == 60 * GB);
/// The new partition's GPT name.
const NAME: &str = "Stela macOS";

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
        let serial = self.serial.clone().unwrap_or_default();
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

/// Which partition flow the picker is preparing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Goal {
    /// Installing macOS (paired automatically with `STELA-SYS` when creating a
    /// new free-space partition and no `STELA-SYS` partition exists yet).
    MacOs,
    /// Creating a standalone `STELA-SYS` FAT32 partition in free space for an
    /// existing macOS installation.
    StelaSys,
}

struct Picker {
    goal: Goal,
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
    choose_for(Goal::MacOs)
}

/// Choose unallocated free space for an internal `STELA-SYS` FAT32 boot and
/// cache partition; `None` when the user leaves, or without a framebuffer or
/// keyboard.
pub fn choose_internal_stela() -> Option<Plan> {
    choose_for(Goal::StelaSys)
}

fn choose_for(goal: Goal) -> Option<Plan> {
    let Some((screen, font)) = Framebuffer::from_firmware().zip(font::console()) else {
        output::arguments(format_args!(
            "INSTALLER refused: no framebuffer to draw on\n"
        ));
        return None;
    };
    let mut canvas = Canvas::new(screen, font);
    let min_bytes = match goal {
        Goal::MacOs => MIN_BYTES,
        Goal::StelaSys => disk_plan::STELA_SYS_MIN_BYTES,
    };
    let mut disks = disks_for(min_bytes, goal);
    // Each disk that can be chosen answers a second or two of reads, so
    // the list can say which are too slow for macOS to start on.
    if disks.iter().any(|disk| disk.refusal.is_none()) {
        let (width, height) = canvas.size();
        canvas.fill(0, 0, width, height, ui::BACKGROUND);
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
        goal,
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
        output::arguments(format_args!(
            "INSTALLER disk {} {} serial={} bytes={} rotation={} random_us={} \
             sequential_kib_s={} table={} refusal={:?}\n",
            disk.bus,
            disk.model,
            stela_contracts::masked::Tail(disk.serial.as_deref().unwrap_or_default()),
            disk.bytes(),
            disk.rotation,
            disk.speed.map_or(0, |speed| speed.random_us),
            disk.speed.map_or(0, |speed| speed.sequential_kib_s),
            disk.table.as_ref().map_or(0, |t| t.partitions.len()),
            disk.refusal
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
                    match self.goal {
                        Goal::StelaSys => {
                            if bytes < disk_plan::STELA_SYS_MIN_BYTES {
                                self.notice = Some(refuse!(
                                    "STELA-SYS needs at least 2 GiB of unallocated space"
                                ));
                            } else {
                                self.place = Some(Place::Free { first, end });
                                let most = bytes / MIB * MIB;
                                self.size = disk_plan::STELA_SYS_DEFAULT_BYTES
                                    .clamp(disk_plan::STELA_SYS_MIN_BYTES, most);
                                self.page = Page::Size;
                            }
                        }
                        Goal::MacOs => {
                            if bytes < MIN_BYTES {
                                self.notice = Some(refuse!("macOS needs at least 60 GB"));
                            } else {
                                self.place = Some(Place::Free { first, end });
                                self.size = bytes / MIB * MIB;
                                self.page = Page::Size;
                            }
                        }
                    }
                }
                Some(Segment {
                    content: Content::Partition(n),
                    ..
                }) if self.goal == Goal::MacOs
                    && self.chosen().partition(n).role() == Some(Role::AppleRegion) =>
                {
                    self.place = Some(Place::Reuse(n));
                    self.focus = Focus::Back;
                    self.page = Page::Confirm;
                }
                Some(Segment {
                    content: Content::Partition(_),
                    ..
                }) => {
                    self.notice = Some(refuse!(
                        "Choose free space: this build never deletes or shrinks a partition"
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
        match self.goal {
            Goal::StelaSys => {
                let least = disk_plan::STELA_SYS_MIN_BYTES;
                let step = if most.saturating_sub(least) < 4 * 1024 * MIB {
                    512 * MIB
                } else {
                    1024 * MIB
                };
                (least, most, step)
            }
            Goal::MacOs => {
                // A round step: the power of two GB nearest a 32nd of the range.
                let step = ((most - MIN_BYTES) / 32 / GB).max(1).next_power_of_two() * GB;
                (MIN_BYTES, most, step)
            }
        }
    }

    fn dual_esp_bytes(&self) -> Option<u64> {
        if self.goal != Goal::MacOs || !matches!(self.place, Some(Place::Free { .. })) {
            return None;
        }
        if has_stela_sys(self.chosen()) {
            return None;
        }
        (self.size >= MIN_BYTES + disk_plan::STELA_SYS_DEFAULT_BYTES)
            .then_some(disk_plan::STELA_SYS_DEFAULT_BYTES)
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
        let dual_esp = self.dual_esp_bytes();
        let chosen_place = self.place.ok_or(refuse!("nothing was chosen"))?;
        let disk = &mut self.disks[self.disk];
        let ends = disk.ends()?;
        let serial = disk.serial.clone().unwrap_or_default();
        let geometry = disk.geometry;
        let volume_serial = u32::from_le_bytes(
            disk.entropy()().0[..4]
                .try_into()
                .expect("4 bytes of guid entropy"),
        );
        let plan = match self.goal {
            Goal::StelaSys => {
                let Place::Free { first, .. } = chosen_place else {
                    return Err(refuse!("STELA-SYS requires unallocated free space"));
                };
                disk_plan::plan_stela_sys(
                    &disk_plan::StelaSysDecision {
                        serial: &serial,
                        geometry,
                        ends: &ends,
                        table: disk.table.as_ref(),
                        first_lba: first,
                        bytes: self.size,
                        volume_serial,
                        mode,
                    },
                    &mut disk.entropy(),
                )
            }
            Goal::MacOs => match (chosen_place, dual_esp) {
                (Place::Free { first, .. }, Some(esp_bytes)) => {
                    let macos_first = first + esp_bytes / geometry.block_bytes;
                    let macos_bytes = self.size - esp_bytes;
                    disk_plan::plan_with_stela_sys(
                        &disk_plan::Decision {
                            serial: &serial,
                            geometry,
                            ends: &ends,
                            table: disk.table.as_ref(),
                            place: disk_plan::Place::Free {
                                first_lba: macos_first,
                                bytes: macos_bytes,
                            },
                            name: NAME,
                            mode,
                        },
                        Some((first, esp_bytes, volume_serial)),
                        &mut disk.entropy(),
                    )
                }
                _ => {
                    let place = match chosen_place {
                        Place::Reuse(n) => disk_plan::Place::Reuse(n),
                        Place::Free { first, .. } => disk_plan::Place::Free {
                            first_lba: first,
                            bytes: self.size,
                        },
                    };
                    disk_plan::plan(
                        &disk_plan::Decision {
                            serial: &serial,
                            geometry,
                            ends: &ends,
                            table: disk.table.as_ref(),
                            place,
                            name: NAME,
                            mode,
                        },
                        &mut disk.entropy(),
                    )
                }
            },
        }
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
         written now; Stela's drivers {} after the firmware has exited\n",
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
fn bus(path: &str) -> &'static str {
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

fn has_stela_sys(disk: &Disk) -> bool {
    disk.table.as_ref().is_some_and(|table| {
        table
            .partitions
            .iter()
            .any(|p| p.role() == Some(Role::Esp) && p.name == disk_plan::STELA_SYS_NAME)
    })
}

/// Every writable whole disk of this PC but the one Stela started from.
fn disks_for(min_bytes: u64, goal: Goal) -> Vec<Disk> {
    let started = boot_disk();
    let Ok(handles) = boot::find_handles::<BlockIO>() else {
        return Vec::new();
    };
    let mut disks = Vec::new();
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
        // As the firmware reports it, which may be no size at all: a UFS
        // logical unit without media reported 0 bytes. Such a disk is
        // listed, refused, and never read as a GPT.
        let geometry = gpt::Disk {
            block_bytes: u64::from(media.block_size()),
            blocks: media.last_block().checked_add(1).unwrap_or(0),
        };
        let serial = disk_serial(handle, &path);
        // What a disk without a serial number offers, which says why.
        if serial.is_none() {
            output::arguments(format_args!(
                "INSTALLER disk {} without a serial number: {}\n",
                bus(&path),
                serial_sources(handle, &path)
            ));
        }
        let rotation = disk_rotation(handle);
        let mut disk = Disk {
            media: media.media_id(),
            io,
            geometry,
            model: disk_model(handle, &path).unwrap_or_else(|| format!("{} disk", bus(&path))),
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
        if geometry.usable().is_some() {
            let found = gpt::read(geometry, |lba, blocks| {
                disk.read(lba, blocks)
                    .map_err(|error| stela_formats::payload::PayloadError::Io(error.to_string()))
            });
            match found {
                Ok(Found::Table { table, .. }) => disk.table = Some(table),
                Ok(Found::Blank | Found::Interrupted) => {}
                Err(_) => disk.foreign = true,
            }
        }
        // Why Stela's own drivers cannot reach the disk, if they cannot.
        disk.refusal = crate::pci_io::disk_controller(handle)
            .and_then(|function| stela_drivers::probe::disk_refusal(&function));
        if disk.table.is_some() {
            disk.usable = disk.header_usable();
        }
        disks.push(disk);
    }
    // Stela's own drivers must reach each disk, and find it again by a
    // serial number no other listed disk reports.
    let candidates: Vec<_> = disks
        .iter()
        .map(|disk| chosen_disk::Candidate {
            serial: disk.serial.as_deref(),
            bytes: disk.bytes(),
            size: chosen_disk::size_refusal(disk.geometry),
            controller: disk.refusal,
        })
        .collect();
    let refusals: Vec<_> = (0..disks.len())
        .map(|index| chosen_disk::picker_refusal(&candidates, index, min_bytes))
        .collect();
    for (disk, refusal) in disks.iter_mut().zip(refusals) {
        disk.refusal = refusal;
        if goal == Goal::StelaSys && disk.refusal.is_none() {
            let has_gap = !disk.foreign
                && disk.table.is_some()
                && segments_of(disk).into_iter().any(|segment| {
                    if segment.content != Content::Free {
                        return false;
                    }
                    let unit = disk.mib_blocks();
                    let first = segment.first.div_ceil(unit) * unit;
                    let end = segment.end / unit * unit;
                    end.saturating_sub(first) * disk.geometry.block_bytes
                        >= disk_plan::STELA_SYS_MIN_BYTES
                });
            if !has_gap {
                disk.refusal = Some("Needs at least 2 GiB of unallocated free space");
            }
        }
    }
    disks
}

/// Stela's macOS partitions on this PC's disks, each as the record names
/// one (`SERIAL:GUID`), in the disks' order. A disk without a serial number
/// of its own is passed over, as is one the picker refuses: Stela could not
/// find it again, or its drivers cannot reach it.
pub fn installed() -> Vec<String> {
    let disks = disks_for(MIN_BYTES, Goal::MacOs);
    let mut found = Vec::new();
    for disk in &disks {
        let (Some(serial), Some(table)) = (disk.serial.as_deref(), disk.table.as_ref()) else {
            continue;
        };
        let alone = disks
            .iter()
            .filter(|other| other.serial.as_deref() == Some(serial))
            .count()
            == 1;
        if !alone
            || disk.refusal.is_some()
            || serial.is_empty()
            || serial.contains(char::is_whitespace)
        {
            continue;
        }
        for partition in &table.partitions {
            if partition.role() == Some(Role::AppleRegion) {
                found.push(format!("{serial}:{}", partition.unique_guid));
            }
        }
    }
    found
}

/// Partition GUIDs (`unique_guid.0`) of every `STELA-SYS` EFI partition found
/// on non-USB disks connected to firmware.
pub(crate) fn stela_sys_guids() -> Vec<[u8; 16]> {
    let mut guids = Vec::new();
    for disk in disks_for(disk_plan::STELA_SYS_MIN_BYTES, Goal::MacOs) {
        if disk.bus == "USB" {
            continue;
        }
        let Some(table) = disk.table.as_ref() else {
            continue;
        };
        for partition in &table.partitions {
            if partition.role() == Some(Role::Esp) && partition.name == disk_plan::STELA_SYS_NAME {
                guids.push(partition.unique_guid.0);
            }
        }
    }
    guids
}

/// A partition type's name and colour.
fn kind(partition: &gpt::Partition) -> (&'static str, u32) {
    if let Some(role) = partition.role() {
        return match role {
            Role::AppleRegion => (NAME, ui::BLUE),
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
        canvas.fill(0, 0, width, height, ui::BACKGROUND);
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
            canvas.text_centred(width / 2, height - 76, &notice.to_string(), 1, ui::ORANGE);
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
        let heading = match self.goal {
            Goal::MacOs => "Size for macOS",
            Goal::StelaSys => "Size for STELA-SYS",
        };
        self.title(canvas, layout, heading, &disk.model);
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
        let destructive = self.goal == Goal::MacOs && matches!(self.place, Some(Place::Reuse(_)));
        let dual_esp = self.dual_esp_bytes();
        let title = match self.goal {
            Goal::StelaSys => "Create internal STELA-SYS?",
            Goal::MacOs if destructive => "Erase and install macOS?",
            Goal::MacOs => "Install macOS?",
        };
        self.title(canvas, layout, title, "");
        let disk = self.chosen();
        let block = disk.geometry.block_bytes;
        let mut rows: Vec<(&str, String, u32)> = Vec::new();
        // Two disks of one model differ by size or serial number.
        let disk_line = format!("{}, {}", disk.model, size(disk.bytes()));
        rows.push(("Disk", disk_line, ui::TEXT));
        if let Some(serial) = &disk.serial {
            rows.push(("Serial", serial.clone(), ui::TEXT));
        }
        if self.goal == Goal::MacOs
            && let Some(caution) = &disk.caution
        {
            rows.push(("Speed", caution.clone(), ui::ORANGE));
        }
        match self.goal {
            Goal::StelaSys => {
                rows.push((
                    "STELA-SYS",
                    format!("New {} FAT32 partition", size(self.size)),
                    ui::TEXT,
                ));
            }
            Goal::MacOs => {
                if let Some(esp_bytes) = dual_esp {
                    rows.push((
                        "STELA-SYS",
                        format!("New {} FAT32 partition", size(esp_bytes)),
                        ui::TEXT,
                    ));
                }
                rows.push((
                    "macOS",
                    match self.place {
                        Some(Place::Reuse(n)) => {
                            format!("{}, replaced", size(disk.partition(n).blocks() * block))
                        }
                        _ => format!("New {} partition", size(self.size - dual_esp.unwrap_or(0))),
                    },
                    ui::TEXT,
                ));
            }
        }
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
