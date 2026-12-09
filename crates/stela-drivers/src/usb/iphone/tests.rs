use super::*;
use crate::usb::xhci::model::{self, *};
use crate::usb::xhci::{Found, SlotId};
use alloc::vec;

fn device(configurations: Vec<Vec<u8>>) -> Device {
    Device {
        vendor_ethernet_tcr: None,
        vendor_ethernet_revision: None,
        id: SlotId::fixture(1),
        slot: 1,
        speed: 3,
        location: "iphone model".into(),
        descriptor: [
            18, 1, 0, 2, 0, 0, 0, 64, 0xac, 0x05, 0x12, 0x12, 0, 1, 0, 0, 0, 1,
        ],
        configurations,
        configuration: Vec::new(),
        manufacturer: None,
        product: None,
        serial: None,
        language: None,
    }
}

/// A configuration whose tethering interface is at alternate 1.
fn tethering(value: u8) -> Vec<u8> {
    let mut bytes = vec![
        9, 2, 0, 0, 2, value, 0, 0x80, 50, // configuration
        9, 4, 2, 0, 0, 0xff, 0xfd, 1, 0, // interface 2, alternate 0
        9, 4, 2, 1, 2, 0xff, 0xfd, 1, 0, // interface 2, alternate 1
        7, 5, 0x83, 2, 0, 2, 0, // bulk IN, 512 bytes
        7, 5, 0x04, 2, 0, 2, 0, // bulk OUT, 512 bytes
    ];
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

fn still_image(value: u8) -> Vec<u8> {
    let mut bytes = vec![
        9, 2, 0, 0, 1, value, 0, 0x80, 50, // configuration
        9, 4, 0, 0, 0, 6, 1, 1, 0, // still image
    ];
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

/// A configuration the generic score would take over the tethering one: a
/// keyboard interface the host already supports.
fn keyboard(value: u8) -> Vec<u8> {
    let mut bytes = vec![
        9, 2, 0, 0, 1, value, 0, 0x80, 50, // configuration
        9, 4, 0, 0, 1, 3, 1, 1, 0, // HID boot keyboard
        7, 5, 0x81, 3, 8, 0, 10, // interrupt IN
    ];
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

#[test]
fn only_an_apple_device_with_the_tethering_triple_selects_that_configuration() {
    let offered = device(vec![still_image(1), tethering(3)]);
    assert_eq!(configurations(&offered), vec![1]);
    // A non Apple vendor that happens to expose ff/fd/01 is not a phone.
    let mut other = offered.clone();
    other.descriptor[8..10].copy_from_slice(&0x1234u16.to_le_bytes());
    assert!(configurations(&other).is_empty());
    // No tethering triple, no preference.
    let no_tethering = device(vec![still_image(1)]);
    assert!(configurations(&no_tethering).is_empty());
    // A tethering interface without its bulk alternate is not usable.
    let mut no_bulk = tethering(3);
    // Drop both endpoint descriptors and the alternate-1 interface.
    no_bulk.truncate(18);
    let total = no_bulk.len() as u16;
    no_bulk[2..4].copy_from_slice(&total.to_le_bytes());
    assert!(configurations(&device(vec![no_bulk])).is_empty());
}

/// A tethering configuration whose bulk endpoints carry no packet size:
/// `sanitize` drops them, leaving the tethering interface unplannable.
fn gutted_tethering(value: u8) -> Vec<u8> {
    let mut bytes = tethering(value);
    // The two 7-byte endpoint descriptors follow the 9-byte header and the
    // two 9-byte interface descriptors; zero each one's wMaxPacketSize.
    for offset in [27, 34] {
        bytes[offset + 4..offset + 6].copy_from_slice(&0u16.to_le_bytes());
    }
    bytes
}

#[test]
fn a_gutted_tethering_configuration_does_not_hide_a_later_usable_one() {
    // The raw descriptors still name ff/fd/01 with a bulk pair, so the
    // preference must not stop at the first tethering configuration: it
    // must take the later one whose interface survives sanitization and
    // plans, which binding would accept.
    let mut dev = device(vec![gutted_tethering(1), tethering(3)]);
    model::select(&mut dev).unwrap();
    assert_eq!(dev.configuration_value(), 3);
    // A phone whose only tethering configuration is gutted falls through to
    // the generic score, as before the preference existed.
    let mut broken = device(vec![gutted_tethering(1)]);
    model::select(&mut broken).unwrap();
    assert_eq!(broken.configuration_value(), 1);
}

#[test]
fn selection_prefers_tethering_over_a_configuration_the_generic_score_would_take() {
    let mut dev = device(vec![keyboard(1), tethering(3)]);
    model::select(&mut dev).unwrap();
    assert_eq!(dev.configuration_value(), 3);
}

#[test]
fn the_plan_selects_the_bulk_alternate_and_its_endpoints() {
    let configuration = tethering(3);
    let all = crate::usb::descriptor::interfaces(&configuration);
    let dev = device(vec![configuration]);
    let planned = plan(&dev, &all[0], &all).unwrap();
    let Plan::Iphone(binding) = planned else {
        panic!("not an iPhone plan");
    };
    assert_eq!(binding.setting(), (2, 1));
    assert_eq!(binding.endpoints().len(), 2);
    assert!(binding.endpoints().iter().any(|e| e.is_in()));
    assert!(binding.endpoints().iter().any(|e| !e.is_in()));
    // Another vendor's identical interface is refused.
    let mut other = dev.clone();
    other.descriptor[8..10].copy_from_slice(&0x1234u16.to_le_bytes());
    assert!(plan(&other, &all[0], &all).is_err());
}

#[test]
fn legacy_frames_skip_two_padding_bytes_and_control_frames_are_dropped() {
    let mut dropped = 0;
    let frame = [0xde, 0xad, 0xbe, 0xef];
    let mut buffer = vec![0xaa, 0xbb];
    buffer.extend_from_slice(&frame);
    assert_eq!(
        decode(&buffer, Framing::Legacy, &mut dropped),
        vec![frame.to_vec()]
    );
    // An empty transfer and the phone's four-byte control frame carry no
    // Ethernet frame and are not damage.
    assert!(decode(&[], Framing::Legacy, &mut dropped).is_empty());
    assert!(decode(&[0, 1, 0, 0], Framing::Legacy, &mut dropped).is_empty());
    // Too short to hold a frame is dropped.
    assert!(decode(&[0, 0], Framing::Legacy, &mut dropped).is_empty());
    assert_eq!(dropped, 1);
}

fn ncm_block(frames: &[&[u8]]) -> Vec<u8> {
    let mut block = vec![0u8; NCM_HEADER];
    block[0..4].copy_from_slice(b"NCMH");
    block[4..6].copy_from_slice(&(NTH16_SIZE as u16).to_le_bytes());
    block[10..12].copy_from_slice(&(NTH16_SIZE as u16).to_le_bytes());
    block[12..16].copy_from_slice(b"NCM0");
    let mut at = NCM_HEADER;
    for (entry, frame) in frames.iter().enumerate() {
        block.extend_from_slice(frame);
        let dpe = NDP16_DPE_OFFSET + entry * 4;
        block[dpe..dpe + 2].copy_from_slice(&(at as u16).to_le_bytes());
        block[dpe + 2..dpe + 4].copy_from_slice(&(frame.len() as u16).to_le_bytes());
        at += frame.len();
    }
    // The null DPE is already zeroed by the header allocation.
    let total = block.len() as u16;
    block[8..10].copy_from_slice(&total.to_le_bytes());
    block
}

#[test]
fn ncm_blocks_deliver_each_datagram_and_stop_at_the_null_entry() {
    let first = [0x01u8; 60];
    let second = [0x02u8; 14];
    let block = ncm_block(&[&first, &second]);
    let mut dropped = 0;
    assert_eq!(
        ncm_frames(&block, &mut dropped),
        vec![first.to_vec(), second.to_vec()]
    );
    assert_eq!(dropped, 0);
    // A truncated header or wrong signature is one dropped block.
    assert!(ncm_frames(&block[..NCM_HEADER - 1], &mut dropped).is_empty());
    let mut wrong = block.clone();
    wrong[0] = 0;
    assert!(ncm_frames(&wrong, &mut dropped).is_empty());
    assert_eq!(dropped, 2);
    // A datagram that reaches past the block fails after the frames before it.
    let mut outside = ncm_block(&[&first, &second]);
    outside[NDP16_DPE_OFFSET + 6..NDP16_DPE_OFFSET + 8].copy_from_slice(&(u16::MAX).to_le_bytes());
    assert_eq!(ncm_frames(&outside, &mut dropped), vec![first.to_vec()]);
    assert_eq!(dropped, 3);
}

#[test]
fn ncm_blocks_reject_datagrams_inside_the_headers_and_oversized_frames() {
    let mut dropped = 0;
    // A datagram index before the fixed headers.
    let mut inside = ncm_block(&[&[1u8; 60]]);
    inside[NDP16_DPE_OFFSET..NDP16_DPE_OFFSET + 2].copy_from_slice(&20u16.to_le_bytes());
    assert!(ncm_frames(&inside, &mut dropped).is_empty());
    assert_eq!(dropped, 1);
    // A datagram longer than an Ethernet frame is dropped alone.
    let mut oversized = vec![0u8; NCM_HEADER + MAX_FRAME + 1];
    oversized[0..4].copy_from_slice(b"NCMH");
    oversized[10..12].copy_from_slice(&(NTH16_SIZE as u16).to_le_bytes());
    oversized[12..16].copy_from_slice(b"NCM0");
    oversized[NDP16_DPE_OFFSET..NDP16_DPE_OFFSET + 2]
        .copy_from_slice(&(NCM_HEADER as u16).to_le_bytes());
    oversized[NDP16_DPE_OFFSET + 2..NDP16_DPE_OFFSET + 4]
        .copy_from_slice(&((MAX_FRAME + 1) as u16).to_le_bytes());
    assert!(ncm_frames(&oversized, &mut dropped).is_empty());
    assert_eq!(dropped, 2);
}

/// A tethering configuration whose bulk endpoints a full-speed model host
/// can configure: interface 2 at alternate 1, 64-byte bulk packets.
fn attach_configuration() -> Vec<u8> {
    let mut bytes = vec![
        9, 2, 0, 0, 2, 3, 0, 0x80, 50, // configuration 3
        9, 4, 2, 0, 0, 0xff, 0xfd, 1, 0, // interface 2, alternate 0
        9, 4, 2, 1, 2, 0xff, 0xfd, 1, 0, // interface 2, alternate 1
        7, 5, 0x83, 2, 64, 0, 0, // bulk IN
        7, 5, 0x02, 2, 64, 0, 0, // bulk OUT
    ];
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

#[test]
fn attach_reads_the_address_enables_ncm_and_selects_the_bulk_alternate() {
    use crate::usb::descriptor::{SET_INTERFACE, setup};
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (controller, hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    assert_eq!(dev.configuration_value(), 3);
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    assert_eq!(found.iphone_links.len(), 1);
    let link = &mut found.iphone_links[0];
    assert!(link.mac().is_valid());
    assert!(matches!(link.framing, Framing::Ncm));
    assert!(link.diagnostic().unwrap().contains("NCM"));
    // The phone is asked for its address, then enabled for NCM, and only
    // then is the bulk setting selected.
    let get_mac = setup(0xc0, GET_MACADDR, 0, 2, CONTROL_LENGTH);
    let enable = setup(0x41, ENABLE_NCM, 0, 2, 0);
    let select = setup(0x01, SET_INTERFACE, 1, 2, 0);
    let requests: Vec<_> = hardware
        .borrow()
        .setup
        .iter()
        .map(|(request, _)| *request)
        .collect();
    let address = requests
        .iter()
        .position(|request| *request == get_mac)
        .unwrap();
    let enabled = requests
        .iter()
        .position(|request| *request == enable)
        .unwrap();
    let selected = requests
        .iter()
        .position(|request| *request == select)
        .unwrap();
    assert!(address < enabled && enabled < selected);
    assert_eq!(hardware.borrow().configuration_seen_before_endpoints, [3]);
    // A frame leaves bare, and an NCM block brings its datagram in.
    let frame = vec![0x5a; 60];
    link.transmit(&frame).unwrap();
    assert_eq!(hardware.borrow().outgoing, vec![frame.clone()]);
    hardware.borrow_mut().extend_bulk(7, [ncm_block(&[&frame])]);
    assert_eq!(link.receive().unwrap(), Some(frame));
}

/// A phone that arrives after macOS started does not start: its tethering
/// interface is reported unused, saying what its owner can do about it.
#[test]
fn a_phone_that_arrives_after_boot_is_reported_unused() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (mut controller, _hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    model::boot_ended(&mut controller);
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    assert!(found.iphone_links.is_empty());
    assert_eq!(
        found.unused,
        [(
            "configuration model interface 2 (Apple USB Ethernet)".into(),
            AFTER_BOOT_IPHONE
        )]
    );
}

/// With the boot line's option off, the phone's tethering interface binds
/// nothing and is reported unused, saying how to turn it on.
#[test]
fn a_phone_binds_only_when_the_boot_asked_for_tethering() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (mut controller, _hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    controller.set_iphone_tethering(false);
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    assert!(found.iphone_links.is_empty());
    assert_eq!(
        found.unused,
        [(
            "configuration model interface 2 (Apple USB Ethernet)".into(),
            NO_IPHONE_TETHERING
        )]
    );
}

#[test]
fn a_stalled_ncm_request_keeps_the_legacy_framing_the_phone_booted_with() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (controller, hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    // The phone refuses ENABLE_NCM: Linux then reads legacy frames.
    hardware.borrow_mut().stall_control = Some(ENABLE_NCM);
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    assert_eq!(found.iphone_links.len(), 1);
    let link = &mut found.iphone_links[0];
    assert!(matches!(link.framing, Framing::Legacy));
    // A legacy transfer starts with two padding bytes before the frame.
    let frame = vec![0x3c; 60];
    let mut padded = vec![0xaa, 0xbb];
    padded.extend_from_slice(&frame);
    hardware.borrow_mut().extend_bulk(7, [padded]);
    assert_eq!(link.receive().unwrap(), Some(frame));
}

#[test]
fn the_carrier_answer_is_read_as_linux_reads_it() {
    assert!(carrier_on(&[CARRIER_ON]));
    assert!(!carrier_on(&[0]));
    // iOS answers with the carrier in the second byte of a longer reply.
    assert!(carrier_on(&[0, CARRIER_ON, 0]));
    assert!(!carrier_on(&[0, 0, 0]));
    // No answer is no carrier.
    assert!(!carrier_on(&[]));
}

#[test]
fn a_silent_phone_does_not_hold_the_controller_while_its_carrier_is_asked() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (controller, hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    let link = &mut found.iphone_links[0];
    // A completed transfer confirms the link before its carrier is trusted.
    hardware
        .borrow_mut()
        .extend_bulk(7, [ncm_block(&[&[0x2a; 60]])]);
    assert!(link.receive().unwrap().is_some());
    // The phone stops answering the carrier request: no new answer, so the
    // last one (down) stands, without waiting the request out. Each turn
    // leaves the controller free for the guest network's other polling.
    hardware.borrow_mut().silence_control = Some(CARRIER);
    assert!(!link.carrier());
    assert!(link.carrier_check.is_some());
    assert!(shared.try_borrow_mut().is_ok());
    for _ in 0..3 {
        assert!(!link.carrier());
        assert!(shared.try_borrow_mut().is_ok());
    }
    // Still under way, not waited on.
    assert!(link.carrier_check.is_some());
}

#[test]
fn a_failed_carrier_request_keeps_the_answer_the_phone_gave() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (controller, hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    let link = &mut found.iphone_links[0];
    hardware
        .borrow_mut()
        .extend_bulk(7, [ncm_block(&[&[0x2a; 60]])]);
    assert!(link.receive().unwrap().is_some());
    // The last completed request said the link is up.
    link.up = true;
    // The next request fails instead of answering: Linux keeps the last
    // answer (`ipheth_carrier_set` returns on a `usb_control_msg` error)
    // and asks again next second, so the guest link does not bounce.
    hardware.borrow_mut().stall_control = Some(CARRIER);
    for _ in 0..4 {
        assert!(link.carrier());
        if link.carrier_check.is_none() {
            break;
        }
    }
    assert!(link.carrier_check.is_none());
    assert!(link.up);
    assert_eq!(link.carrier_errors, 1);
}

#[test]
fn the_phone_takes_only_its_own_station_address_back() {
    use alloc::rc::Rc;
    use core::cell::RefCell;
    let mut dma = TestRegion::new(256 * 1024 * 8);
    let (controller, _hardware) = unconfigured_cancellation_controller_with_configurations(
        &mut dma,
        &[attach_configuration()],
    );
    let mut dev = model::addressed_device(&controller, vec![attach_configuration()]);
    dev.descriptor[8..12].copy_from_slice(&[0xac, 0x05, 0x28, 0x12]);
    model::select(&mut dev).unwrap();
    let shared = Rc::new(RefCell::new(controller));
    let mut found = Found::default();
    bind(&shared, dev, &mut dma, &mut found);
    assert!(found.failures.is_empty(), "{:?}", found.failures);
    let link = &mut found.iphone_links[0];
    // A failover back to a recovered phone asks it for the guest's address,
    // which is this link's own: taking it is a no-op that succeeds, so the
    // phone is not refused and macOS is not stranded on a dead adapter.
    let own = link.mac();
    assert!(link.adopt_station(own));
    // Any other address is refused: the phone cannot be told to use it.
    assert!(!link.adopt_station(Mac([0x02, 0, 0, 0, 0, 1])));
}
