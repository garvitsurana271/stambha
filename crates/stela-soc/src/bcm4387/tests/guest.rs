//! The guest's Wi-Fi menu through the chip to the host station: scripted
//! driver exchanges (escan, joins) against a [`HostView`] the test plays.
use super::*;
use crate::bcm4387::host::{
    Credential, HOST_SCAN_MS, HostCommand, HostView, JOIN_WAIT_MS, RECONNECT_GRACE_MS, SCAN_WAIT_MS,
};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use stela_drivers::net::Join;
use stela_drivers::net::Mac;
use stela_drivers::net::wifi::network::Secret;

/// Event buffers the test host posts: enough for a long scan list.
const EVENT_BUFFERS: u32 = 48;
/// The bytes of each 2048 Apple's driver posts.
const EVENT_BYTES: u16 = 2044;

/// One event the chip posted: type, status, reason, address and data.
#[derive(Debug, Clone)]
pub(super) struct Event {
    pub(super) kind: u32,
    pub(super) status: u32,
    pub(super) reason: u32,
    pub(super) address: [u8; 6],
    pub(super) data: Vec<u8>,
}

/// A booted chip with its rings up and event buffers posted.
pub(super) fn started() -> Host {
    let mut host = Host::new();
    host.memory
        .0
        .resize(0x80000 + EVENT_BUFFERS as usize * 0x800, 0);
    let shared = host.boot();
    host.rings(shared);
    for index in 0..EVENT_BUFFERS {
        host.post(
            0x0d,
            0x7000 + index,
            0x8_0000 + HOST + u64::from(index) * 0x800,
            EVENT_BYTES,
        );
    }
    host.doorbell();
    host
}

impl Host {
    /// The events the chip posted since the last call, each buffer posted
    /// again once read.
    pub(super) fn events(&mut self) -> Vec<Event> {
        if self.chip.pending() {
            self.chip.service(&mut self.memory).unwrap();
        }
        let mut out = Vec::new();
        for item in self.completions(0) {
            if item[0] != 0x0e {
                continue;
            }
            let id = u32::from_le_bytes(item[4..8].try_into().unwrap());
            let length = usize::from(u16::from_le_bytes([item[12], item[13]]));
            let address = 0x8_0000 + HOST + u64::from(id - 0x7000) * 0x800;
            let mut packet = vec![0u8; length];
            self.memory.read(address, &mut packet).unwrap();
            let be = |at: usize| u32::from_be_bytes(packet[at..at + 4].try_into().unwrap());
            let data_length = be(44) as usize;
            out.push(Event {
                kind: be(28),
                status: be(32),
                reason: be(36),
                address: packet[48..54].try_into().unwrap(),
                data: packet[72..72 + data_length].to_vec(),
            });
            // Apple's driver: 8 bytes more than the message's length, from 4
            // before it, end at a guard page after rounding up to 8; a scan
            // result's whole length is read from after its 12-byte header.
            assert!(length + 12 <= 0x800);
            let page_end = (length + 12).next_multiple_of(8) - 4;
            if (be(28), be(32)) == (69, 8) {
                let result = u32::from_le_bytes(packet[72..76].try_into().unwrap()) as usize;
                assert_eq!(result, data_length);
                assert!(
                    72 + 12 + result <= page_end,
                    "{result} bytes read past the page"
                );
            }
            self.post(0x0d, id, address, EVENT_BYTES);
        }
        if !out.is_empty() {
            self.doorbell();
        }
        out
    }

    /// The guest's `escan` with `sync_id`.
    pub(super) fn escan(&mut self, sync_id: u16) {
        let mut escan = vec![0u8; 64];
        escan[..6].copy_from_slice(b"escan\0");
        escan[6 + 6..6 + 8].copy_from_slice(&sync_id.to_le_bytes());
        assert_eq!(self.ioctl(263, &escan, 0).0, 0);
    }

    pub(super) fn serve(&mut self, view: &HostView<'_>) -> Vec<HostCommand> {
        let commands = self.chip.serve(view);
        if self.chip.pending() {
            self.chip.service(&mut self.memory).unwrap();
        }
        commands
    }
}

/// The networks around: a 2.4 GHz, a 5 GHz and a 6 GHz BSS.
pub(super) fn around() -> Vec<Scanned> {
    let rsn = vec![
        48, 20, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0,
    ];
    let bss = |last: u8, ssid: &[u8], band: Band, channel: u16, signal: i8| Scanned {
        bssid: Mac([0xa0, 0, 0, 0, 0, last]),
        ssid: ssid.to_vec(),
        band,
        channel,
        signal_dbm: signal,
        capabilities: 0x0411,
        beacon_interval: 100,
        elements: [&[0, ssid.len() as u8][..], ssid, &rsn].concat(),
    };
    vec![
        bss(1, b"Home", Band::Ghz2, 6, -48),
        bss(2, b"Home", Band::Ghz5, 44, -61),
        bss(3, b"Cafe", Band::Ghz6, 37, -72),
    ]
}

pub(super) fn view<'a>(now_ms: u64, scan: &'a [Scanned], generation: u64) -> HostView<'a> {
    HostView {
        now_ms,
        station: [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        carrier: false,
        association: None,
        scan_generation: generation,
        scan,
        join: None,
        guest_alive: true,
        driver_crashes: 0,
    }
}

/// A scan result's BSSID, SSID, chanspec and RSSI.
fn listed(event: &Event) -> ([u8; 6], Vec<u8>, u16, i16) {
    let info = &event.data[12..];
    // The version, then the record's length with its IEs, by which
    // `processScanResults` (0xfffffe00090f198c) walks the results.
    assert_eq!(info[..4], 109u32.to_le_bytes());
    assert_eq!(info[4..8], (info.len() as u32).to_le_bytes());
    (
        info[8..14].try_into().unwrap(),
        info[19..19 + usize::from(info[18])].to_vec(),
        u16::from_le_bytes([info[72], info[73]]),
        i16::from_le_bytes([info[78], info[79]]),
    )
}

/// macOS's escan is answered with every BSS the station heard (real
/// BSSIDs, bands and signals) and the scan's end, at once, and the station
/// is asked to scan again, at most once per its interval.
#[test]
fn an_escan_lists_every_network_the_station_heard() {
    let mut host = started();
    let networks = around();
    let _ = host.serve(&view(1_000, &networks, 3));
    host.escan(0x42);
    let commands = host.serve(&view(1_000, &networks, 3));
    assert!(matches!(commands[..], [HostCommand::Scan]));
    let events = host.events();
    let results: Vec<&Event> = events.iter().filter(|event| event.kind == 69).collect();
    assert_eq!(results.len(), 4, "three BSSes and the end");
    let listed: Vec<_> = results[..3].iter().map(|event| listed(event)).collect();
    assert_eq!(
        listed,
        [
            ([0xa0, 0, 0, 0, 0, 1], b"Home".to_vec(), 0x1006, -48),
            ([0xa0, 0, 0, 0, 0, 2], b"Home".to_vec(), 0xd02c, -61),
            ([0xa0, 0, 0, 0, 0, 3], b"Cafe".to_vec(), 0x5025, -72),
        ]
    );
    assert!(results[..3].iter().all(|event| event.status == 8));
    assert_eq!(results[3].status, 0, "the scan's end");
    assert_eq!(
        u16::from_le_bytes([results[3].data[8], results[3].data[9]]),
        0x42
    );
    // The IEs ride along: the RSN element tells macOS the security.
    let info = &results[0].data[12..];
    let ies = &info[128..];
    assert!(ies.windows(2).any(|pair| pair == [48, 20]));
    // A second scan soon after is answered from the list, the station left alone.
    host.escan(0x43);
    let commands = host.serve(&view(1_000 + HOST_SCAN_MS - 1, &networks, 3));
    assert!(commands.is_empty());
    assert_eq!(host.events().iter().filter(|e| e.kind == 69).count(), 4);
    host.escan(0x44);
    let commands = host.serve(&view(1_000 + HOST_SCAN_MS, &networks, 3));
    assert!(matches!(commands[..], [HostCommand::Scan]));
}

/// The log says which listed network a scan names and what each one is, once
/// for an unchanged list and question, and never a name or an address.
#[test]
fn a_scan_s_question_and_list_are_logged_without_names() {
    let mut host = started();
    let mut networks = around();
    networks[2]
        .elements
        .extend([221, 4, 0x00, 0x17, 0xf2, 0x06]);
    let ask = |host: &mut Host, name: &[u8]| {
        let mut escan = vec![0u8; 6 + 1232];
        escan[..6].copy_from_slice(b"escan\0");
        escan[6] = 3;
        // `wl_scan_params_v2`: a version and a length, the name, the counts.
        escan[6 + 8..6 + 12].copy_from_slice(&[2, 0, 0xc8, 4]);
        escan[6 + 12] = name.len() as u8;
        escan[6 + 76..6 + 80].copy_from_slice(&[38, 0, 1, 0]);
        escan[6 + 16..6 + 16 + name.len()].copy_from_slice(name);
        assert_eq!(host.ioctl(263, &escan, 0).0, 0);
    };
    let lines =
        |host: &mut Host, networks: &[Scanned], now: u64| {
            let _ = host.serve(&view(now, networks, 3));
            let _ = host.events();
            let lines: Vec<String> = host.chip.take_trace();
            assert!(lines.iter().all(|line| !line.contains("Home")
                && !line.contains("Cafe")
                && !line.contains("a0:")));
            lines
                .into_iter()
                .filter(|line| line.contains("asks for") || line.contains("WLAN network"))
                .collect::<Vec<_>>()
        };
    ask(&mut host, b"Cafe");
    let first = lines(&mut host, &networks, 1_000);
    assert_eq!(first.len(), 4, "{first:?}");
    assert!(
        first[0].contains(
            "listed network 3 by name: a first name of 4 bytes, 1 more names, 38 channels"
        ),
        "{first:?}"
    );
    assert!(first[1].contains("Ghz2 channel 6, PSK") && first[1].contains("-48 dBm"));
    assert!(!first[1].contains("Apple") && first[3].contains("an Apple element"));
    // The same question, only a signal moved: nothing new to say.
    networks[0].signal_dbm = -50;
    ask(&mut host, b"Cafe");
    assert!(lines(&mut host, &networks, 2_000).is_empty());
    ask(&mut host, b"");
    let last = lines(&mut host, &networks[..2], 3_000);
    assert_eq!(last.len(), 3, "{last:?}");
    assert!(last[0].contains("no listed network by name"));
}

/// What the host card hears: 40 access points, hidden and 32-byte names,
/// 2.4, 5 and 6 GHz, each with HT, VHT and HE elements and vendor ones, of
/// every length modulo 8 up to more than a result holds. Each result stays
/// within what Apple's driver may read (`Host::events`), and its elements
/// are whole.
#[test]
fn a_crowded_scan_s_results_stay_within_the_driver_s_guarded_page() {
    let element = |id: u8, bytes: usize| [&[id, bytes as u8][..], &vec![0x5a; bytes]].concat();
    let networks: Vec<Scanned> = (0..40usize)
        .map(|index| {
            let ssid = vec![b'n'; [0, 1, 7, 32][index % 4]];
            let mut elements = element(0, ssid.len());
            for (id, bytes) in [
                (45, 26),
                (61, 22),
                (191, 12),
                (192, 5),
                (255, 30 + index % 8),
            ] {
                elements.extend(element(id, bytes));
            }
            for _ in 0..index / 4 {
                elements.extend(element(221, 200 + index % 8));
            }
            Scanned {
                bssid: Mac([0xa0, 0, 0, 0, 1, index as u8]),
                ssid,
                elements,
                ..around()[index % 3].clone()
            }
        })
        .collect();
    let mut host = started();
    host.escan(5);
    let _ = host.serve(&view(1_000, &networks, 1));
    let events = host.events();
    assert_eq!(events.len(), 41);
    for (event, network) in events.iter().zip(&networks) {
        assert_eq!((event.kind, event.status), (69, 8));
        assert_eq!(listed(event).1, network.ssid);
        let info = &event.data[12..];
        let mut rest = &info[128..];
        assert!(network.elements.starts_with(rest));
        assert_eq!(info[120..124], (rest.len() as u32).to_le_bytes());
        while let [_, length, ..] = *rest {
            rest = rest
                .get(2 + usize::from(length)..)
                .expect("a whole element");
        }
        assert!(rest.is_empty());
    }
    assert_eq!((events[40].kind, events[40].status), (69, 0));
}

/// With no list yet, a scan waits for the station's next one; with none
/// coming, it ends empty after its wait, as a firmware scan that heard
/// nothing does.
#[test]
fn a_first_scan_waits_for_the_stations_list() {
    let mut host = started();
    let networks = around();
    let _ = host.serve(&view(0, &[], 0));
    host.escan(7);
    assert!(matches!(
        host.serve(&view(10, &[], 0))[..],
        [HostCommand::Scan]
    ));
    assert!(host.events().is_empty(), "nothing yet");
    let _ = host.serve(&view(500, &networks, 1));
    let events = host.events();
    assert_eq!(events.iter().filter(|e| e.kind == 69).count(), 4);
    host.escan(8);
    let _ = host.serve(&view(20_000, &[], 1));
    assert!(host.events().is_empty());
    let _ = host.serve(&view(20_000 + SCAN_WAIT_MS, &[], 1));
    let events = host.events();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].kind, events[0].status), (69, 0));
}

impl Host {
    /// The guest's key for its next join: `wsec`, `wpa_auth`, then a
    /// passphrase through `WLC_SET_WSEC_PMK` when it gives one.
    pub(super) fn key(&mut self, wsec: u32, wpa_auth: u32, passphrase: Option<&[u8]>) {
        assert_eq!(self.ioctl(134, &wsec.to_le_bytes(), 0).0, 0);
        assert_eq!(self.ioctl(165, &wpa_auth.to_le_bytes(), 0).0, 0);
        if let Some(passphrase) = passphrase {
            let mut pmk = vec![0u8; 4 + 129];
            pmk[..2].copy_from_slice(&(passphrase.len() as u16).to_le_bytes());
            pmk[2..4].copy_from_slice(&1u16.to_le_bytes());
            pmk[4..4 + passphrase.len()].copy_from_slice(passphrase);
            assert_eq!(self.ioctl(268, &pmk, 0).0, 0);
        }
    }

    /// The guest's `WLC_SET_SSID` of `name`.
    pub(super) fn join(&mut self, name: &[u8]) {
        let mut ssid = vec![0u8; 36 + 6];
        ssid[..4].copy_from_slice(&(name.len() as u32).to_le_bytes());
        ssid[4..4 + name.len()].copy_from_slice(name);
        assert_eq!(self.ioctl(26, &ssid, 0).0, 0);
    }
}

/// A join's outcome from the station, when it comes after the request, and
/// the events (type, status, reason) the guest then gets.
type Case = (Option<Join>, u64, Vec<(u32, u32, u32)>);

fn kinds(events: &[Event]) -> Vec<(u32, u32, u32)> {
    events
        .iter()
        .map(|event| (event.kind, event.status, event.reason))
        .collect()
}

/// A WPA2 join from macOS's menu: the passphrase it gave goes to the
/// station's own join, and the station's outcome comes back as the
/// firmware's events, with the BSS the station associated with.
#[test]
fn a_join_runs_on_the_station_with_the_guests_passphrase() {
    let mut host = started();
    let networks = around();
    let _ = host.serve(&view(0, &networks, 1));
    host.key(4, 0x80, Some(b"correct horse"));
    host.join(b"Cafe");
    let commands = host.serve(&view(10, &networks, 1));
    let [HostCommand::Join { ssid, secret }] = &commands[..] else {
        panic!("{commands:?}")
    };
    assert_eq!(ssid, b"Cafe");
    assert!(matches!(secret, Secret::Passphrase(p) if p.as_bytes() == b"correct horse"));
    assert!(
        host.events().is_empty(),
        "nothing before the station's outcome"
    );
    // The station joined, its association not up yet: still waiting.
    let joined = Join::Joined {
        ssid: b"Cafe".to_vec(),
    };
    let mut turn = view(20, &networks, 1);
    turn.join = Some(&joined);
    let _ = host.serve(&turn);
    assert!(!host.chip.linked());
    let cafe = networks[2].clone();
    let mut up = view(30, &networks, 1);
    up.carrier = true;
    up.association = Some(&cafe);
    let _ = host.serve(&up);
    assert!(host.chip.linked());
    let events = host.events();
    assert_eq!(
        kinds(&events),
        [(3, 0, 0), (7, 0, 0), (16, 0, 0), (0, 0, 0), (46, 6, 0)],
        "auth, assoc, link up, keyed, joined"
    );
    assert!(events.iter().all(|event| event.address == cafe.bssid.0));
    // The signal follows the station's scans.
    let mut weaker = cafe.clone();
    weaker.signal_dbm = -80;
    let mut later = view(40, &networks, 2);
    later.carrier = true;
    later.association = Some(&weaker);
    let _ = host.serve(&later);
    let (status, rssi) = host.ioctl(127, &[0; 10], 10);
    assert_eq!(status, 0);
    assert_eq!(i32::from_le_bytes(rssi[..4].try_into().unwrap()), -80);
    // So does the channel, which the AP takes its stations to: the same BSS,
    // and no event of a new link.
    let mut moved = cafe.clone();
    moved.band = Band::Ghz5;
    moved.channel = 149;
    let mut after = view(50, &networks, 2);
    after.carrier = true;
    after.association = Some(&moved);
    let _ = host.events();
    let _ = host.serve(&after);
    let (status, info) = host.ioctl(136, &[0; 4], 2048);
    assert_eq!(status, 0);
    assert_eq!(info[4 + 8..4 + 14], cafe.bssid.0);
    assert_eq!(u16::from_le_bytes([info[4 + 72], info[4 + 73]]) & 0xff, 149);
    assert!(host.events().is_empty());
    assert!(host.chip.linked());
}

/// A wrong password fails as a firmware supplicant's handshake timeout, a
/// network not found as no networks, a refusal as a failed authentication,
/// and a station that says nothing as a timeout; the guest is never linked.
#[test]
fn each_failed_join_ends_as_the_firmware_reports_it() {
    let networks = around();
    let cases: [Case; 4] = [
        (
            Some(Join::WrongPassword {
                ssid: b"Cafe".to_vec(),
            }),
            0,
            vec![(46, 7, 15), (6, 0, 15), (0, 1, 0)],
        ),
        (
            Some(Join::NotInRange {
                ssid: b"Cafe".to_vec(),
            }),
            0,
            vec![(0, 3, 0)],
        ),
        (
            Some(Join::Failed {
                ssid: b"Cafe".to_vec(),
            }),
            0,
            vec![(3, 1, 0), (0, 1, 0)],
        ),
        (None, JOIN_WAIT_MS, vec![(0, 2, 0)]),
    ];
    for (outcome, later, expected) in cases {
        let mut host = started();
        let _ = host.serve(&view(0, &networks, 1));
        host.key(4, 0x80, Some(b"wrong horse"));
        host.join(b"Cafe");
        let _ = host.serve(&view(10, &networks, 1));
        // Another network's outcome is not this join's.
        let other = Join::WrongPassword {
            ssid: b"Home".to_vec(),
        };
        let mut turn = view(11, &networks, 1);
        turn.join = Some(&other);
        let _ = host.serve(&turn);
        assert!(host.events().is_empty());
        let mut turn = view(10 + later, &networks, 1);
        turn.join = outcome.as_ref();
        let _ = host.serve(&turn);
        assert_eq!(kinds(&host.events()), expected, "{outcome:?}");
        assert!(!host.chip.linked());
    }
}

/// An open network's join carries no key; a protected one with no key, or
/// one the station cannot use, fails at once without asking the station.
#[test]
fn an_open_join_has_no_key_and_a_missing_key_is_refused_at_once() {
    let mut host = started();
    let _ = host.serve(&view(0, &[], 0));
    host.join(b"Library");
    let commands = host.serve(&view(1, &[], 0));
    assert!(matches!(
        &commands[..],
        [HostCommand::Join {
            secret: Secret::Open,
            ..
        }]
    ));
    let mut host = started();
    let _ = host.serve(&view(0, &[], 0));
    host.key(4, 0x80, None);
    host.join(b"Cafe");
    assert!(host.serve(&view(1, &[], 0)).is_empty());
    assert_eq!(kinds(&host.events()), [(3, 1, 0), (0, 1, 0)]);
    host.key(4, 0x80, Some(b"short"));
    host.join(b"Cafe");
    assert!(
        host.serve(&view(2, &[], 0)).is_empty(),
        "under 8 characters"
    );
}

/// The other ways macOS may hand over a key: a raw PMK, an SAE password
/// through `sae_password`, and `wsec_info`'s passphrase TLV.
#[test]
fn a_pmk_an_sae_password_and_a_wsec_info_passphrase_are_keys() {
    let mut pmk = vec![0u8; 4 + 32];
    pmk[..2].copy_from_slice(&32u16.to_le_bytes());
    pmk[4..].fill(7);
    assert_eq!(
        Credential::from_wsec_pmk(&pmk),
        Some(Credential::Pmk(zeroize::Zeroizing::new([7; 32])))
    );
    let mut host = started();
    let _ = host.serve(&view(0, &[], 0));
    let mut sae = b"sae_password\0".to_vec();
    sae.extend_from_slice(&12u16.to_le_bytes());
    sae.extend_from_slice(b"a sae secret");
    sae.resize(13 + 130, 0);
    assert_eq!(host.ioctl(263, &sae, 0).0, 0);
    assert_eq!(
        host.ioctl(262, b"sae_password\0", 128).0,
        -23,
        "a key is never read back"
    );
    let log = host.chip.take_trace().concat();
    assert!(
        log.contains("WLAN set iovar sae_password (130 bytes)"),
        "{log}"
    );
    assert!(!log.contains("a sae secret"), "the name, never the value");
    host.key(4, 0x40000, None);
    host.join(b"Home");
    let commands = host.serve(&view(1, &[], 0));
    assert!(matches!(
        &commands[..],
        [HostCommand::Join { secret: Secret::Passphrase(p), .. }] if p.as_bytes() == b"a sae secret"
    ));
    // As `setAssocWsecInfoPMKPassword` lays it out, behind another TLV.
    let info = |pmk: &[u8], password: &[u8]| {
        let mut body = vec![0u8; 0x24];
        body[1] = 1;
        let mut part = |at: usize, value: &[u8]| {
            let offset = body.len() as u16;
            body[at..at + 2].copy_from_slice(&(value.len() as u16).to_le_bytes());
            body[at + 2..at + 4].copy_from_slice(&offset.to_le_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        };
        part(0x1c, pmk);
        part(0x20, password);
        let bytes = body.len() as u16;
        body[2..4].copy_from_slice(&bytes.to_le_bytes());
        let mut info = vec![1, 0, 0, 2];
        info.extend_from_slice(&[0x02, 1, 4, 0, 4, 0, 0, 0, 0x08, 1]);
        info.extend_from_slice(&bytes.to_le_bytes());
        info.extend_from_slice(&body);
        info
    };
    let both = info(&[9; 32], b"wsec words");
    assert_eq!(
        Credential::from_wsec_info(&both),
        Some(Credential::Passphrase(zeroize::Zeroizing::new(
            b"wsec words".to_vec()
        )))
    );
    assert_eq!(
        Credential::from_wsec_info(&info(&[9; 32], b"")),
        Some(Credential::Pmk(zeroize::Zeroizing::new([9; 32])))
    );
    let info = both;
    assert_eq!(Credential::from_wsec_info(&[2, 0, 0, 0]), None);
    assert_eq!(Credential::from_wsec_info(&info[..12]), None, "torn TLV");
}

/// The joined BSS is in every list, even one taken before the join; the
/// station moving to another BSS of the network is a roam; its link loss
/// reaches the guest as a deauthentication and link down; and the guest
/// leaving touches nothing on the station.
#[test]
fn a_joined_guest_follows_the_stations_link_roams_and_losses() {
    let mut host = started();
    let networks = around();
    let home = networks[1].clone();
    let mut up = view(0, &networks[..1], 1);
    up.carrier = true;
    up.association = Some(&home);
    let _ = host.serve(&up);
    host.escan(1);
    let _ = host.serve(&up);
    let found: Vec<_> = host
        .events()
        .iter()
        .filter(|event| event.kind == 69 && event.status == 8)
        .map(|event| listed(event).0)
        .collect();
    assert_eq!(found, [[0xa0, 0, 0, 0, 0, 1], [0xa0, 0, 0, 0, 0, 2]]);
    // The station's own network, already joined: joined at once.
    host.join(b"Home");
    let commands = host.serve(&up);
    assert!(matches!(&commands[..], [HostCommand::Join { .. }]));
    let joined = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    let mut turn = view(1, &networks[..1], 1);
    turn.carrier = true;
    turn.association = Some(&home);
    turn.join = Some(&joined);
    let _ = host.serve(&turn);
    assert!(host.chip.linked());
    let _ = host.events();
    // BSS info is the real one: its channel and signal.
    let (status, info) = host.ioctl(136, &[0; 4], 2048);
    assert_eq!(status, 0);
    assert_eq!(u16::from_le_bytes([info[4 + 72], info[4 + 73]]), 0xd02c);
    assert_eq!(i16::from_le_bytes([info[4 + 78], info[4 + 79]]), -61);
    // The station moves to the 2.4 GHz BSS of the same network.
    let other = networks[0].clone();
    let mut moved = view(2, &networks, 2);
    moved.carrier = true;
    moved.association = Some(&other);
    let _ = host.serve(&moved);
    let events = host.events();
    assert_eq!(kinds(&events), [(19, 0, 0), (16, 0, 0)]);
    assert_eq!(events[0].address, other.bssid.0);
    // The station's link goes for a moment and comes back on the first
    // BSS: the guest stays joined, and the move back is a roam.
    let _ = host.serve(&view(3, &networks, 2));
    let _ = host.serve(&view(3 + RECONNECT_GRACE_MS - 1, &networks, 2));
    assert!(host.events().is_empty(), "within the grace");
    let mut back = view(3 + RECONNECT_GRACE_MS - 1, &networks, 2);
    back.carrier = true;
    back.association = Some(&home);
    let _ = host.serve(&back);
    assert_eq!(kinds(&host.events()), [(19, 0, 0), (16, 0, 0)]);
    assert!(host.chip.linked());
    // Gone for longer: the guest's link goes too.
    let _ = host.serve(&view(100_000, &networks, 2));
    assert!(host.events().is_empty());
    let _ = host.serve(&view(100_000 + RECONNECT_GRACE_MS, &networks, 2));
    assert_eq!(kinds(&host.events()), [(6, 0, 0), (16, 0, 0)]);
    assert!(!host.chip.linked());
    // Joined again, then the guest leaves: the station is not asked.
    host.join(b"Home");
    let _ = host.serve(&turn);
    let mut turn = view(4, &networks, 2);
    turn.carrier = true;
    turn.association = Some(&home);
    turn.join = Some(&joined);
    let _ = host.serve(&turn);
    assert!(host.chip.linked());
    assert_eq!(kinds(&host.events()).last(), Some(&(46, 6, 0)));
    assert_eq!(host.ioctl(52, &[0; 4], 0).0, 0);
    assert!(host.serve(&turn).is_empty());
    assert!(!host.chip.linked());
}

/// A BSS's IEs are cut at the last whole element within the limit, so its
/// event fits a buffer; a 6 GHz channel takes Broadcom's 6 GHz band bits.
#[test]
fn long_ies_end_at_a_whole_element_and_each_band_has_its_chanspec() {
    use super::super::msgbuf::{chanspec, trim_ies};
    let ies = [0, 2, b'a', b'b', 48, 3, 1, 2, 3, 221, 1];
    assert_eq!(trim_ies(&ies, 100), &ies[..9], "the torn last element goes");
    assert_eq!(trim_ies(&ies, 8), &ies[..4]);
    assert_eq!(trim_ies(&[], 8), &[] as &[u8]);
    assert_eq!(chanspec(Band::Ghz2, 1), 0x1001);
    assert_eq!(chanspec(Band::Ghz5, 149), 0xd095);
    assert_eq!(chanspec(Band::Ghz6, 233), 0x50e9);
}

/// macOS's scan abort (`escan` with action 3) ends the scan that waits for
/// the station's list, with the firmware's abort status, and starts none.
#[test]
fn an_escan_abort_ends_the_waiting_scan_and_starts_none() {
    let mut host = started();
    host.escan(7);
    let _ = host.serve(&view(0, &[], 0));
    assert!(host.events().is_empty());
    let mut abort = vec![0u8; 64];
    abort[..6].copy_from_slice(b"escan\0");
    abort[6 + 4] = 3;
    abort[6 + 6] = 8;
    assert_eq!(host.ioctl(263, &abort, 0).0, 0);
    assert!(host.serve(&view(20_000, &[], 0)).is_empty());
    let log = host.chip.take_trace().concat();
    assert!(log.contains("WLAN scan 7 aborted"), "{log}");
    assert!(!log.contains("WLAN scan 7 complete"), "{log}");
    assert!(!log.contains("sync 8"), "{log}");
}

/// Boot 47's order after the setup, then the join macOS never got to: AWDL
/// is refused, the chip is reset and started again, and an open network is
/// joined by the BSSID macOS named though the station is on another of its
/// BSSs, with the keyed event that ends macOS's join, and left with the
/// link-down it waits for.
#[test]
fn boot_47s_order_reaches_a_join_and_a_leave() {
    const NAMED: [u8; 6] = [0x10, 1, 1, 1, 1, 1];
    let mut host = started();
    let cap = host.ioctl(262, b"cap\0", 0x404).1;
    assert!(String::from_utf8_lossy(&cap).contains(" evt_ext"));
    assert_eq!(host.ioctl(2, &[], 0).0, 0);
    assert_eq!(host.ioctl(263, b"nolinkup\0\0\0\0\0", 0).0, 0);
    let mut awdl = b"awdl_if\0".to_vec();
    awdl.resize(28, 0);
    assert_eq!(host.ioctl(263, &awdl, 0).0, -23);
    assert!(host.events().is_empty());
    crate::apcie::function::Function::reset(&mut host.chip);

    let mut host = started();
    assert_eq!(host.ioctl(2, &[], 0).0, 0);
    let home = around().remove(0);
    let list = [home.clone()];
    host.escan(3);
    let _ = host.serve(&view(0, &list, 1));
    assert_eq!(kinds(&host.events()), [(69, 8, 0), (69, 0, 0)]);
    let mut ssid = vec![0u8; 0x48];
    ssid[0] = 4;
    ssid[4..8].copy_from_slice(b"Home");
    ssid[0x2a] = 1;
    ssid[0x32..0x38].copy_from_slice(&NAMED);
    assert_eq!(host.ioctl(26, &ssid, 0).0, 0);
    let commands = host.serve(&view(1, &list, 1));
    assert!(matches!(
        &commands[..],
        [HostCommand::Join {
            secret: Secret::Open,
            ..
        }]
    ));
    let outcome = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    let on = HostView {
        carrier: true,
        association: Some(&home),
        join: Some(&outcome),
        ..view(2, &list, 1)
    };
    let _ = host.serve(&on);
    assert_eq!(
        kinds(&host.events()),
        [(3, 0, 0), (7, 0, 0), (16, 0, 0), (0, 0, 0), (46, 6, 0)]
    );
    assert_eq!(host.ioctl(23, &[], 6), (0, NAMED.to_vec()));
    let on = HostView { join: None, ..on };
    let _ = host.serve(&on);
    assert!(host.events().is_empty(), "no roam to where it already is");
    assert_eq!(host.ioctl(52, &[0; 12], 0).0, 0);
    let _ = host.serve(&HostView {
        now_ms: 2_000,
        ..on
    });
    let log = host.chip.take_trace().concat();
    assert!(
        log.contains("ioctl 26; event 3/0/0/0; event 7/0/0/0; event 16/0/0/1;"),
        "{log}"
    );
    assert!(
        log.contains("event 16/0/0/0; ioctl 52;"),
        "link down: {log}"
    );
    assert!(!log.contains("Home"), "names and statuses only");
}

impl Host {
    /// An iovar's value as Apple's driver takes it: `bytes` of it, with the
    /// name's length asked for too.
    fn get(&mut self, name: &[u8], bytes: usize) -> (i16, Vec<u8>) {
        let output = (bytes + name.len() + 1).next_multiple_of(4);
        let input = [name, &[0]].concat();
        let (status, answer) = self.ioctl(262, &input, output as u16);
        assert!(status != 0 || answer.len() > bytes + name.len());
        (status, answer)
    }

    /// What macOS reads once its link is up, each with the length its
    /// driver wants, or it leaves (`getExtendedBssInfo`, boot 51), and the
    /// first frame each way on flow ring `flow`.
    fn use_network(&mut self, flow: u16, akm: u8) {
        let (status, rates) = self.ioctl(114, &[], 20);
        assert_eq!((status, rates.len()), (0, 20));
        assert!((1..=16).contains(&rates[0]));
        let (status, set) = self.get(b"cur_rateset", 0x34);
        assert_eq!((status, &set[..4]), (0, &rates[..4]));
        let (status, rsn) = self.get(b"wpaie", 0x101);
        assert_eq!((status, rsn[0], rsn[1], rsn[19]), (0, 48, 20, akm));
        assert_eq!(self.ioctl(136, &1932u32.to_le_bytes(), 1932).1.len(), 1932);
        assert_eq!(self.ioctl(77, &[], 4), (0, vec![1, 0, 0, 0]));
        assert_eq!(self.get(b"chanspec", 16).1[..2], 0xd02cu16.to_le_bytes());
        for (name, bytes) in [(&b"nrate"[..], 4), (b"wme_ac_sta", 16), (b"vndr_ie", 4)] {
            assert_eq!(self.get(name, bytes).0, 0);
        }
        // The frames counted grow with each reading, traffic or not.
        let frames = |host: &mut Self| {
            let (status, info) = host.get(b"sta_info", 0x108);
            assert_eq!((status, info[0]), (0, 4));
            u32::from_le_bytes(info[0x58..0x5c].try_into().unwrap())
        };
        let before = frames(self);
        assert!(frames(self) > before);

        let mut create = vec![0u8; 40];
        create[0] = 0x03;
        create[22..24].copy_from_slice(&flow.to_le_bytes());
        create[28..30].copy_from_slice(&16u16.to_le_bytes());
        create[30..32].copy_from_slice(&48u16.to_le_bytes());
        create[32..40].copy_from_slice(&FLOW.to_le_bytes());
        self.control(&create);
        self.doorbell();
        let created = self.completions(0);
        assert!(created.iter().any(|item| item[0] == 0x04
            && item[8..10] == [0, 0]
            && item[10..12] == flow.to_le_bytes()));
        // ARP in LLC and SNAP form, as the driver may write it.
        let payload = [&[0xaa, 0xaa, 3, 0, 0, 0, 8, 6][..], &[0x11; 28]].concat();
        self.put(TX_DATA, &payload);
        let mut post = vec![0u8; 48];
        post[0] = 0x0f;
        post[4..8].copy_from_slice(&0x0003_0009u32.to_le_bytes());
        post[8..14].fill(0xff);
        post[14..20].copy_from_slice(&MAC);
        post[20..22].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        post[32..40].copy_from_slice(&TX_DATA.to_le_bytes());
        post[42..44].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        self.submit(usize::from(flow), FLOW, 16, 48, &post);
        self.doorbell();
        let sent = self.chip.take_frame().unwrap();
        assert_eq!((&sent[12..14], sent.len()), (&[8, 6][..], 14 + 28));
        let status = self.completions(1);
        assert_eq!((status[0][0], &status[0][14..16]), (0x10, &[0, 0][..]));
        assert_eq!(status[0][4..8], 0x0003_0009u32.to_le_bytes());

        let mut post = vec![0u8; 32];
        post[0] = 0x11;
        post[4..8].copy_from_slice(&5u32.to_le_bytes());
        post[10..12].copy_from_slice(&2048u16.to_le_bytes());
        post[24..32].copy_from_slice(&RX.to_le_bytes());
        self.submit(1, RINGS[1], ITEMS[1].0, 32, &post);
        self.doorbell();
        assert!(self.chip.deliver(&[0xff; 60]));
        self.chip.service(&mut self.memory).unwrap();
        let landed = self.completions(2);
        assert_eq!((landed[0][0], landed[0][14]), (0x12, 60));
        assert_eq!(frames(self), before + 3, "two readings and a frame");

        let mut delete = vec![0u8; 40];
        delete[0] = 0x05;
        delete[8..10].copy_from_slice(&flow.to_le_bytes());
        self.control(&delete);
        self.doorbell();
        assert!(self.completions(0).iter().any(|item| item[0] == 0x06));
    }
}

/// Boot 51's join, whole: macOS joins a WPA3 network, reads its rates,
/// sends and receives, leaves and joins again. The disassociation's buffer
/// comes back, without which the driver resets the chip.
#[test]
fn a_network_is_joined_used_left_and_joined_again() {
    let mut host = started();
    let networks = around();
    let home = networks[1].clone();
    let joined = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    let _ = host.serve(&view(0, &networks, 1));
    assert_eq!(host.get(b"sta_info", 0x108).0, -21, "not joined");
    for (turn, flow) in [(1_000, 3), (90_000, 4)] {
        host.key(4, 0x4_0000, Some(b"correct horse"));
        host.join(b"Home");
        let mut up = view(turn, &networks, 1);
        assert_eq!(host.serve(&up).len(), 1);
        up.carrier = true;
        up.association = Some(&home);
        up.join = Some(&joined);
        let _ = host.serve(&up);
        assert!(host.chip.linked());
        assert_eq!(host.events().len(), 5);
        host.use_network(flow, 8);
        let leave = [8, 0, 0, 0, 0xa0, 0, 0, 0, 0, 2, 0, 0];
        assert_eq!(host.ioctl(52, &leave, 12), (0, leave.to_vec()));
        up.join = None;
        let _ = host.serve(&up);
        assert!(!host.chip.linked());
    }
    assert!(host.chip.active());
}

/// The first flow ring Apple's driver makes is past its debug ring, 2:
/// the submission rings the chip has less its flow rings.
#[test]
fn flow_rings_start_past_the_debug_ring() {
    let mut host = Host::new();
    let shared = host.boot();
    let info = host.r2(shared + 0x30);
    let limits = host.r2(info + 0x34);
    assert_eq!((limits >> 16) - (limits & 0xffff), 3);
}

/// The chip holds the 512 receive buffers it said it takes and leaves the
/// rest on the ring; a frame that uses one makes room for the next, with no
/// doorbell.
#[test]
fn receive_buffers_past_the_chip_s_own_stay_on_the_ring() {
    let mut host = joined_home();
    let post = |host: &mut Host, id: u32| {
        let mut post = vec![0u8; 32];
        post[0] = 0x11;
        post[4..8].copy_from_slice(&id.to_le_bytes());
        post[10..12].copy_from_slice(&2048u16.to_le_bytes());
        post[24..32].copy_from_slice(&RX.to_le_bytes());
        host.submit(1, RINGS[1], ITEMS[1].0, 32, &post);
    };
    for part in 0..4 {
        for id in 0..128 {
            post(&mut host, part * 128 + id);
        }
        host.doorbell();
    }
    for id in 512..520 {
        post(&mut host, id);
    }
    host.doorbell();
    // Two laps of the ring taken, eight items left.
    assert_eq!(host.host32(H2D_R + 4), 0);
    for _ in 0..9 {
        assert!(host.chip.deliver(&[0xff; 60]));
    }
    host.chip.service(&mut host.memory).unwrap();
    assert_eq!(host.completions(2).len(), 9);
    assert_eq!(host.host32(H2D_R + 4), 8);
}

/// A flow ring with the debug ring's ID is refused.
#[test]
fn a_flow_ring_never_takes_a_live_ring_s_id() {
    let mut host = started();
    let mut create = vec![0u8; 40];
    create[0] = 0x1b;
    create[8..10].copy_from_slice(&2u16.to_le_bytes());
    create[16..24].copy_from_slice(&FLOW.to_le_bytes());
    create[24..26].copy_from_slice(&64u16.to_le_bytes());
    create[26..28].copy_from_slice(&40u16.to_le_bytes());
    host.control(&create);
    let mut flow = vec![0u8; 40];
    flow[0] = 0x03;
    flow[22..24].copy_from_slice(&2u16.to_le_bytes());
    flow[28..30].copy_from_slice(&256u16.to_le_bytes());
    flow[30..32].copy_from_slice(&48u16.to_le_bytes());
    host.control(&flow);
    host.doorbell();
    let answers = host.completions(0);
    let refused = answers.iter().find(|item| item[0] == 0x04).unwrap();
    assert_eq!(refused[8..12], [1, 0, 2, 0]);
}

/// A chip whose guest joined "Home".
pub(super) fn joined_home() -> Host {
    let mut host = started();
    let networks = around();
    let joined = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    host.key(4, 0x80, Some(b"correct horse"));
    host.join(b"Home");
    let _ = host.serve(&view(0, &networks, 1));
    let mut up = view(1, &networks, 1);
    up.carrier = true;
    up.association = Some(&networks[0]);
    up.join = Some(&joined);
    let _ = host.serve(&up);
    assert!(host.chip.linked());
    let _ = host.events();
    host
}

impl Host {
    fn flow_ring(&mut self, flow: u16, items: u16) {
        let mut create = vec![0u8; 40];
        create[0] = 0x03;
        create[22..24].copy_from_slice(&flow.to_le_bytes());
        create[28..30].copy_from_slice(&items.to_le_bytes());
        create[30..32].copy_from_slice(&48u16.to_le_bytes());
        create[32..40].copy_from_slice(&FLOW.to_le_bytes());
        self.control(&create);
        self.doorbell();
        let _ = self.completions(0);
    }

    fn send(&mut self, flow: u16, items: u16, id: u32) {
        let mut post = vec![0u8; 48];
        post[0] = 0x0f;
        post[4..8].copy_from_slice(&id.to_le_bytes());
        post[8..14].fill(0xff);
        post[14..20].copy_from_slice(&MAC);
        post[20..22].copy_from_slice(&[8, 0]);
        post[32..40].copy_from_slice(&TX_DATA.to_le_bytes());
        post[42..44].copy_from_slice(&46u16.to_le_bytes());
        self.submit(usize::from(flow), FLOW, items, 48, &post);
    }
}

/// More frames than the host's network took wait on their ring, none lost
/// and none reported sent before it is the chip's; they go on as it takes
/// them, with no doorbell. A ring the host deletes has every frame's status
/// before the answer.
#[test]
fn a_slow_host_network_holds_the_guests_frames() {
    let mut host = joined_home();
    host.flow_ring(3, 512);
    for id in 0..300 {
        host.send(3, 512, id);
    }
    host.doorbell();
    // The test host's completion ring has 255 free items.
    let mut statuses = host.completions(1).len();
    assert_eq!(host.host32(H2D_R + 12), 256);
    for _ in 0..100 {
        assert!(host.chip.take_frame().is_some());
    }
    assert!(host.chip.pending());
    host.chip.service(&mut host.memory).unwrap();
    statuses += host.completions(1).len();
    assert_eq!((host.host32(H2D_R + 12), statuses), (300, 300));
    let left = core::iter::from_fn(|| host.chip.take_frame()).count();
    assert_eq!(left, 200);

    for id in 0..260 {
        host.send(3, 512, id);
    }
    host.doorbell();
    let mut statuses = host.completions(1).len();
    let mut delete = vec![0u8; 40];
    delete[0] = 0x05;
    delete[8..10].copy_from_slice(&3u16.to_le_bytes());
    host.control(&delete);
    host.doorbell();
    statuses += host.completions(1).len();
    assert_eq!(statuses, 260);
    assert!(host.completions(0).iter().any(|item| item[0] == 0x06));
}

/// The chip takes frames from the network while its backlog has room, and a
/// host that reads its completions slowly, but reads them, is no stall.
#[test]
fn a_heavy_download_is_bounded_and_no_stall() {
    let mut host = joined_home();
    for _ in 0..256 {
        assert!(host.chip.has_room());
        assert!(host.chip.deliver(&[0xff; 60]));
    }
    assert!(!host.chip.has_room() && !host.chip.deliver(&[0xff; 60]));
    let dongle = host.chip.dongle.as_mut().unwrap();
    let _ = dongle.stalled();
    for _ in 0..2 {
        for id in 0..200 {
            let mut post = vec![0u8; 32];
            post[0] = 0x11;
            post[4..8].copy_from_slice(&(id as u32).to_le_bytes());
            post[10..12].copy_from_slice(&2048u16.to_le_bytes());
            post[24..32].copy_from_slice(&RX.to_le_bytes());
            host.submit(1, RINGS[1], ITEMS[1].0, 32, &post);
        }
        host.doorbell();
    }
    // 255 of 256 completions fit the ring: one waits.
    let dongle = host.chip.dongle.as_mut().unwrap();
    assert!(!dongle.stalled(), "some were written");
    assert!(dongle.stalled(), "none since");
    assert_eq!(host.completions(2).len(), 255);
    host.chip.service(&mut host.memory).unwrap();
    assert!(!host.chip.dongle.as_mut().unwrap().stalled());
}

/// Each kind of network: its scan result has the access point's own RSN
/// element, from which macOS chooses, the key macOS gives goes to the
/// station, the log says what the network offers, and `wpaie` has the key
/// management macOS chose.
#[test]
fn each_security_type_is_listed_as_advertised_and_joined_with_its_key() {
    let rsn = |akms: &[u8], protection: u8| {
        let mut rsn = vec![1, 0, 0x00, 0x0f, 0xac, 4, 1, 0, 0x00, 0x0f, 0xac, 4];
        rsn.extend_from_slice(&[akms.len() as u8, 0]);
        for &akm in akms {
            rsn.extend_from_slice(&[0x00, 0x0f, 0xac, akm]);
        }
        rsn.extend_from_slice(&[protection, 0]);
        [&[48, rsn.len() as u8][..], &rsn].concat()
    };
    let cases = [
        (rsn(&[2], 0), 0x80, Some(2), "PSK (frame protection off)"),
        (
            rsn(&[2, 8], 0x80),
            0x4_0000,
            Some(8),
            "PSK+SAE (frame protection optional)",
        ),
        (
            rsn(&[8], 0xc0),
            0x4_0000,
            Some(8),
            "SAE (frame protection required)",
        ),
        (Vec::new(), 0, None, "open"),
    ];
    for (element, wpa_auth, akm, offers) in cases {
        let mut network = around()[0].clone();
        network.elements = [&[0, 4][..], b"Home", &element].concat();
        network.capabilities = if akm.is_some() { 0x11 } else { 0x01 };
        let networks = [network];
        let mut host = started();
        host.escan(1);
        let _ = host.serve(&view(0, &networks, 1));
        assert_eq!(host.events()[0].data[12 + 128..], networks[0].elements);
        let _ = host.chip.take_trace();
        match akm {
            Some(_) => host.key(4, wpa_auth, Some(b"correct horse")),
            None => host.key(0, 0, None),
        }
        host.join(b"Home");
        let commands = host.serve(&view(1, &networks, 1));
        let [HostCommand::Join { secret, .. }] = &commands[..] else {
            panic!("{commands:?}")
        };
        assert_eq!(matches!(secret, Secret::Passphrase(_)), akm.is_some());
        assert_eq!(matches!(secret, Secret::Open), akm.is_none());
        let log = host.chip.take_trace().concat();
        assert!(log.contains(&format!("offers {offers}\n")), "{log}");
        let joined = Join::Joined {
            ssid: b"Home".to_vec(),
        };
        let mut up = view(2, &networks, 1);
        up.carrier = true;
        up.association = Some(&networks[0]);
        up.join = Some(&joined);
        let _ = host.serve(&up);
        assert!(host.chip.linked());
        let _ = host.events();
        let (status, element) = host.get(b"wpaie", 0x101);
        assert_eq!((status, element[19]), (0, akm.unwrap_or(0)));
    }
}

/// A network macOS gives no key for is refused, whatever key an earlier
/// join had.
#[test]
fn a_join_never_uses_an_earlier_networks_key() {
    let mut host = joined_home();
    host.key(4, 0x80, None);
    host.join(b"Cafe");
    let networks = around();
    assert!(host.serve(&view(5, &networks, 1)).is_empty());
    assert!(kinds(&host.events()).contains(&(0, 1, 0)), "refused");
}

/// Wi-Fi off and on in macOS's menu: macOS leaves the network, the driver
/// quiesces without touching the chip's power (`powerOff`, DriverKit driver
/// 0x100148778), and on, asks what `powerOn` (0x100234810) asks, scans and
/// joins by itself. No answer is one it resets the chip for
/// (`Host::ioctl`), and the chip never was.
#[test]
fn wifi_off_and_on_again_rejoins_without_a_reset() {
    let mut host = joined_home();
    let networks = around();
    assert_eq!(host.ioctl(52, &[0; 12], 12).0, 0);
    for set in [&b"event_msgs"[..], b"txcapstate", b"scanmac", b"ecounters"] {
        let input = [set, &[0; 5]].concat();
        assert_eq!(host.ioctl(263, &input, input.len() as u16).0, 0);
    }
    let _ = host.serve(&view(1_000, &networks, 1));
    assert!(!host.chip.linked());
    for get in [
        &b"mpc_dur"[..],
        b"pm_dur",
        b"bus:wakeup_data",
        b"spmi_scan_fwd",
    ] {
        assert_eq!(host.get(get, 16).0, -23);
    }
    assert_eq!(host.ioctl(127, &[0; 10], 12).0, 0);
    assert_eq!(host.ioctl(83, &[], 4).0, 0);
    assert_eq!(host.ioctl(263, b"nolinkup\0\0\0\0\0", 13).0, 0);
    host.escan(2);
    let _ = host.serve(&view(30_000, &networks, 1));
    let _ = host.events();
    host.key(4, 0x80, Some(b"correct horse"));
    host.join(b"Home");
    let joined = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    let mut up = view(30_010, &networks, 1);
    up.carrier = true;
    up.association = Some(&networks[0]);
    assert_eq!(host.serve(&up).len(), 1);
    up.join = Some(&joined);
    let _ = host.serve(&up);
    assert!(host.chip.linked());
    assert_eq!(host.chip.resets, 0);
}

/// A join the station has not ended ends for macOS before its own 17 s,
/// and one that ends later brings no link up.
#[test]
fn a_slow_join_times_out_before_macos_gives_it_up() {
    const { assert!(JOIN_WAIT_MS < 17_000) };
    let mut host = started();
    let networks = around();
    host.key(4, 0x80, Some(b"correct horse"));
    host.join(b"Home");
    let _ = host.serve(&view(0, &networks, 1));
    let _ = host.serve(&view(JOIN_WAIT_MS, &networks, 1));
    assert_eq!(kinds(&host.events()), [(0, 2, 0)]);
    let joined = Join::Joined {
        ssid: b"Home".to_vec(),
    };
    let mut late = view(JOIN_WAIT_MS + 1, &networks, 1);
    late.carrier = true;
    late.association = Some(&networks[0]);
    late.join = Some(&joined);
    let _ = host.serve(&late);
    assert!(!host.chip.linked());
}

/// A host that checks each completion as Apple's driver does, which panics
/// at an index past a ring and at a completion it cannot match: every
/// request ID is one it posted and completes once (IDs are used again, 0
/// among them), every item has its lap's phase, and a frame lies whole in
/// its buffer. It looks at its rings only when the chip interrupted it,
/// often late and not to their end.
struct Checked {
    host: Host,
    seed: u64,
    /// The flow ring in use, `None` while its deletion waits.
    flow: Option<u16>,
    next_flow: u16,
    tx_free: Vec<u32>,
    /// Each frame on a flow ring or its status on the way, by request ID.
    tx_posted: BTreeMap<u32, u16>,
    rx_free: Vec<u32>,
    rx_posted: BTreeSet<u32>,
    /// The frames given to the chip and not seen yet, in order.
    down: VecDeque<Vec<u8>>,
    interrupted: bool,
    sent: u32,
    left_chip: u32,
    dropped: u32,
    given: u32,
    statuses: u32,
    deletions: u32,
}

const FLOW_ITEMS: u16 = 256;
const TX_IDS: u32 = 700;
const RX_IDS: u32 = 768;
const RX_BYTES: u64 = 0x800;
const TX_SLOTS: u64 = HOST + 0x40_0000;
const RX_SLOTS: u64 = HOST + 0x50_0000;

impl Checked {
    fn new(seed: u64) -> Self {
        let mut host = joined_home();
        host.memory
            .0
            .resize(0x50_0000 + (RX_IDS * 0x800) as usize, 0);
        host.flow_ring(3, FLOW_ITEMS);
        Self {
            host,
            seed,
            flow: Some(3),
            next_flow: 3,
            tx_free: (0..TX_IDS).rev().collect(),
            tx_posted: BTreeMap::new(),
            rx_free: (0..RX_IDS).rev().collect(),
            rx_posted: BTreeSet::new(),
            down: VecDeque::new(),
            interrupted: true,
            sent: 0,
            left_chip: 0,
            dropped: 0,
            given: 0,
            statuses: 0,
            deletions: 0,
        }
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed % limit
    }

    fn room(&mut self, ring: usize, items: u16) -> u16 {
        let read = self.host.host32(H2D_R + 4 * ring as u64) as u16;
        assert!(read < items, "Apple's driver panics: Invalid index");
        (read + items - self.host.h2d_write[ring] - 1) % items
    }

    fn post_buffers(&mut self) {
        for _ in 0..self.room(1, ITEMS[1].0) {
            let Some(id) = self.rx_free.pop() else { break };
            let mut post = vec![0u8; 32];
            post[0] = 0x11;
            post[4..8].copy_from_slice(&id.to_le_bytes());
            post[10..12].copy_from_slice(&(RX_BYTES as u16).to_le_bytes());
            let address = RX_SLOTS + u64::from(id) * RX_BYTES;
            post[24..32].copy_from_slice(&address.to_le_bytes());
            self.host.submit(1, RINGS[1], ITEMS[1].0, 32, &post);
            assert!(self.rx_posted.insert(id));
        }
    }

    fn send(&mut self, most: u64) {
        let Some(flow) = self.flow else { return };
        let room = u64::from(self.room(usize::from(flow), FLOW_ITEMS));
        for _ in 0..most.min(room) {
            let Some(id) = self.tx_free.pop() else { break };
            let data = TX_SLOTS + u64::from(id) * 64;
            let mut payload = [0u8; 46];
            payload[..4].copy_from_slice(&self.sent.to_le_bytes());
            self.host.put(data, &payload);
            let mut post = vec![0u8; 48];
            post[0] = 0x0f;
            post[4..8].copy_from_slice(&id.to_le_bytes());
            post[8..14].fill(0xff);
            post[14..20].copy_from_slice(&MAC);
            post[20..22].copy_from_slice(&[8, 0]);
            post[32..40].copy_from_slice(&data.to_le_bytes());
            post[42..44].copy_from_slice(&46u16.to_le_bytes());
            self.host
                .submit(usize::from(flow), FLOW, FLOW_ITEMS, 48, &post);
            assert_eq!(self.tx_posted.insert(id, flow), None);
            self.sent += 1;
        }
    }

    /// Delete the flow ring, frames on it and all.
    fn delete(&mut self) {
        if let Some(flow) = self.flow.take() {
            let mut delete = vec![0u8; 40];
            delete[0] = 0x05;
            delete[8..10].copy_from_slice(&flow.to_le_bytes());
            self.host.control(&delete);
        }
    }

    fn give(&mut self, most: u64) {
        for _ in 0..most {
            let mut frame = vec![self.given as u8; 60 + self.below(1455) as usize];
            frame[..6].copy_from_slice(&MAC);
            frame[12..14].copy_from_slice(&[8, 0]);
            frame[14..18].copy_from_slice(&self.given.to_le_bytes());
            if !self.host.chip.has_room() || !self.host.chip.deliver(&frame) {
                break;
            }
            self.down.push_back(frame);
            self.given += 1;
        }
    }

    /// The host's network takes the guest's frames, in order. Only a
    /// deleted flow ring's may be missing, those past the chip's backlog.
    fn carry(&mut self, most: u64) {
        for _ in 0..most {
            let Some(frame) = self.host.chip.take_frame() else {
                break;
            };
            let number = u32::from_le_bytes(frame[14..18].try_into().unwrap());
            assert!(number >= self.left_chip, "{number} again or late");
            self.dropped += number - self.left_chip;
            self.left_chip = number + 1;
            let deleted = self.deletions + u32::from(self.flow.is_none());
            assert!(self.dropped <= deleted * u32::from(FLOW_ITEMS));
            assert!(self.dropped == 0 || deleted > 0);
        }
    }

    fn service(&mut self, doorbell: bool) {
        if doorbell {
            self.host.doorbell();
        } else if self.host.chip.pending() {
            self.host.chip.service(&mut self.host.memory).unwrap();
        }
        self.interrupted |= self.host.chip.take_message();
    }

    fn read_rings(&mut self, most: usize) {
        if !core::mem::take(&mut self.interrupted) {
            return;
        }
        let word = |item: &[u8]| u32::from_le_bytes(item[4..8].try_into().unwrap());
        let half = |item: &[u8], at: usize| u16::from_le_bytes([item[at], item[at + 1]]);
        let sent = self.host.completions_up_to(1, most);
        let received = self.host.completions_up_to(2, most);
        self.interrupted = sent.len() == most || received.len() == most;
        for item in sent {
            assert_eq!(item[0], 0x10);
            let flow = self.tx_posted.remove(&word(&item));
            assert_eq!(flow, Some(half(&item, 10)), "status for an unsent frame");
            self.tx_free.insert(0, word(&item));
            self.statuses += 1;
        }
        for item in received {
            assert_eq!(item[0], 0x12);
            let id = word(&item);
            assert!(self.rx_posted.remove(&id), "a buffer not posted");
            let (length, offset) = (u64::from(half(&item, 14)), u64::from(half(&item, 16)));
            assert!(length + offset <= RX_BYTES);
            let mut frame = vec![0u8; length as usize];
            let at = RX_SLOTS + u64::from(id) * RX_BYTES + offset;
            self.host.memory.read(at, &mut frame).unwrap();
            assert!(Some(frame) == self.down.pop_front(), "another frame");
            self.rx_free.insert(0, id);
        }
        for item in self.host.completions(0) {
            if item[0] != 0x06 {
                continue;
            }
            // Every frame's status is on the ring before the answer.
            let flow = half(&item, 10);
            for item in self.host.completions(1) {
                assert_eq!(self.tx_posted.remove(&word(&item)), Some(half(&item, 10)));
                self.tx_free.insert(0, word(&item));
                self.statuses += 1;
            }
            assert!(self.tx_posted.values().all(|&on| on != flow));
            self.deletions += 1;
            self.next_flow = if self.next_flow == 6 {
                3
            } else {
                self.next_flow + 1
            };
            let flow = self.next_flow;
            let mut create = vec![0u8; 40];
            create[0] = 0x03;
            create[22..24].copy_from_slice(&flow.to_le_bytes());
            create[28..30].copy_from_slice(&FLOW_ITEMS.to_le_bytes());
            create[30..32].copy_from_slice(&48u16.to_le_bytes());
            create[32..40].copy_from_slice(&FLOW.to_le_bytes());
            self.host.h2d_write[usize::from(flow)] = 0;
            for indices in [H2D_W, H2D_R] {
                self.host.put(indices + 4 * u64::from(flow), &[0; 4]);
            }
            self.host.control(&create);
            self.service(true);
            self.flow = Some(flow);
        }
    }
}

/// A hundred thousand frames each way, every ring many times round, with a
/// host and a host network that lag, rings left full and flow rings deleted
/// with frames on them: no completion breaks a rule Apple's driver panics
/// for, no other frame is lost or
/// changes place, and no interrupt is missing.
#[test]
fn a_hundred_thousand_frames_each_way_keep_the_driver_s_rules() {
    const FRAMES: u32 = 100_000;
    let mut guest = Checked::new(0x9e37_79b9_7f4a_7c15);
    let mut quiet = 0;
    while guest.statuses < FRAMES || guest.left_chip < FRAMES || guest.given < FRAMES {
        quiet += 1;
        assert!(quiet < 200_000, "the data path stalled");
        let most = guest.below(300);
        guest.post_buffers();
        guest.send(most);
        guest.give(most / 2);
        if guest.below(150) == 0 {
            guest.delete();
        }
        let doorbell = guest.below(3) != 0;
        guest.service(doorbell);
        let carried = guest.below(300);
        guest.carry(carried);
        if guest.below(4) != 0 {
            let most = 1 + guest.below(400) as usize;
            guest.read_rings(most);
        }
    }
    // Everything on its way arrives, the chip ringing for each part.
    for _ in 0..200 {
        guest.post_buffers();
        guest.service(true);
        guest.carry(u64::MAX);
        guest.read_rings(usize::MAX);
    }
    assert!(guest.tx_posted.is_empty() && guest.down.is_empty());
    assert_eq!(guest.statuses, guest.sent);
    // A last deletion may have dropped the last frames.
    assert!(guest.left_chip + u32::from(FLOW_ITEMS) > guest.sent);
    assert!(guest.dropped < FRAMES / 10, "{} dropped", guest.dropped);
    assert!(guest.deletions > 10, "{}", guest.deletions);
    assert!(guest.host.chip.active(), "{:?}", guest.host.chip.fallback());
}
