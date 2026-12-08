//! Perceptual 16-stop stepping for native Linux DRM panel backlights
//! (`BACKLIGHT_RAW`, such as `amdgpu_bl0` on eDP OLED panels or
//! `intel_backlight`), driven by ACPI brightness key notifications, and the
//! choice between such a backlight and ACPI video's `_BCM` ([`choose`]).

use alloc::{format, string::String};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Whether the brightness keys drive the GPU's own Linux backlight whenever
/// it has one (`--panel-backlight`), nouveau's among them. Without it
/// [`choose`] picks as Linux does.
pub static NATIVE: AtomicBool = AtomicBool::new(false);

/// ACPICA's `ACPI_OSI_WIN_8`, the value `_OSI ("Windows 2012")` keeps
/// (`stela_drivers::platform::acpi::Session::osi_windows`).
pub const OSI_WINDOWS_2012: u8 = 0x0c;

/// The `_OSI` string of ACPICA's `ACPI_OSI_WIN_*` `value`, as its
/// `acpi_default_supported_interfaces` lists them.
pub fn osi_name(value: u8) -> Option<&'static str> {
    const NAMES: [&str; 23] = [
        "Windows 2000",
        "Windows 2001",
        "Windows 2001 SP1",
        "Windows 2001.1",
        "Windows 2001 SP2",
        "Windows 2001.1 SP1",
        "Windows 2006",
        "Windows 2006.1",
        "Windows 2006 SP1",
        "Windows 2006 SP2",
        "Windows 2009",
        "Windows 2012",
        "Windows 2013",
        "Windows 2015",
        "Windows 2016",
        "Windows 2017",
        "Windows 2017.2",
        "Windows 2018",
        "Windows 2018.2",
        "Windows 2019",
        "Windows 2020",
        "Windows 2021",
        "Windows 2022",
    ];
    NAMES.get(usize::from(value).checked_sub(1)?).copied()
}

/// What steps a built-in panel's brightness on the brightness keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    /// The GPU driver's own `BACKLIGHT_RAW` device.
    Native,
    /// ACPI video's `_BCM` on the display output devices with `_BCL`.
    AcpiVideo,
}

/// [`choose`]'s pick and the boot log's line saying why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub control: Control,
    pub line: String,
}

/// What steps the panel's brightness, as Linux's
/// `__acpi_video_get_backlight_type` picks between ACPI video and the GPU
/// driver's own backlight (`raw`): the GPU's own where the firmware asked
/// `_OSI` for Windows 2012 or later (`osi_windows`, Linux's
/// `acpi_osi_is_win8` in `prefer_native_over_acpi_video`), as such firmware
/// leaves the panel to the GPU's driver and its `_BCM` may reach nothing,
/// or where ACPI has no display output with `_BCL` and `_BCM`
/// (`acpi_video`); else ACPI video. With `--panel-backlight` (`asked`) the
/// GPU's own whenever it has one. nouveau's own is taken only when asked,
/// as GSP-RM may refuse its brightness controls, where an NVIDIA-driven
/// panel's `_BCM` is the firmware's own way.
pub fn choose(raw: Option<Raw<'_>>, osi_windows: u8, acpi_video: bool, asked: bool) -> Choice {
    let video = |line: String| Choice {
        control: Control::AcpiVideo,
        line,
    };
    let native = |line: String| Choice {
        control: Control::Native,
        line,
    };
    let Some(raw) = raw else {
        return video(String::from(
            "BACKLIGHT keys: no GPU driver registered a backlight of its own, so the brightness \
             keys step ACPI video's _BCM",
        ));
    };
    let device = format!("{} of {}", raw.name, raw.owner);
    if raw.max == 0 {
        return video(format!(
            "BACKLIGHT keys: {device} has no levels (max 0), so the brightness keys step ACPI \
             video's _BCM"
        ));
    }
    if asked {
        return native(format!(
            "BACKLIGHT keys: {device} takes the brightness keys (--panel-backlight); ACPI video's \
             _BCM is left alone"
        ));
    }
    if raw.owner.starts_with("nouveau ") {
        return video(format!(
            "BACKLIGHT keys: {device} takes the brightness keys only with --panel-backlight, so \
             they step ACPI video's _BCM"
        ));
    }
    let asked_of = match osi_name(osi_windows) {
        Some(name) => format!("asked _OSI (\"{name}\")"),
        None => String::from("asked _OSI of no Windows version"),
    };
    if osi_windows >= OSI_WINDOWS_2012 {
        return native(format!(
            "BACKLIGHT keys: {device} takes the brightness keys: the firmware {asked_of}, \
             Windows 2012 or later, so as Linux the GPU's own backlight is used and ACPI video's \
             _BCM is left alone"
        ));
    }
    if !acpi_video {
        return native(format!(
            "BACKLIGHT keys: {device} takes the brightness keys: ACPI has no display output with \
             _BCL and _BCM"
        ));
    }
    video(format!(
        "BACKLIGHT keys: ACPI video's _BCM takes the brightness keys: the firmware {asked_of} \
         and of nothing from Windows 2012 on, so as Linux {device} is left to it \
         (--panel-backlight takes it)"
    ))
}

/// The level the GPU's own backlight is raised to once the display is
/// taken, where it is `now`: under 5% of `max` the panel is dark or near
/// it, as Fennec's laptops were as the GPU started, so the level it held
/// before the display was taken (`started`) where that was 5% or more, else
/// the maximum, as ACPI video's registration sets its highest. `None`
/// leaves it as it is.
pub fn raised(started: Option<u32>, now: u32, max: u32) -> Option<u32> {
    let dim = |level: u32| u64::from(level) * 100 < u64::from(max) * 5;
    if max == 0 || !dim(now.min(max)) {
        return None;
    }
    Some(match started {
        Some(level) if !dim(level.min(max)) => level.min(max),
        _ => max,
    })
}

/// `ACPI_VIDEO_NOTIFY_*` codes (matching `stela_drivers::probe::backlight`).
pub const NOTIFY_CYCLE: u32 = 0x85;
pub const NOTIFY_INC: u32 = 0x86;
pub const NOTIFY_DEC: u32 = 0x87;
pub const NOTIFY_ZERO: u32 = 0x88;
pub const NOTIFY_OFF: u32 = 0x89;

/// 16 perceptual stops in per-mille of `max_brightness` (1.5% ..= 100%).
/// Fine steps at the bottom keep OLED panels controllable indoors without
/// blanking the panel on `NOTIFY_DEC`, while still reaching 100% in 15 taps.
const STOPS_PER_MILLE: [u32; 16] = [
    15, 30, 50, 80, 120, 170, 230, 300, 380, 470, 560, 660, 760, 860, 930, 1000,
];

fn stop_level(max: u32, per_mille: u32) -> u32 {
    if max == 0 {
        return 0;
    }
    let scaled = ((u64::from(max) * u64::from(per_mille) + 500) / 1000) as u32;
    scaled.clamp(1, max)
}

/// The next raw backlight level for `event` given `current` and `max`, on
/// [`STOPS_PER_MILLE`]'s stops: INC the next stop above, DEC the next
/// below, CYCLE the next above or the lowest after the highest. Never 0:
/// the lowest stop is at least 1, as at 0 i915 turns the panel's backlight
/// off. `None` for ZERO, OFF and any other event, which leave the panel as
/// it is, as Linux's ACPI video driver leaves the GPU's own backlight and
/// passes ZERO and OFF on as keys (`KEY_BRIGHTNESS_ZERO`,
/// `KEY_DISPLAY_OFF`), where dev64's Dell sent 0x88 as macOS started and
/// its panel went dark; and for a backlight without levels (`max` 0).
pub fn step(current: u32, max: u32, event: u32) -> Option<u32> {
    if max == 0 {
        return None;
    }
    let current = current.min(max);
    let levels = STOPS_PER_MILLE.map(|pm| stop_level(max, pm));
    let min = levels[0];
    let above = || levels.iter().copied().find(|&lvl| lvl > current);
    let below = || levels.iter().copied().rev().find(|&lvl| lvl < current);
    match event {
        NOTIFY_INC => Some(above().unwrap_or(max)),
        NOTIFY_DEC => Some(below().unwrap_or(min)),
        NOTIFY_CYCLE => Some(above().unwrap_or(min)),
        _ => None,
    }
}

/// The ACPI notifications already named in the boot log ([`Self::first`]),
/// each kept as a nonzero hash of its device's path and its value, at most
/// `N` of them; lock-free, as the firmware's notifications arrive as
/// deferred work.
pub struct Named<const N: usize> {
    seen: [AtomicU64; N],
}
impl<const N: usize> Default for Named<N> {
    fn default() -> Self {
        Self::new()
    }
}
impl<const N: usize> Named<N> {
    pub const fn new() -> Self {
        Self {
            seen: [const { AtomicU64::new(0) }; N],
        }
    }
    /// Whether the notification `value` on `path` arrives for the first
    /// time; false for one already named, and for every new one once `N`
    /// are named.
    pub fn first(&self, path: &str, value: u32) -> bool {
        // FNV-1a over the path, a separator and the value; 0 marks free.
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in path.bytes().chain([0]).chain(value.to_le_bytes()) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        let hash = hash.max(1);
        for slot in &self.seen {
            match slot.compare_exchange(0, hash, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(held) if held == hash => return false,
                Err(_) => {}
            }
        }
        false
    }
}

/// The boot log's line for ACPI notification `value` on the device at
/// `path`, the first time it arrives ([`Named`]): for a brightness one
/// (0x85-0x89), the source of a brightness key press, ZERO and OFF saying
/// they leave the panel as it is ([`step`]); for any other, a notification
/// no driver here may take, such as a vendor's WMI or HID hotkey event a
/// brightness key could send instead.
pub fn notify_line(path: Option<&str>, value: u32) -> String {
    const STEPPED: &str =
        "the GPU panel backlight or HOST ACPI backlight lines say what it stepped";
    const LEFT: &str = "it leaves the panel's brightness as it is, as Linux leaves the GPU's own \
                        backlight";
    let path = path.unwrap_or("an unnamed device");
    let (what, effect) = match value {
        NOTIFY_INC => ("up", STEPPED),
        NOTIFY_DEC => ("down", STEPPED),
        NOTIFY_CYCLE => ("cycle", STEPPED),
        NOTIFY_ZERO => ("to zero", LEFT),
        NOTIFY_OFF => ("off", LEFT),
        _ => {
            return format!(
                "HOST ACPI notify {value:#04x} on {path} (each device's value named once)"
            );
        }
    };
    format!(
        "BACKLIGHT key {what}: from ACPI Notify {value:#04x} on {path} (each source named once; \
         {effect})"
    )
}

/// A GPU driver's own `BACKLIGHT_RAW` device, as [`report`] names it.
#[derive(Clone, Copy, Debug)]
pub struct Raw<'a> {
    /// Its device's name, such as `intel_backlight` or `amdgpu_bl0`.
    pub name: &'a str,
    /// The driver and device that registered it, such as `i915 0000:00:02.0`.
    pub owner: &'a str,
    pub max: u32,
}

/// The boot log's line of a built-in panel's backlight once the display is
/// taken: the GPU driver's device (`raw`), the level it held as the driver
/// started (`started`, before the display was taken) and the level it holds
/// now (`after`), each with its share of the maximum; or that no GPU driver
/// registered one, so ACPI video sets the panel's brightness.
pub fn report(raw: Option<Raw<'_>>, started: Option<u32>, after: u32) -> String {
    let Some(raw) = raw else {
        return String::from(
            "BACKLIGHT none: no GPU driver registered a backlight of its own; the panel keeps \
             what the firmware or ACPI video sets",
        );
    };
    let share = |level: u32| match raw.max {
        0 => String::from("?"),
        max => format!("{}%", u64::from(level.min(max)) * 100 / u64::from(max)),
    };
    let before = match started {
        Some(level) => format!("{level} ({})", share(level)),
        None => String::from("unread"),
    };
    let dark = if after == 0 {
        "; at zero the panel is dark"
    } else if raw.max != 0 && u64::from(after) * 100 < u64::from(raw.max) * 5 {
        "; under 5%, near the lowest"
    } else {
        ""
    };
    format!(
        "BACKLIGHT {} set by {}: before the display {before}, after {after} ({}), max {}{dark}",
        raw.name,
        raw.owner,
        share(after),
        raw.max
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line says which driver owns the backlight and what it did to it,
    /// for a report like Fennec's of the lowest brightness as the GPU
    /// started.
    #[test]
    fn the_line_names_the_driver_and_its_levels_before_and_after() {
        let raw = Raw {
            name: "intel_backlight",
            owner: "i915 0000:00:02.0",
            max: 96000,
        };
        assert_eq!(
            report(Some(raw), Some(48000), 960),
            "BACKLIGHT intel_backlight set by i915 0000:00:02.0: before the display 48000 \
             (50%), after 960 (1%), max 96000; under 5%, near the lowest"
        );
        assert_eq!(
            report(Some(raw), None, 0),
            "BACKLIGHT intel_backlight set by i915 0000:00:02.0: before the display unread, \
             after 0 (0%), max 96000; at zero the panel is dark"
        );
        assert_eq!(
            report(Some(raw), Some(96000), 96000),
            "BACKLIGHT intel_backlight set by i915 0000:00:02.0: before the display 96000 \
             (100%), after 96000 (100%), max 96000"
        );
        assert!(report(None, None, 0).starts_with("BACKLIGHT none: "));
    }

    const INTEL: Raw<'static> = Raw {
        name: "intel_backlight",
        owner: "i915 0000:00:02.0",
        max: 96000,
    };

    /// dev64's Dell: firmware that asks for Windows 2012 or later and an
    /// i915 backlight of its own, where the keys stepped ACPI's `_BCM` from
    /// 100 while the panel's own PWM stayed at 25%. As Linux, the GPU's own
    /// backlight takes them.
    #[test]
    fn windows_2012_firmware_with_a_gpu_backlight_gives_the_keys_to_it() {
        let choice = choose(Some(INTEL), 0x17, true, false);
        assert_eq!(choice.control, Control::Native);
        assert_eq!(
            choice.line,
            "BACKLIGHT keys: intel_backlight of i915 0000:00:02.0 takes the brightness keys: the \
             firmware asked _OSI (\"Windows 2022\"), Windows 2012 or later, so as Linux the \
             GPU's own backlight is used and ACPI video's _BCM is left alone"
        );
        assert_eq!(
            choose(Some(INTEL), OSI_WINDOWS_2012, true, false).control,
            Control::Native
        );
        let amd = Raw {
            name: "amdgpu_bl1",
            owner: "amdgpu 0000:c4:00.0",
            max: 255,
        };
        assert_eq!(
            choose(Some(amd), 0x0e, true, false).control,
            Control::Native
        );
    }

    /// Older firmware keeps ACPI video where it has a `_BCM`, as Linux;
    /// without one, or with `--panel-backlight`, the GPU's own takes them.
    #[test]
    fn older_firmware_keeps_acpi_video_where_it_has_one() {
        let choice = choose(Some(INTEL), 0x0b, true, false);
        assert_eq!(choice.control, Control::AcpiVideo);
        assert_eq!(
            choice.line,
            "BACKLIGHT keys: ACPI video's _BCM takes the brightness keys: the firmware asked _OSI \
             (\"Windows 2009\") and of nothing from Windows 2012 on, so as Linux intel_backlight \
             of i915 0000:00:02.0 is left to it (--panel-backlight takes it)"
        );
        assert!(
            choose(Some(INTEL), 0, true, false)
                .line
                .contains("asked _OSI of no Windows version")
        );
        assert_eq!(
            choose(Some(INTEL), 0x0b, false, false).control,
            Control::Native
        );
        assert_eq!(
            choose(Some(INTEL), 0x0b, true, true).control,
            Control::Native
        );
    }

    /// No backlight of the GPU's own, one without levels, or nouveau's
    /// unasked: ACPI video's `_BCM` keeps the keys.
    #[test]
    fn without_a_usable_gpu_backlight_acpi_video_keeps_the_keys() {
        assert_eq!(choose(None, 0x17, true, true).control, Control::AcpiVideo);
        let none = Raw { max: 0, ..INTEL };
        assert_eq!(
            choose(Some(none), 0x17, true, true).control,
            Control::AcpiVideo
        );
        let nouveau = Raw {
            name: "nv_backlight",
            owner: "nouveau 0000:01:00.0",
            max: 100,
        };
        assert_eq!(
            choose(Some(nouveau), 0x17, true, false).control,
            Control::AcpiVideo
        );
        assert_eq!(
            choose(Some(nouveau), 0x17, false, false).control,
            Control::AcpiVideo
        );
        assert_eq!(
            choose(Some(nouveau), 0x17, true, true).control,
            Control::Native
        );
    }

    #[test]
    fn osi_names_follow_acpicas_values() {
        assert_eq!(osi_name(0), None);
        assert_eq!(osi_name(0x01), Some("Windows 2000"));
        assert_eq!(osi_name(0x0b), Some("Windows 2009"));
        assert_eq!(osi_name(OSI_WINDOWS_2012), Some("Windows 2012"));
        assert_eq!(osi_name(0x0e), Some("Windows 2015"));
        assert_eq!(osi_name(0x17), Some("Windows 2022"));
        assert_eq!(osi_name(0x18), None);
    }

    /// A panel dark or near it once the display is taken goes back to the
    /// level it held before, or to the maximum where that was dim too; one
    /// lit is left as the firmware or the user had it.
    #[test]
    fn a_dim_panel_is_raised_to_the_level_it_had() {
        assert_eq!(raised(Some(24800), 24800, 96000), None);
        assert_eq!(raised(Some(4800), 4800, 96000), None);
        assert_eq!(raised(Some(48000), 960, 96000), Some(48000));
        assert_eq!(raised(Some(48000), 0, 96000), Some(48000));
        assert_eq!(raised(Some(960), 0, 96000), Some(96000));
        assert_eq!(raised(None, 0, 255), Some(255));
        assert_eq!(raised(Some(500), 0, 255), Some(255));
        assert_eq!(raised(None, 0, 0), None);
    }

    #[test]
    fn oled_496k_steps_monotonically_down_and_up() {
        let max = 496_000;
        let mut cur = max;
        let mut down = alloc::vec![cur];
        for _ in 0..20 {
            let next = step(cur, max, NOTIFY_DEC).unwrap();
            if next == cur {
                break;
            }
            assert!(next < cur);
            cur = next;
            down.push(cur);
        }
        assert_eq!(down.len(), 16);
        assert_eq!(*down.last().unwrap(), 7_440);
        // Further DEC stays at the non-zero floor.
        assert_eq!(step(cur, max, NOTIFY_DEC), Some(7_440));

        let mut up = alloc::vec![cur];
        for _ in 0..20 {
            let next = step(cur, max, NOTIFY_INC).unwrap();
            if next == cur {
                break;
            }
            assert!(next > cur);
            cur = next;
            up.push(cur);
        }
        assert_eq!(up.len(), 16);
        assert_eq!(*up.last().unwrap(), max);
    }

    #[test]
    fn pwm_255_and_cycle_work() {
        assert_eq!(step(255, 255, NOTIFY_CYCLE), Some(4));
        assert_eq!(step(0, 255, NOTIFY_INC), Some(4));
        assert_eq!(step(0, 255, NOTIFY_DEC), Some(4));
        assert_eq!(step(0, 0, NOTIFY_INC), None);
    }

    /// dev64's Dell (0.6.5 test 6): the firmware's 0x88 as macOS started
    /// set intel_backlight from 24800 (another boot 96000) to 0 of 96000,
    /// and the screen went black. ZERO and OFF, and any other event, leave
    /// the panel as it is.
    #[test]
    fn zero_and_off_leave_the_panel_as_it_is() {
        for current in [24_800, 96_000, 0] {
            assert_eq!(step(current, 96_000, NOTIFY_ZERO), None);
            assert_eq!(step(current, 96_000, NOTIFY_OFF), None);
            assert_eq!(step(current, 96_000, 0x80), None);
        }
    }

    /// No press steps a backlight to 0: from any level, on any number of
    /// levels, up, down and cycle land between the lowest stop (1.5%, at
    /// least 1) and the maximum; i915's intel_backlight of 96000 bottoms
    /// out at 1440.
    #[test]
    fn no_step_reaches_zero() {
        for max in [1, 2, 3, 7, 64, 100, 255, 1000, 96_000, 496_000, u32::MAX] {
            let floor = stop_level(max, STOPS_PER_MILLE[0]);
            assert!(floor >= 1);
            for current in [0, 1, floor, max / 3, max / 2, max, u32::MAX] {
                for event in [NOTIFY_INC, NOTIFY_DEC, NOTIFY_CYCLE] {
                    let to = step(current, max, event).unwrap();
                    assert!(
                        (floor..=max).contains(&to),
                        "{max} {current} {event:#x} -> {to}"
                    );
                }
            }
        }
        let mut level = 96_000;
        for _ in 0..40 {
            level = step(level, 96_000, NOTIFY_DEC).unwrap();
        }
        assert_eq!(level, 1_440);
    }

    /// dev64's Dell (0.6.5 test 5): brightness keys did nothing and the log
    /// could not say whether any notification came. Each source of a press,
    /// and each other notification, is named the first time it arrives.
    #[test]
    fn each_notification_source_is_named_once() {
        let named = Named::<3>::new();
        let lcd = "\\_SB_.PC00.GFX0.LCD_";
        assert!(named.first(lcd, NOTIFY_INC));
        assert!(!named.first(lcd, NOTIFY_INC));
        assert!(named.first(lcd, NOTIFY_DEC));
        assert!(named.first("\\_SB_.AMW0", 0xd0));
        assert!(!named.first(lcd, NOTIFY_DEC));
        // Full: nothing new is named.
        assert!(!named.first("\\_SB_.HIDD", 0xc0));
        assert_eq!(
            notify_line(Some(lcd), NOTIFY_INC),
            "BACKLIGHT key up: from ACPI Notify 0x86 on \\_SB_.PC00.GFX0.LCD_ (each source named \
             once; the GPU panel backlight or HOST ACPI backlight lines say what it stepped)"
        );
        assert!(
            notify_line(None, NOTIFY_DEC)
                .starts_with("BACKLIGHT key down: from ACPI Notify 0x87 on an unnamed device")
        );
        assert_eq!(
            notify_line(Some("\\_SB_.AMW0"), 0xd0),
            "HOST ACPI notify 0xd0 on \\_SB_.AMW0 (each device's value named once)"
        );
        // ZERO and OFF step nothing ([`step`]), and their line says so.
        assert_eq!(
            notify_line(Some(lcd), NOTIFY_ZERO),
            "BACKLIGHT key to zero: from ACPI Notify 0x88 on \\_SB_.PC00.GFX0.LCD_ (each source \
             named once; it leaves the panel's brightness as it is, as Linux leaves the GPU's \
             own backlight)"
        );
        assert!(notify_line(None, NOTIFY_OFF).starts_with(
            "BACKLIGHT key off: from ACPI Notify 0x89 on an unnamed device (each source named \
             once; it leaves"
        ));
    }
}
