//! Whether a boot gives macOS its own Wi-Fi hardware: Apple's PCIe root
//! complex with the modeled BCM4387 behind port 0 (`stela_soc::bcm4387`),
//! which macOS's Wi-Fi menu drives through the host's own Wi-Fi station.
//!
//! It is on by default wherever the guest network's host adapter is a
//! supported Wi-Fi chip, and nowhere else: a boot whose guest network is
//! wired, or that has none, presents exactly what it did before, and says
//! nothing about it. `--no-wifi-native` turns it off and wins over every
//! other option; `--wifi-native` presents the chip whatever the adapter,
//! and `--wifi-native-port` the root complex with a neutral function only,
//! as they did when the path was opt-in.
//!
//! The chip falls back to the USB Ethernet bridge by itself when macOS's
//! driver cannot use it (`stela_soc::bcm4387::host::Watch`), so the
//! default costs no one their network. A macOS panic in the path's drivers
//! turns the default off for the boots after it ([`panic_record`]) until a
//! boot that presents the chip starts them without one.
pub mod panic_record;

pub use panic_record::{Driver, Record};

use alloc::{format, string::String};

/// What the root complex's port 0 presents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The modeled BCM4387 Wi-Fi function.
    Chip,
    /// A neutral function no driver claims (`--wifi-native-port`).
    Port,
}

/// What the options ask for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// `--wifi-native`.
    pub chip: bool,
    /// `--wifi-native-port`.
    pub port: bool,
    /// `--no-wifi-native`.
    pub off: bool,
}

/// Why the choice is what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// `--no-wifi-native`.
    TurnedOff,
    /// `--wifi-native`.
    AskedChip,
    /// `--wifi-native-port`.
    AskedPort,
    /// The default: the guest network's adapter is a Wi-Fi chip.
    WifiAdapter,
    /// The default: the guest network's adapter is wired.
    WiredAdapter,
    /// The default: the guest has no network.
    NoGuestNetwork,
    /// The default would be on (a Wi-Fi adapter), but an earlier boot's
    /// macOS panicked in the path's drivers ([`panic_record::earlier`]).
    EarlierPanic,
}

/// What a boot presents, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub stage: Option<Stage>,
    pub why: Why,
    /// Whether the guest network's adapter is a Wi-Fi chip.
    wifi: bool,
    /// The earlier boots' panic record, if any.
    earlier: Option<Record>,
}

/// The choice for a boot that `asked`, whose guest network's host adapter
/// is a Wi-Fi chip (`Some(true)`), wired (`Some(false)`), or absent, after
/// the `earlier` boots' panic record. A record turns only the default off:
/// an option that asks for the path is followed, and a boot that presents
/// the chip with it is the one that can end the record.
pub fn choose(asked: Asked, guest_adapter_wifi: Option<bool>, earlier: Option<Record>) -> Choice {
    let wifi = guest_adapter_wifi == Some(true);
    let (stage, why) = if asked.off {
        (None, Why::TurnedOff)
    } else if asked.chip {
        (Some(Stage::Chip), Why::AskedChip)
    } else if asked.port {
        (Some(Stage::Port), Why::AskedPort)
    } else {
        match guest_adapter_wifi {
            Some(true) if earlier.is_some() => (None, Why::EarlierPanic),
            Some(true) => (Some(Stage::Chip), Why::WifiAdapter),
            Some(false) => (None, Why::WiredAdapter),
            None => (None, Why::NoGuestNetwork),
        }
    };
    Choice {
        stage,
        why,
        wifi,
        earlier,
    }
}

/// Whether native Wi-Fi is off whatever the guest network's adapter turns
/// out to be: `--no-wifi-native`, or the `earlier` boots' panic record where
/// no option asks for the path. Known before the adapter is, for the Wi-Fi
/// chips' scan-only start ([`scan_only`]).
pub fn turned_off(asked: Asked, earlier: Option<Record>) -> bool {
    asked.off || (earlier.is_some() && !asked.chip && !asked.port)
}

impl Choice {
    /// The boot log's line for the choice; none for a boot the default
    /// leaves as it was, so that it reads as before.
    pub fn line(&self) -> Option<String> {
        let told = self.earlier.map(Record::told);
        let mut line = match (self.why, told) {
            (Why::WifiAdapter, _) => String::from(
                "WIFI NATIVE on by default: the guest network's host adapter is Wi-Fi, so macOS \
                 gets its own Wi-Fi hardware and menu (--no-wifi-native turns it off)",
            ),
            (Why::AskedChip, None) => String::from("WIFI NATIVE on: --wifi-native"),
            (Why::AskedChip, Some(told)) => format!(
                "WIFI NATIVE on: --wifi-native, though on an earlier boot {told}; if its \
                 drivers start without a panic, native Wi-Fi is on by default again"
            ),
            (Why::AskedPort, _) => String::from("WIFI NATIVE port only: --wifi-native-port"),
            (Why::TurnedOff, _) if self.wifi => String::from(
                "WIFI NATIVE off: --no-wifi-native; macOS's network is the USB Ethernet bridge",
            ),
            (Why::EarlierPanic, told) => format!(
                "WIFI NATIVE off: on an earlier boot {}, so this boot gives macOS the USB \
                 Ethernet bridge, as --no-wifi-native would; --wifi-native tries native Wi-Fi \
                 again, and a boot whose Wi-Fi drivers start without a panic turns it back on",
                told.unwrap_or_default()
            ),
            (Why::TurnedOff | Why::WiredAdapter | Why::NoGuestNetwork, _) => return None,
        };
        line.push('\n');
        Some(line)
    }

    /// The record line this boot writes to keep native Wi-Fi off for the
    /// boots after it: one for every boot that has the earlier boots'
    /// record and does not present the chip. A boot that presents it writes
    /// none here; its own panic, if any, is its record.
    pub fn record_line(&self) -> Option<String> {
        let record = self.earlier?;
        (self.stage != Some(Stage::Chip)).then(|| {
            Record {
                driver: record.driver,
                kept: true,
            }
            .line()
        })
    }
}

/// Whether a boot with no Wi-Fi network set still starts the PC's Wi-Fi
/// chips, scanning only, so that macOS's own menu can join a network: a
/// boot with a guest network (`guest_network`), native Wi-Fi not turned off,
/// and no install's own client (`host_client`) that would wait for a link
/// no network gives. With a network set (`network_set`) the chips start as
/// they always did.
pub fn scan_only(off: bool, guest_network: bool, host_client: bool, network_set: bool) -> bool {
    !off && guest_network && !host_client && !network_set
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_on_by_default_for_a_wifi_guest_adapter_and_nowhere_else() {
        let default = Asked::default();
        assert_eq!(choose(default, Some(true), None).stage, Some(Stage::Chip));
        assert_eq!(choose(default, Some(false), None).stage, None);
        assert_eq!(choose(default, None, None).stage, None);
        assert!(
            choose(default, Some(true), None)
                .line()
                .unwrap()
                .contains("on by default")
        );
        // A boot the default leaves alone says nothing new.
        assert_eq!(choose(default, Some(false), None).line(), None);
        assert_eq!(choose(default, None, None).line(), None);
    }

    #[test]
    fn the_off_switch_wins_and_the_old_options_keep_their_meaning() {
        let off = Asked {
            off: true,
            chip: true,
            port: true,
        };
        assert_eq!(choose(off, Some(true), None).stage, None);
        assert!(
            choose(off, Some(true), None)
                .line()
                .unwrap()
                .contains("--no-wifi-native")
        );
        assert_eq!(
            choose(off, Some(false), None).line(),
            None,
            "nothing was on"
        );
        let chip = Asked {
            chip: true,
            ..Asked::default()
        };
        assert_eq!(choose(chip, Some(false), None).stage, Some(Stage::Chip));
        assert_eq!(choose(chip, None, None).stage, Some(Stage::Chip));
        let port = Asked {
            port: true,
            ..Asked::default()
        };
        assert_eq!(choose(port, Some(true), None).stage, Some(Stage::Port));
        let both = Asked {
            chip: true,
            port: true,
            off: false,
        };
        assert_eq!(choose(both, Some(true), None).stage, Some(Stage::Chip));
    }

    #[test]
    fn wifi_chips_start_scanning_only_for_a_guest_with_no_network_set() {
        assert!(scan_only(false, true, false, false));
        assert!(!scan_only(true, true, false, false), "turned off");
        assert!(!scan_only(false, false, false, false), "no guest network");
        assert!(!scan_only(false, true, true, false), "an install's client");
        assert!(!scan_only(false, true, false, true), "a network is set");
    }

    /// Test 6's boot 40 panicked in `AppleOLYHAL`: the next boot, whose
    /// adapter is the same Wi-Fi chip, presents no chip, says why, keeps
    /// the record for the boots after it and starts no scan-only chip; an
    /// option that asks for the path is still followed.
    #[test]
    fn an_earlier_panic_turns_only_the_default_off_and_is_carried() {
        let record = Some(Record {
            driver: Driver::OlyHal,
            kept: false,
        });
        let default = Asked::default();
        let off = choose(default, Some(true), record);
        assert_eq!(off.stage, None);
        assert_eq!(off.why, Why::EarlierPanic);
        let line = off.line().unwrap();
        assert!(line.starts_with("WIFI NATIVE off: "), "{line}");
        assert!(line.contains("com.apple.driver.AppleOLYHAL"), "{line}");
        assert!(line.contains("--wifi-native tries"), "{line}");
        assert_eq!(
            off.record_line().as_deref(),
            Some("WIFI NATIVE RECORD kept-off driver=AppleOLYHAL build=0.6.5\n")
        );
        assert!(turned_off(default, record));
        assert!(!scan_only(turned_off(default, record), true, false, false));
        // The default without a record, as before.
        let on = choose(default, Some(true), None);
        assert_eq!(on.stage, Some(Stage::Chip));
        assert_eq!(on.record_line(), None);
        assert!(!turned_off(default, None));
        // --wifi-native presents the chip and writes no carried record: its
        // own boot decides.
        let chip = Asked {
            chip: true,
            ..Asked::default()
        };
        let asked = choose(chip, Some(true), record);
        assert_eq!(asked.stage, Some(Stage::Chip));
        assert!(asked.line().unwrap().contains("though on an earlier boot"));
        assert_eq!(asked.record_line(), None);
        assert!(!turned_off(chip, record));
        // A boot without the chip for another reason carries it too.
        for (asked, adapter) in [
            (
                Asked {
                    off: true,
                    ..Asked::default()
                },
                Some(true),
            ),
            (default, Some(false)),
            (default, None),
            (
                Asked {
                    port: true,
                    ..Asked::default()
                },
                Some(true),
            ),
        ] {
            let choice = choose(asked, adapter, record);
            assert_ne!(choice.stage, Some(Stage::Chip));
            assert!(choice.record_line().is_some(), "{asked:?} {adapter:?}");
        }
    }
}
