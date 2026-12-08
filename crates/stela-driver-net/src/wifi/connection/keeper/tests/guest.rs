//! What a guest's own Wi-Fi menu asks of a keeper: the scan list, a scan
//! now, and a join of a network of its choosing.
use super::*;

/// A radio whose scans end at once with `heard` (it names no channel, so a
/// scan has no part to run) and which joins nothing.
struct Listed {
    heard: Vec<Bss>,
    stage: Stage,
    deauthenticated: u32,
}

impl Link for Listed {
    fn mac(&self) -> Mac {
        LOCAL
    }
    fn transmit(&mut self, _: &[u8]) -> Result<(), LinkError> {
        Ok(())
    }
    fn receive(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
}

impl Radio for Listed {
    type Handle = usize;
    type Profile = ();
    type Management = ();
    type Error = &'static str;
    const NAME: &'static str = "listed";
    const LISTEN_INTERVAL: u16 = 1;
    fn deferred(_: &Self::Error) -> bool {
        false
    }
    fn service(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn take_event(&mut self) -> Option<Event> {
        None
    }
    fn stage(&self) -> Stage {
        self.stage
    }
    fn station(&self) -> &Station {
        unreachable!("no join runs")
    }
    fn channels(&self, _: Band) -> Vec<(Channel, u32)> {
        Vec::new()
    }
    fn probes(&self, _: Channel) -> bool {
        false
    }
    fn supported_channels(&self, _: Band) -> &'static [u8] {
        &[]
    }
    fn regulated_power_dbm(&self, _: u16) -> i32 {
        0
    }
    fn advertisement(&self, _: Band) -> Result<Advertisement, Self::Error> {
        Err("listed")
    }
    fn profile(&self, _: Peer) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn begin_scan(&mut self, _: scan::Request, _: u64) -> Result<(), Self::Error> {
        Err("listed")
    }
    unsafe fn retire_scan(&mut self) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn six_ghz_scan(
        &self,
        _: &scan::Request,
        _: scan::six_ghz::Options,
    ) -> Result<Option<scan::Request>, Self::Error> {
        Ok(None)
    }
    fn bss(&self) -> Vec<(usize, &Bss)> {
        self.heard.iter().enumerate().collect()
    }
    fn observation(&self, _: usize) -> Result<Arc<NativeBssObservation>, Self::Error> {
        Err("listed")
    }
    fn join(&mut self, _: usize, _: Join, _: ()) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn begin_external_authentication(
        &mut self,
        _: usize,
        _: (),
        _: Option<Affiliation>,
        _: u64,
    ) -> Result<Arc<external::Session>, Self::Error> {
        Err("listed")
    }
    fn begin_six_ghz_external_authentication(
        &mut self,
        _: usize,
        _: Selection,
        _: (),
        _: Option<Affiliation>,
        _: u64,
    ) -> Result<Arc<external::Session>, Self::Error> {
        Err("listed")
    }
    fn transmit_external_authentication(
        &mut self,
        _: &external::Session,
        _: external::Frame<'_>,
    ) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn associate_external(
        &mut self,
        _: &external::Session,
        _: usize,
        _: Join,
    ) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn configure(&mut self) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn send_control(&mut self, _: &[u8], _: Option<KeyIdentity>) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn install_key(
        &mut self,
        _: bool,
        _: u8,
        _: &[u8],
        _: ReplaySeed,
    ) -> Result<KeyIdentity, Self::Error> {
        Err("listed")
    }
    fn install_link_key(
        &mut self,
        _: u8,
        _: u8,
        _: &[u8],
        _: ReplaySeed,
    ) -> Result<(), Self::Error> {
        Err("listed")
    }
    unsafe fn install_management_key(
        &mut self,
        _: u64,
        _: u8,
        _: &[u8],
        _: PacketNumber,
    ) -> Result<(), Self::Error> {
        Err("listed")
    }
    unsafe fn rotate_management_key(
        &mut self,
        _: &(),
        _: u8,
        _: &[u8],
        _: PacketNumber,
    ) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn authorize_port(&mut self, _: u64) -> Result<(), Self::Error> {
        Err("listed")
    }
    fn deauthenticate(&mut self, _: u16) -> Result<(), Self::Error> {
        self.deauthenticated += 1;
        self.stage = Stage::Idle;
        Ok(())
    }
    unsafe fn retire_peer(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A BSS of `ssid` heard at `signal`, protected when `rsn` is.
fn heard(last: u8, ssid: &[u8], signal: i8, rsn: bool) -> Bss {
    let mut bss = beacon(&join(PortPolicy::Controlled));
    bss.bssid = Mac([2, 0, 0, 0, 0, last]);
    bss.transmitter = bss.bssid;
    bss.ssid = Some(ssid.to_vec());
    bss.signal_dbm = Some(signal);
    bss.capabilities = if rsn { 0x11 } else { 0x01 };
    bss.elements = if rsn {
        vec![
            48, 20, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 2, 0, 0,
        ]
    } else {
        Vec::new()
    };
    bss
}

fn listed(network: Network, heard: Vec<Bss>) -> Keeper<Listed> {
    core::mem::forget(crate::test_clock::virtualize());
    let radio = Listed {
        heard,
        stage: Stage::Idle,
        deauthenticated: 0,
    };
    Keeper::keep(radio, network, Arc::new(NoEntropy), MODEL)
}

fn saved(ssid: &[u8], secret: Secret) -> Network {
    Network {
        ssid: ssid.to_vec(),
        secret,
        country: None,
        alternates: Vec::new(),
    }
}

/// A scan keeps every named BSS once, its strongest record, for the guest's
/// list, and numbers itself; a hidden BSS is not listed.
#[test]
fn a_scan_lists_each_named_bss_once_at_its_strongest() {
    let mut hidden = heard(4, b"", -40, true);
    hidden.ssid = Some(vec![0; 3]);
    let networks = vec![
        heard(1, b"cafe", -70, false),
        heard(2, b"office", -55, true),
        heard(1, b"cafe", -60, false),
        hidden,
    ];
    let mut keeper = listed(Network::scan_only(None), networks);
    assert_eq!(
        (keeper.scan_generation(), keeper.scan_results()),
        (0, vec![])
    );
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 1);
    let list = keeper.scan_results();
    assert_eq!(list.len(), 2, "{list:?}");
    let cafe = list.iter().find(|entry| entry.ssid == b"cafe").unwrap();
    assert_eq!(
        (cafe.bssid, cafe.signal_dbm),
        (Mac([2, 0, 0, 0, 0, 1]), -60)
    );
    assert_eq!((cafe.band, cafe.channel), (Band::Ghz5, 36));
    let office = list.iter().find(|entry| entry.ssid == b"office").unwrap();
    assert_eq!(office.capabilities, 0x11);
    assert_eq!(&office.elements[..2], &[48, 20]);
    assert!(Link::association(&keeper).is_none());
}

/// With no network to join the keeper only scans, by itself every 30 s and
/// sooner when a guest asks, no more than once per 10 s.
#[test]
fn a_scan_only_keeper_scans_by_itself_and_on_request_within_its_rate() {
    let mut keeper = listed(
        Network::scan_only(None),
        vec![heard(1, b"cafe", -50, false)],
    );
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 1);
    assert!(
        keeper.take_join().is_none(),
        "nothing to join, nothing missed"
    );
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 1, "the next waits");
    assert!(keeper.request_scan());
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 2);
    assert!(!keeper.request_scan(), "too soon after the last");
    crate::test_clock::advance(MODEL, GUEST_SCAN_INTERVAL_US);
    assert!(keeper.request_scan());
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 3);
    crate::test_clock::advance(MODEL, IDLE_SCAN_US);
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 4, "by itself after its interval");
}

/// A guest's scan cuts a failure's wait short, but the scan joins nothing
/// before the wait would have ended.
#[test]
fn a_guest_scan_during_a_failures_wait_joins_nothing_early() {
    let mut keeper = listed(saved(b"home", Secret::Open), vec![]);
    keeper.poll();
    assert_eq!(
        keeper.take_join(),
        Some(crate::Join::NotInRange {
            ssid: b"home".to_vec()
        })
    );
    let State::Waiting { at } = keeper.state else {
        panic!("waiting after a miss")
    };
    assert!(keeper.request_scan());
    keeper.poll();
    assert_eq!(keeper.scan_generation(), 2);
    assert!(matches!(keeper.state, State::Waiting { at: again } if again == at));
}

/// Joining the network already joined, with the same key, is joined at
/// once and given even though the last outcome was the same.
#[test]
fn joining_the_joined_network_with_its_key_is_joined_at_once() {
    let mut keeper = listed(saved(b"cafe", Secret::Open), vec![]);
    keeper.state = State::Open;
    keeper.note_join(crate::Join::Joined {
        ssid: b"cafe".to_vec(),
    });
    assert!(keeper.take_join().is_some());
    assert!(keeper.join_network(b"cafe", Secret::Open));
    assert_eq!(
        keeper.take_join(),
        Some(crate::Join::Joined {
            ssid: b"cafe".to_vec()
        })
    );
    assert!(matches!(keeper.state, State::Open));
    assert_eq!(keeper.link.deauthenticated, 0);
    assert!(keeper.trial.is_none());
}

/// A guest's network leads while on trial; missing from the scan, the
/// guest hears it is not in range and the boot's network leads again.
#[test]
fn a_guest_network_not_in_range_gives_the_preferred_place_back() {
    let secret = Secret::parse(b"guest password").unwrap();
    let mut keeper = listed(saved(b"home", Secret::Open), vec![]);
    keeper.state = State::Open;
    keeper.link.stage = Stage::Busy;
    assert!(keeper.join_network(b"cafe", secret));
    assert_eq!(
        keeper.link.deauthenticated, 1,
        "the association it held ends"
    );
    assert!(matches!(keeper.state, State::Leaving { .. }));
    assert_eq!(keeper.candidates[0].0.ssid, b"cafe");
    assert!(keeper.directed, "the scan names the guest's network");
    keeper.poll();
    keeper.poll();
    assert!(keeper.take_join().is_none(), "one miss is scanned again");
    assert!(keeper.directed);
    keeper.poll();
    assert_eq!(
        keeper.take_join(),
        Some(crate::Join::NotInRange {
            ssid: b"cafe".to_vec()
        })
    );
    let names: Vec<&[u8]> = keeper.candidates.iter().map(|(n, _)| &n.ssid[..]).collect();
    assert_eq!(names, [&b"home"[..]]);
}

/// A guest's network whose BSS the key cannot join fails as such; a key
/// that was wrong for a network already saved gives the saved key back.
#[test]
fn a_failed_guest_join_restores_the_saved_network_and_its_key() {
    let mut keeper = listed(
        saved(b"home", Secret::Psk(Zeroizing::new([7; 32]))),
        vec![heard(1, b"cafe", -50, true)],
    );
    // Open, against a protected BSS: refused.
    assert!(keeper.join_network(b"cafe", Secret::Open));
    keeper.poll();
    assert_eq!(
        keeper.take_join(),
        Some(crate::Join::Failed {
            ssid: b"cafe".to_vec()
        })
    );
    assert_eq!(keeper.candidates.len(), 1);
    // A different key for the saved network, which the handshake refuses.
    assert!(keeper.join_network(b"home", Secret::Psk(Zeroizing::new([9; 32]))));
    assert_eq!(*keeper.candidates[0].1, [9; 32]);
    keeper.network = keeper.candidates[0].0.clone();
    keeper.note_join(crate::Join::WrongPassword {
        ssid: b"home".to_vec(),
    });
    assert_eq!(keeper.candidates.len(), 1);
    assert_eq!(*keeper.candidates[0].1, [7; 32], "the saved key is back");
    assert!(keeper.trial.is_none());
}

/// A join that failed short of its key on the guest's network says so.
#[test]
fn a_guest_join_that_fails_in_association_is_reported_failed() {
    let mut keeper = listed(Network::scan_only(None), vec![]);
    assert!(keeper.join_network(b"cafe", Secret::Open));
    keeper.network = keeper.candidates[0].0.clone();
    keeper.failed(0, String::from("listed: association refused"));
    assert!(keeper.take_join().is_none(), "tried once more, at once");
    assert!(matches!(keeper.state, State::Leaving { at: 0 }));
    assert_eq!(keeper.failures, 0);
    keeper.failed(0, String::from("listed: association refused"));
    assert_eq!(
        keeper.take_join(),
        Some(crate::Join::Failed {
            ssid: b"cafe".to_vec()
        })
    );
    assert!(keeper.candidates.is_empty(), "back to scanning only");
    assert!(!keeper.join_network(b"", Secret::Open));
    assert!(!keeper.join_network(&[b'x'; 33], Secret::Open));
}

/// A BSS an active scan knows by its probe response alone is listened for
/// on its channel before the join, once; a beacon is joined at once.
#[test]
fn a_probe_response_is_followed_by_a_listen_for_the_beacon() {
    use crate::wifi::scan::result::Kind;
    let mut response = heard(1, b"cafe", -50, false);
    response.kind = Kind::ProbeResponse;
    let mut keeper = listed(saved(b"cafe", Secret::Open), vec![response.clone()]);
    keeper.choose(0);
    assert!(keeper.confirming, "the listen was asked for");
    assert!(keeper.chosen.is_none());
    keeper.choose(0);
    assert!(keeper.chosen.is_some(), "no second listen");
    let mut keeper = listed(
        saved(b"cafe", Secret::Open),
        vec![heard(1, b"cafe", -50, false)],
    );
    keeper.choose(0);
    assert!(!keeper.confirming && keeper.chosen.is_some());

    // The beacon stands through a later probe response; a beacon replaces
    // either.
    let mut hidden = heard(1, b"", -70, false);
    hidden.ssid = None;
    let kept = hidden.followed_by(response.clone());
    assert_eq!((kept.kind, kept.signal_dbm), (Kind::Beacon, Some(-50)));
    assert_eq!(kept.ssid.as_deref(), Some(&b"cafe"[..]));
    let beacon = response.followed_by(hidden);
    assert_eq!((beacon.kind, beacon.signal_dbm), (Kind::Beacon, Some(-70)));
    assert_eq!(beacon.ssid.as_deref(), Some(&b"cafe"[..]));
}
