//! The USB Audio Class 2.0 speaker on the native hub (`--audio`): its
//! port, the hub without it, and the guest's frames reaching the owner.
use super::trackpad::cabled;
use super::*;
use crate::usb::{
    BusPeer, Reply, Token,
    audio::Audio,
    control::{
        GET_DESCRIPTOR, SET_ADDRESS, SET_CONFIGURATION, SET_INTERFACE,
        tests::{setup, transfer},
    },
    hub::Ports,
    trackpad::{self, Config, Identity, Trackpad},
};
use stela_drivers::input::multitouch::Surface;

fn a_trackpad() -> Trackpad {
    Trackpad::new(
        Config {
            identity: Identity::MagicTrackpad2,
            surface: Surface {
                width_um: 100_000,
                height_um: 60_000,
            },
        },
        &trackpad::serial(1),
    )
}

fn attachments(network: bool, bluetooth: bool, trackpad: bool, audio: bool) -> Attachments {
    Attachments {
        input: Peripheral::new(),
        hide_input: false,
        trackpad: trackpad.then(a_trackpad),
        network: network.then(|| {
            Ecm::with_model(Mac([2, 0, 0, 0, 0, 1]), crate::usb::ecm::Model::Ncm).unwrap()
        }),
        bluetooth: bluetooth.then(Hci::new),
        disks: Vec::new(),
        audio: audio.then(Audio::new),
        touch_dropped: 0,
    }
}

/// What the guest enumerates on one port: its speed, device descriptor and
/// configuration descriptor, read from a function nobody has addressed.
fn port(ports: &mut Attachments, port: usize) -> (Speed, Vec<u8>, Vec<u8>) {
    let speed = ports.speed(port);
    let function = ports.function(port);
    let device = transfer(function, setup(0x80, GET_DESCRIPTOR, 0x100, 0, 18), &[]).unwrap();
    let configuration =
        transfer(function, setup(0x80, GET_DESCRIPTOR, 0x200, 0, 1024), &[]).unwrap();
    (speed, device, configuration)
}

fn every_port(ports: &mut Attachments) -> Vec<(Speed, Vec<u8>, Vec<u8>)> {
    (0..ports.count()).map(|n| port(ports, n)).collect()
}

/// (vendor, product, device class) of a device descriptor.
fn identity(device: &[u8]) -> (u16, u16, u8) {
    (
        u16::from_le_bytes([device[8], device[9]]),
        u16::from_le_bytes([device[10], device[11]]),
        device[4],
    )
}

/// Every mix of the other functions.
fn mixes() -> impl Iterator<Item = (bool, bool, bool)> {
    (0..8u8).map(|bits| (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0))
}

/// Without `--audio` the hub is today's: the port count, each port's speed
/// and the identities in their order, as 0.6.2 cabled them, and the disk
/// budget the old formula gave.
#[test]
fn without_audio_the_hub_s_devices_are_unchanged() {
    for (network, bluetooth, trackpad) in mixes() {
        let mut ports = attachments(network, bluetooth, trackpad, false);
        let seen: Vec<(Speed, (u16, u16, u8))> = every_port(&mut ports)
            .into_iter()
            .map(|(speed, device, _)| (speed, identity(&device)))
            .collect();
        let mut expected = vec![(Speed::Full, identity_of(&mut Peripheral::new()))];
        if network {
            let mut ecm =
                Ecm::with_model(Mac([2, 0, 0, 0, 0, 1]), crate::usb::ecm::Model::Ncm).unwrap();
            expected.push((Speed::High, identity_of(&mut ecm)));
        }
        if bluetooth {
            expected.push((Speed::High, identity_of(&mut Hci::new())));
        }
        if trackpad {
            // Apple's Magic Trackpad 2, behind the transaction translator.
            expected.push((Speed::Full, identity_of(&mut a_trackpad())));
            assert_eq!(identity_of(&mut a_trackpad()).0, 0x05ac);
        }
        assert_eq!(seen, expected, "network={network} bluetooth={bluetooth}");
        assert!(seen.iter().all(|(_, (vendor, product, _))| {
            // pid.codes' test product 3 is the speaker.
            (*vendor, *product) != (0x1209, 0x0003)
        }));
        let old = hub::MAX_PORTS - 1 - network as usize - bluetooth as usize - trackpad as usize;
        assert_eq!(
            UsbCables::disk_ports(network, bluetooth, trackpad, false),
            old
        );
        assert_eq!(
            UsbCables::disk_ports(network, bluetooth, trackpad, true),
            old - 1
        );
    }
    // A cabled board without the flag has no speaker to report or take
    // from, and its hub the ports it had.
    let mut d = cabled(UsbCables::default());
    assert_eq!(d.audio_status(), None);
    assert_eq!(d.audio_take(&mut [[0; 2]; 4]), 0);
    assert_eq!(
        d.usb_masters[0].peripheral.as_ref().unwrap().ports.count(),
        1
    );
}

fn identity_of(function: &mut dyn Function) -> (u16, u16, u8) {
    identity(&transfer(function, setup(0x80, GET_DESCRIPTOR, 0x100, 0, 18), &[]).unwrap())
}

/// With `--audio` the speaker takes one port after every other function,
/// at high speed, and the ports before it enumerate byte for byte as they
/// do without it: macOS sees one new device and nothing else move.
#[test]
fn the_speaker_is_the_last_port_and_moves_nothing() {
    for (network, bluetooth, trackpad) in mixes() {
        let mut without = attachments(network, bluetooth, trackpad, false);
        let mut with = attachments(network, bluetooth, trackpad, true);
        let before = every_port(&mut without);
        let after = every_port(&mut with);
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after[..before.len()], before[..]);
        let (speed, device, _) = after.last().unwrap();
        assert_eq!(*speed, Speed::High);
        // Miscellaneous class: functions described by interface
        // associations, as a UAC2 device is.
        assert_eq!(identity(device), (0x1209, 0x0003, 0xef));
        if trackpad {
            assert_eq!(with.speed(with.count() - 2), Speed::Full);
        }
    }
    // Seven ports at most: the speaker counts against them.
    let full = attachments(true, true, true, true);
    assert!(full.count() <= hub::MAX_PORTS);
}

fn the_speaker(d: &mut AppleDevices) -> &mut Audio {
    d.usb_masters[0]
        .peripheral
        .as_mut()
        .unwrap()
        .ports
        .audio
        .as_mut()
        .expect("a speaker is cabled")
}

/// The guest's frames reach the owner through the machine: a 16-bit
/// isochronous packet on the speaker's endpoint comes out of `audio_take`
/// MSB-aligned, in order, and the status names the stream.
#[test]
fn the_guest_s_frames_reach_the_owner() {
    let mut d = cabled(UsbCables {
        audio: true,
        ..UsbCables::default()
    });
    let hub = d.usb_masters[0].peripheral.as_ref().unwrap();
    assert_eq!(hub.ports.count(), 2);
    let speaker = the_speaker(&mut d);
    transfer(speaker, setup(0, SET_ADDRESS, 6, 0, 0), &[]).unwrap();
    transfer(speaker, setup(0, SET_CONFIGURATION, 1, 0, 0), &[]).unwrap();
    // Idle: configured, no streaming setting.
    let (status, queued) = d.audio_status().unwrap();
    assert_eq!((status.bits, queued), (0, 0));
    let speaker = the_speaker(&mut d);
    transfer(speaker, setup(0x01, SET_INTERFACE, 1, 1, 0), &[]).unwrap();
    // Three stereo frames of 16-bit samples, little-endian.
    let mut packet = Vec::new();
    for sample in [0x1234i16, -2, 0x7fff, i16::MIN, 1, -1] {
        packet.extend_from_slice(&sample.to_le_bytes());
    }
    assert_eq!(
        speaker.packet(1, Token::Out, &mut packet).unwrap(),
        Reply::Ack(12)
    );
    let (status, queued) = d.audio_status().unwrap();
    assert_eq!((status.bits, queued, status.counters.received), (16, 3, 3));
    let mut out = [[0i32; 2]; 8];
    assert_eq!(d.audio_take(&mut out), 3);
    assert_eq!(
        out[..3],
        [
            [0x1234 << 16, -2 << 16],
            [0x7fff << 16, i32::MIN],
            [1 << 16, -1 << 16]
        ]
    );
    assert_eq!(d.audio_take(&mut out), 0);
}
