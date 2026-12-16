use super::*;
use alloc::string::ToString;

/// A 52 Wh pack at a 15.4 V design voltage, three quarters full,
/// discharging at 15.4 W: the shape of an mWh laptop firmware.
fn energy() -> Readings {
    Readings {
        unit: Unit::Energy,
        design_capacity: Some(52_000),
        full_charge_capacity: Some(48_000),
        design_voltage_mv: Some(15_400),
        warning_capacity: Some(4_800),
        low_capacity: Some(1_540),
        cycle_count: Some(42),
        state: Some(DISCHARGING),
        rate: Some(15_400),
        remaining_capacity: Some(36_000),
        voltage_mv: Some(16_000),
        model: Name::new(b"A32-K55"),
        serial: Name::new(b"0123"),
    }
}

/// A 5000 mAh pack a quarter full, charging at 2.4 A: an mAh firmware.
fn charge() -> Readings {
    Readings {
        unit: Unit::Charge,
        design_capacity: Some(5_000),
        full_charge_capacity: Some(4_800),
        design_voltage_mv: Some(11_550),
        warning_capacity: Some(480),
        low_capacity: Some(150),
        cycle_count: None,
        state: Some(CHARGING),
        rate: Some(2_400),
        remaining_capacity: Some(1_200),
        voltage_mv: Some(12_000),
        model: Name::new(b"Pack"),
        serial: Name::default(),
    }
}

#[test]
fn energy_firmware_converts_every_capacity_and_the_rate_through_the_design_voltage() {
    let battery = BatteryState::from_readings(&energy(), Some(false));
    assert_eq!(battery.status, Status::Discharging);
    // mWh * 1000 / mV, rounded to the nearest mAh.
    assert_eq!(battery.design_mah, Some(3_377));
    assert_eq!(battery.full_mah, Some(3_117));
    assert_eq!(battery.remaining_mah, Some(2_338));
    assert_eq!(battery.warning_mah, Some(312));
    assert_eq!(battery.low_mah, Some(100));
    // 15.4 W at the 15.4 V the capacities were converted with, not 16 V.
    assert_eq!(battery.current_ma, Some(-1_000));
    assert_eq!(battery.power_mw, Some(15_400));
    assert_eq!(battery.voltage_mv, Some(16_000));
    // The percentage and times come from the firmware's own units.
    assert_eq!(battery.percent, Some(75));
    assert_eq!(battery.time_to_empty_min, Some(140));
    assert_eq!(battery.time_to_full_min, None);
    assert_eq!(battery.cycle_count, Some(42));
    assert!(!battery.critical);
    assert_eq!(battery.model.text(), b"A32-K55");
}

#[test]
fn energy_firmware_without_a_design_voltage_converts_through_the_present_one() {
    let readings = Readings {
        design_voltage_mv: None,
        ..energy()
    };
    let battery = BatteryState::from_readings(&readings, Some(false));
    assert_eq!(battery.full_mah, Some(3_000));
    assert_eq!(battery.remaining_mah, Some(2_250));
    assert_eq!(battery.current_ma, Some(-963));
    // A zero design voltage is no voltage either.
    let zero = Readings {
        design_voltage_mv: Some(0),
        ..energy()
    };
    assert_eq!(
        BatteryState::from_readings(&zero, Some(false)).full_mah,
        Some(3_000)
    );
}

#[test]
fn charge_firmware_keeps_its_units_and_derives_power_from_the_present_voltage() {
    let battery = BatteryState::from_readings(&charge(), Some(true));
    assert_eq!(battery.status, Status::Charging);
    assert_eq!(
        (battery.design_mah, battery.full_mah, battery.remaining_mah),
        (Some(5_000), Some(4_800), Some(1_200))
    );
    assert_eq!(battery.current_ma, Some(2_400));
    assert_eq!(battery.power_mw, Some(28_800));
    assert_eq!(battery.percent, Some(25));
    assert_eq!(battery.time_to_full_min, Some(90));
    assert_eq!(battery.time_to_empty_min, None);
    assert_eq!(battery.cycle_count, None);
}

#[test]
fn unknown_values_stay_unknown_and_no_voltage_converts_no_energy() {
    let readings = Readings {
        design_voltage_mv: None,
        voltage_mv: None,
        rate: None,
        cycle_count: None,
        ..energy()
    };
    let battery = BatteryState::from_readings(&readings, Some(false));
    assert_eq!(
        (battery.design_mah, battery.full_mah, battery.remaining_mah),
        (None, None, None)
    );
    assert_eq!((battery.current_ma, battery.power_mw), (None, None));
    assert_eq!(battery.voltage_mv, None);
    // The percentage needs no voltage.
    assert_eq!(battery.percent, Some(75));
    // An unknown rate discharges, as Linux's nonzero test counts it, with
    // no time estimate.
    assert_eq!(battery.status, Status::Discharging);
    assert_eq!(battery.time_to_empty_min, None);

    let unknown = Readings {
        remaining_capacity: None,
        full_charge_capacity: None,
        design_capacity: None,
        state: None,
        ..charge()
    };
    let on_battery = BatteryState::from_readings(&unknown, Some(false));
    assert_eq!(on_battery.percent, None);
    assert_eq!(on_battery.time_to_full_min, None);
    // Unknown state bits: discharging off AC, not charging on it.
    assert_eq!(on_battery.status, Status::Discharging);
    assert_eq!(
        BatteryState::from_readings(&unknown, Some(true)).status,
        Status::NotCharging
    );
    assert_eq!(
        BatteryState::from_readings(&unknown, None).status,
        Status::NotCharging
    );
}

#[test]
fn the_percentage_rounds_to_nearest_falls_back_to_the_design_capacity_and_holds_at_100() {
    let at = |remaining, full, design| {
        let readings = Readings {
            remaining_capacity: remaining,
            full_charge_capacity: full,
            design_capacity: design,
            ..charge()
        };
        BatteryState::from_readings(&readings, Some(true)).percent
    };
    assert_eq!(at(Some(1), Some(3), None), Some(33));
    assert_eq!(at(Some(2), Some(3), None), Some(67));
    assert_eq!(at(Some(0), Some(3), None), Some(0));
    assert_eq!(at(Some(4_900), Some(4_800), None), Some(100));
    // Linux's ACPI_BATTERY_CAPACITY_VALID: zero is no full charge capacity.
    assert_eq!(at(Some(2_500), Some(0), Some(5_000)), Some(50));
    assert_eq!(at(Some(2_500), None, Some(5_000)), Some(50));
    assert_eq!(at(Some(2_500), None, None), None);
    assert_eq!(at(Some(2_500), Some(0), Some(0)), None);
}

#[test]
fn status_follows_linux_for_a_full_a_charge_limited_and_an_idle_battery() {
    let with = |state, rate, remaining, full, design, ac| {
        let readings = Readings {
            state,
            rate,
            remaining_capacity: remaining,
            full_charge_capacity: full,
            design_capacity: design,
            ..charge()
        };
        BatteryState::from_readings(&readings, ac)
    };
    // No bit and full: full, with no current and no time.
    let full = with(Some(0), Some(0), Some(4_800), Some(4_800), None, Some(true));
    assert_eq!(full.status, Status::Full);
    assert_eq!(full.current_ma, Some(0));
    assert_eq!(
        (full.time_to_full_min, full.time_to_empty_min),
        (None, None)
    );
    assert_eq!(full.percent, Some(100));
    // Full by the design capacity when the full charge capacity is unknown.
    let design = with(Some(0), Some(0), Some(5_000), None, Some(5_000), Some(true));
    assert_eq!(design.status, Status::Full);
    // No bit, not full: not charging; nor is an empty one full.
    assert_eq!(
        with(Some(0), Some(0), Some(4_000), Some(4_800), None, Some(true)).status,
        Status::NotCharging
    );
    assert_eq!(
        with(Some(0), Some(0), Some(0), Some(0), Some(0), Some(true)).status,
        Status::NotCharging
    );
    // Charging bit at full with no rate: not charging; with a rate, charging.
    assert_eq!(
        with(
            Some(CHARGING),
            Some(0),
            Some(4_800),
            Some(4_800),
            None,
            Some(true)
        )
        .status,
        Status::NotCharging
    );
    assert_eq!(
        with(
            Some(CHARGING),
            Some(5),
            Some(4_800),
            Some(4_800),
            None,
            Some(true)
        )
        .status,
        Status::Charging
    );
    // The charge-limiting bit: not charging.
    let limited = with(
        Some(CHARGE_LIMITING),
        Some(0),
        Some(3_840),
        Some(4_800),
        None,
        Some(true),
    );
    assert_eq!(limited.status, Status::NotCharging);
    assert_eq!(limited.current_ma, Some(0));
    // Discharging bit with no rate: idle on AC, discharging off it.
    assert_eq!(
        with(
            Some(DISCHARGING),
            Some(0),
            Some(3_000),
            Some(4_800),
            None,
            Some(true)
        )
        .status,
        Status::NotCharging
    );
    let idle = with(
        Some(DISCHARGING),
        Some(0),
        Some(3_000),
        Some(4_800),
        None,
        Some(false),
    );
    assert_eq!(idle.status, Status::Discharging);
    assert_eq!(idle.current_ma, Some(0));
    assert_eq!(idle.time_to_empty_min, None);
    // Both bits: discharging wins, as in Linux.
    assert_eq!(
        with(
            Some(DISCHARGING | CHARGING),
            Some(100),
            Some(3_000),
            Some(4_800),
            None,
            Some(true)
        )
        .status,
        Status::Discharging
    );
}

#[test]
fn critical_is_the_firmware_bit_or_the_low_capacity_while_discharging() {
    let with = |state, remaining| {
        let readings = Readings {
            state: Some(state),
            remaining_capacity: Some(remaining),
            rate: Some(800),
            ..charge()
        };
        BatteryState::from_readings(&readings, Some(state & DISCHARGING == 0))
    };
    assert!(with(DISCHARGING | CRITICAL, 1_000).critical);
    assert!(with(CRITICAL, 1_000).critical);
    assert!(with(DISCHARGING, 150).critical);
    assert!(!with(DISCHARGING, 151).critical);
    // The bit alone is the firmware's own word; the low capacity is not.
    assert!(with(DISCHARGING | CRITICAL, 1_000).critical_bit);
    assert!(with(CRITICAL, 1_000).critical_bit);
    assert!(!with(DISCHARGING, 150).critical_bit);
    // At the low capacity on AC, charging: not critical.
    assert!(!with(CHARGING, 150).critical);
    // No low capacity, or a zero one, takes nothing from the bit.
    let unset = Readings {
        state: Some(DISCHARGING),
        low_capacity: Some(0),
        remaining_capacity: Some(0),
        ..charge()
    };
    assert!(!BatteryState::from_readings(&unset, Some(false)).critical);
}

#[test]
fn the_full_capacity_falls_back_to_the_design_capacity_as_the_percentage_does() {
    for full in [None, Some(0)] {
        let readings = Readings {
            full_charge_capacity: full,
            ..energy()
        };
        let battery = BatteryState::from_readings(&readings, Some(false));
        assert_eq!(battery.full_mah, battery.design_mah);
        assert_eq!(battery.full_mah, Some(3_377));
        assert_eq!(battery.percent, Some(69));
    }
}

#[test]
fn a_reading_is_complete_with_a_percentage_a_remaining_and_a_full_capacity() {
    let missing = |readings: Readings| BatteryState::from_readings(&readings, Some(true)).missing();
    assert_eq!(missing(energy()), None);
    assert_eq!(missing(charge()), None);
    // An EC not ready yet: _BST's remaining capacity unknown.
    assert_eq!(
        missing(Readings {
            remaining_capacity: None,
            ..charge()
        }),
        Some("percentage")
    );
    // No full charge and no design capacity.
    for capacity in [None, Some(0)] {
        assert_eq!(
            missing(Readings {
                full_charge_capacity: capacity,
                design_capacity: capacity,
                ..charge()
            }),
            Some("percentage")
        );
    }
    // An mWh firmware with no voltage converts no capacity: the percentage
    // alone would leave B0UC and B0CM 0.
    assert_eq!(
        missing(Readings {
            design_voltage_mv: None,
            voltage_mv: Some(0),
            ..energy()
        }),
        Some("remaining capacity")
    );
}

#[test]
fn a_reading_at_0_is_no_battery_to_attach() {
    let battery = |readings: Readings| BatteryState::from_readings(&readings, Some(true));
    // A firmware's fixed `_BST` package before its EC answers, or a pulled
    // battery: a remaining capacity of 0, so 0%.
    let empty = battery(Readings {
        remaining_capacity: Some(0),
        ..charge()
    });
    assert_eq!((empty.percent, empty.remaining_mah), (Some(0), Some(0)));
    assert!(empty.reads_empty());
    assert_eq!(empty.missing(), Some("charge above 0"));
    // 20 of 4800 mAh rounds to 0%, which macOS reads as empty too.
    let rounded = battery(Readings {
        remaining_capacity: Some(20),
        ..charge()
    });
    assert_eq!(
        (rounded.percent, rounded.remaining_mah),
        (Some(0), Some(20))
    );
    assert_eq!(rounded.missing(), Some("charge above 0"));
    // As is a remaining charge of 0 at any percentage.
    let drained = BatteryState {
        remaining_mah: Some(0),
        ..battery(charge())
    };
    assert_eq!(drained.percent, Some(25));
    assert_eq!(drained.missing(), Some("charge above 0"));
    // 1% is a battery to attach.
    let low = battery(Readings {
        remaining_capacity: Some(48),
        ..charge()
    });
    assert_eq!(low.percent, Some(1));
    assert!(!low.reads_empty());
    assert_eq!(low.missing(), None);
    // An unknown value is named before a 0.
    assert_eq!(
        BatteryState {
            full_mah: None,
            ..empty
        }
        .missing(),
        Some("full charge capacity")
    );
}

#[test]
fn a_low_capacity_counts_only_below_a_tenth_of_the_full_one() {
    let with = |low, full, design| {
        let readings = Readings {
            state: Some(DISCHARGING),
            low_capacity: low,
            full_charge_capacity: full,
            design_capacity: design,
            remaining_capacity: Some(400),
            rate: Some(800),
            ..charge()
        };
        BatteryState::from_readings(&readings, Some(false))
    };
    // 479 of 4800 is below a tenth: trusted, and 400 is under it.
    let trusted = with(Some(479), Some(4_800), None);
    assert!(trusted.low_trusted && trusted.critical);
    // A tenth or more, the whole capacity, or zero: ignored, and only the
    // firmware's critical bit is left.
    for low in [Some(480), Some(600), Some(4_800), Some(0), None] {
        let battery = with(low, Some(4_800), None);
        assert!(!battery.low_trusted && !battery.critical, "{low:?}");
    }
    // Against the design capacity when the full charge capacity is unknown.
    assert!(with(Some(450), None, Some(5_000)).low_trusted);
    assert!(!with(Some(450), None, None).low_trusted);
    // Ignored, the bit still makes it critical.
    let readings = Readings {
        state: Some(DISCHARGING | CRITICAL),
        low_capacity: Some(4_800),
        ..charge()
    };
    assert!(BatteryState::from_readings(&readings, Some(false)).critical);
}

#[test]
fn the_thresholds_name_the_warning_and_low_capacities_and_an_ignored_low() {
    let battery = |readings: Readings| BatteryState::from_readings(&readings, Some(false));
    assert_eq!(
        battery(energy()).thresholds().to_string(),
        "warning=312 mAh low=100 mAh"
    );
    let bogus = Readings {
        low_capacity: Some(600),
        ..charge()
    };
    assert_eq!(
        battery(bogus).thresholds().to_string(),
        "warning=480 mAh low=600 mAh (ignored: not below a tenth of full)"
    );
    let unknown = Readings {
        warning_capacity: None,
        low_capacity: None,
        ..charge()
    };
    assert_eq!(
        battery(unknown).thresholds().to_string(),
        "warning=? mAh low=? mAh"
    );
}

#[test]
fn names_keep_31_bytes_up_to_the_first_nul() {
    assert_eq!(Name::new(b"serial\0ignored").text(), b"serial");
    let long = [b'x'; 40];
    assert_eq!(Name::new(&long).text(), &long[..31]);
    assert_eq!(Name::new(&long).padded()[31], 0);
    assert_eq!(Name::new(b"").text(), b"");
    let mut padded = [0u8; 32];
    padded[..4].copy_from_slice(b"Pack");
    assert_eq!(Name::new(b"Pack").padded(), &padded);
    // Bytes no printable ASCII character is are '?'; a NUL still ends it.
    assert_eq!(Name::new(b"A\x01B\x7fC\xffD ~\0E").text(), b"A?B?C?D ~");
    assert_eq!(Name::new(&[0x80; 40]).text(), &[b'?'; 31]);
}

#[test]
fn summaries_differ_where_macos_would_act_and_nowhere_else() {
    let snapshot = |readings: Readings, ac| PowerSnapshot {
        ac_online: ac,
        battery: Some(BatteryState::from_readings(&readings, ac)),
    };
    let base = snapshot(energy(), Some(false));
    // Voltage and rate jitter change no summary.
    let jitter = snapshot(
        Readings {
            voltage_mv: Some(15_900),
            rate: Some(15_000),
            ..energy()
        },
        Some(false),
    );
    assert_eq!(base.summary(), jitter.summary());
    let step = snapshot(
        Readings {
            remaining_capacity: Some(35_500),
            ..energy()
        },
        Some(false),
    );
    let plugged = snapshot(energy(), Some(true));
    let none = PowerSnapshot {
        ac_online: Some(false),
        battery: None,
    };
    let unknown = PowerSnapshot {
        ac_online: None,
        battery: None,
    };
    let packs = [base, step, plugged, none, unknown].map(|s| s.summary().pack());
    for (index, pack) in packs.iter().enumerate() {
        assert_ne!(*pack, 0);
        assert!(!packs[..index].contains(pack), "{index}");
    }
    assert_eq!(
        base.summary(),
        Summary {
            ac_online: Some(false),
            status: Some(Status::Discharging),
            percent: Some(75),
            critical: false,
        }
    );
}

#[test]
fn the_log_line_names_percent_status_power_and_charge() {
    let snapshot = PowerSnapshot {
        ac_online: Some(false),
        battery: Some(BatteryState::from_readings(&energy(), Some(false))),
    };
    assert_eq!(
        snapshot.to_string(),
        "battery 75% discharging 15.4 W ac=0 charge=2338/3117 mAh design=3377 mAh \
         voltage=16000 mV current=-1000 mA cycles=42 empty_in=140 min"
    );
    let unknown = Readings {
        design_voltage_mv: None,
        voltage_mv: None,
        rate: None,
        cycle_count: None,
        remaining_capacity: None,
        state: Some(DISCHARGING | CRITICAL),
        ..energy()
    };
    let critical = PowerSnapshot {
        ac_online: None,
        battery: Some(BatteryState::from_readings(&unknown, None)),
    };
    assert_eq!(
        critical.to_string(),
        "battery ?% discharging ? W ac=? charge=?/? mAh design=? mAh \
         voltage=? mV current=? mA cycles=? critical"
    );
    let charging = PowerSnapshot {
        ac_online: Some(true),
        battery: Some(BatteryState::from_readings(&charge(), Some(true))),
    };
    assert_eq!(
        charging.to_string(),
        "battery 25% charging 28.8 W ac=1 charge=1200/4800 mAh design=5000 mAh \
         voltage=12000 mV current=2400 mA cycles=? full_in=90 min"
    );
    let none = PowerSnapshot {
        ac_online: Some(true),
        battery: None,
    };
    assert_eq!(none.to_string(), "battery none ac=1");
}

#[cfg(feature = "native-acpi")]
#[test]
fn a_control_method_batterys_snapshot_carries_its_units_unknowns_and_cycle_count() {
    use super::super::battery::{self, Extended, Information, Snapshot, State};
    let information = Information {
        unit: battery::Unit::Energy,
        design_capacity: Some(52_000),
        full_charge_capacity: None,
        rechargeable: Some(true),
        design_voltage_mv: Some(15_400),
        warning_capacity: Some(4_800),
        low_capacity: None,
        low_granularity: None,
        high_granularity: None,
        model: b"A32-K55".to_vec(),
        serial: b"0123".to_vec(),
        chemistry: b"LION".to_vec(),
        oem: b"ASUS".to_vec(),
        extended: Some(Extended {
            revision: 1,
            cycle_count: Some(42),
            accuracy: None,
            maximum_sampling_ms: None,
            minimum_sampling_ms: None,
            maximum_averaging_ms: None,
            minimum_averaging_ms: None,
            swapping_capability: None,
        }),
    };
    let snapshot = Snapshot {
        status: 0x1f,
        information: information.clone(),
        state: State {
            flags: DISCHARGING,
            rate: Some(15_400),
            remaining_capacity: Some(36_000),
            voltage_mv: None,
        },
    };
    let readings = Readings::acpi(&snapshot);
    assert_eq!(readings.unit, Unit::Energy);
    assert_eq!(readings.design_capacity, Some(52_000));
    assert_eq!(readings.full_charge_capacity, None);
    assert_eq!(readings.design_voltage_mv, Some(15_400));
    assert_eq!(readings.warning_capacity, Some(4_800));
    assert_eq!(readings.low_capacity, None);
    assert_eq!(readings.cycle_count, Some(42));
    assert_eq!(readings.state, Some(DISCHARGING));
    assert_eq!(
        (
            readings.rate,
            readings.remaining_capacity,
            readings.voltage_mv
        ),
        (Some(15_400), Some(36_000), None)
    );
    assert_eq!(readings.model.text(), b"A32-K55");
    assert_eq!(readings.serial.text(), b"0123");
    // `_BIF` has no cycle count; unknown state bits stay unknown.
    let older = Snapshot {
        information: Information {
            extended: None,
            unit: battery::Unit::Charge,
            ..information
        },
        state: State {
            flags: u32::MAX,
            ..snapshot.state
        },
        ..snapshot
    };
    let readings = Readings::acpi(&older);
    assert_eq!(readings.unit, Unit::Charge);
    assert_eq!((readings.cycle_count, readings.state), (None, None));
}

#[test]
fn the_test_battery_goes_through_the_same_conversion() {
    let charging = PowerSnapshot::synthetic(80, TestState::Charging);
    assert_eq!(charging.ac_online, Some(true));
    let battery = charging.battery.unwrap();
    assert_eq!(battery.status, Status::Charging);
    assert_eq!(battery.percent, Some(80));
    assert_eq!(
        (battery.remaining_mah, battery.full_mah, battery.design_mah),
        (Some(3_840), Some(4_800), Some(5_000))
    );
    assert_eq!(battery.current_ma, Some(1_600));
    assert_eq!(battery.time_to_full_min, Some(36));
    assert_eq!(battery.model.text(), b"Stela test battery");

    let discharging = PowerSnapshot::synthetic(5, TestState::Discharging);
    assert_eq!(discharging.ac_online, Some(false));
    let battery = discharging.battery.unwrap();
    assert_eq!(battery.status, Status::Discharging);
    assert_eq!(battery.current_ma, Some(-800));
    assert_eq!(battery.percent, Some(5));
    assert_eq!(battery.time_to_empty_min, Some(18));
    assert!(!battery.critical);
    // The least percentage `--test-battery` charges at attaches.
    let least = PowerSnapshot::synthetic(1, TestState::Charging);
    assert_eq!(least.battery.unwrap().missing(), None);

    let full = PowerSnapshot::synthetic(100, TestState::Full);
    let battery = full.battery.unwrap();
    assert_eq!((battery.status, battery.percent), (Status::Full, Some(100)));
    assert_eq!(battery.current_ma, Some(0));
    // Past 100 the percentage holds.
    assert_eq!(
        PowerSnapshot::synthetic(150, TestState::Charging)
            .battery
            .unwrap()
            .percent,
        Some(100)
    );
}

#[test]
fn thinkpad_packs_combine_into_one_discharging_battery() {
    // Internal pack idle and full while the firmware drains the rear one.
    let internal = Readings {
        unit: Unit::Charge,
        design_capacity: Some(2094),
        full_charge_capacity: Some(1216),
        design_voltage_mv: Some(11460),
        warning_capacity: Some(61),
        low_capacity: Some(17),
        cycle_count: Some(489),
        state: Some(0),
        rate: Some(0),
        remaining_capacity: Some(1216),
        voltage_mv: Some(12581),
        ..Readings::default()
    };
    let rear = Readings {
        design_capacity: Some(6220),
        full_charge_capacity: Some(2720),
        warning_capacity: Some(136),
        low_capacity: Some(27),
        cycle_count: Some(612),
        state: Some(DISCHARGING),
        rate: Some(1500),
        remaining_capacity: Some(2310),
        voltage_mv: Some(11900),
        ..internal
    };
    let both = Readings::combine(&[internal, rear]).unwrap();
    assert_eq!(both.full_charge_capacity, Some(3936));
    assert_eq!(both.remaining_capacity, Some(3526));
    assert_eq!(both.design_capacity, Some(8314));
    assert_eq!(both.state, Some(DISCHARGING));
    assert_eq!(both.rate, Some(1500));
    assert_eq!(both.cycle_count, Some(612));
    let state = BatteryState::from_readings(&both, Some(false));
    assert_eq!(state.status, Status::Discharging);
    assert_eq!(state.percent, Some(90));
    // Alone, the idle internal pack reads as a full battery on mains.
    let alone = BatteryState::from_readings(&internal, Some(false));
    assert_eq!(alone.status, Status::Full);

    // Both full on the charger: one full battery.
    let full = Readings::combine(&[
        internal,
        Readings {
            state: Some(0),
            rate: Some(0),
            remaining_capacity: Some(2720),
            ..rear
        },
    ])
    .unwrap();
    let state = BatteryState::from_readings(&full, Some(true));
    assert_eq!(state.status, Status::Full);
    assert_eq!(state.percent, Some(100));

    // A pack in mWh does not add to one in mAh.
    let energy = Readings {
        unit: Unit::Energy,
        ..rear
    };
    assert_eq!(Readings::combine(&[internal, energy]), None);
}
