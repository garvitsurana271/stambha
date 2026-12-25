//! The fork's hand-written options against the startup lines a stick
//! holds: each in every place on each line, twice, and with bad values, so
//! no option of the fork's changes what a line setup wrote means.
use super::*;
use crate::laptop::{self, Choice, Facts};
use alloc::{format, string::String, vec, vec::Vec};

/// The plain `macOS` startup choice of a tester's stick, as setup wrote it
/// (its ECID and network made up), one option and its value a group.
const MACOS: [&str; 9] = [
    "--storage @disk",
    "--nor @disk",
    "--preboot @disk",
    "--ecid 0x0000000000001234",
    "--guest-network",
    "--wifi HomeNet",
    "--wifi-country IN",
    "--input",
    "--guest-pes 8",
];

/// The stick's startup choices: `macOS`, then the ones hand-written from it.
fn stick_lines() -> Vec<Vec<String>> {
    let base: Vec<String> = MACOS.iter().map(|group| String::from(*group)).collect();
    let with = |extra: &[&str]| {
        let mut line = base.clone();
        line.extend(extra.iter().map(|group| String::from(*group)));
        line
    };
    vec![
        base.clone(),
        with(&["--laptop off"]),
        with(&["--profile", "--laptop off"]),
        with(&["--bluetooth-lend", "--laptop off"]),
        with(&["--acpi-hardware"]),
    ]
}

/// The lines setup itself writes (its Preboot, bundle and Install lines),
/// which must parse and serialize exactly as they are.
fn setup_lines() -> Vec<Vec<String>> {
    let groups = |groups: &[&str]| groups.iter().map(|g| String::from(*g)).collect::<Vec<_>>();
    let storage = format!("--storage {DISK}");
    let nor = format!("--nor {DISK}");
    let preboot = format!("--preboot {DISK}");
    vec![
        groups(&[
            &storage,
            &nor,
            &preboot,
            "--ecid 0x0000000000001234",
            "--external-disks",
            "--guest-network",
        ]),
        groups(&[&storage, &nor, "--bundle \\EFI\\stela\\r"]),
        groups(&[
            &storage,
            &nor,
            "--bundle \\stela\\boot\\22A\\r",
            "--ecid 0x0000000000000001",
            "--install \\stela\\install\\22A\\payload.json",
            "--install-source 33333333-4444-5555-6666-777777777777",
            "--development-restore",
        ]),
    ]
}

/// `--system` and `groups`, with `inserted` before group `at`.
fn line(groups: &[String], inserted: &[(&str, usize)]) -> String {
    let mut text = String::from("--system");
    for at in 0..=groups.len() {
        for (option, _) in inserted.iter().filter(|(_, place)| *place == at) {
            text.push(' ');
            text.push_str(option);
        }
        if let Some(group) = groups.get(at) {
            text.push(' ');
            text.push_str(group);
        }
    }
    text
}

/// One of the fork's hand-written options: its spellings, what each sets,
/// and the errors a bad value and a second copy give.
struct Fork {
    valid: &'static [&'static str],
    set: fn(&mut System, &str),
    bad: &'static [(&'static str, Error)],
    /// `None` for a flag a second copy of which is accepted, as `--profile`.
    duplicate: Option<Error>,
}

fn value(option: &str) -> &str {
    option.split_once(' ').map_or("", |(_, value)| value)
}

fn on(option: &str) -> bool {
    value(option) == "on"
}

fn forks() -> [Fork; 39] {
    [
        Fork {
            valid: &["--prompt-jobs on", "--prompt-jobs off"],
            set: |o, t| o.prompt_jobs = Some(on(t)),
            bad: &[
                ("--prompt-jobs", Error::PromptJobs),
                ("--prompt-jobs 1", Error::PromptJobs),
            ],
            duplicate: Some(Error::DuplicatePromptJobs),
        },
        Fork {
            valid: &["--acpi-hardware"],
            set: |o, _| o.acpi_hardware = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--no-acpi-hardware"],
            set: |o, _| o.no_acpi_hardware = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &[
                "--asus-mode performance",
                "--asus-mode turbo",
                "--asus-mode silent",
                "--asus-mode off",
            ],
            set: |o, t| o.asus_mode = Some(AsusMode::parse(value(t)).unwrap()),
            bad: &[
                ("--asus-mode", Error::AsusMode),
                ("--asus-mode balanced", Error::AsusMode),
                ("--asus-mode Performance", Error::AsusMode),
            ],
            duplicate: Some(Error::DuplicateAsusMode),
        },
        Fork {
            valid: &["--keep-running-on-panic"],
            set: |o, _| o.keep_running_on_panic = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--cpu-balanced"],
            set: |o, _| o.cpu_balanced = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--no-cpu-balanced"],
            set: |o, _| o.no_cpu_balanced = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--panel-backlight"],
            set: |o, _| o.panel_backlight = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--intel-wifi-wide"],
            set: |o, _| o.intel_wifi_wide = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--no-intel-wifi-wide"],
            set: |o, _| o.no_intel_wifi_wide = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--intel-bluetooth-rom"],
            set: |o, _| o.intel_bluetooth_rom = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--intel-wifi-7000"],
            set: |o, _| o.intel_wifi_7000 = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--tlbi-keep on", "--tlbi-keep off"],
            set: |o, t| o.tlbi_keep = Some(on(t)),
            bad: &[
                ("--tlbi-keep", Error::TlbiKeep),
                ("--tlbi-keep yes", Error::TlbiKeep),
                ("--tlbi-keep ON", Error::TlbiKeep),
                ("--tlbi-keep 1", Error::TlbiKeep),
            ],
            duplicate: Some(Error::DuplicateTlbiKeep),
        },
        Fork {
            valid: &["--share-aliases on", "--share-aliases off"],
            set: |o, t| o.share_aliases = Some(on(t)),
            bad: &[
                ("--share-aliases", Error::ShareAliases),
                ("--share-aliases yes", Error::ShareAliases),
                ("--share-aliases ON", Error::ShareAliases),
                ("--share-aliases 1", Error::ShareAliases),
            ],
            duplicate: Some(Error::DuplicateShareAliases),
        },
        Fork {
            valid: &["--refill-cap 0", "--refill-cap 512", "--refill-cap 8192"],
            set: |o, t| o.refill_cap = Some(value(t).parse().unwrap()),
            bad: &[
                ("--refill-cap", Error::RefillCap),
                ("--refill-cap 8193", Error::RefillCap),
                ("--refill-cap on", Error::RefillCap),
                ("--refill-cap 0x10", Error::RefillCap),
            ],
            duplicate: Some(Error::DuplicateRefillCap),
        },
        Fork {
            valid: &["--refill-learn on", "--refill-learn off"],
            set: |o, t| o.refill_learn = Some(on(t)),
            bad: &[
                ("--refill-learn", Error::RefillLearn),
                ("--refill-learn yes", Error::RefillLearn),
                ("--refill-learn ON", Error::RefillLearn),
                ("--refill-learn 1", Error::RefillLearn),
            ],
            duplicate: Some(Error::DuplicateRefillLearn),
        },
        Fork {
            valid: &["--tlbi-verify-check"],
            set: |o, _| o.tlbi_verify_check = true,
            bad: &[],
            duplicate: Some(Error::DuplicateTlbiVerifyCheck),
        },
        Fork {
            valid: &["--host-core on", "--host-core off"],
            set: |o, t| o.host_core = Some(on(t)),
            bad: &[
                ("--host-core", Error::HostCore),
                ("--host-core true", Error::HostCore),
                ("--host-core 1", Error::HostCore),
            ],
            duplicate: Some(Error::DuplicateHostCore),
        },
        Fork {
            valid: &["--gpu-aspm off", "--gpu-aspm firmware"],
            set: |o, t| o.gpu_aspm = Some(GpuAspm::parse(value(t)).unwrap()),
            bad: &[
                ("--gpu-aspm", Error::GpuAspm),
                ("--gpu-aspm on", Error::GpuAspm),
                ("--gpu-aspm performance", Error::GpuAspm),
            ],
            duplicate: Some(Error::DuplicateGpuAspm),
        },
        Fork {
            valid: &["--hle"],
            set: |o, _| o.hle = true,
            bad: &[],
            duplicate: Some(Error::DuplicateHle),
        },
        Fork {
            valid: &["--hle-off bzero", "--hle-off memmove,strlen"],
            set: |o, t| {
                o.hle_off = match value(t) {
                    "bzero" => vec![stela_engine::hle::Id::Bzero],
                    _ => vec![
                        stela_engine::hle::Id::Memmove,
                        stela_engine::hle::Id::Strlen,
                    ],
                }
            },
            bad: &[
                ("--hle-off", Error::HleId),
                ("--hle-off nosuch", Error::HleId),
                ("--hle-off memmove,", Error::HleId),
            ],
            duplicate: Some(Error::DuplicateHle),
        },
        Fork {
            valid: &["--tier2 on", "--tier2 off"],
            set: |o, t| o.tier2 = Some(on(t)),
            bad: &[
                ("--tier2", Error::Tier2),
                ("--tier2 yes", Error::Tier2),
                ("--tier2 ON", Error::Tier2),
            ],
            duplicate: Some(Error::DuplicateTier2),
        },
        Fork {
            valid: &["--tier2-check"],
            set: |o, _| o.tier2_check = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--pack-preload on", "--pack-preload off"],
            set: |o, t| o.pack_preload = Some(on(t)),
            bad: &[
                ("--pack-preload", Error::PackPreload),
                ("--pack-preload yes", Error::PackPreload),
                ("--pack-preload OFF", Error::PackPreload),
            ],
            duplicate: Some(Error::DuplicatePackPreload),
        },
        Fork {
            valid: &["--host-cursor on", "--host-cursor off"],
            set: |o, t| o.host_cursor = Some(on(t)),
            bad: &[
                ("--host-cursor", Error::HostCursor),
                ("--host-cursor yes", Error::HostCursor),
                ("--host-cursor ON", Error::HostCursor),
            ],
            duplicate: Some(Error::DuplicateHostCursor),
        },
        Fork {
            valid: &["--i915-guc auto", "--i915-guc off", "--i915-guc on"],
            set: |o, t| o.i915_guc = crate::intel_guc::Setting::parse(&t["--i915-guc ".len()..]),
            bad: &[
                ("--i915-guc", Error::I915Guc),
                ("--i915-guc OFF", Error::I915Guc),
                ("--i915-guc 0", Error::I915Guc),
            ],
            duplicate: Some(Error::DuplicateI915Guc),
        },
        Fork {
            valid: &[
                "--intel-gpu-driver auto",
                "--intel-gpu-driver i915",
                "--intel-gpu-driver xe",
            ],
            set: |o, t| {
                o.intel_gpu_driver =
                    crate::intel_driver::Choice::parse(&t["--intel-gpu-driver ".len()..])
            },
            bad: &[
                ("--intel-gpu-driver", Error::IntelGpuDriver),
                ("--intel-gpu-driver XE", Error::IntelGpuDriver),
                ("--intel-gpu-driver amdgpu", Error::IntelGpuDriver),
            ],
            duplicate: Some(Error::DuplicateIntelGpuDriver),
        },
        Fork {
            valid: &["--audio"],
            set: |o, _| o.audio = true,
            bad: &[],
            duplicate: Some(Error::DuplicateAudio),
        },
        Fork {
            valid: &["--no-audio"],
            set: |o, _| o.no_audio = true,
            bad: &[],
            duplicate: Some(Error::DuplicateNoAudio),
        },
        Fork {
            valid: &["--no-bluetooth-lend"],
            set: |o, _| o.no_bluetooth_lend = true,
            bad: &[],
            duplicate: Some(Error::DuplicateNoBluetoothLend),
        },
        Fork {
            valid: &["--iphone-tethering"],
            set: |o, _| o.iphone_tethering = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--no-iphone-tethering"],
            set: |o, _| o.no_iphone_tethering = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--store-esp"],
            set: |o, _| o.store_esp = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--io-cstates"],
            set: |o, _| o.io_cstates = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--realtek-link-per-run"],
            set: |o, _| o.realtek_link_per_run = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--network-retarget"],
            set: |o, _| o.network_retarget = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--disk-look-any-pe"],
            set: |o, _| o.disk_look_any_pe = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--profile-loops"],
            set: |o, _| o.profile_loops = true,
            bad: &[],
            duplicate: None,
        },
        Fork {
            valid: &["--skip-late-nvidia"],
            set: |o, _| o.skip_late_nvidia = true,
            bad: &[],
            duplicate: None,
        },
    ]
}

/// `--core-trial` is a read-only boot of its own: on any line that names
/// a disk or a network it is refused, wherever it stands, so a stray copy
/// never boots a stick's macOS without its disks.
#[test]
fn core_trial_anywhere_on_a_stick_or_setup_line_is_refused() {
    for groups in all_lines() {
        for at in 0..=groups.len() {
            let text = line(&groups, &[("--core-trial", at)]);
            assert_eq!(
                System::parse(&text),
                Err(Error::Constraint(Constraint::CoreTrial)),
                "{text}"
            );
        }
    }
    let trial = "--system --bundle \\stela\\boot\\m2u\\r --storage-ram 0x200000000 --native-cores 16 --core-trial";
    assert!(round_trip(trial).core_trial);
}

fn all_lines() -> Vec<Vec<String>> {
    let mut lines = stick_lines();
    lines.extend(setup_lines());
    lines
}

#[test]
fn setup_lines_and_the_stick_s_choices_mean_what_they_meant() {
    for groups in setup_lines() {
        let text = line(&groups, &[]);
        assert_eq!(round_trip(&text).to_string(), text);
    }
    for groups in stick_lines() {
        let options = round_trip(&line(&groups, &[]));
        // None of the fork's options is set by a line that does not hold it.
        let held = |option: &str| groups.iter().any(|g| g.starts_with(option));
        assert_eq!(options.acpi_hardware, held("--acpi-hardware"));
        assert!(!options.no_acpi_hardware);
        assert_eq!(options.asus_mode, None);
        assert!(!options.keep_running_on_panic);
        assert_eq!(options.tlbi_keep(), (false, false));
        assert!(!options.host_core());
        assert_eq!(options.gpu_aspm, None);
        assert!(!options.hle && options.hle_off.is_empty());
        assert!(!options.core_trial);
        // The boot's defaults turn it on (apply_feature_defaults).
        assert!(!options.iphone_tethering && !options.no_iphone_tethering);
        assert!(options.tier2.is_none() && !options.tier2_check && !options.tier2_runs());
        assert!(options.pack_preload.is_none() && !options.pack_preload());
        assert!(options.host_cursor.is_none() && options.host_cursor());
        assert_eq!(options.i915_guc, None);
        assert_eq!(options.i915_guc(), crate::intel_guc::Setting::Auto);
        assert_eq!(options.intel_gpu_driver, None);
        assert_eq!(
            options.intel_gpu_driver(),
            crate::intel_driver::Choice::Auto
        );
        // No line setup or the stick writes gives the guest a speaker;
        // the boot's defaults do (apply_feature_defaults).
        assert!(!options.audio && !options.no_audio && !options.no_bluetooth_lend);
        assert!(!options.store_esp);
        assert!(!options.io_cstates);
        assert!(!options.realtek_link_per_run);
        assert!(!options.network_retarget);
        assert!(!options.disk_look_any_pe);
        // `--profile` alone does not count self-loops.
        assert!(!options.profile_loops);
        assert!(!options.skip_late_nvidia);
    }
}

#[test]
fn the_firmware_read_finds_its_option_in_a_line_that_does_not_parse_yet() {
    assert!(skips_late_nvidia(
        b"--system --storage @disk --skip-late-nvidia\n"
    ));
    for line in [
        &b"--system --storage @disk"[..],
        b"",
        b"--skip-late-nvidia",
        b"--system --skip-late-nvidia-x",
        b"--system --skip-late-nvidia \xff",
    ] {
        assert!(!skips_late_nvidia(line));
    }
}

#[test]
fn each_fork_option_means_the_same_in_every_place_of_every_line() {
    let mut checked = 0;
    for groups in all_lines() {
        let plain = System::parse(&line(&groups, &[])).unwrap();
        for fork in forks() {
            for option in fork.valid {
                let mut expected = plain.clone();
                (fork.set)(&mut expected, option);
                for at in 0..=groups.len() {
                    let text = line(&groups, &[(option, at)]);
                    assert_eq!(round_trip(&text), expected, "{text}");
                    checked += 1;
                }
            }
        }
    }
    // 8 lines of 3 to 11 groups, 19 spellings.
    assert!(checked > 1000, "{checked}");
}

#[test]
fn a_second_copy_anywhere_is_refused_or_changes_nothing() {
    for groups in all_lines() {
        let plain = System::parse(&line(&groups, &[])).unwrap();
        for fork in forks() {
            let first = fork.valid[0];
            let second = fork.valid[fork.valid.len() - 1];
            for i in 0..=groups.len() {
                for j in i..=groups.len() {
                    let text = line(&groups, &[(first, i), (second, j)]);
                    match &fork.duplicate {
                        Some(error) => {
                            assert_eq!(System::parse(&text), Err(*error), "{text}")
                        }
                        None => {
                            let mut expected = plain.clone();
                            (fork.set)(&mut expected, first);
                            assert_eq!(System::parse(&text), Ok(expected), "{text}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_bad_value_anywhere_is_its_option_s_own_error() {
    for groups in all_lines() {
        for fork in forks() {
            for (bad, error) in fork.bad {
                for at in 0..=groups.len() {
                    let text = line(&groups, &[(bad, at)]);
                    assert_eq!(System::parse(&text), Err(*error), "{text}");
                }
            }
        }
    }
}

/// A laptop's facts as the FA608 reads them, with ACPI hardware mode
/// running.
const LAPTOP: Facts = Facts {
    pm_profile: Some(2),
    battery: true,
    lid: true,
    precision_touchpad: true,
    trackpad_port: true,
    hardware: laptop::Hardware::Running,
};

#[test]
fn laptop_off_takes_nothing_and_leaves_acpi_hardware_on() {
    let base = line(&stick_lines()[0], &[]);
    let mut off = System::parse(&format!("{base} --laptop off --acpi-hardware")).unwrap();
    let plan = laptop::plan(&off, LAPTOP);
    for choice in [plan.battery, plan.lid, plan.brightness_keys, plan.trackpad] {
        assert_eq!(choice, Choice::Skipped("--laptop off"));
    }
    plan.apply(&mut off);
    assert!(off.acpi_hardware);
    assert_eq!((off.battery, off.lid, off.trackpad), (None, None, None));
    assert!(!off.brightness_keys);
    // The battery + lid choice: auto, so the laptop takes its features too.
    let mut auto = System::parse(&format!("{base} --acpi-hardware")).unwrap();
    let plan = laptop::plan(&auto, LAPTOP);
    plan.apply(&mut auto);
    assert!(auto.acpi_hardware && auto.brightness_keys);
    assert_eq!(auto.battery, Some(Battery::Host));
    assert_eq!(auto.lid, Some(Lid::Method));
    assert_eq!(auto.trackpad, Some(GuestTrackpad::Mt2));
    assert!(plan.takes_brightness_keys());
}

#[test]
fn profile_takes_the_host_core_and_the_tlbi_keep_beside_it() {
    let base = line(&stick_lines()[0], &[]);
    let speed = "--profile --tlbi-keep on --tlbi-verify-check --host-core on";
    let options = round_trip(&format!("{base} {speed}"));
    assert!(options.profile && options.parallel && options.host_core());
    assert_eq!(options.tlbi_keep(), (true, true));
    // Eight PEs and a host core on a 16-thread laptop.
    assert_eq!(
        crate::host_core::plan(options.host_core(), options.parallel, 8, 16),
        crate::host_core::Plan::Reserve { executors: 9 }
    );
    // The profile entry as the stick has it (`--laptop off`) with them.
    let profiled = round_trip(&format!("{base} --profile --laptop off {speed}"));
    assert_eq!(profiled.laptop(), Laptop::Off);
    assert_eq!(profiled.tlbi_keep(), (true, true));
}
