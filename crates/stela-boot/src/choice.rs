//! The startup menu (`stela_loader::mount_interface`): when the boot volume
//! has `choices.cfg`, `stela.efi` shows on the framebuffer, in Stambha's
//! look ([`ui`], `menu_page`), a tile for each entry that can start now,
//! then for the PC firmware's own boot entries (`firmware::entries`), then
//! for the Wi-Fi page, with one highlighted. A macOS entry
//! is left out until a macOS is installed or while Install macOS has not
//! prepared its SSD or the disk it chose is gone (`chosen_disk::Stale`),
//! and Install macOS once it has (`selection::ready`). Left and Right, or Up
//! and Down, move the highlight, Enter starts the highlighted entry, and an
//! entry's key (`1`-`9`, then `a`-`z`) starts it at once; a firmware entry
//! restarts the PC into it.
//! When the first entry, the one `stela.cfg` holds, is the only Mac that
//! can start now and the PC has no other system on its disks, it starts at
//! once unless a key is held or pressed within [`GLANCE`], as a Mac shows
//! its startup options only when asked (`mount_interface::opening`). When
//! there is a choice to make, such as Windows or Linux beside the Mac, a
//! countdown from the file's timeout starts the first entry; any key stops
//! it. A timeout of 0 opens the menu only when a key is already pressed.
//! A file that cannot be read or parsed is reported and
//! `stela.cfg` boots, so a damaged file never stops the default boot. A
//! machine that can only be set up waits at the menu with no countdown and
//! its setup entry highlighted ([`hold`]).
use crate::{
    console::{self, Framebuffer, font},
    firmware::entries::{self, Entry},
    output,
    selection::{self, Readiness},
    status,
    ui::{self, Canvas},
};
use alloc::{format, string::String, vec::Vec};
use core::time::Duration;
use stela_boot_core::{
    chosen_disk::{NotOffered, Picked, RecordState, Stale, pick},
    festive::Snow,
    menu_page,
    options::{System, WIFI_PREFER, wifi_word},
    paint::Area,
    wifi_hardware, wifi_page,
};
use stela_contracts::refuse;
use stela_loader::mount_interface::{
    CHOICES_FILE, CHOSEN_DISK, ChoiceKind, Choices, DISK_FILE, Opening, opening, with_disk,
};
use stela_runtime::pc::{
    disk_plan::{Mode, Plan},
    disk_writes::Pending,
};
use uefi::{
    CString16,
    boot::{self, EventType, TimerTrigger, Tpl},
    fs::{FileSystem, PathBuf},
    proto::console::text::{Key, ScanCode},
};

const TICK: Duration = Duration::from_secs(1);
/// How long a key may still come to open the menu when the first entry
/// starts without one: longer than a held key's repeat and a USB keyboard's
/// polling, short enough not to be a wait.
const GLANCE: Duration = Duration::from_millis(250);
/// Between two steps of the holidays' snow.
const FLURRY: Duration = Duration::from_millis(80);

pub(crate) enum Press {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    Escape,
    Enter,
    Character(char),
    Other,
}

/// What a wait for a key ended with.
pub(crate) enum Wait {
    Key(Press),
    /// The key event fired without a key.
    Nothing,
    Timeout,
    /// The console cannot be waited on.
    NoInput,
}

/// [`key`], with the snow over `canvas` falling a step every [`FLURRY`].
fn key_in_the_snow(timeout: Option<Duration>, snow: &mut Snow, canvas: &mut Canvas) -> Wait {
    let steps = timeout.map(|timeout| timeout.as_millis() / FLURRY.as_millis());
    let mut step = 0;
    loop {
        match key(Some(FLURRY)) {
            Wait::Timeout => step += 1,
            ended => return ended,
        }
        if steps.is_some_and(|steps| step >= steps) {
            return Wait::Timeout;
        }
        snow.fall(canvas);
        canvas.show_pixels(snow.touched());
    }
}

/// The next key, waiting up to `timeout` (forever with `None`).
pub(crate) fn key(timeout: Option<Duration>) -> Wait {
    let Ok(keys) = uefi::system::with_stdin(|input| input.wait_for_key_event()) else {
        return Wait::NoInput;
    };
    let timer = match timeout {
        Some(duration) => {
            // SAFETY: a plain timer event without a notification function.
            let Ok(timer) =
                (unsafe { boot::create_event(EventType::TIMER, Tpl::APPLICATION, None, None) })
            else {
                return Wait::NoInput;
            };
            if boot::set_timer(&timer, TimerTrigger::Relative(duration)).is_err() {
                let _ = boot::close_event(timer);
                return Wait::NoInput;
            }
            Some(timer)
        }
        None => None,
    };
    let mut events = Vec::from([keys]);
    // SAFETY: the copy is only waited on and closed once, below.
    events.extend(timer.as_ref().map(|t| unsafe { t.unsafe_clone() }));
    let signaled = boot::wait_for_event(&events).ok();
    if let Some(timer) = timer {
        let _ = boot::close_event(timer);
    }
    match signaled {
        Some(0) => pressed().map_or(Wait::Nothing, Wait::Key),
        Some(_) => Wait::Timeout,
        None => Wait::NoInput,
    }
}

/// A key already waiting, without waiting.
fn pressed() -> Option<Press> {
    Some(
        match uefi::system::with_stdin(|input| input.read_key()).ok()?? {
            Key::Printable(character) => match char::from(character) {
                '\r' | '\n' => Press::Enter,
                character => Press::Character(character),
            },
            Key::Special(ScanCode::UP) => Press::Up,
            Key::Special(ScanCode::DOWN) => Press::Down,
            Key::Special(ScanCode::LEFT) => Press::Left,
            Key::Special(ScanCode::RIGHT) => Press::Right,
            Key::Special(ScanCode::HOME) => Press::Home,
            Key::Special(ScanCode::END) => Press::End,
            Key::Special(ScanCode::DELETE) => Press::Delete,
            Key::Special(ScanCode::ESCAPE) => Press::Escape,
            Key::Special(_) => Press::Other,
        },
    )
}

/// The volume's startup choices; `None` when it has none or they cannot be
/// read, which is reported.
fn read(volume: &mut FileSystem) -> Option<Choices> {
    let path = CString16::try_from(CHOICES_FILE).map(PathBuf::from).ok()?;
    if !matches!(volume.try_exists(&path), Ok(true)) {
        return None;
    }
    let choices = volume
        .read(&path)
        .map_err(|_| refuse!("cannot read choices.cfg"))
        .and_then(|bytes| String::from_utf8(bytes).map_err(|_| refuse!("choices.cfg is not UTF-8")))
        .and_then(|text| Ok(Choices::parse(&text)?));
    match choices {
        Ok(choices) => {
            // The menu offers the Wi-Fi of a chip an entry would start.
            stela_drivers::net::wifi::intel::gen1::enable(choices.entries.iter().any(|entry| {
                System::parse(&entry.options).is_ok_and(|system| system.intel_wifi_7000)
            }));
            Some(choices)
        }
        Err(error) => {
            output::arguments(format_args!("CHOICES refused: {error}\n"));
            None
        }
    }
}

/// The partitions Install macOS chose (`SERIAL:GUID`), in the order the
/// USB recorded them: one line per PC whose disk was chosen. Lines that are
/// not a partition are refused and left out.
fn chosen_disks(volume: &mut FileSystem) -> Vec<String> {
    let Some(path) = CString16::try_from(DISK_FILE).map(PathBuf::from).ok() else {
        return Vec::new();
    };
    let Ok(bytes) = volume.read(&path) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        output::arguments(format_args!("CHOSEN DISK refused: not UTF-8\n"));
        return Vec::new();
    };
    let mut disks = Vec::new();
    for line in text.lines() {
        let disk = line.trim();
        if disk.is_empty() {
            continue;
        }
        match disk.parse::<stela_runtime::pc::storage::Target>() {
            Ok(_) => disks.push(String::from(disk)),
            Err(_) => {
                output::arguments(format_args!("CHOSEN DISK refused: {disk:?}\n"));
            }
        }
    }
    disks
}

/// The last partition Install macOS chose, when it chose one.
pub fn chosen_disk(volume: &mut FileSystem) -> Option<String> {
    chosen_disks(volume).pop()
}

/// The partition the macOS choices start from, and whether it was found on
/// this PC's disks and not read from the record: the last record on this
/// PC while it starts macOS (or is still here), else the one of Stela's
/// macOS partitions on this PC's disks that macOS starts from when every
/// record belongs to another PC (`chosen_disk::pick`). A USB made new, or
/// used on another PC, thus offers the macOS this PC holds instead of only
/// Install macOS, which would erase it.
fn startup_disk(
    volume: &mut FileSystem,
    choices: &Choices,
    pending: &Pending,
) -> (Option<String>, bool) {
    let records = chosen_disks(volume);
    let mut pending = pending.clone();
    pending.replace_plan(None);
    // Only choices that take the chosen disk can take another.
    let takes = choices
        .entries
        .iter()
        .any(|entry| entry.kind() == ChoiceKind::Mac && unchosen(entry.options.as_bytes()));
    if !takes {
        return (records.last().cloned(), false);
    }
    let states_for = |disk: Option<&str>| -> Vec<Readiness> {
        choices
            .entries
            .iter()
            .filter(|entry| entry.kind() == ChoiceKind::Mac && unchosen(entry.options.as_bytes()))
            .filter_map(|entry| {
                with_disk(&entry.options, disk)
                    .map(|options| selection::ready(&options, ChoiceKind::Mac, &pending))
            })
            .collect()
    };
    let record_states: Vec<RecordState> = records
        .iter()
        .map(|record| {
            let states = states_for(Some(record));
            if states.iter().any(|state| *state == Readiness::Ready) {
                RecordState::Ready
            } else if states
                .iter()
                .all(|state| *state == Readiness::Stale(Stale::Absent))
            {
                RecordState::Absent
            } else {
                RecordState::Present
            }
        })
        .collect();
    let found = crate::installer::installed();
    let ready: Vec<bool> = found
        .iter()
        .map(|disk| {
            states_for(Some(disk))
                .iter()
                .any(|state| *state == Readiness::Ready)
        })
        .collect();
    match pick(&record_states, &ready) {
        Picked::Record(index) => (records.get(index).cloned(), false),
        Picked::Found(index) => {
            match records.is_empty() {
                true => output::arguments(format_args!(
                    "CHOSEN DISK found: the USB holds no record and one partition on this PC \
                     starts macOS; the macOS choice starts from it\n"
                )),
                false => output::arguments(format_args!(
                    "CHOSEN DISK found: the USB records no disk on this PC and one partition \
                     here starts macOS; the macOS choice starts from it\n"
                )),
            }
            (found.get(index).cloned(), true)
        }
        Picked::Several(count) => {
            match records.is_empty() {
                true => output::arguments(format_args!(
                    "CHOSEN DISK not found: {count} partitions on this PC start macOS and the \
                     USB holds no record of one\n"
                )),
                false => output::arguments(format_args!(
                    "CHOSEN DISK not found: {count} partitions on this PC start macOS and the \
                     USB records none of them\n"
                )),
            }
            (None, false)
        }
        Picked::None => (records.last().cloned(), false),
    }
}

/// Why the macOS choice `options` is left out though this PC's disks hold a
/// macOS partition of Stela's; `None` when they hold none. `recorded` is how
/// the choice stands on the disk the USB records, none without a record, and
/// each partition found is then asked itself.
fn not_offered(
    options: &str,
    recorded: Option<Readiness>,
    pending: &Pending,
) -> Option<NotOffered> {
    let found = crate::installer::installed();
    if found.is_empty() {
        return None;
    }
    let states: Vec<Readiness> = match recorded {
        Some(readiness) => Vec::from([readiness]),
        None => found
            .iter()
            .filter_map(|disk| with_disk(options, Some(disk)))
            .map(|options| selection::ready(&options, ChoiceKind::Mac, pending))
            .collect(),
    };
    let ready = states.iter().filter(|r| **r == Readiness::Ready).count();
    let why = if ready > 1 {
        NotOffered::Several
    } else {
        // What a person would least like erased comes first.
        states
            .iter()
            .filter_map(|readiness| match readiness {
                Readiness::Ready => None,
                Readiness::Unknown => Some((0, NotOffered::Unread)),
                Readiness::Unprepared => Some((2, NotOffered::Unfinished)),
                Readiness::NotInstalled | Readiness::Stale(Stale::NoMacOs) => {
                    Some((3, NotOffered::NoSystem))
                }
                Readiness::Stale(_) => Some((1, NotOffered::OtherDisk)),
            })
            .min_by_key(|(order, _)| *order)
            .map(|(_, why)| why)?
    };
    output::arguments(format_args!(
        "CHOICE macOS not offered though this PC has {} macOS partitions: {why:?}\n",
        found.len()
    ));
    Some(why)
}

/// The disk a choice of `kind` takes ([`chosen_disk::disk_for`]).
fn disk_for(kind: ChoiceKind, disk: Option<&str>, found: bool) -> Option<&str> {
    stela_boot_core::chosen_disk::disk_for(kind == ChoiceKind::Mac, disk, found)
}

/// Add `disk` to the partitions macOS starts from, once a disk is chosen.
/// The earlier lines stay: a USB used on several PCs boots each one's Mac.
fn write_disk(volume: &mut FileSystem, disk: &str) -> bool {
    let Some(path) = CString16::try_from(DISK_FILE).map(PathBuf::from).ok() else {
        return false;
    };
    let mut disks = chosen_disks(volume);
    disks.retain(|recorded| recorded != disk);
    disks.push(String::from(disk));
    let text = format!("{}\n", disks.join("\n"));
    volume.write(&path, text).is_ok()
}

/// Record `disk` as a partition macOS starts from, once a macOS choice
/// found on the PC's disks is taken.
fn record(volume: &mut FileSystem, disk: &str) {
    match write_disk(volume, disk) {
        true => output::arguments(format_args!("CHOSEN DISK {disk}\n")),
        false => output::arguments(format_args!(
            "CHOSEN DISK not recorded: the USB could not be written\n"
        )),
    }
}

/// `options` with the chosen disk in place of [`CHOSEN_DISK`], or as they
/// are while none is chosen, which the default boot then holds for.
pub fn resolve(volume: &mut FileSystem, options: Vec<u8>, pending: &Pending) -> Vec<u8> {
    let Ok(text) = core::str::from_utf8(&options) else {
        return options;
    };
    // The disk the startup choices take ([`startup_disk`]), so that the
    // default boot is checked on the macOS this PC holds.
    let disk = match read(volume) {
        Some(choices) => startup_disk(volume, &choices, pending).0,
        None => chosen_disk(volume),
    };
    match with_disk(text, disk.as_deref()) {
        Some(resolved) => resolved.into_bytes(),
        None => options,
    }
}

/// Whether `options` still name a disk Install macOS has not chosen.
pub fn unchosen(options: &[u8]) -> bool {
    core::str::from_utf8(options)
        .is_ok_and(|text| text.split_ascii_whitespace().any(|w| w == CHOSEN_DISK))
}

/// The SSD (`--storage`) a startup choice's options name.
fn storage(options: &str) -> Option<&str> {
    let mut words = options.split_ascii_whitespace();
    words.find(|word| *word == "--storage")?;
    words.next()
}

/// One entry of the menu.
enum Item {
    /// Entry `n` of the startup choices.
    Choice(usize, ChoiceKind),
    /// One of the PC firmware's own boot entries.
    Firmware(Entry),
}

/// The menu.
struct Menu<'a> {
    choices: &'a Choices,
    /// The partition Install macOS chose, when it chose one, or the one
    /// found on this PC's disks ([`startup_disk`]).
    disk: Option<String>,
    /// The partition was found, and the record does not name it yet.
    found: bool,
    items: Vec<Item>,
    selected: usize,
    /// Seconds before the first entry starts, while the countdown runs.
    countdown: Option<u32>,
    /// The first entry starts unless a key asks for the menu.
    glance: bool,
    /// Why the last firmware entry chosen did not start.
    notice: Option<&'static str>,
    /// Why the machine can only be set up, shown while nothing else is.
    held: Option<&'a str>,
    /// Why a macOS partition on this PC's disks is not offered, shown in
    /// place of `held`.
    not_offered: Option<NotOffered>,
    /// The Wi-Fi network an entry joins (its `--wifi`), which `W` opens the
    /// Wi-Fi page for ([`crate::wifi_menu`]); none when no entry joins one.
    wifi: Option<String>,
    /// The USB holds saved networks (`options::WIFI_SAVED`), which `W` also
    /// opens the page for, to save or forget one, without `--wifi`.
    wifi_saved: bool,
    /// The saved network the Wi-Fi page chose to join first this boot, when
    /// not `--wifi`'s ([`with_prefer`]).
    wifi_prefer: Option<String>,
    /// The PC may have a Wi-Fi chip the driver starts
    /// ([`crate::wifi_menu::hardware`]); without one `W` opens a page that
    /// says why instead of the Wi-Fi page.
    wifi_offered: bool,
    /// What the census found of the PC's Wi-Fi, once the menu read it.
    wifi_hardware: Option<wifi_hardware::Hardware>,
}

/// What the menu was left with.
enum Pick {
    /// An item, by its index.
    Item(usize),
    /// `W`: the Wi-Fi page.
    Wifi,
    /// `W` without a Wi-Fi chip the driver starts: the page saying why.
    Unavailable(Vec<String>),
}

impl<'a> Menu<'a> {
    /// The menu of `choices`: those that can start now, then the firmware's
    /// entries. An entry is checked on its disk as choosing it leaves the
    /// `pending` work: the updates done and no plan, which a choice
    /// replaces. `held` is why the machine can only be set up.
    fn new(
        choices: &'a Choices,
        held: Option<&'a str>,
        (disk, found): (Option<String>, bool),
        pending: &Pending,
    ) -> Self {
        let mut pending = pending.clone();
        pending.replace_plan(None);
        let pending = &pending;
        // A choice on a disk not chosen yet waits for Install macOS.
        let resolved: Vec<Option<String>> = choices
            .entries
            .iter()
            .map(|entry| {
                with_disk(
                    &entry.options,
                    disk_for(entry.kind(), disk.as_deref(), found),
                )
            })
            .collect();
        let readiness: Vec<Readiness> = choices
            .entries
            .iter()
            .zip(&resolved)
            .map(|(entry, options)| match options {
                Some(options) => selection::ready(options, entry.kind(), pending),
                None => Readiness::Unprepared,
            })
            .collect();
        // The SSDs a macOS choice is known to start from,
        // which Install macOS has prepared already.
        let prepared: Vec<Option<&str>> = choices
            .entries
            .iter()
            .zip(&readiness)
            .zip(&resolved)
            .filter(|((_, r), _)| **r == Readiness::Ready)
            .map(|(_, options)| options.as_deref().and_then(storage))
            .collect();
        let mut items = Vec::new();
        // The first macOS choice left out, while none can start.
        let mut missing = None;
        for (n, entry) in choices.entries.iter().enumerate() {
            let kind = entry.kind();
            let left_out = match (kind, readiness[n]) {
                (ChoiceKind::Mac, Readiness::NotInstalled) => Some("no macOS is installed"),
                (ChoiceKind::Mac, Readiness::Unprepared) => Some("its SSD is not prepared"),
                (ChoiceKind::Mac, Readiness::Stale(stale)) => Some(stale.reason()),
                // Install macOS that chooses its disk is always offered.
                (ChoiceKind::Setup, _)
                    if !unchosen(entry.options.as_bytes())
                        && prepared.contains(&storage(&entry.options)) =>
                {
                    Some("its SSD is prepared")
                }
                _ => None,
            };
            match left_out {
                Some(reason) => {
                    output::arguments(format_args!(
                        "CHOICE {} ({}) left out: {reason}\n",
                        n + 1,
                        entry.name
                    ));
                    if kind == ChoiceKind::Mac && missing.is_none() {
                        missing = Some(n);
                    }
                }
                None => items.push(Item::Choice(n, kind)),
            }
        }
        let mac_offered = items
            .iter()
            .any(|item| matches!(item, Item::Choice(_, ChoiceKind::Mac)));
        let not_offered = missing.filter(|_| !mac_offered).and_then(|n| {
            not_offered(
                &choices.entries[n].options,
                resolved[n].as_ref().map(|_| readiness[n]),
                pending,
            )
        });
        // A setup without its restore choice still lists its own.
        if items.is_empty() {
            items.extend(
                choices
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(n, entry)| Item::Choice(n, entry.kind())),
            );
        }
        items.extend(entries::list().into_iter().map(Item::Firmware));
        let selected = match held {
            Some(_) => items
                .iter()
                .position(|item| matches!(item, Item::Choice(_, ChoiceKind::Setup)))
                .unwrap_or(0),
            None => 0,
        };
        // The first entry starts by itself only when it starts the Mac,
        // with no countdown when that Mac is the only one ready.
        let first_mac = match items.first() {
            Some(Item::Choice(n, ChoiceKind::Mac)) => Some(readiness[*n] == Readiness::Ready),
            _ => None,
        };
        let ready_macs = items
            .iter()
            .filter(|item| {
                matches!(item, Item::Choice(n, ChoiceKind::Mac) if readiness[*n] == Readiness::Ready)
            })
            .count();
        // The PC's other systems, such as Windows or Linux, which the
        // menu offers beside the Mac.
        let other_systems = items
            .iter()
            .filter(|item| matches!(item, Item::Firmware(entry) if entry.on_disk))
            .count();
        let opens = match held {
            Some(_) => Opening::Wait,
            None => opening(
                choices.timeout_seconds,
                first_mac,
                ready_macs,
                other_systems,
            ),
        };
        Self {
            choices,
            disk,
            found,
            countdown: match opens {
                Opening::Countdown(seconds) => Some(seconds),
                Opening::Glance | Opening::Wait => None,
            },
            glance: opens == Opening::Glance,
            items,
            selected,
            notice: None,
            held,
            not_offered,
            wifi: choices
                .entries
                .iter()
                .find_map(|entry| System::parse(&entry.options).ok()?.ssid),
            wifi_saved: false,
            wifi_prefer: None,
            wifi_offered: true,
            wifi_hardware: None,
        }
    }

    fn name(&self, item: &'a Item) -> &'a str {
        match item {
            Item::Choice(n, _) => &self.choices.entries[*n].name,
            Item::Firmware(entry) => &entry.name,
        }
    }

    /// Whether the menu starts macOS by itself, at once or after its
    /// countdown, with macOS's own Wi-Fi hardware wherever Wi-Fi is its
    /// network (`stela_boot_core::wifi_native`).
    fn starts_native_wifi(&self) -> bool {
        use stela_boot_core::wifi_native::{Asked, turned_off};
        let Some(Item::Choice(n, ChoiceKind::Mac)) = self.items.first() else {
            return false;
        };
        (self.glance || self.countdown.is_some())
            && System::parse(&self.choices.entries[*n].options).is_ok_and(|system| {
                let asked = Asked {
                    chip: system.wifi_native,
                    port: system.wifi_native_port,
                    off: system.no_wifi_native,
                };
                system.guest_network && !turned_off(asked, crate::log_file::earlier_wifi_native())
            })
    }

    /// What `W`, or Enter on the Wi-Fi tile, opens: the Wi-Fi page, or the
    /// page saying why the PC's Wi-Fi is not available.
    fn wifi_pick(&self) -> Option<Pick> {
        if self.wifi_offered {
            return Some(Pick::Wifi);
        }
        self.wifi_hardware
            .as_ref()
            .and_then(wifi_hardware::Hardware::unavailable)
            .map(Pick::Unavailable)
    }

    /// The Wi-Fi tile's line, when the menu shows the tile after the
    /// entries: with a Wi-Fi chip the driver starts, or one it does not
    /// support yet; not on a PC with no Wi-Fi chip, where `W` still says so.
    fn wifi_tile(&self) -> Option<String> {
        if self.wifi_offered {
            return Some(wifi_page::tile_detail(
                self.wifi.as_deref(),
                self.wifi_prefer.as_deref(),
                self.wifi_saved,
            ));
        }
        self.wifi_hardware
            .as_ref()
            .and_then(wifi_hardware::Hardware::unsupported_line)
            .map(|_| String::from("Not supported yet"))
    }

    /// The tiles: the entries, then the Wi-Fi tile when there is one.
    fn tiles(&self) -> Vec<menu_page::Tile> {
        let mut tiles: Vec<menu_page::Tile> = self
            .items
            .iter()
            .map(|item| match item {
                Item::Choice(n, kind) => {
                    menu_page::choice_tile(&self.choices.entries[*n].name, *kind)
                }
                Item::Firmware(entry) => menu_page::firmware_tile(&entry.name),
            })
            .collect();
        tiles.extend(self.wifi_tile().map(|detail| menu_page::wifi_tile(&detail)));
        tiles
    }

    /// The tiles under the version, the chosen one lit, then the countdown
    /// or a notice over the keys ([`menu_page`]). Where the page has no
    /// room for the holidays' snow.
    fn draw(&self, canvas: &mut Canvas) -> Vec<Area> {
        let held = self.not_offered.map(NotOffered::screen).or(self.held);
        let status = match (self.notice, self.countdown, held) {
            (Some(notice), _, _) => Some(String::from(notice)),
            (None, Some(seconds), _) => Some(format!(
                "Starting {} in {seconds} s \u{b7} press any key to choose",
                self.name(&self.items[0])
            )),
            (None, None, Some(held)) => Some(String::from(held)),
            (None, None, None) => None,
        };
        let lines: Vec<(String, u32)> = status.map(|line| (line, ui::WARN)).into_iter().collect();
        let tiles = self.tiles();
        let page = menu_page::Page {
            version: env!("CARGO_PKG_VERSION"),
            tiles: &tiles,
            selected: self.selected,
            lines: &lines,
            wifi_key: self.wifi_tile().is_some(),
        };
        menu_page::draw(canvas, &page);
        menu_page::snow_free(canvas, &page)
    }

    /// The chosen item; `None` without console input.
    fn run(&mut self) -> Option<Pick> {
        console::release();
        let (screen, font) = Framebuffer::from_firmware().zip(font::console())?;
        let mut canvas = Canvas::new(screen, font);
        let mut snow = ui::festive().then(|| Snow::new(&canvas));
        loop {
            let free = self.draw(&mut canvas);
            if let Some(snow) = &mut snow {
                snow.page_drawn(&mut canvas, free);
                snow.fall(&mut canvas);
            }
            canvas.show();
            let timeout = self.countdown.map(|_| TICK);
            let wait = match &mut snow {
                Some(snow) => key_in_the_snow(timeout, snow, &mut canvas),
                None => key(timeout),
            };
            if let Wait::Key(_) = wait {
                self.countdown = None;
                self.notice = None;
            }
            let items = self.items.len();
            // The Wi-Fi tile, when shown, comes after the entries.
            let tiles = items + usize::from(self.wifi_tile().is_some());
            match wait {
                Wait::Key(Press::Up | Press::Left) => {
                    self.selected = (self.selected + tiles - 1) % tiles
                }
                Wait::Key(Press::Down | Press::Right) => {
                    self.selected = (self.selected + 1) % tiles
                }
                Wait::Key(Press::Enter) if self.selected >= items => {
                    if let Some(pick) = self.wifi_pick() {
                        return Some(pick);
                    }
                }
                Wait::Key(Press::Enter) => return Some(Pick::Item(self.selected)),
                Wait::Key(Press::Character(key)) => {
                    let chosen = (0..items).find(|&n| Choices::key(n) == Some(key));
                    if let Some(chosen) = chosen {
                        return Some(Pick::Item(chosen));
                    }
                    // The page saves a network on a USB with none yet too.
                    if matches!(key, 'w' | 'W')
                        && let Some(pick) = self.wifi_pick()
                    {
                        return Some(pick);
                    }
                }
                Wait::Key(_) | Wait::Nothing => {}
                Wait::Timeout => match self.countdown {
                    Some(1) => return Some(Pick::Item(0)),
                    Some(seconds) => self.countdown = Some(seconds - 1),
                    None => {}
                },
                Wait::NoInput => return None,
            }
        }
    }
}

/// What boots: the options, and the change Install macOS's disk picker
/// planned for the disk they name, which Stela's drivers make after the
/// firmware has exited (`pc::disk_plan`). The plan belongs to these options
/// alone: another choice made later replaces both, and nothing of a
/// dropped plan was written.
pub struct Chosen {
    pub options: Vec<u8>,
    pub plan: Option<Plan>,
}

impl From<Vec<u8>> for Chosen {
    /// Options that change no disk before they boot.
    fn from(options: Vec<u8>) -> Self {
        Self {
            options,
            plan: None,
        }
    }
}

/// Log the chosen entry; its options, on `disk`.
fn chosen(choices: &Choices, index: usize, disk: Option<&str>) -> Vec<u8> {
    let entry = &choices.entries[index];
    // Its line in choices.cfg runs, not stela.cfg's: an option written by
    // hand into stela.cfg alone does not reach it (dev64's
    // --gpu-strict-families in test 6).
    output::arguments(format_args!("CHOICE {} ({})\n", index + 1, entry.name));
    output::arguments(format_args!(
        "CHOICE options: its line in \\EFI\\stela\\choices.cfg runs in place of stela.cfg's\n"
    ));
    status::info(&format!("Starting {}", entry.name));
    with_disk(&entry.options, disk)
        .unwrap_or_else(|| entry.options.clone())
        .into_bytes()
}

/// `options` with `--wifi-prefer` naming `prefer`, when they join a `--wifi`
/// network and prefer none yet: the Wi-Fi page's choice, for this boot only.
fn with_prefer(mut options: Vec<u8>, prefer: Option<&str>) -> Vec<u8> {
    let Some(name) = prefer else {
        return options;
    };
    let joins = core::str::from_utf8(&options)
        .ok()
        .and_then(|text| System::parse(text).ok())
        .is_some_and(|system| system.ssid.is_some() && system.wifi_prefer.is_none());
    if !joins {
        return options;
    }
    while options.last().is_some_and(u8::is_ascii_whitespace) {
        options.pop();
    }
    options.extend_from_slice(format!(" {WIFI_PREFER} {}", wifi_word(name)).as_bytes());
    output::arguments(format_args!(
        "CHOICE Wi-Fi: a saved network chosen at the menu joins first this boot
"
    ));
    options
}

/// Whether a key asks for the menu: one already pressed or held, or one
/// pressed within [`GLANCE`].
fn asked() -> bool {
    pressed().is_some() || matches!(key(Some(GLANCE)), Wait::Key(_))
}

/// `menu` until one of `choices` is chosen; its options. Install macOS asks
/// first on a PC with no graphics card Stela drives
/// ([`crate::install_caution`]). Install macOS that chooses its disk always
/// opens the disk picker first
/// ([`installer::choose`]), where the partition chosen before can be chosen
/// again, and returns to the menu when the picker is left. The picker gives
/// a plan and writes nothing to the disk; the plan goes with the options. A
/// firmware entry chosen restarts the PC into it. `None` without console
/// input to choose with.
fn menu(volume: &mut FileSystem, choices: &Choices, mut menu: Menu<'_>) -> Option<Chosen> {
    menu.wifi_saved = crate::wifi_menu::saved(volume);
    let hardware = menu
        .wifi_hardware
        .take()
        .unwrap_or_else(crate::wifi_menu::hardware);
    menu.wifi_offered = hardware.offered();
    menu.wifi_hardware = Some(hardware);
    if menu.wifi_offered
        && let Some(hint) = wifi_page::hint_line(menu.wifi.as_deref(), menu.wifi_saved)
    {
        output::arguments(format_args!("{hint}"));
    }
    loop {
        let index = match menu.run()? {
            Pick::Item(index) => index,
            Pick::Unavailable(lines) => {
                crate::wifi_menu::unavailable(&lines);
                continue;
            }
            Pick::Wifi => {
                let configured = menu.wifi.clone();
                let chosen = crate::wifi_menu::run(
                    volume,
                    configured.as_deref(),
                    menu.wifi_prefer.as_deref(),
                );
                // Only a boot that joins `--wifi` takes a preference.
                if let (Some(configured), Some(name)) = (configured.as_deref(), chosen) {
                    menu.wifi_prefer = (name != configured).then_some(name);
                }
                // A preference the page forgot, or one whose key no boot can
                // use, is no longer named as joined first.
                menu.wifi_prefer = stela_boot_core::wifi_page::kept_preference(
                    menu.wifi_prefer.take(),
                    &crate::wifi_menu::listed(volume, configured.as_deref()),
                );
                menu.wifi_saved = crate::wifi_menu::saved(volume);
                continue;
            }
        };
        // Install macOS on a PC with no graphics card Stela drives asks
        // first, once a boot: the install would finish and the Mac then not
        // start ([`crate::install_caution`]).
        if matches!(menu.items[index], Item::Choice(_, ChoiceKind::Setup))
            && !crate::install_caution::confirmed()
        {
            continue;
        }
        let n = match &menu.items[index] {
            Item::Choice(n, ChoiceKind::Setup)
                if unchosen(choices.entries[*n].options.as_bytes()) =>
            {
                *n
            }
            Item::Choice(n, kind) => {
                if let (true, ChoiceKind::Mac, Some(disk)) = (menu.found, kind, &menu.disk) {
                    record(volume, disk);
                }
                let disk = disk_for(*kind, menu.disk.as_deref(), menu.found);
                return Some(
                    with_prefer(chosen(choices, *n, disk), menu.wifi_prefer.as_deref()).into(),
                );
            }
            Item::Firmware(entry) => {
                output::arguments(format_args!("CHOICE firmware entry ({})\n", entry.name));
                menu.notice = Some(entries::start(entry.number));
                continue;
            }
        };
        let Some(plan) = crate::installer::choose() else {
            continue;
        };
        let disk = format!("{}:{}", plan.serial, plan.partition.guid);
        // A check writes nothing, the USB's record included: the partition
        // recorded, if any, stays the one macOS starts from.
        if plan.mode == Mode::Check {
            output::arguments(format_args!(
                "CHOSEN DISK not recorded: Check only writes nothing, the record included\n"
            ));
            return Some(Chosen {
                options: with_prefer(chosen(choices, n, Some(&disk)), menu.wifi_prefer.as_deref()),
                plan: Some(plan),
            });
        }
        // The record goes to the USB before the disk is changed: a boot
        // that stops in between finds no such partition and chooses again
        // (`chosen_disk::Stale`). Earlier PCs' records stay.
        if !write_disk(volume, &disk) {
            menu.notice = Some("The chosen disk could not be recorded on the USB.");
            continue;
        }
        output::arguments(format_args!("CHOSEN DISK {disk}\n"));
        return Some(Chosen {
            options: with_prefer(chosen(choices, n, Some(&disk)), menu.wifi_prefer.as_deref()),
            plan: Some(plan),
        });
    }
}

/// What to boot: the chosen entry's options, or `options` (`stela.cfg`).
/// `held` is why the default boot can only wait for the setup restore, when
/// it can. `pending` is the disk work decided so far, which the entries'
/// disks are read with (`selection::ready`). The log names options written
/// where they are not used ([`unread_options`]).
pub fn choose(
    volume: &mut FileSystem,
    options: Vec<u8>,
    held: Option<&str>,
    pending: &Pending,
) -> Chosen {
    let stela_cfg = options.clone();
    let chosen = choose_entry(volume, options, held, pending);
    unread_options(volume, &stela_cfg, &chosen.options);
    chosen
}

/// Say in the log which options are written where this start does not read
/// them (`options_files`): a file under `\EFI\stela\` of a name Stambha
/// does not read, and options of `stela.cfg` that the menu entry's own line
/// in `choices.cfg`, which runs in its place, does not name.
fn unread_options(volume: &mut FileSystem, stela_cfg: &[u8], chosen: &[u8]) {
    use stela_boot_core::options_files;
    let exists = |volume: &mut FileSystem, path: &str| {
        CString16::try_from(path)
            .map(PathBuf::from)
            .is_ok_and(|path| matches!(volume.try_exists(&path), Ok(true)))
    };
    let choices = exists(volume, CHOICES_FILE);
    for name in options_files::MISNAMED {
        if exists(volume, &format!("\\EFI\\stela\\{name}")) {
            output::arguments(format_args!(
                "{}",
                options_files::misnamed_line(name, choices)
            ));
        }
    }
    if choices
        && stela_cfg != chosen
        && let (Ok(stela_cfg), Ok(chosen)) = (
            core::str::from_utf8(stela_cfg),
            core::str::from_utf8(chosen),
        )
        && let Some(line) = options_files::left_out_line(stela_cfg, chosen)
    {
        output::arguments(format_args!("{line}"));
    }
}

/// [`choose`]'s choice.
fn choose_entry(
    volume: &mut FileSystem,
    options: Vec<u8>,
    held: Option<&str>,
    pending: &Pending,
) -> Chosen {
    if let Some(reason) = held {
        return hold(volume, reason, pending).unwrap_or(options.into());
    }
    let Some(choices) = read(volume) else {
        return options.into();
    };
    let hardware = crate::wifi_menu::hardware();
    let (disk, found) = startup_disk(volume, &choices, pending);
    let early = (choices.timeout_seconds != 0)
        .then(|| Menu::new(&choices, None, (disk.clone(), found), pending));
    let native = early.as_ref().is_some_and(Menu::starts_native_wifi);
    let prefer = prompt_wifi(volume, &choices, &hardware, native);
    // The first choice as it starts with no menu, recording a found disk
    // when it is a macOS choice.
    let first = |volume: &mut FileSystem, n: usize| {
        let kind = choices.entries.get(n).map(|entry| entry.kind());
        if let (true, Some(ChoiceKind::Mac), Some(disk)) = (found, kind, &disk) {
            record(volume, disk);
        }
        let disk = match kind {
            Some(kind) => disk_for(kind, disk.as_deref(), found),
            None => disk.as_deref(),
        };
        chosen(&choices, n, disk)
    };
    // Only a key pressed before the menu opens asks for it.
    if choices.timeout_seconds == 0 && pressed().is_none() {
        return with_prefer(first(volume, 0), prefer.as_deref()).into();
    }
    let mut opened =
        early.unwrap_or_else(|| Menu::new(&choices, None, (disk.clone(), found), pending));
    if opened.glance
        && !asked()
        && let Some(Item::Choice(n, _)) = opened.items.first()
    {
        return with_prefer(first(volume, *n), prefer.as_deref()).into();
    }
    opened.wifi_prefer = prefer;
    opened.wifi_hardware = Some(hardware);
    menu(volume, &choices, opened).unwrap_or_else(|| chosen(&choices, 0, disk.as_deref()).into())
}

/// Open the Wi-Fi page by itself before the menu when
/// [`wifi_prompt::decide`] says to, on a PC whose census found a Wi-Fi chip
/// the driver starts (`hardware`): with no network set up, or on the one the
/// earlier boot could not join. Never on a boot that may run with nobody at
/// the PC (see `wifi_prompt`); a console with no input leaves it at once.
/// Nor on one that starts macOS by itself with its own Wi-Fi (`native`).
/// The network chosen there, which `--wifi-prefer` names for this boot.
fn prompt_wifi(
    volume: &mut FileSystem,
    choices: &Choices,
    hardware: &stela_boot_core::wifi_hardware::Hardware,
    native: bool,
) -> Option<String> {
    use stela_boot_core::{options::DEFAULT_WIFI_KEY, wifi_hardware::Hardware, wifi_prompt};
    let system = choices.entries.iter().find_map(|entry| {
        System::parse(&entry.options)
            .ok()
            .filter(|s| s.ssid.is_some())
    });
    let configured = system.as_ref().and_then(|system| system.ssid.clone());
    let key = system
        .as_ref()
        .map(|system| String::from(system.wifi_key.as_deref().unwrap_or(DEFAULT_WIFI_KEY)));
    // The usable saved networks' names, in the order a record counts them.
    let mut file = crate::wifi_menu::saved_file(volume).unwrap_or_default();
    let saved: Vec<String> = stela_boot_core::wifi_saved::parse(&file)
        .networks
        .into_iter()
        .filter_map(|network| String::from_utf8(network.ssid).ok())
        .collect();
    stela_boot_core::wifi_saved::wipe(&mut file);
    let facts = wifi_prompt::Facts {
        earlier: crate::log_file::earlier(),
        supported: matches!(hardware, Hardware::Supported(_)),
        held: false,
        no_menu: choices.timeout_seconds == 0,
        network: configured.is_some() || !saved.is_empty(),
        native,
    };
    let decided = wifi_prompt::decide(&facts);
    output::arguments(format_args!("{}", wifi_prompt::line(&decided)));
    let prompt = decided.ok()?;
    let chosen = crate::wifi_menu::open(
        volume,
        configured.as_deref(),
        key.as_deref(),
        prompt,
        &saved,
    );
    // Only a boot that joins `--wifi` takes a preference, as at the menu.
    chosen.filter(|name| {
        configured
            .as_deref()
            .is_some_and(|configured| configured != name)
    })
}

/// Wait at the menu after `reason`, with no countdown, as LLB waits in
/// recovery mode for a restore host: the machine can only be set up. The
/// setup entry starts highlighted; any entry may be chosen, and one that
/// cannot boot either returns here. Returns what the chosen entry boots;
/// `None` when the volume has no choices or no console input to choose with.
pub fn hold(volume: &mut FileSystem, reason: &str, pending: &Pending) -> Option<Chosen> {
    let choices = read(volume)?;
    output::arguments(format_args!("HOLD {reason}\n"));
    let disk = startup_disk(volume, &choices, pending);
    let held = Menu::new(&choices, Some(reason), disk, pending);
    menu(volume, &choices, held)
}
