// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright 2004-2005 Red Hat, Inc.
//! AHCI power cases.
use super::*;
#[test]
fn link_power_policy_follows_port_and_device_features() {
    // Reference: libata ata_eh_link_set_lpm.
    let host = CAP_AGGRESSIVE_LPM | CAP_SLUMBER | CAP_PARTIAL;
    // Hotplug-capable and eSATA ports, and hosts without LPM states,
    // stay at maximum power.
    assert!(!Lpm::new(host, 0, COMMAND_HOTPLUG).allowed);
    assert!(!Lpm::new(host | CAP_EXTERNAL, 0, COMMAND_EXTERNAL).allowed);
    assert!(Lpm::new(host, 0, COMMAND_EXTERNAL).allowed);
    assert!(!Lpm::new(CAP_AGGRESSIVE_LPM, 0, 0).allowed);
    assert!(Lpm::new(CAP_AGGRESSIVE_LPM, CAP2_DEVICE_SLEEP, 0).allowed);

    let (mut fixture, _clock) = recovering(identify_page("S1", 1024));
    fixture.disk.lpm = Lpm {
        hipm: true,
        dipm: true,
        ..Lpm::new(host, 0, 0)
    };
    let link = Link::new(&[]);
    block_on(fixture.disk.configure_lpm(&link, DEVICE_TRIES)).unwrap();
    // DIPM off and on around Partial and Slumber allowed with ALPE.
    assert_eq!(link.issued.get(), 2);
    assert_eq!(link.writes_to(PORT_SATA_CONTROL), [0x400]);
    assert_ne!(link.read32(PORT_COMMAND) & COMMAND_AGGRESSIVE_LPM, 0);
    assert_eq!(fixture.disk.lpm.policy, LPM_MED_POWER_WITH_DIPM);

    // A hard reset wakes the link to maximum power before revalidating,
    // then restores the policy; without HIPM, ALPE stays off.
    fixture.disk.lpm.hipm = false;
    let link = Link::new(&[Fault::Timeout]);
    assert_eq!(
        fixture
            .disk
            .issue_on(&link, ATA_FLUSH_CACHE_EXT, 0, 0, 0, false),
        Ok(())
    );
    let controls = link.writes_to(PORT_SATA_CONTROL);
    assert!(controls.ends_with(&[0x700, 0x400]), "{controls:x?}");
    assert_eq!(link.read32(PORT_COMMAND) & COMMAND_AGGRESSIVE_LPM, 0);
    assert_eq!(fixture.disk.lpm.policy, LPM_MED_POWER_WITH_DIPM);

    // A failure with two tries left disables LPM; the old policy stays.
    // (The revalidation's IDENTIFY data reported no DIPM.)
    fixture.disk.lpm.dipm = true;
    let link = Link::new(&[Fault::Timeout]);
    assert!(matches!(
        block_on(fixture.disk.set_lpm(&link, LPM_MAX_POWER, 2)),
        Err(BlockError::Expired(expired)) if expired.step.starts_with("ATA SET FEATURES (0xef)")
    ));
    assert!(!fixture.disk.lpm.allowed);
    assert_eq!(fixture.disk.lpm.policy, LPM_MED_POWER_WITH_DIPM);
}

/// IDENTIFY data of an NCQ disk of this model, which starts link power
/// saving itself too.
fn samsung_page(model: &str) -> [u8; 512] {
    let mut page = identify_page("S1", 1024);
    let mut text = model.as_bytes().to_vec();
    text.resize(2 * IDENTIFY_MODEL.len(), b' ');
    for pair in text.chunks_mut(2) {
        pair.swap(0, 1);
    }
    page[2 * IDENTIFY_MODEL.start..2 * IDENTIFY_MODEL.end].copy_from_slice(&text);
    for (word, value) in [(76, 1u16 << 8 | 0x6), (78, SATA_FEATURE_DIPM)] {
        page[2 * word..2 * word + 2].copy_from_slice(&value.to_le_bytes());
    }
    page
}

#[test]
fn a_samsung_870_keeps_its_link_at_full_power_behind_amd_and_ati_controllers_alone() {
    // Reference: libata ata_dev_config_lpm, ATA_QUIRK_NO_LPM_ON_ATI_AND_AMD.
    const VENDOR_ASMEDIA: u16 = 0x1b21;
    let configure = |model: &str, vendor: u16| {
        let page = samsung_page(model);
        let found = identify(&page).unwrap();
        assert!(found.dipm);
        let (mut fixture, _clock) = recovering(page);
        fixture.disk.ncq.host = true;
        fixture.disk.vendor = vendor;
        fixture.disk.lpm = Lpm {
            hipm: true,
            dipm: true,
            ..Lpm::new(CAP_AGGRESSIVE_LPM | CAP_SLUMBER | CAP_PARTIAL, 0, 0)
        };
        let link = Link::new(&[]);
        // As firmware may leave it.
        link.registers.borrow_mut()[PORT_COMMAND / 4] |= COMMAND_AGGRESSIVE_LPM;
        block_on(fixture.disk.configure(&link, &found)).unwrap();
        block_on(fixture.disk.configure_lpm(&link, DEVICE_TRIES)).unwrap();
        let saving = link.read32(PORT_COMMAND) & COMMAND_AGGRESSIVE_LPM != 0;
        let control = link.writes_to(PORT_SATA_CONTROL).pop().unwrap();
        let named = fixture.disk.full_power_for_host();
        assert_eq!(named, fixture.disk.lpm.policy == LPM_MAX_POWER);
        // A port without link power management is no news.
        fixture.disk.lpm.allowed = false;
        assert!(!fixture.disk.full_power_for_host());
        (fixture.disk.lpm.policy, saving, control)
    };
    let full = (LPM_MAX_POWER, false, SATA_CONTROL_POWER);
    let saving = (LPM_MED_POWER_WITH_DIPM, true, SATA_CONTROL_NO_DEVICE_SLEEP);
    for model in [
        "Samsung SSD 860 EVO 1TB",
        "Samsung SSD 870 QVO 1TB",
        "SAMSUNG MZ7LH960HAJR",
    ] {
        assert_eq!(configure(model, VENDOR_AMD), full, "{model}");
        assert_eq!(configure(model, VENDOR_ATI), full, "{model}");
        assert_eq!(configure(model, INTEL), saving, "{model}");
        assert_eq!(configure(model, VENDOR_ASMEDIA), saving, "{model}");
    }
    // Another disk saves power behind an AMD controller.
    assert_eq!(configure("Samsung SSD 850 EVO", VENDOR_AMD), saving);
}

#[test]
fn a_samsung_870_takes_no_queued_commands_behind_an_ati_controller_alone() {
    // Reference: libata ata_dev_config_ncq, ATA_QUIRK_NO_NCQ_ON_ATI.
    let queues = |model: &str, vendor: u16| {
        let found = identify(&samsung_page(model)).unwrap();
        assert!(found.ncq);
        let (mut fixture, _clock) = recovering(samsung_page(model));
        fixture.disk.ncq.host = true;
        fixture.disk.vendor = vendor;
        block_on(fixture.disk.configure(&Link::new(&[]), &found)).unwrap();
        fixture.disk.ncq.enabled()
    };
    for model in [
        "Samsung SSD 860 EVO 1TB",
        "Samsung SSD 870 QVO 1TB",
        "SAMSUNG MZ7LH960HAJR",
    ] {
        assert!(!queues(model, VENDOR_ATI), "{model}");
        assert!(queues(model, VENDOR_AMD), "{model}");
        assert!(queues(model, INTEL), "{model}");
    }
    assert!(queues("Samsung SSD 850 EVO", VENDOR_ATI));
}

#[test]
fn a_started_port_knows_its_controllers_vendor() {
    for (vendor, full_power) in [(VENDOR_AMD, true), (VENDOR_ATI, true), (INTEL, false)] {
        let _clock = crate::test_clock::virtualize();
        let mut registers = Box::new([0u32; 32]);
        registers[PORT_SATA_STATUS / 4] = DEVICE_PRESENT;
        registers[PORT_SIGNATURE / 4] = SIGNATURE_ATA;
        let mut memory = vec![0u64; 32768];
        let start = memory.as_mut_ptr() as u64;
        // SAFETY: the model's registers and memory outlive the port and its
        // disk; there is no physical device.
        let (port, mut dma) = unsafe {
            (
                Mmio::new(registers.as_mut_ptr() as u64, size_of_val(&registers[..])),
                RegionAllocator::new(start..start + (memory.len() * 8) as u64),
            )
        };
        let started = Disk::start(
            port,
            Controller {
                vendor,
                capabilities: CAP_64BIT | CAP_AGGRESSIVE_LPM | CAP_SLUMBER | CAP_PARTIAL,
                capabilities_2: 0,
            },
            Clock {
                ticks_per_microsecond: 1,
            },
            &mut dma,
            Control::model(Rc::new(MinimumModel::default())),
        );
        // Nothing answers IDENTIFY: the refusal keeps the disk as built.
        let Err(mut refusal) = started else {
            panic!("a silent port must refuse");
        };
        let disk = refusal._kept.get_mut().disk.as_mut().expect("a built disk");
        disk.quirks = quirks::NO_LPM_ON_ATI_AND_AMD;
        assert_eq!(disk.full_power_for_host(), full_power, "{vendor:x}");
    }
}

#[test]
fn devslp_uses_reported_timing_and_port_capabilities() {
    // Reference: ata_dev_config_devslp and ahci_set_aggressive_devslp.
    let mut page = identify_page("S1", 1024);
    page[2 * 78..2 * 78 + 2].copy_from_slice(&(1u16 << 8).to_le_bytes());
    let found = identify(&page).unwrap();
    let (mut fixture, _clock) = recovering(page);
    // One buffer answers all three log reads: the directory lists the
    // IDENTIFY DEVICE data log, whose page 0 lists SATA Settings.
    let log = &mut fixture.disk.table.bytes_mut()[LOG_DATA..LOG_DATA + 512];
    (log[8], log[9], log[2 * 0x30]) = (1, LOG_SATA_SETTINGS, 1);
    let link = Link::new(&[]);
    block_on(fixture.disk.configure(&link, &found)).unwrap();
    assert!(fixture.disk.devslp);
    assert_eq!(link.issued.get(), 3);

    // Firmware's aggressive DevSleep is turned off on the way to
    // max_power, before SControl lifts the restrictions.
    fixture.disk.lpm.capabilities_2 = CAP2_DEVICE_SLEEP | CAP2_AGGRESSIVE_DEVICE_SLEEP;
    link.registers.borrow_mut()[PORT_DEVICE_SLEEP / 4] = 0x3;
    block_on(fixture.disk.apply_lpm(&link, LPM_MAX_POWER)).unwrap();
    assert_eq!(link.writes_to(PORT_DEVICE_SLEEP), [DEVICE_SLEEP_PRESENT]);
    let table = fixture.disk.table.bytes();
    assert_eq!(
        [table[2], table[3], table[12]],
        [ATA_SET_FEATURES, 0x90, 0x09]
    );
    let order: Vec<usize> = link
        .writes
        .borrow()
        .iter()
        .filter(|(at, _)| matches!(*at, PORT_DEVICE_SLEEP | PORT_SATA_CONTROL))
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(order, [PORT_DEVICE_SLEEP, PORT_SATA_CONTROL]);

    // Without the IDENTIFY DEVICE data log the disk gets NO_ID_DEV_LOG.
    fixture.disk.table.bytes_mut()[LOG_DATA + 2 * 0x30] = 0;
    block_on(fixture.disk.configure(&link, &found)).unwrap();
    assert!(!fixture.disk.devslp);
    assert_ne!(fixture.disk.quirks & quirks::NO_ID_DEV_LOG, 0);
}

#[test]
fn flush_opcode_follows_write_cache_capabilities() {
    let identify = |defaults: u16, enabled: u16, commands: u16| {
        move |index: usize| match index {
            IDENTIFY_DEFAULTS => defaults,
            IDENTIFY_ENABLED_1 => enabled,
            IDENTIFY_COMMANDS_2 => commands,
            _ => 0,
        }
    };
    let cache = ENABLED_1_WRITE_CACHE;
    let ext = WORD_VALID | COMMANDS_2_LBA48 | COMMANDS_2_FLUSH_EXT;
    assert_eq!(
        flush_command(identify(WORD_VALID, cache, ext)),
        Some(ATA_FLUSH_CACHE_EXT)
    );
    // Without the extended command, or with word 83 unsigned.
    assert_eq!(
        flush_command(identify(WORD_VALID, cache, ext & !COMMANDS_2_FLUSH_EXT)),
        Some(ATA_FLUSH_CACHE)
    );
    assert_eq!(
        flush_command(identify(WORD_VALID, cache, ext & !WORD_VALID)),
        Some(ATA_FLUSH_CACHE)
    );
    // A disabled or unreported write cache needs no flush.
    assert_eq!(flush_command(identify(WORD_VALID, 0, ext)), None);
    assert_eq!(flush_command(identify(0, cache, ext)), None);

    let mut fixture = Fixture::new();
    fixture.disk.flush = None;
    let issued = fixture.disk.port.read32(PORT_ISSUE);
    assert_eq!(fixture.disk.flush_cache(), Ok(()));
    assert_eq!(fixture.disk.port.read32(PORT_ISSUE), issued);
    fixture.disk.fault = Some(BlockError::Timeout);
    assert_eq!(fixture.disk.flush_cache(), Err(BlockError::Timeout));
}
