// SPDX-License-Identifier: GPL-2.0-only
// Adapted from pinned Linux mac80211/mlme.c: Copyright 2004, Instant802
// Networks, Inc.; 2005, Devicescape Software, Inc.; 2006-2007 Jiri Benc;
// 2007, Michael Wu; 2013-2014 Intel Mobile Communications GmbH; 2018-2026
// Intel Corporation. Full source notices in NOTICE.
//! What mac80211 does for rtw88 once associated. `ieee80211_rx_mgmt_beacon`
//! lets a beacon's slot, EDCA and width replace what association said, and
//! `ieee80211_sta_process_chanswitch` moves the link in software, the host
//! timing the move: rtw88 has no `channel_switch` or `abort_channel_switch`, so
//! a switch once begun runs to its end. The station's frames and record of the
//! AP go with it (`ieee80211_chswitch_done`). After the move silence holds until a
//! beacon is heard, and unlike mac80211, which waits on a beacon for good, the
//! connection monitor runs again to give up on one that never comes.
//!
//! Beacons and acknowledgements come from an AP that forgot the station too.
//! wpa_supplicant's SA Query (`sme_start_sa_query`) finds that out once such an
//! AP answers with an unprotected departure, and here also once data goes long
//! unanswered. Where the query cannot tell, a link that returns at once is
//! left after a longer such silence.
use super::*;
use crate::wifi::station::{
    csa::{
        self, Announced, Announcement, ChannelSwitch, Frame, Progress, Refusal, Source, Switch,
        Watch,
    },
    monitor::{Monitor, Step},
    phy::Wmm,
};

/// One TU.
const TU_US: u64 = 1024;
/// A silence worth telling: Linux would have ended the link in it.
const QUIET_US: u64 = 1_200_000;
/// `sa_query_max_timeout` and `sa_query_retry_timeout`.
const QUERY_US: u64 = 1000 * TU_US;
const QUERY_AGAIN_US: u64 = 201 * TU_US;
/// The least time from one SA Query to the next, as
/// `sme_event_unprot_disconnect` keeps it.
const QUERY_REST_US: u64 = 10_000_000;
/// `WLAN_REASON_PREV_AUTH_NOT_VALID`.
const FORGOTTEN: u16 = 2;
/// Frames that expect an answer gone without one, and for how long, before the AP is
/// asked whether it still knows this one, and before the link is left.
const DOUBTFUL: (u32, u64) = (8, 5_000_000);
const DEAD: (u32, u64) = (20, 12_000_000);
/// The least time between two links left for that: joining anew does not help
/// against a network that has nowhere to send the frames.
const DEAD_REST_US: u64 = 300_000_000;

/// An SA Query under way.
#[derive(Clone, Copy, Debug)]
struct Query {
    /// The first request's transaction identifier; each next one's follows.
    first: u16,
    sent: u16,
    next: u64,
    until: u64,
}

/// `ieee80211_handle_bss_capability`'s slot.
pub(super) fn short_slot(band: Band, capabilities: u16) -> bool {
    band != Band::Ghz2 || capabilities & (1 << 10) != 0
}

/// What beacons said of the AP, over what association said.
pub(super) struct Following {
    monitor: Monitor,
    watch: Watch,
    capabilities: u16,
    /// The WMM parameter set count and parameters.
    edca: Option<(u8, [AccessCategory; 4])>,
    definition: ChannelDefinition,
    /// `ave_beacon_signal`, in sixteenths of a dBm.
    signal: Option<i32>,
    /// The TX report number the nullfunc awaits.
    probing: Option<u8>,
    /// `have_beacon`.
    heard_beacon: bool,
    query: Option<Query>,
    /// When the last query began, `last_unprot_disconnect`.
    queried: Option<u64>,
    /// The frames sent to one station since one last came, and since when.
    unanswered: (u32, u64),
    /// A frame came for this station alone. Until one does, all it sends
    /// counts: a client without an address asks everyone for one.
    reached: bool,
}

impl Following {
    pub(super) fn new(context: &AssociationContext, patience_us: u64, now: u64) -> Self {
        Self {
            monitor: Monitor::new(context.beacon().beacon_interval, now).patient(patience_us),
            watch: Watch {
                committed: true,
                ..Watch::default()
            },
            capabilities: context.beacon().capabilities,
            edca: context
                .negotiated()
                .wmm
                .as_ref()
                .map(|wmm| (wmm.parameter_set_count, wmm.access_categories)),
            definition: context.definition(),
            signal: None,
            probing: None,
            heard_beacon: false,
            query: None,
            queried: None,
            unanswered: (0, now),
            reached: false,
        }
    }

    /// The host sends `ethernet`, which one to a single station expects
    /// something back for.
    pub(super) fn asked(&mut self, ethernet: &[u8], now: u64) {
        if !self.reached || ethernet.first().is_some_and(|first| first & 1 == 0) {
            if self.unanswered.0 == 0 {
                self.unanswered.1 = now;
            }
            self.unanswered.0 = self.unanswered.0.saturating_add(1);
        }
    }

    /// `ethernet` came for the host.
    pub(super) fn answered(&mut self, ethernet: &[u8]) {
        if ethernet.first().is_some_and(|first| first & 1 == 0) {
            self.unanswered.0 = 0;
            self.reached = true;
        }
    }

    /// Whether more than `frames` went unanswered for longer than `time`.
    fn unheeded(&self, (frames, time): (u32, u64), now: u64) -> bool {
        self.unanswered.0 >= frames && now.saturating_sub(self.unanswered.1) >= time
    }

    /// The width the link runs at.
    pub(super) fn width(&self) -> Width {
        self.definition.width
    }

    /// The AP asked for silence.
    pub(super) fn silent(&self) -> bool {
        self.watch.silent()
    }

    /// `ewma_beacon_signal_add`: each beacon counts for a quarter.
    fn weigh(&mut self, signal_dbm: i8) -> i8 {
        let heard = i32::from(signal_dbm) * 16;
        let mean = self.signal.map_or(heard, |mean| mean + (heard - mean) / 4);
        self.signal = Some(mean);
        (mean / 16) as i8
    }

    /// `ieee80211_powersave_allowed`, of what this follows.
    pub(super) fn may_sleep(&self) -> bool {
        self.heard_beacon && !self.monitor.probing() && !self.watch.moving()
    }

    /// A unicast frame came from the AP.
    pub(super) fn heard(&mut self, now: u64) {
        self.monitor.heard(now);
    }

    /// The TX report `number` said whether the AP took a frame.
    pub(super) fn reported(&mut self, number: u8, acknowledged: bool, now: u64) {
        if self.probing == Some(number) {
            self.probing = None;
            self.monitor.acknowledged(acknowledged, now);
        }
    }
}

impl<D: Device> Rtl8822c<D> {
    /// `ieee80211_rx_mgmt_beacon`.
    pub(super) fn beacon_heard(&mut self, frame: &Mpdu, now: u64) -> Result<(), Error> {
        let (Some(context), Some(following)) = (self.context.clone(), &mut self.following) else {
            return Ok(());
        };
        if frame.header().transmitter != Some(context.bssid())
            || self.station.phase() != Peering::Associated
        {
            return Ok(());
        }
        // One still queued when the link moved is of the channel it left.
        let control = following.definition.control;
        if (frame.radio.band, frame.radio.channel) != (control.band, control.number) {
            return Ok(());
        }
        let silence = following.monitor.silence(now);
        if following.monitor.probing() && silence >= QUIET_US {
            self.quiet(silence);
        }
        let Some(following) = &mut self.following else {
            return Ok(());
        };
        following.monitor.beacon(now);
        following.heard_beacon = true;
        let bytes = frame.bytes();
        let (Some(&[low, high]), Some(elements)) = (
            bytes.get(34..36).and_then(|bits| bits.first_chunk()),
            bytes.get(36..),
        ) else {
            return Ok(());
        };
        let band = following.definition.control.band;
        let parsed = csa::parse(elements, Frame::Beacon, None, band, context.negotiated());
        if self.announcement(&context, parsed, Source::Beacon, now) {
            return Ok(());
        }
        let Some(following) = &mut self.following else {
            return Ok(());
        };
        let width = (!following.watch.moving())
            .then(|| context.beacon_definition(elements, following.definition.control));
        if matches!(width, Some(Err(_))) {
            following.watch.drop_connection();
            return Ok(());
        }
        let capabilities = u16::from_le_bytes([low, high]);
        let slot = short_slot(band, capabilities);
        let mut parameters = slot != short_slot(band, following.capabilities);
        following.capabilities = capabilities;
        // ieee80211_sta_wmm_params: a count differs, and 15 to 0 counts.
        if let (Some((count, _)), Some(new)) = (following.edca, Wmm::announced(elements))
            && new.0 != count
        {
            following.edca = Some(new);
            parameters = true;
        }
        let moved = match width {
            Some(Ok(definition)) if definition != following.definition => {
                following.definition = definition;
                true
            }
            _ => false,
        };
        let settled = !following.watch.moving();
        if parameters && let Some((_, edca)) = following.edca {
            Self::hardware(self.device.set_edca(&edca, slot))?;
        }
        if moved {
            self.retune(&context)?;
        }
        if settled {
            self.renew(&context, frame, now);
        }
        Ok(())
    }

    /// `ieee80211_rx_bss_info`: the AP's record follows its beacons, so a link
    /// that ends is sought where the AP is now, and its channel and signal are
    /// told as they are.
    fn renew(&mut self, context: &AssociationContext, frame: &Mpdu, now: u64) {
        let ticket = context.beacon().ticket;
        let mut policy = Admitted(&self.channels);
        let Ok(mut bss) = scan::result::parse(ticket, frame, self.address, &mut policy) else {
            return;
        };
        if let Some(following) = &mut self.following {
            bss.signal_dbm = bss.signal_dbm.map(|signal| following.weigh(signal));
        }
        self.hear(bss, now);
    }

    /// What `ieee80211_sta_process_chanswitch` makes of an announcement on
    /// `context`'s link, and whether it gave the link up.
    fn announcement(
        &mut self,
        context: &AssociationContext,
        parsed: Result<Option<ChannelSwitch>, Refusal>,
        source: Source,
        now: u64,
    ) -> bool {
        let Some(following) = &mut self.following else {
            return true;
        };
        let current = following.definition;
        let ap = context.bssid();
        let Announced::Begin(switch) = following.watch.announced(ap, parsed, source, &current)
        else {
            return false;
        };
        following.watch.blocked_tx = switch.block_tx;
        let control = switch.definition.control;
        if !self.channels.iter().any(|(channel, _)| *channel == control) {
            following.watch.drop_connection();
            return true;
        }
        let interval = u64::from(context.beacon().beacon_interval);
        let beacons = u64::from(switch.count.max(1) - 1);
        following.watch.switch = Some(Switch {
            ap,
            announced: switch,
            progress: Progress::Announced,
            tsf: 0,
            due: now + beacons * interval * TU_US,
            silence_ends: None,
            recount: None,
            misbehaved: false,
        });
        false
    }

    /// A Spectrum Management or (Protected Dual of) Public action frame, as
    /// `ieee80211_sta_rx_queued_mgmt` takes it.
    pub(super) fn switch_action(&mut self, body: &[u8], now: u64) {
        let (Some(announcement), Some(context), Some(following)) = (
            Announcement::of(body),
            self.context.clone(),
            &self.following,
        ) else {
            return;
        };
        let band = following.definition.control.band;
        let negotiated = context.negotiated();
        let Announcement {
            elements,
            extended,
            source,
        } = announcement;
        let parsed = csa::parse(elements, Frame::Action, extended, band, negotiated);
        self.announcement(&context, parsed, source, now);
    }

    /// `ieee80211_sta_work`, the monitors' timers and `csa_switch_work`.
    pub(super) fn follow(&mut self, now: u64) -> Result<(), Error> {
        let (Some(context), Some(following)) = (self.context.clone(), &mut self.following) else {
            return Ok(());
        };
        if self.left || self.station.phase() != Peering::Associated {
            return Ok(());
        }
        if core::mem::take(&mut following.watch.dropped) {
            return self.lose();
        }
        if let Some(active) = &mut following.watch.switch
            && active.progress == Progress::Announced
        {
            if now < active.due {
                return Ok(());
            }
            active.progress = Progress::Moved;
            following.definition = active.announced.definition;
            following.monitor.restart(now);
            return self.retune(&context);
        }
        // `ieee80211_offchannel_return` starts the monitors over.
        if self.hop.is_some() {
            following.monitor.restart(now);
            if let Some(query) = &mut following.query {
                *query = Query {
                    next: now,
                    until: now + QUERY_US,
                    ..*query
                };
            }
            return Ok(());
        }
        if self.question(now)? {
            return Ok(());
        }
        let Some(following) = &mut self.following else {
            return Ok(());
        };
        match following.monitor.poll(now) {
            Step::Wait => Ok(()),
            Step::Lost => self.lose(),
            Step::Probe => {
                // `ieee80211_recalc_ps`: a station in doubt stays awake.
                self.power_save(false)?;
                self.probe(&context);
                Ok(())
            }
        }
    }

    /// `sme_event_unprot_disconnect`: ask the AP whether it still holds the
    /// association. wpa_supplicant heeds reasons 6 and 7 alone; the answer
    /// settles it whatever the reason.
    pub(super) fn doubt(&mut self, now: u64) {
        let Some(following) = &mut self.following else {
            return;
        };
        if !self.station.protected_port_authorized()
            || following.query.is_some()
            || following
                .queried
                .is_some_and(|last| now < last + QUERY_REST_US)
        {
            return;
        }
        following.queried = Some(now);
        following.query = Some(Query {
            first: (now / TU_US) as u16,
            sent: 0,
            next: now,
            until: now + QUERY_US,
        });
    }

    /// `sme_sa_query_rx` of a response to `transaction`.
    pub(super) fn vouched(&mut self, transaction: u16) {
        if let Some(following) = &mut self.following
            && let Some(query) = following.query
            && transaction.wrapping_sub(query.first) < query.sent
        {
            following.query = None;
        }
    }

    /// `sme_sa_query_timer`, and the watch over frames gone unanswered.
    /// Whether the link was left.
    fn question(&mut self, now: u64) -> Result<bool, Error> {
        let doubtful = self
            .following
            .as_ref()
            .is_some_and(|following| following.unheeded(DOUBTFUL, now));
        if D::RETURNS_AT_ONCE && doubtful {
            self.doubt(now);
        }
        let Some(following) = &mut self.following else {
            return Ok(false);
        };
        if let Some(query) = &mut following.query {
            if now >= query.until {
                return self.abandon("the AP no longer knows this station");
            }
            if now >= query.next {
                let [low, high] = query.first.wrapping_add(query.sent).to_le_bytes();
                query.sent += 1;
                query.next = now + QUERY_AGAIN_US;
                let (local, ap) = self.station.addresses().map_err(Error::Station)?;
                let request = [SA_QUERY_CATEGORY, 0, low, high];
                self.outbox
                    .push_back((None, management(local, ap, 0xd0, true, &request)));
            }
            return Ok(false);
        }
        let frames = following.unanswered.0;
        if D::RETURNS_AT_ONCE
            && following.unheeded(DEAD, now)
            && self.given_up.is_none_or(|last| now >= last + DEAD_REST_US)
        {
            self.given_up = Some(now);
            let state = self.device.diagnostic().unwrap_or_default();
            return self.abandon(&format!("{frames} frames went unanswered ({state})"));
        }
        Ok(false)
    }

    /// `wpa_supplicant_deauthenticate` of a link that carries nothing.
    fn abandon(&mut self, why: &str) -> Result<bool, Error> {
        self.tell_end(why);
        self.events.push_back(keeper::Event::ConnectionLost);
        keeper::Radio::deauthenticate(self, FORGOTTEN)?;
        Ok(true)
    }

    /// `ieee80211_sta_connection_lost`, which sends nothing to a lost AP.
    fn lose(&mut self) -> Result<(), Error> {
        self.tell_end("the AP went quiet");
        self.events.push_back(keeper::Event::ConnectionLost);
        let action = self.station.disconnect().map_err(Error::Station)?;
        self.act(action);
        Ok(())
    }

    /// `rtw_ops_config` of the link's channel, then `rtw_sta_rc_work`.
    fn retune(&mut self, context: &AssociationContext) -> Result<(), Error> {
        self.power_save(false)?;
        let Some(following) = &self.following else {
            return Ok(());
        };
        let definition = following.definition;
        // `ieee80211_chswitch_done`: every frame from here on is of this channel,
        // and the station refuses one of any other.
        if self.station.switch_channel(context, definition).is_err() {
            return self.lose();
        }
        let eirp_mbm = self.eirp_mbm(definition.control.frequency_mhz);
        Self::hardware(self.device.tune(&definition, false, eirp_mbm))?;
        self.tuned = Some(definition.control);
        let info = rate_info(context, definition.width, true, 0);
        Self::hardware(self.device.adapt_rates(context, info))
    }

    /// `ieee80211_send_nullfunc`, with its TX report asked for.
    fn probe(&mut self, context: &AssociationContext) {
        let report = self.report;
        self.report = self.report.wrapping_add(4);
        let Some(following) = &mut self.following else {
            return;
        };
        following.probing = Some(report);
        let info = rate_info(context, following.width(), false, 0);
        let mut bytes = alloc::vec![0; 24];
        bytes[..2].copy_from_slice(&[0x48, 1]);
        bytes[4..10].copy_from_slice(&context.bssid().0);
        bytes[10..16].copy_from_slice(&self.address.0);
        bytes[16..22].copy_from_slice(&context.bssid().0);
        let packet = Packet {
            size: bytes.len() as u16,
            mac_id: MAC_ID,
            queue: 7,
            rate_id: info.rate_id,
            rate: highest_rate(context),
            width: info.width,
            ldpc: info.ldpc,
            stbc: u8::from(peer_stbc(context)),
            report: Some(report),
            device_sequence: true,
            ..Packet::default()
        };
        self.held.push_back((Queue::Voice, packet, bytes));
    }
}
