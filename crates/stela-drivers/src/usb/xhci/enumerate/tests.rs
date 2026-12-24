use super::*;
use crate::bus::dma::TestRegion;
use crate::usb::xhci::model::*;
use alloc::collections::BTreeMap;

#[test]
fn multi_tt_hubs_use_the_status_endpoint_of_alternate_setting_one() {
    // Interface 0 alternate 0 (single TT) and 1 (multi TT), each with
    // an interrupt IN status endpoint of its own.
    let configuration = [
        9, 2, 41, 0, 1, 1, 0, 0xe0, 0, //
        9, 4, 0, 0, 1, HUB_CLASS, 0, 1, 0, //
        7, 5, 0x81, 3, 1, 0, 12, //
        9, 4, 0, 1, 1, HUB_CLASS, 0, 2, 0, //
        7, 5, 0x82, 3, 1, 0, 12,
    ];
    assert_eq!(
        hub_status_endpoint(&configuration, 0).unwrap().address,
        0x81
    );
    assert_eq!(
        hub_status_endpoint(&configuration, MULTI_TT_ALTERNATE)
            .unwrap()
            .address,
        0x82
    );
    assert!(hub_status_endpoint(&configuration, 2).is_none());
}

#[test]
fn port_connections_count_after_a_steady_hundred_milliseconds() {
    // A bounce (connected, changed, gone, back) restarts the window.
    let samples = [(true, true), (false, true), (true, true), (true, false)];
    let mut taken = samples
        .iter()
        .copied()
        .chain(core::iter::repeat((true, false)));
    let mut count = 0;
    let mut waits = 0;
    let connected = debounce_with_delay(
        || {
            count += 1;
            Ok(taken.next().unwrap())
        },
        || {
            waits += 1;
            Ok(())
        },
    );
    assert_eq!(connected, Ok(true));
    // Three changing samples, then four steady ones of 25 ms each.
    assert_eq!(count, 3 + (DEBOUNCE_STABLE_US / DEBOUNCE_STEP_US) as usize);
    assert_eq!(waits, count - 1);
    assert_eq!(
        debounce_with_delay(|| Ok((false, false)), || Ok(())),
        Ok(false)
    );
    let mut flapping = false;
    assert_eq!(
        debounce_with_delay(
            || {
                flapping = !flapping;
                Ok((flapping, true))
            },
            || Ok(())
        ),
        Err(BlockError::Unsupported("USB port connection never settled"))
    );
}

#[test]
fn an_empty_root_port_is_skipped_without_waiting() {
    let mut samples = 0;
    let mut waits = 0;
    let settled = debounce_ports_with_delay(
        3,
        0,
        |_| {
            samples += 1;
            Ok((false, false))
        },
        || {
            waits += 1;
            Ok(())
        },
    );
    assert_eq!(settled, [Ok((false, 0)), Ok((false, 0)), Ok((false, 0))]);
    assert_eq!((samples, waits), (3, 0));
}

/// After a controller reset a device may connect only some time later:
/// one that connects 300 ms after the first sample is debounced and found,
/// and an empty port is declared empty after the settle window.
#[test]
fn a_root_port_that_connects_after_the_reset_is_found_within_the_settle_window() {
    let mut elapsed = [0u64; 2];
    let settled = debounce_ports_with_delay(
        2,
        CONNECT_SETTLE_US,
        |port| {
            let connected = port == 0 && elapsed[port] >= 300_000;
            let changed = connected && elapsed[port] == 300_000;
            elapsed[port] += DEBOUNCE_STEP_US;
            Ok((connected, changed))
        },
        || Ok(()),
    );
    assert_eq!(settled[0], Ok((true, 300_000 + DEBOUNCE_STABLE_US)));
    assert_eq!(settled[1], Ok((false, CONNECT_SETTLE_US)));
}

#[test]
fn connected_root_ports_debounce_in_one_window() {
    let mut first = [true; 4];
    let mut waits = 0;
    let settled = debounce_ports_with_delay(
        4,
        0,
        |port| {
            // Port 2 is empty; the others connect with a change.
            let changed = core::mem::replace(&mut first[port], false);
            Ok((port != 2, changed && port != 2))
        },
        || {
            waits += 1;
            Ok(())
        },
    );
    let stable = Ok((true, DEBOUNCE_STABLE_US));
    assert_eq!(
        settled,
        [stable.clone(), stable.clone(), Ok((false, 0)), stable]
    );
    // Three connected ports share one 100 ms window: 4 waits, not 12.
    assert_eq!(waits, (DEBOUNCE_STABLE_US / DEBOUNCE_STEP_US) as usize);
}

#[test]
fn a_bouncing_root_port_settles_late_and_a_flapping_one_times_out_alone() {
    let mut samples = [0usize; 3];
    let settled = debounce_ports_with_delay(
        3,
        0,
        |port| {
            samples[port] += 1;
            let n = samples[port];
            Ok(match port {
                // Connected, then a bounce at the second sample.
                0 => (n != 2, n <= 3),
                // Never steady.
                1 => (n % 2 == 0, true),
                // A device that was there all along, its change cleared.
                _ => (true, false),
            })
        },
        || Ok(()),
    );
    assert_eq!(
        settled[0],
        Ok((true, DEBOUNCE_STABLE_US + 2 * DEBOUNCE_STEP_US))
    );
    assert_eq!(
        settled[1],
        Err(BlockError::Unsupported("USB port connection never settled"))
    );
    assert_eq!(settled[2], Ok((true, DEBOUNCE_STABLE_US)));
    // A failed wait fails every port still settling.
    assert_eq!(
        debounce_ports_with_delay(2, 0, |_| Ok((true, true)), || Err(BlockError::Timeout)),
        [Err(BlockError::Timeout), Err(BlockError::Timeout)]
    );
}

#[test]
fn a_port_probe_reads_as_the_boot_log_line() {
    let probe = PortProbe {
        port: 3,
        connected: true,
        debounce_us: 100_400,
        reset_us: 61_000,
        enumerate_us: 12_999,
        left: None,
    };
    assert_eq!(
        format!("{probe}"),
        "port=3 connected=true debounce_ms=100 reset_ms=61 enumerate_ms=12"
    );
}

#[test]
fn unavailable_debounce_timing_refuses_before_port_sampling_and_failed_wait_is_explicit() {
    for rate in [0, u64::MAX, (u64::MAX / 2) / 60_000_000 + 1] {
        assert!(
            debounce(
                Minimum::retain(crate::minimum_model::refusing(Clock {
                    ticks_per_microsecond: rate
                })),
                || panic!("unavailable clock sampled real port")
            )
            .is_err()
        );
    }
    assert_eq!(
        debounce_with_delay(|| Ok((true, false)), || Err(BlockError::Timeout)),
        Err(BlockError::Timeout)
    );
}

#[test]
fn hub_ports_past_fifteen_route_as_fifteen() {
    assert_eq!(child_route(0, 0, 3), 3);
    assert_eq!(child_route(0x3, 1, 9), 0x93);
    assert_eq!(child_route(0x3, 1, 20), 0xf3);
    assert_eq!(child_route(0, 4, MAX_HUB_PORTS), 0xf_0000);
}

#[test]
fn the_first_setup_waits_for_set_address_recovery() {
    let mut dma = TestRegion::new(16 * 1024 * 8);
    let (mut controller, model) = address_controller(&mut dma, SUCCESS);
    let attachment = Attachment {
        root_port: 1,
        route: 0,
        tier: 0,
        speed: FULL_SPEED,
        translator: None,
        parent: None,
    };
    let slot = controller.address(attachment, &mut dma).unwrap();
    let request = setup(
        0x80,
        GET_DESCRIPTOR,
        u16::from(DEVICE_DESCRIPTOR) << 8,
        0,
        8,
    );
    assert_eq!(controller.control(slot, request, &[]).unwrap().len(), 8);
    let state = model.borrow();
    assert_eq!(state.commands_seen, [ENABLE_SLOT, ADDRESS_DEVICE]);
    assert_eq!(state.setup_seen, [request]);
    assert!(!state.early_setup);
}

#[test]
fn an_address_device_error_does_not_issue_a_setup() {
    let mut dma = TestRegion::new(16 * 1024 * 8);
    let (mut controller, model) = address_controller(&mut dma, 4);
    let attachment = Attachment {
        root_port: 1,
        route: 0,
        tier: 0,
        speed: FULL_SPEED,
        translator: None,
        parent: None,
    };
    assert_eq!(
        controller
            .identify(attachment, String::from("port 1"), &mut dma)
            .unwrap_err(),
        (
            String::from("slot 1 Address Device"),
            BlockError::Device { status: 4 }
        )
    );
    let state = model.borrow();
    // The slot no driver was given is disabled and free for reuse.
    assert_eq!(
        state.commands_seen,
        [ENABLE_SLOT, ADDRESS_DEVICE, reset::DISABLE_SLOT]
    );
    assert!(state.setup_seen.is_empty());
    assert_eq!(controller.slot_ownership[1], reset::Ownership::Vacant);
    assert_eq!(controller.dcbaa.read::<u64>(8), 0);
}

#[test]
fn descriptor_failure_keeps_the_request_and_completion_code() {
    let mut dma = TestRegion::new(16 * 1024 * 8);
    let (mut controller, model) = address_controller(&mut dma, SUCCESS);
    let attachment = Attachment {
        root_port: 1,
        route: 0,
        tier: 0,
        speed: FULL_SPEED,
        translator: None,
        parent: None,
    };
    let slot = controller.address(attachment, &mut dma).unwrap();
    // Model a descriptor transfer failing after successful addressing.
    model.borrow_mut().ready_at = u64::MAX;
    assert_eq!(
        controller
            .enumeration_descriptor(slot, CONFIGURATION_DESCRIPTOR, 2, 9)
            .unwrap_err(),
        (
            String::from("slot 1 EP0 GET_DESCRIPTOR type=2 index=2 length=9"),
            BlockError::Device { status: 4 }
        )
    );
    let state = model.borrow();
    assert_eq!(
        state.setup_seen,
        [setup(0x80, GET_DESCRIPTOR, 0x0202, 0, 9)]
    );
    assert_eq!(
        state.commands_seen,
        [ENABLE_SLOT, ADDRESS_DEVICE, RESET_ENDPOINT, SET_DEQUEUE]
    );
}

#[test]
fn all_configuration_indices_travel_through_ep0_and_selection_uses_the_wire_value() {
    use configuration::tests::{device, ecm, vendor};
    let mut dma = TestRegion::new(128 * 1024 * 8);
    let (mut controller, model) =
        unconfigured_cancellation_controller_with_configurations(&mut dma, &[]);
    let originals = vec![vendor(9), ecm(42), vendor(5)];
    model.borrow_mut().descriptors = originals
        .iter()
        .enumerate()
        .map(|(index, bytes)| (CONFIGURATION_DESCRIPTOR, index as u8, bytes.clone()))
        .collect();
    let inventory = controller.configurations(1, 3).unwrap();
    assert_eq!(inventory, originals);
    let mut device = device(inventory);
    configuration::select(&mut device).unwrap();
    assert_eq!(device.configuration_value(), 42);
    assert_eq!(
        model
            .borrow()
            .setup
            .iter()
            .map(|(request, _)| request[2])
            .collect::<Vec<_>>(),
        vec![0, 0, 1, 1, 2, 2]
    );
    let all = interfaces(&device.configuration);
    let plan = configuration::plan(&device, &all[0], &all).unwrap();
    assert!(
        controller
            .configure(1, &plan.endpoints(), None, &mut dma)
            .is_err()
    );
    assert!(model.borrow().seen.is_empty());
    controller
        .set_configuration(1, device.configuration_value())
        .unwrap();
    controller
        .configure(1, &plan.endpoints(), None, &mut dma)
        .unwrap();
    assert_eq!(controller.current_configuration(1), Ok(Some(42)));
    assert_eq!(model.borrow().configuration_seen_before_endpoints, vec![42]);
    assert_eq!(
        model.borrow().setup.last().unwrap().0,
        setup(0, SET_CONFIGURATION, 42, 0, 0)
    );
    let requests = model.borrow().setup.len();
    controller.set_configuration(1, 42).unwrap(); // Another class binder must not reset the device.
    assert_eq!(model.borrow().setup.len(), requests);
    assert!(controller.set_configuration(1, 9).is_err());
    assert!(
        controller
            .control(1, setup(0, SET_CONFIGURATION, 42, 0, 0), &[])
            .is_err()
    );
    assert_eq!(model.borrow().setup.len(), requests);
    assert_eq!(controller.current_configuration(1), Ok(Some(42)));
}

#[test]
fn descriptor_inventory_refuses_truncation_duplicate_values_and_silent_size_caps() {
    use configuration::tests::vendor;
    for scenario in 0..5 {
        let mut dma = TestRegion::new(128 * 1024 * 8);
        let (mut controller, model) = unconfigured_cancellation_controller(&mut dma);
        let mut bytes = vendor(7);
        match scenario {
            0 => {
                bytes.pop();
            }
            1 => {
                bytes[2..4].copy_from_slice(&4097u16.to_le_bytes());
            }
            2 => {
                bytes[5] = 0;
            }
            3 => {
                bytes[2..4].copy_from_slice(&8u16.to_le_bytes());
            }
            _ => {}
        }
        model.borrow_mut().descriptors = vec![
            (CONFIGURATION_DESCRIPTOR, 0, bytes.clone()),
            (CONFIGURATION_DESCRIPTOR, 1, bytes),
        ];
        let error = controller.configurations(1, 2).unwrap_err();
        assert!(matches!(error.1, BlockError::Unsupported(_)), "{error:?}");
        assert_eq!(controller.current_configuration(1), Ok(Some(0)));
        assert!(model.borrow().seen.is_empty());
        if scenario == 1 || scenario == 3 {
            assert_eq!(model.borrow().setup.len(), 1); // Reject before requesting capped/full bytes.
        }
    }
}

#[test]
fn configuration_inventory_has_an_explicit_aggregate_resource_limit() {
    use configuration::tests::vendor;
    let mut dma = TestRegion::new(128 * 1024 * 8);
    let (mut controller, model) = unconfigured_cancellation_controller(&mut dma);
    for index in 0..17 {
        let mut bytes = vendor(index + 1);
        while bytes.len() < CONTROL_BYTES {
            bytes.extend_from_slice(&[2, 0x25]); // Preserved unknown class descriptors.
        }
        bytes[2..4].copy_from_slice(&(CONTROL_BYTES as u16).to_le_bytes());
        model
            .borrow_mut()
            .descriptors
            .push((CONFIGURATION_DESCRIPTOR, index, bytes));
    }
    assert_eq!(
        controller.configurations(1, 17).unwrap_err().1,
        BlockError::Unsupported("USB configuration inventory exceeds 64 KiB")
    );
    assert_eq!(model.borrow().setup.len(), 34);
    assert_eq!(controller.current_configuration(1), Ok(Some(0)));
    assert!(model.borrow().seen.is_empty());
}

/// xHCI 1.2 4.19.8: a USB 3 device attached across the controller's reset
/// can be left with its link untrained, which its root port shows only as
/// Cold Attach Status, SS.Inactive or Compliance Mode without a connection.
/// Linux warm-resets such a port, and the device is then enumerated.
#[test]
fn a_usb3_root_port_the_reset_left_untrained_is_warm_reset_and_enumerated() {
    const RX_DETECT: u32 = 5;
    for status in [
        PP | CAS | RX_DETECT << PLS_SHIFT,
        PP | CAS | LINK_COMPLIANCE << PLS_SHIFT,
        PP | LINK_INACTIVE << PLS_SHIFT,
        PP | LINK_COMPLIANCE << PLS_SHIFT,
    ] {
        let nodes = BTreeMap::from([(0, hub::model::Node::leaf(SUPER_SPEED))]);
        let mut dma = TestRegion::new(256 * 1024 * 8);
        let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
        model.borrow_mut().root_status = Some(status);
        let (mut failures, mut probes) = (Vec::new(), Vec::new());
        let devices = controller.enumerate_timed(&mut dma, &mut failures, &mut probes);
        assert!(failures.is_empty(), "{status:#x}: {failures:?}");
        assert_eq!(devices.len(), 1, "{status:#x}");
        assert_eq!(devices[0].speed, SUPER_SPEED);
        assert!(probes[0].connected);
        let after = model.borrow().root_status.unwrap();
        assert_eq!(after & (CAS | CCS | PED | WRC | PRC), CCS | PED);
    }
}

/// A warm reset that leaves no connection is an empty port, as Linux's
/// -ENOTCONN leaves it, with Cold Attach Status cleared and the port
/// disabled; Cold Attach Status means nothing on a USB 2 port, which stays
/// empty.
#[test]
fn an_untrainable_usb3_link_is_an_empty_port_and_a_usb2_port_ignores_cold_attach() {
    let nodes = BTreeMap::from([(0, hub::model::Node::leaf(SUPER_SPEED))]);
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
    model.borrow_mut().root_status = Some(PP | CAS);
    model.borrow_mut().root_untrainable = true;
    let mut failures = Vec::new();
    assert!(controller.enumerate(&mut dma, &mut failures).is_empty());
    assert!(failures.is_empty(), "{failures:?}");
    let after = model.borrow().root_status.unwrap();
    assert_eq!(after & (CAS | CCS | PED | WRC | PRC), 0);

    let nodes = BTreeMap::from([(0, hub::model::Node::leaf(HIGH_SPEED))]);
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
    model.borrow_mut().root_status = Some(PP | CAS);
    let (mut failures, mut probes) = (Vec::new(), Vec::new());
    assert!(
        controller
            .enumerate_timed(&mut dma, &mut failures, &mut probes)
            .is_empty()
    );
    assert!(failures.is_empty() && !probes[0].connected);
    // Empty at its first sample, it still waited out the connect settle
    // time, after the connected ports, before it counted as empty.
    assert_eq!(probes.len(), 1);
    assert!(probes[0].debounce_us > 0, "{:?}", probes[0]);
    assert_eq!(model.borrow().root_status, Some(PP | CAS));
}

/// A controller whose devices are enumerated after other devices started
/// has spent its connect settle time already: what is left is waited, and
/// nothing once the time has passed.
#[test]
fn the_settle_time_left_falls_with_the_time_the_ports_were_powered() {
    assert_eq!(settle_left(0), CONNECT_SETTLE_US);
    assert_eq!(settle_left(200_000), CONNECT_SETTLE_US - 200_000);
    assert_eq!(settle_left(CONNECT_SETTLE_US), 0);
    assert_eq!(settle_left(u64::MAX), 0);
    // With none left an empty port is empty at its first sample, and a
    // connected one still debounces for its 100 ms.
    let mut delays = 0;
    let settled = debounce_ports_with_delay(
        2,
        settle_left(CONNECT_SETTLE_US),
        |port| Ok((port == 1, false)),
        || {
            delays += 1;
            Ok(())
        },
    );
    assert_eq!(settled[0], Ok((false, 0)));
    assert_eq!(settled[1], Ok((true, DEBOUNCE_STABLE_US)));
    assert_eq!(delays, DEBOUNCE_STABLE_US / DEBOUNCE_STEP_US);
}

/// Tries 0-1 use Linux's old scheme and tries 2-3 its new one, for USB 2.0
/// speeds only; Linux's `USE_NEW_SCHEME` has them the other way round.
#[test]
fn usb2_tries_two_and_three_use_the_new_scheme_and_superspeed_never_does() {
    for speed in [LOW_SPEED, FULL_SPEED, HIGH_SPEED] {
        let schemes: Vec<_> = (0..PORT_INIT_TRIES)
            .map(|attempt| Scheme::for_try(attempt, speed))
            .collect();
        assert_eq!(
            schemes,
            [Scheme::Old, Scheme::Old, Scheme::New, Scheme::New]
        );
    }
    for attempt in 0..PORT_INIT_TRIES {
        assert_eq!(Scheme::for_try(attempt, SUPER_SPEED), Scheme::Old);
        assert_eq!(Scheme::for_try(attempt, SUPER_SPEED_PLUS), Scheme::Old);
    }
}

/// A device that answers the old scheme is addressed once, on try 0,
/// without BSR: its first request is the 8-byte read at its address.
#[test]
fn a_device_that_answers_the_old_scheme_is_addressed_once_without_bsr() {
    for speed in [FULL_SPEED, HIGH_SPEED] {
        let nodes = BTreeMap::from([(0, hub::model::Node::leaf(speed))]);
        let mut dma = TestRegion::new(256 * 1024 * 8);
        let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
        let mut failures = Vec::new();
        let devices = controller.enumerate(&mut dma, &mut failures);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(devices.len(), 1);
        let model = model.borrow();
        assert_eq!(model.address_commands.len(), 1, "{speed}");
        assert!(!model.address_commands[0].1);
        assert_eq!(
            model.requests[0].2,
            setup(
                0x80,
                GET_DESCRIPTOR,
                u16::from(DEVICE_DESCRIPTOR) << 8,
                0,
                8
            )
        );
    }
}

/// A USB stick on a Dell Latitude 5400 answered the old scheme's 8-byte
/// read and then failed the 18-byte one with a transaction error on every
/// try. A device that answers only the new scheme fails tries 0-1 and is
/// enumerated on try 2: Address Device with BSR, the 64-byte read at the
/// default address, then Address Device without BSR whose EP0 dequeue
/// pointer is past that read's three TRBs, then the 18-byte read.
#[test]
fn a_device_that_answers_only_the_new_scheme_is_enumerated_on_try_two() {
    for speed in [FULL_SPEED, HIGH_SPEED] {
        let mut node = hub::model::Node::leaf(speed);
        node.new_scheme_only = true;
        let nodes = BTreeMap::from([(0, node)]);
        let mut dma = TestRegion::new(256 * 1024 * 8);
        let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
        let mut failures = Vec::new();
        let devices = controller.enumerate(&mut dma, &mut failures);
        assert!(failures.is_empty(), "{speed}: {failures:?}");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].descriptor[0], 18);
        let model = model.borrow();
        let blocks: Vec<bool> = model.address_commands.iter().map(|c| c.1).collect();
        assert_eq!(blocks, [false, false, true, false], "{speed}");
        let (default, addressed) = (model.address_commands[2], model.address_commands[3]);
        assert_eq!(default.0, addressed.0, "one slot for both Address Devices");
        assert_eq!(default.2 & 1, 1);
        assert_eq!(addressed.2, default.2 + 3 * TRB as u64);
        let device = |length| {
            setup(
                0x80,
                GET_DESCRIPTOR,
                u16::from(DEVICE_DESCRIPTOR) << 8,
                0,
                length,
            )
        };
        let reads: Vec<[u8; 8]> = model.requests.iter().map(|r| r.2).take(6).collect();
        assert_eq!(
            reads,
            [
                device(8),
                device(18),
                device(8),
                device(18),
                device(64),
                device(18)
            ],
            "{speed}"
        );
        if speed == FULL_SPEED {
            // Try 2's EP0 max packet, the 64-byte reply's bMaxPacketSize0,
            // goes in the second Address Device's input context: no
            // Evaluate Context follows the Address Device with BSR.
            let blocked = model
                .commands
                .iter()
                .enumerate()
                .filter(|(_, (kind, _))| *kind == ADDRESS_DEVICE)
                .nth(2)
                .unwrap()
                .0;
            assert!(
                !model.commands[blocked..]
                    .iter()
                    .any(|(kind, _)| *kind == EVALUATE_CONTEXT)
            );
        }
    }
}

/// A SuperSpeed device keeps the old scheme on every try, and the failure
/// names the scheme its last try used.
#[test]
fn a_superspeed_device_never_uses_bsr_and_the_failure_names_the_scheme() {
    let mut node = hub::model::Node::leaf(SUPER_SPEED);
    node.new_scheme_only = true;
    let nodes = BTreeMap::from([(0, node)]);
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
    let mut failures = Vec::new();
    assert!(controller.enumerate(&mut dma, &mut failures).is_empty());
    let model = model.borrow();
    // Every try is addressed, none with BSR.
    assert_eq!(model.address_commands.len(), PORT_INIT_TRIES);
    assert!(model.address_commands.iter().all(|c| !c.1));
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].0.ends_with("(last of 4 tries, old scheme)"),
        "{failures:?}"
    );
}

/// A USB 3 root port enables by itself once its link trains, so the first
/// try sends no reset. A try that failed left the device's slot disabled
/// and its upstream current reserved; each later try hot-resets the port,
/// as Linux `hub_port_init` resets the port before every try, which also
/// retires that reservation. Without it, a SuperSpeed device that failed
/// once was never addressed again ("USB port still has an unretired current
/// owner"). A USB 2 port is reset before every try already.
#[test]
fn a_root_device_that_fails_its_first_try_is_reset_and_enumerated_on_the_next() {
    for speed in [SUPER_SPEED, HIGH_SPEED, FULL_SPEED] {
        let mut node = hub::model::Node::leaf(speed);
        node.failed_full_descriptors = 1;
        let nodes = BTreeMap::from([(0, node)]);
        let mut dma = TestRegion::new(256 * 1024 * 8);
        let (mut controller, model) = hub::tests::controller(&mut dma, 32, nodes);
        let mut failures = Vec::new();
        let devices = controller.enumerate(&mut dma, &mut failures);
        assert!(failures.is_empty(), "{speed}: {failures:?}");
        assert_eq!(devices.len(), 1, "{speed}");
        assert_eq!(devices[0].speed, speed);
        let model = model.borrow();
        assert_eq!(model.address_commands.len(), 2, "{speed}");
        assert!(model.address_commands.iter().all(|c| !c.1), "{speed}");
    }
}

/// What the model stick of [`Moving`] does when its USB 2 port is reset.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AtReset {
    /// The port enables, as any USB 2 device's does.
    Stays,
    /// It leaves, and connects on the USB 3 port this long after.
    Moves(u64),
    /// It leaves, and connects on the USB 2 port again this long after.
    Returns(u64),
    /// It leaves for good.
    Leaves,
    /// Every reset leaves the port disabled and the device connected.
    NeverEnables,
}

/// Three root ports: a USB 2 port 1 and a USB 3 port 2, one connector's two
/// halves, and an always empty USB 2 port 3. One device, the hub model's
/// node 0, is on port 1 at first. The hub model's own port is the one the
/// device is on.
struct Moving {
    inner: hub::model::RegistersModel,
    at_reset: AtReset,
    state: Rc<RefCell<MovingState>>,
}

#[derive(Default)]
struct MovingState {
    /// PORTSC of port 1 while the device is not running there.
    usb2: u32,
    /// The port the hub model stands for once the device runs.
    on: Option<usize>,
    /// When and where a device that left connects again.
    due: Option<(u64, usize)>,
    resets: usize,
    /// First and last sample of port 3.
    sampled: Option<(u64, u64)>,
}

const VIRTUAL: Clock = Clock {
    ticks_per_microsecond: 1,
};

impl Moving {
    fn arrive(&mut self) {
        let mut state = self.state.borrow_mut();
        let Some((_, port)) = state.due.take_if(|(at, _)| VIRTUAL.now_us() >= *at) else {
            return;
        };
        if port == 1 {
            state.usb2 = PP | CCS | CSC;
            return;
        }
        state.on = Some(port);
        let mut model = self.inner.0.borrow_mut();
        model.nodes.get_mut(&0).unwrap().speed = SUPER_SPEED;
        model.root_status = Some(PP | CCS | PED | CSC | u32::from(SUPER_SPEED) << PORT_SPEED_SHIFT);
    }
}

impl Registers for Moving {
    fn read32(&mut self, at: usize) -> u32 {
        self.arrive();
        let on = self.state.borrow().on;
        match at {
            HCSPARAMS1 => 3 << 24 | 32,
            // Port 1 and port 3 speak USB 2, port 2 USB 3.
            0x80 => 2 << 24 | 4 << 8 | SUPPORTED_PROTOCOL,
            0x88 => 1 | 1 << 8,
            0x90 => 3 << 24 | 4 << 8 | SUPPORTED_PROTOCOL,
            0x98 => 2 | 1 << 8,
            0xa0 => 2 << 24 | SUPPORTED_PROTOCOL,
            0xa8 => 3 | 1 << 8,
            0x440 if on == Some(1) => self.inner.read32(0x440),
            0x440 => self.state.borrow().usb2,
            0x450 if on == Some(2) => self.inner.read32(0x440),
            0x450 => PP | 5 << PLS_SHIFT,
            0x460 => {
                let now = VIRTUAL.now_us();
                let mut state = self.state.borrow_mut();
                let first = state.sampled.map_or(now, |(first, _)| first);
                state.sampled = Some((first, now));
                PP
            }
            _ => self.inner.read32(at),
        }
    }

    fn write32(&mut self, at: usize, value: u32) {
        let on = self.state.borrow().on;
        match at {
            0x440 if on == Some(1) => self.inner.write32(0x440, value),
            0x440 => {
                let mut state = self.state.borrow_mut();
                state.usb2 &= !(value & PORT_CHANGES);
                if value & PR == 0 {
                    return;
                }
                state.resets += 1;
                let again = state.resets > 1;
                let now = VIRTUAL.now_us();
                state.due = match self.at_reset {
                    AtReset::Moves(after) => Some((now + after, 2)),
                    AtReset::Returns(after) if !again => Some((now + after, 1)),
                    _ => None,
                };
                match self.at_reset {
                    AtReset::NeverEnables => state.usb2 |= PRC,
                    AtReset::Stays | AtReset::Returns(_)
                        if again || self.at_reset == AtReset::Stays =>
                    {
                        state.on = Some(1);
                        let speed = u32::from(HIGH_SPEED) << PORT_SPEED_SHIFT;
                        self.inner.0.borrow_mut().root_status = Some(PP | CCS | PED | PRC | speed);
                    }
                    _ => state.usb2 = PP | PRC | CSC,
                }
            }
            0x450 if on == Some(2) => self.inner.write32(0x440, value),
            0x450 | 0x460 => {}
            _ => self.inner.write32(at, value),
        }
    }
}

struct Scan {
    devices: Vec<Device>,
    failures: Vec<(String, BlockError)>,
    probes: Vec<PortProbe>,
    resets: usize,
    /// How long the scan took, and how long port 3 was looked at.
    took_us: u64,
    empty_us: u64,
}

/// The first enumeration of [`Moving`], its ports quiet when `connected_at_first`
/// is false, as they are for a while after a controller's reset.
fn scan(at_reset: AtReset, connected_at_first: bool) -> Scan {
    let nodes = BTreeMap::from([(0, hub::model::Node::leaf(HIGH_SPEED))]);
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let model = Rc::new(RefCell::new(hub::model::Hardware::new(32, nodes)));
    let state = Rc::new(RefCell::new(MovingState {
        usb2: if connected_at_first { PP | CCS } else { PP },
        ..MovingState::default()
    }));
    let minimum = crate::minimum_model::owned(VIRTUAL);
    if !connected_at_first {
        state.borrow_mut().due = Some((VIRTUAL.now_us() + 60_000, 1));
    }
    let mut controller = Controller::new(
        Box::new(Moving {
            inner: hub::model::RegistersModel(model),
            at_reset,
            state: state.clone(),
        }),
        VIRTUAL,
        &mut dma,
        "two halves".into(),
        minimum,
    )
    .unwrap();
    assert_eq!(controller.port_major, [2, 3, 2]);
    let (mut failures, mut probes) = (Vec::new(), Vec::new());
    let start = VIRTUAL.now_us();
    let devices = controller.enumerate_timed(&mut dma, &mut failures, &mut probes);
    let took_us = VIRTUAL.now_us() - start;
    let state = state.borrow();
    let (first, last) = state.sampled.unwrap();
    Scan {
        devices,
        failures,
        probes,
        resets: state.resets,
        took_us,
        empty_us: last - first,
    }
}

/// A USB 3 stick the firmware ran at USB 2 left its USB 2 port at the reset
/// and connected on its USB 3 port, which had already counted as empty: it
/// was lost to the boot. It is found, whether its first port connected at
/// once or only within the settle time, and no failure is left.
#[test]
fn a_device_that_leaves_its_usb2_port_at_the_reset_is_found_on_its_usb3_port() {
    for connected_at_first in [true, false] {
        for after in [50_000, 200_000, 450_000] {
            let scan = scan(AtReset::Moves(after), connected_at_first);
            assert!(scan.failures.is_empty(), "{after}: {:?}", scan.failures);
            assert_eq!(scan.devices.len(), 1, "{after}");
            assert_eq!(scan.devices[0].speed, SUPER_SPEED);
            assert_eq!(scan.devices[0].location, "two halves port 2");
            assert_eq!(scan.resets, 1);
            assert_eq!(scan.probes.len(), 3, "one probe for each port");
            let probe = |port| scan.probes.iter().find(|probe| probe.port == port).unwrap();
            let (port, steady_us) = probe(1).left.unwrap().found.unwrap();
            assert_eq!(port, 2);
            assert!(steady_us <= CONNECT_SETTLE_US + DEBOUNCE_STABLE_US);
            assert!(probe(2).connected && !probe(3).connected);
        }
    }
}

/// The extra look is one settle time and one debounce at most, and the
/// failure is reported once.
#[test]
fn a_device_that_leaves_for_good_is_reported_once_within_the_settle_time() {
    for at_reset in [AtReset::Leaves, AtReset::NeverEnables] {
        for connected_at_first in [true, false] {
            let scan = scan(at_reset, connected_at_first);
            assert!(scan.devices.is_empty());
            assert_eq!(
                scan.failures,
                [(
                    String::from("two halves port 1 enable/reset port"),
                    NOT_ENABLED
                )],
                "{at_reset:?}"
            );
            let left = scan.probes.iter().find_map(|probe| probe.left).unwrap();
            assert_eq!(left.found, None);
            assert!(
                scan.took_us
                    <= 2 * (CONNECT_SETTLE_US + DEBOUNCE_STABLE_US) + 2 * RESET_RECOVERY_US,
                "{at_reset:?}: {}",
                scan.took_us
            );
        }
    }
}

#[test]
fn a_device_that_returns_to_the_usb2_port_it_left_is_enumerated_there() {
    let scan = scan(AtReset::Returns(200_000), true);
    assert!(scan.failures.is_empty(), "{:?}", scan.failures);
    assert_eq!(scan.devices.len(), 1);
    assert_eq!(scan.devices[0].speed, HIGH_SPEED);
    assert_eq!(scan.resets, 2);
    let left = scan.probes.iter().find_map(|probe| probe.left).unwrap();
    assert_eq!(left.found.unwrap().0, 1);
}

/// Without a failed reset the empty ports are looked at as before: for what
/// is left of one settle time, and never again.
#[test]
fn a_device_that_stays_at_usb2_starts_there_and_no_port_is_looked_at_again() {
    let scan = scan(AtReset::Stays, true);
    assert!(scan.failures.is_empty(), "{:?}", scan.failures);
    assert_eq!(scan.devices.len(), 1);
    assert_eq!(scan.devices[0].speed, HIGH_SPEED);
    assert_eq!(scan.resets, 1);
    assert!(scan.probes.iter().all(|probe| probe.left.is_none()));
    // The samples are a step apart, so the last may be one step late.
    assert!(
        scan.empty_us <= CONNECT_SETTLE_US + DEBOUNCE_STEP_US,
        "{}",
        scan.empty_us
    );
}
