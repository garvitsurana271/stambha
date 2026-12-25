//! Enumeration (USB 2.0 9.1, 11): root and hub ports are debounced, reset
//! and addressed, and each device's descriptors read.
use super::*;

/// A port's debounce: whether a device stayed connected, and how long
/// the port took to settle in microseconds.
type Debounced = Result<(bool, u64), BlockError>;

/// Address Device's Block Set Address Request (xHCI 1.2b 6.4.3.4).
const BSR: u32 = 1 << 9;

/// How a try of [`Controller::connect_with`] addresses a USB 2.0 device,
/// after Linux `hub_port_init`. The old scheme sends SET_ADDRESS first,
/// then reads 8 bytes of the device descriptor. The new scheme, as Windows
/// does, reads the device descriptor with a 64-byte request at the default
/// address before SET_ADDRESS; some devices answer only that order.
///
/// Linux `USE_NEW_SCHEME` gives the new scheme to tries 0-1 and the old to
/// tries 2-3. Here the order is the other way round: every device that
/// enumerates today does so on try 0 with the old scheme and sees no
/// change, and only a device that failed it twice gets the new one.
/// SuperSpeed devices are addressed by the link, so they keep the old one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scheme {
    Old,
    New,
}

impl Scheme {
    pub(super) fn for_try(attempt: usize, speed: u8) -> Self {
        if attempt >= PORT_INIT_TRIES / 2 && matches!(speed, LOW_SPEED | FULL_SPEED | HIGH_SPEED) {
            Self::New
        } else {
            Self::Old
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Old => "old scheme",
            Self::New => "new scheme",
        }
    }
}

/// Linux `hub_port_debounce`: sample a port until its connection holds
/// steady and say whether a device is there. `sample` returns the port's
/// connection and connect change, clearing a change it reports.
#[cfg(test)]
pub(super) fn debounce(
    minimum: Minimum,
    sample: impl FnMut() -> Result<(bool, bool), BlockError>,
) -> Result<bool, BlockError> {
    minimum.check()?;
    debounce_with_delay(sample, || minimum.wait_us(DEBOUNCE_STEP_US))
}

#[cfg(test)]
fn debounce_with_delay(
    mut sample: impl FnMut() -> Result<(bool, bool), BlockError>,
    mut delay: impl FnMut() -> Result<(), BlockError>,
) -> Result<bool, BlockError> {
    block_on(debounce_steps(async || sample(), async || delay()))
}

/// [`debounce`]'s samples, `delay` apart.
async fn debounce_steps(
    mut sample: impl AsyncFnMut() -> Result<(bool, bool), BlockError>,
    mut delay: impl AsyncFnMut() -> Result<(), BlockError>,
) -> Result<bool, BlockError> {
    let mut debounce = Debounce::default();
    let mut total = 0;
    loop {
        let (connected, changed) = sample().await?;
        if let Some(connected) = debounce.observe(connected, changed) {
            return Ok(connected);
        }
        if total >= DEBOUNCE_TIMEOUT_US {
            return Err(BlockError::Unsupported("USB port connection never settled"));
        }
        delay().await?;
        total += DEBOUNCE_STEP_US;
    }
}

/// What is left of [`CONNECT_SETTLE_US`] once the ports have been powered
/// for `waited_us`.
fn settle_left(waited_us: u64) -> u64 {
    CONNECT_SETTLE_US.saturating_sub(waited_us)
}

/// Linux `hub_port_debounce` for several ports at once, as its hub threads
/// debounce in parallel: every unsettled port is sampled at each step, so the
/// whole set settles in one window. A port with no connection and no connect
/// change is empty once it stays so for `settle_us` from the first sample:
/// right after a controller reset a USB 3 link retrains and a USB 2 device
/// signals its connection again, which Linux finds later as a port change.
/// With `settle_us` 0 such a port is empty at its first sample. Each result
/// is the port's connection and the microseconds it took to settle.
fn debounce_ports_with_delay(
    count: usize,
    settle_us: u64,
    mut sample: impl FnMut(usize) -> Result<(bool, bool), BlockError>,
    mut delay: impl FnMut() -> Result<(), BlockError>,
) -> Vec<Debounced> {
    let mut results: Vec<Option<Debounced>> = Vec::new();
    // Each unsettled port, its debounce, and whether it has shown nothing yet.
    let mut pending = Vec::new();
    for port in 0..count {
        match sample(port) {
            Ok((false, false)) if settle_us == 0 => results.push(Some(Ok((false, 0)))),
            Ok((false, false)) => {
                pending.push((port, Debounce::default(), true));
                results.push(None);
            }
            Ok((connected, changed)) => {
                let mut debounce = Debounce::default();
                debounce.observe(connected, changed);
                pending.push((port, debounce, false));
                results.push(None);
            }
            Err(error) => results.push(Some(Err(error))),
        }
    }
    let mut total = 0;
    while !pending.is_empty() {
        let stop = if total >= DEBOUNCE_TIMEOUT_US {
            Some(BlockError::Unsupported("USB port connection never settled"))
        } else {
            delay().err()
        };
        if let Some(error) = stop {
            for (port, ..) in pending.drain(..) {
                results[port] = Some(Err(error.clone()));
            }
            break;
        }
        total += DEBOUNCE_STEP_US;
        pending.retain_mut(|(port, debounce, quiet)| {
            let settled = match sample(*port) {
                Ok((false, false)) if *quiet => (total >= settle_us).then_some(Ok((false, total))),
                Ok((connected, changed)) => {
                    *quiet = false;
                    debounce
                        .observe(connected, changed)
                        .map(|connected| Ok((connected, total)))
                }
                Err(error) => Some(Err(error)),
            };
            let done = settled.is_some();
            if done {
                results[*port] = settled;
            }
            !done
        });
    }
    results
        .into_iter()
        .map(|result| result.expect("every port settled, failed or timed out"))
        .collect()
}

/// How one root port fared in the first enumeration, for boot-time
/// diagnostics: `port=<n> connected=<bool> debounce_ms=<ms> reset_ms=<ms>
/// enumerate_ms=<ms>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortProbe {
    pub port: u8,
    pub connected: bool,
    /// From the first sample until the connection held steady.
    pub debounce_us: u64,
    /// Port resets, every try included.
    pub reset_us: u64,
    /// Addressing, descriptors and configuration, every try included.
    pub enumerate_us: u64,
    /// The USB 2 port's reset ended with the port disabled.
    pub left: Option<LeftAtReset>,
}

/// A USB 2 root port whose reset ended with the port disabled: its device
/// left or moved, as a USB 3 device the firmware ran at USB 2 does when the
/// reset has it try SuperSpeed again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeftAtReset {
    /// PORTSC once the reset's recovery time had passed.
    pub portsc: u32,
    /// The port a device was then found on, the same one or a USB 3 port
    /// that was empty before, and the microseconds from the failed reset
    /// until its connection held steady.
    pub found: Option<(u8, u64)>,
}

impl core::fmt::Display for LeftAtReset {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "left at its reset, portsc={:#010x}: ", self.portsc)?;
        match self.found {
            Some((port, us)) => write!(
                f,
                "a device was steady on port {port} {} ms later",
                us / 1000
            ),
            None => f.write_str("no device came back"),
        }
    }
}

/// How a root port's reset ended.
pub(super) enum RootReset {
    /// Nothing is connected.
    Empty,
    /// The port is enabled, with its device's speed.
    Enabled(u8),
    /// A USB 2 port's reset completed and left the port disabled.
    Disabled { portsc: u32 },
}

/// A root port [`Controller::enumerate_timed`] looks for again.
struct Left {
    port: u8,
    /// When its reset was found to have failed.
    at: u64,
    /// What to report unless a device turns up.
    failure: Option<(String, BlockError)>,
}

impl core::fmt::Display for PortProbe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "port={} connected={} debounce_ms={} reset_ms={} enumerate_ms={}",
            self.port,
            self.connected,
            self.debounce_us / 1000,
            self.reset_us / 1000,
            self.enumerate_us / 1000
        )
    }
}

#[derive(Default)]
pub(super) struct Debounce {
    connection: Option<bool>,
    stable: u64,
}

impl Debounce {
    /// A notification between timed samples can invalidate stability, but
    /// cannot contribute a sample to the interval.
    pub(super) fn restart_on_change(&mut self, connected: bool, changed: bool) -> bool {
        if !changed && self.connection == Some(connected) {
            return false;
        }
        self.stable = 0;
        self.connection = Some(connected);
        true
    }

    /// Timed observations are at least one debounce step apart.
    pub(super) fn observe(&mut self, connected: bool, changed: bool) -> Option<bool> {
        if self.restart_on_change(connected, changed) {
            return None;
        }
        self.stable += DEBOUNCE_STEP_US;
        (self.stable >= DEBOUNCE_STABLE_US).then_some(connected)
    }
}

/// The status change endpoint of a hub's interface in `alternate`.
pub(super) fn hub_status_endpoint(configuration: &[u8], alternate: u8) -> Option<Endpoint> {
    interfaces(configuration)
        .into_iter()
        .find(|interface| interface.class == HUB_CLASS && interface.alternate == alternate)
        .and_then(|interface| interface.endpoints.first().copied())
}

/// A hub child's route string: the parent's, with this tier's port, which
/// xHCI holds as 15 at most (Linux `usb_alloc_dev`).
pub(super) fn child_route(parent: u32, tier: u8, port: u8) -> u32 {
    parent | u32::from(port.min(MAX_ROUTE_PORT)) << (4 * tier)
}

/// [`debounce`] in an [`Access`]: in steps after boot, each debounce step a
/// wait for the next poll.
pub(super) async fn debounce_with(
    a: &Access<'_>,
    sample: impl AsyncFnMut() -> Result<(bool, bool), BlockError>,
) -> Result<bool, BlockError> {
    a.with(|c| c.minimum.check())?;
    debounce_steps(sample, async || a.minimum_wait(DEBOUNCE_STEP_US).await).await
}

/// How [`Controller::connect`] brings its port up before each try.
pub(super) enum Reset {
    /// A root port enumeration debounced: reset only.
    Root(u8),
    /// A root port that changed while running: powered, debounced and
    /// reset; a device under the port's kept grant is reset with it.
    Changed(u8),
    /// A USB 2 hub's port as the hub comes up.
    Usb2 {
        hub: SlotId,
        port: u8,
        parent: Attachment,
    },
    /// A SuperSpeed hub's port as the hub comes up, the hub's power
    /// observed around its reset.
    SuperSpeed {
        hub: SlotId,
        port: u8,
        parent: Attachment,
        ssp: Option<hub::descriptor::Ssp>,
    },
    /// A running hub's port that changed, its ancestors' power observed
    /// around its reset; `debounced` once its connection held steady over
    /// earlier polls.
    HubChanged {
        hub: SlotId,
        port: u8,
        parent: Attachment,
        ssp: Option<hub::descriptor::Ssp>,
        debounced: bool,
    },
    /// A device a recovery brings back at its original attachment: under
    /// `parent`'s port, its ancestors' power observed around the reset, or
    /// on its root port, its current checked and its device reset first.
    Recover {
        attachment: Attachment,
        parent: Option<SlotId>,
        ssp: Option<hub::descriptor::Ssp>,
        superspeed: bool,
    },
}

/// What [`Controller::connect`] did with its port.
#[derive(Default)]
pub(super) struct Connected {
    /// Microseconds a [`Reset::Root`] port's resets took, every try.
    pub(super) reset_us: u64,
    /// The speed of the last root port reset that found a device.
    pub(super) speed: Option<u8>,
    /// PORTSC after a [`Reset::Root`] port's reset that left it disabled,
    /// and when; the failure pushed last is that reset's.
    disabled: Option<(u32, u64)>,
}

/// The failure of a root port whose reset left it disabled.
const NOT_ENABLED: BlockError = BlockError::Unsupported("root port did not enable");

/// A USB 2 hub child's attachment.
fn usb2_child(hub: u8, parent: Attachment, port: u8, speed: u8) -> Attachment {
    Attachment {
        root_port: parent.root_port,
        route: child_route(parent.route, parent.tier, port),
        tier: parent.tier + 1,
        speed,
        parent: Some((hub, port)),
        translator: match (speed, parent.speed) {
            (LOW_SPEED | FULL_SPEED, HIGH_SPEED) => Some((hub, port)),
            _ => parent.translator,
        },
    }
}

impl Reset {
    /// `retry` after a try on this port failed: a USB 3 root port, which
    /// enables by itself and is not reset for the first try, is hot-reset
    /// then.
    async fn port(
        &mut self,
        a: &Access<'_>,
        connected: &mut Connected,
        retry: bool,
    ) -> Result<Option<Attachment>, BlockError> {
        let root = |port, speed| Attachment {
            root_port: port,
            route: 0,
            tier: 0,
            speed,
            translator: None,
            parent: None,
        };
        match self {
            Self::Root(port) => {
                let clock = a.with(|c| c.clock);
                let start = clock.now_us();
                let reset = Controller::root_reset_with(a, *port, retry).await;
                let end = clock.now_us();
                connected.reset_us += end.saturating_sub(start);
                match reset? {
                    RootReset::Empty => Ok(None),
                    RootReset::Enabled(speed) => Ok(Some(root(*port, speed))),
                    RootReset::Disabled { portsc } => {
                        connected.disabled = Some((portsc, end));
                        Err(NOT_ENABLED)
                    }
                }
            }
            Self::Changed(port) => {
                let Some(speed) = Controller::root_port_with(a, *port).await? else {
                    return Ok(None);
                };
                let attachment = root(*port, speed);
                // USB3 training alone does not retire the old physical address or
                // current owner. A kept grant requires reset ACK.
                if a.with(|c| c.power.port_owner(None, *port).is_some()) {
                    a.with(|c| c.reset_root_device(attachment))?;
                }
                connected.speed = Some(speed);
                Ok(Some(attachment))
            }
            Self::Usb2 { hub, port, parent } => {
                let speed = Controller::hub_port_for_with(a, *hub, *port).await?;
                Ok(speed.map(|speed| usb2_child(hub.hardware_slot(), *parent, *port, speed)))
            }
            Self::SuperSpeed {
                hub,
                port,
                parent,
                ssp,
            } => {
                let slot = hub.hardware_slot();
                Controller::observe_hub_current_with(a, slot).await?;
                let speed =
                    Controller::superspeed_port_for_with(a, *hub, *port, ssp.as_ref()).await;
                // Recheck global permission even when this individual port
                // failed. A local reset error must not hide parent power loss.
                Controller::observe_hub_current_with(a, slot).await?;
                speed?
                    .map(|speed| hub::descriptor::child(slot, *parent, *port, speed))
                    .transpose()
            }
            Self::HubChanged {
                hub,
                port,
                parent,
                ssp,
                debounced,
            } => {
                Controller::observe_current_ancestors_for_with(a, *hub, true).await?;
                let speed = if parent.speed >= SUPER_SPEED {
                    Controller::superspeed_port_for_with(a, *hub, *port, ssp.as_ref()).await
                } else if core::mem::take(debounced) {
                    Controller::reset_debounced_usb2_hub_port_with(a, *hub, *port).await
                } else {
                    Controller::hub_port_for_with(a, *hub, *port).await
                };
                Controller::observe_current_ancestors_for_with(a, *hub, true).await?;
                Ok(speed?.map(|speed| usb2_child(hub.hardware_slot(), *parent, *port, speed)))
            }
            Self::Recover {
                attachment,
                parent,
                ssp,
                superspeed,
            } => {
                let speed = if let Some((_, port)) = attachment.parent {
                    let parent = parent.ok_or(BlockError::Unsupported(
                        "USB recovery original parent absent",
                    ))?;
                    Controller::observe_current_ancestors_for_with(a, parent, true).await?;
                    let speed = if *superspeed {
                        Controller::superspeed_port_for_with(a, parent, port, ssp.as_ref()).await?
                    } else {
                        Controller::hub_port_for_with(a, parent, port).await?
                    };
                    Controller::observe_current_ancestors_for_with(a, parent, true).await?;
                    speed
                } else {
                    a.with(|c| {
                        c.root_current(attachment.root_port, attachment.speed)?;
                        c.reset_root_device(*attachment)
                    })?;
                    Controller::root_port_with(a, attachment.root_port).await?
                };
                Ok(speed.map(|speed| Attachment {
                    speed,
                    ..*attachment
                }))
            }
        }
    }
}

impl Controller {
    /// Enables a slot and addresses the device at `attachment`.
    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn address(
        &mut self,
        attachment: Attachment,
        dma: &mut dyn DmaAllocator,
    ) -> Result<u8, (String, BlockError)> {
        block_on(Self::address_scheme_with(
            &Access::blocking(self, Some(dma)),
            attachment,
            None,
            Scheme::Old,
        ))
    }

    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn address_parent(
        &mut self,
        attachment: Attachment,
        parent_id: Option<SlotId>,
        dma: &mut dyn DmaAllocator,
    ) -> Result<u8, (String, BlockError)> {
        block_on(Self::address_scheme_with(
            &Access::blocking(self, Some(dma)),
            attachment,
            parent_id,
            Scheme::Old,
        ))
    }

    /// Enables a slot and addresses the device at `attachment` by `scheme`.
    /// The new scheme's Address Device sets BSR (xHCI 1.2b 4.6.5, 6.4.3.4):
    /// the slot is enabled with the device left at the default address,
    /// and no SET_ADDRESS is sent.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn address_scheme_with(
        a: &Access<'_>,
        attachment: Attachment,
        parent_id: Option<SlotId>,
        scheme: Scheme,
    ) -> Result<u8, (String, BlockError)> {
        during(
            "validate original USB parent",
            a.with(|c| c.validate_attachment_parent(attachment, parent_id)),
        )?;
        let generation = during("allocate device generation", identity::next_generation())?;
        let slot = during("Enable Slot", Self::fresh_slot_with(a).await)?;
        let input_address = a
            .with_dma(|c, dma| c.address_context(slot, generation, attachment, parent_id, dma))
            .map_err(|error| (format!("slot {slot} allocate contexts and EP0 ring"), error))??;
        let block = scheme == Scheme::New;
        let bsr = if block { BSR } else { 0 };
        let addressed = a
            .command(
                input_address,
                0,
                ADDRESS_DEVICE << 10 | bsr | u32::from(slot) << 24,
            )
            .await;
        if let Err(error) = addressed {
            let _ = a.with(|c| c.disable_slot(slot, reset::Ownership::Vacant));
            let what = if block { " (BSR=1)" } else { "" };
            return Err((format!("slot {slot} Address Device{what}"), error));
        }
        if !block {
            // Address Device sends SET_ADDRESS with BSR=0. The xHC does not
            // time the device's recovery interval (xHCI 1.2b 4.6.5); USB 2.0
            // 9.2.6.3 permits it to ignore Setup packets for another 2 ms.
            during(
                "USB address recovery",
                a.minimum_wait(ADDRESS_RECOVERY_US).await,
            )?;
        }
        a.with(|c| c.slot(slot).unwrap().retiring = false);
        Ok(slot)
    }

    /// The new scheme's second Address Device, BSR=0, on a slot the first
    /// left at the default address: it sends SET_ADDRESS. The input context
    /// is built again with EP0's `max_packet` and, as Linux
    /// `xhci_copy_ep0_dequeue_into_input_ctx` does, EP0's dequeue pointer
    /// at the ring's enqueue position, since the default-address
    /// GET_DESCRIPTOR already moved it past the ring's start.
    async fn set_address_with(a: &Access<'_>, slot: u8, max_packet: u16) -> Result<(), BlockError> {
        let input_address = a.with(|c| {
            c.clear_input(slot)?;
            let context = c.context();
            let state = c.slot(slot)?;
            let dequeue = state.endpoints[1]
                .as_ref()
                .ok_or(BlockError::Unsupported("USB EP0 ring absent"))?
                .ring
                .dequeue_pointer();
            let words = state.context;
            state.input.write(4, 0b11u32);
            for (n, word) in words.iter().enumerate() {
                state.input.write(context + 4 * n, *word);
            }
            let ep0 = 2 * context;
            state.input.write(
                ep0 + 4,
                3 << 1 | CONTROL_TYPE << 3 | u32::from(max_packet) << 16,
            );
            state.input.write(ep0 + 8, dequeue);
            state.input.write(ep0 + 16, 8u32);
            Ok::<_, BlockError>(state.input.device_address())
        })?;
        a.command(
            input_address,
            0,
            ADDRESS_DEVICE << 10 | u32::from(slot) << 24,
        )
        .await?;
        a.minimum_wait(ADDRESS_RECOVERY_US).await
    }

    /// The new device's current, contexts and EP0 ring, ready for Address
    /// Device: the input context's address.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn address_context(
        &mut self,
        slot: u8,
        generation: u64,
        attachment: Attachment,
        parent_id: Option<SlotId>,
        dma: &mut dyn DmaAllocator,
    ) -> Result<u64, (String, BlockError)> {
        if let Err(error) = self.reserve_current(slot, generation, attachment, parent_id) {
            let _ = self.disable_slot(slot, reset::Ownership::Vacant);
            return Err(("reserve USB upstream current".into(), error));
        }
        let context = self.context();
        let allocation = format!("slot {slot} allocate contexts and EP0 ring");
        let slot_resources::Resources {
            output,
            mut input,
            control,
            ring,
        } = during(
            allocation,
            self.address_resources(slot, attachment, parent_id, dma),
        )?;
        let max_packet: u32 = match attachment.speed {
            LOW_SPEED | FULL_SPEED => 8,
            HIGH_SPEED => 64,
            _ => 512,
        };
        let (tt_slot, tt_port) = attachment.translator.unwrap_or((0, 0));
        let slot_context = [
            attachment.route | u32::from(attachment.speed) << 20 | 1 << 27,
            u32::from(attachment.root_port) << 16,
            u32::from(tt_slot) | u32::from(tt_port) << 8,
            0,
        ];
        input.write(4, 0b11u32);
        for (n, word) in slot_context.iter().enumerate() {
            input.write(context + 4 * n, *word);
        }
        let ep0 = 2 * context;
        input.write(ep0 + 4, 3 << 1 | CONTROL_TYPE << 3 | max_packet << 16);
        input.write(ep0 + 8, ring.dequeue_pointer());
        input.write(ep0 + 16, 8u32);
        let mut endpoints: [Option<Transfer>; 32] = Default::default();
        endpoints[1] = Some(Transfer {
            ring,
            streams: None,
            iso: None,
            is_in: false,
            poisoned: false,
            enabled: true,
            in_flight: 0,
            stopped: false,
        });
        let input_address = input.device_address();
        // A failed Address Device may leave the output context untouched.
        // Publish its CPU-owned zeros before DCBAA exposes the device pointer.
        during("publish initial device context", output.sync_dirty())?;
        self.dcbaa
            .write(usize::from(slot) * 8, output.device_address());
        self.slots[usize::from(slot)] = Some(Slot {
            generation,
            parent_id,
            inventory: None,
            consumer: identity::Consumer::Unclaimed,
            suspended: false,
            attachment,
            retiring: true,
            input,
            _output: output,
            context: slot_context,
            endpoints,
            retired_rings: Default::default(),
            control,
            speed: attachment.speed,
            current_configuration: Some(0),
        });
        Ok(input_address)
    }

    /// Changes EP0's max packet size (Evaluate Context, 4.6.7).
    async fn set_control_packet_with(
        a: &Access<'_>,
        slot: u8,
        max_packet: u16,
    ) -> Result<(), BlockError> {
        let input_address = a.with(|c| {
            c.clear_input(slot)?;
            let context = c.context();
            let state = c.slot(slot)?;
            state.input.write(4, 0b10u32);
            state
                .input
                .write(2 * context + 4, u32::from(max_packet) << 16);
            Ok::<_, BlockError>(state.input.device_address())
        })?;
        a.command(
            input_address,
            0,
            EVALUATE_CONTEXT << 10 | u32::from(slot) << 24,
        )
        .await?;
        Ok(())
    }

    /// Every device on the root ports and behind their USB 2.0 hubs; a
    /// device that fails to enumerate is reported and skipped.
    pub fn enumerate(
        &mut self,
        dma: &mut dyn DmaAllocator,
        failures: &mut Vec<(String, BlockError)>,
    ) -> Vec<Device> {
        self.enumerate_timed(dma, failures, &mut Vec::new())
    }

    /// [`Self::enumerate`], recording how long each root port took. The
    /// ports are powered together, debounced together and empty ones skipped
    /// at once; only connected ports are reset and enumerated, one at a time.
    /// A port that shows a connection does not wait out the connect settle
    /// time of those that show none: they are debounced again once the
    /// connected ones are enumerated, which spends that time. Only after a
    /// USB 2 port's reset left it disabled are the empty ports looked at once
    /// more ([`Self::find_left`]).
    pub fn enumerate_timed(
        &mut self,
        dma: &mut dyn DmaAllocator,
        failures: &mut Vec<(String, BlockError)>,
        probes: &mut Vec<PortProbe>,
    ) -> Vec<Device> {
        let mut devices = Vec::new();
        let location = |c: &Self, port: u8| format!("{} port {port}", c.location);
        let mut left = Vec::new();
        // USB 3 ports, empty when a reset failed, that a device was then
        // found on, and when each was steady.
        let mut arrived = Vec::new();
        let mut ports: Vec<u8> = (1..=self.max_ports).collect();
        for settle in [false, true] {
            if ports.is_empty() {
                break;
            }
            let (from, after_reset) = (self.clock.now_us(), !left.is_empty());
            let settled = match self.debounce_roots(&ports, settle) {
                Ok(settled) => settled,
                Err(error) => {
                    failures.push((format!("{} root ports", self.location), error));
                    failures.extend(left.into_iter().filter_map(|left: Left| left.failure));
                    return devices;
                }
            };
            let mut quiet = Vec::new();
            for (port, settled) in ports.into_iter().zip(settled) {
                let (connected, debounce_us) = match settled {
                    // Empty at its first sample: the settle time decides.
                    Ok((false, 0)) if !settle => {
                        quiet.push(port);
                        continue;
                    }
                    Ok(settled) => settled,
                    Err(error) => {
                        failures.push((format!("{} debounce", location(self, port)), error));
                        continue;
                    }
                };
                probes.push(if connected {
                    let before = devices.len();
                    let (probe, gone) =
                        self.start_root(port, debounce_us, dma, &mut devices, failures);
                    left.extend(gone);
                    if after_reset && devices.len() > before && self.is_usb3(port) {
                        arrived.push((port, from + debounce_us));
                    }
                    probe
                } else {
                    PortProbe {
                        port,
                        connected,
                        debounce_us,
                        reset_us: 0,
                        enumerate_us: 0,
                        left: None,
                    }
                });
            }
            ports = quiet;
        }
        if !left.is_empty() {
            self.find_left(left, arrived, dma, &mut devices, failures, probes);
        }
        devices
    }

    fn is_usb3(&self, port: u8) -> bool {
        self.port_major.get(usize::from(port.wrapping_sub(1))) == Some(&3)
    }

    /// Reset a debounced, connected root port and enumerate its device. A
    /// USB 2 port its reset left disabled is given back with its failure,
    /// which is then not in `failures`.
    fn start_root(
        &mut self,
        port: u8,
        debounce_us: u64,
        dma: &mut dyn DmaAllocator,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) -> (PortProbe, Option<Left>) {
        let location = format!("{} port {port}", self.location);
        crate::working(&location);
        let clock = self.clock;
        let start = clock.now_us();
        let done = self.connect(location, None, Reset::Root(port), dma, devices, failures);
        let probe = PortProbe {
            port,
            connected: true,
            debounce_us,
            reset_us: done.reset_us,
            enumerate_us: clock
                .now_us()
                .saturating_sub(start)
                .saturating_sub(done.reset_us),
            left: done.disabled.map(|(portsc, _)| LeftAtReset {
                portsc,
                found: None,
            }),
        };
        let left = done.disabled.map(|(_, at)| Left {
            port,
            at,
            failure: failures.pop(),
        });
        (probe, left)
    }

    /// Look once more for the devices of the USB 2 ports in `left`, whose
    /// resets left them disabled. A USB 3 device the firmware ran at USB 2
    /// tries SuperSpeed again at that reset and connects on its USB 3 port
    /// some time later, when that port had already counted as empty: a boot
    /// stick was lost so, with its translations and log. The connect settle
    /// time runs anew from the last such reset, over these ports and every
    /// empty one, once for them all. A failure is reported unless a device
    /// is found on its own port or on a USB 3 port that was empty: now, or
    /// already, among `earlier`, which may as well be another device and so
    /// does not spare the look.
    fn find_left(
        &mut self,
        mut left: Vec<Left>,
        earlier: Vec<(u8, u64)>,
        dma: &mut dyn DmaAllocator,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
        probes: &mut [PortProbe],
    ) {
        // The wait is no enumerated device's: it has the start's whole time.
        crate::budget::renew();
        self.settle_from = left.iter().map(|left| left.at).max();
        let ports: Vec<u8> = probes
            .iter()
            .filter(|probe| !probe.connected || left.iter().any(|left| left.port == probe.port))
            .map(|probe| probe.port)
            .collect();
        // The change a device made by leaving says nothing of its return: it
        // is cleared, or its port would count as empty after one debounce.
        for &port in &ports {
            self.sample_root(port);
        }
        let from = self.clock.now_us();
        let settled = match self.debounce_roots(&ports, true) {
            Ok(settled) => settled,
            Err(error) => {
                failures.push((format!("{} root ports", self.location), error));
                Vec::new()
            }
        };
        let mut arrived = Vec::new();
        for (port, settled) in ports.into_iter().zip(settled) {
            let debounce_us = match settled {
                Ok((true, debounce_us)) => debounce_us,
                Ok((false, _)) => continue,
                Err(error) => {
                    let location = format!("{} port {port} debounce", self.location);
                    failures.push((location, error));
                    continue;
                }
            };
            let (devices_before, failures_before) = (devices.len(), failures.len());
            let (mut probe, again) = self.start_root(port, debounce_us, dma, devices, failures);
            let found = devices.len() > devices_before;
            let steady = from + debounce_us;
            if let Some(own) = left.iter_mut().find(|left| left.port == port) {
                if found || failures.len() > failures_before {
                    // Its device, or this try's failure, replaces the first.
                    own.failure = None;
                }
            } else {
                failures.extend(again.and_then(|again| again.failure));
                if found && self.is_usb3(port) {
                    arrived.push((port, steady));
                }
            }
            if let Some(seen) = probes.iter_mut().find(|probe| probe.port == port) {
                probe.left = probe.left.or(seen.left);
                if found && let Some(at) = left.iter().find(|left| left.port == port) {
                    probe.left = probe.left.map(|gone| LeftAtReset {
                        found: Some((port, steady.saturating_sub(at.at))),
                        ..gone
                    });
                }
                *seen = probe;
            }
        }
        let mut arrived = arrived.into_iter().chain(earlier);
        for left in left {
            let Some(failure) = left.failure else {
                continue;
            };
            let Some((port, steady)) = arrived.next() else {
                failures.push(failure);
                continue;
            };
            if let Some(gone) = probes
                .iter_mut()
                .find(|probe| probe.port == left.port)
                .and_then(|probe| probe.left.as_mut())
            {
                gone.found = Some((port, steady.saturating_sub(left.at)));
            }
        }
    }

    /// Power every unpowered root port and wait once for them all. The
    /// connect settle time runs from the first call that finds them all
    /// powered, or from a later one that had to power one again.
    pub(super) fn power_roots(&mut self) -> Result<(), BlockError> {
        self.check_minimum()?;
        let mut powered = false;
        for port in 1..=self.max_ports {
            self.validate_current_graph(port)?;
            if self.registers.read32(self.port_offset(port)) & PP == 0 {
                self.write_port(port, PP);
                powered = true;
            }
        }
        if powered {
            self.minimum_wait(PORT_POWER_US)?;
        }
        if powered || self.settle_from.is_none() {
            self.settle_from = Some(self.clock.now_us());
        }
        Ok(())
    }

    /// Power the root ports ([`Self::power_roots`]), then debounce `ports`
    /// together. With `settle`, what is left of the connect settle time
    /// since the ports were powered is waited here, once for them all;
    /// without, a port empty at its first sample is empty at once.
    fn debounce_roots(&mut self, ports: &[u8], settle: bool) -> Result<Vec<Debounced>, BlockError> {
        self.power_roots()?;
        let waited = self
            .clock
            .now_us()
            .saturating_sub(self.settle_from.unwrap_or(u64::MAX));
        let minimum = self.minimum.clone();
        minimum.check()?;
        let settled = debounce_ports_with_delay(
            ports.len(),
            if settle { settle_left(waited) } else { 0 },
            |index| Ok(self.sample_root(ports[index])),
            || minimum.wait_us(DEBOUNCE_STEP_US),
        );
        self.minimum_status(Ok(settled))
    }

    /// A root port's connection and connect change, clearing the change.
    fn sample_root(&mut self, port: u8) -> (bool, bool) {
        let portsc = self.registers.read32(self.port_offset(port));
        if portsc & CSC != 0 {
            self.write_port(port, CSC);
        }
        (
            portsc & CCS != 0 || self.warm_reset_required(port, portsc),
            portsc & CSC != 0,
        )
    }

    /// Linux `hub_port_warm_reset_required`, with Cold Attach Status read as
    /// `xhci_hub_report_usb3_link_state` reads it: a powered USB 3 root port
    /// whose link is in SS.Inactive or Compliance Mode, or that saw a device
    /// it could not train (CAS, xHCI 1.2 4.19.8), holds a device only a warm
    /// reset brings up, whether or not it shows a connection.
    pub(super) fn warm_reset_required(&self, port: u8, portsc: u32) -> bool {
        let link = portsc >> PLS_SHIFT & PLS_FIELD;
        self.port_major.get(usize::from(port.wrapping_sub(1))) == Some(&3)
            && portsc & PP != 0
            && (portsc & CAS != 0 || matches!(link, LINK_INACTIVE | LINK_COMPLIANCE))
    }

    /// Linux `hub_port_connect`: reset a port and enumerate its device, up
    /// to four times; only the last failure is reported.
    pub(super) fn connect(
        &mut self,
        location: String,
        parent_id: Option<SlotId>,
        reset: Reset,
        dma: &mut dyn DmaAllocator,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) -> Connected {
        block_on(Self::connect_with(
            &Access::blocking(self, Some(dma)),
            location,
            parent_id,
            reset,
            devices,
            failures,
        ))
    }

    pub(super) async fn connect_with(
        a: &Access<'_>,
        location: String,
        parent_id: Option<SlotId>,
        mut reset: Reset,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) -> Connected {
        let mut connected = Connected::default();
        let mut failure = None;
        let mut tries = 0;
        // Each device of a controller's start has the start's whole time:
        // one that answers nothing took every later port with it, and a
        // budget that passes in a wait ends the controller.
        crate::budget::renew();
        for attempt in 0..PORT_INIT_TRIES {
            if attempt > 0 && crate::budget::used_us() > PORT_START_US {
                break;
            }
            if let Some(id) = parent_id
                && let Err(error) = a.with(|c| c.validate_topology_id(id))
            {
                failures.push((format!("{location} original parent generation"), error));
                return connected;
            }
            let attachment = match reset.port(a, &mut connected, attempt > 0).await {
                Ok(Some(attachment)) => attachment,
                Ok(None) => return connected,
                Err(error) => {
                    failures.push((format!("{location} enable/reset port"), error));
                    return connected;
                }
            };
            let scheme = Scheme::for_try(attempt, attachment.speed);
            match Self::identify_with(a, attachment, parent_id, location.clone(), scheme).await {
                Ok(device) => {
                    Self::adopt_with(a, device, attachment, location, devices, failures).await;
                    return connected;
                }
                Err(error) => failure = Some((attachment, scheme, error)),
            }
            tries += 1;
        }
        // What follows this device is not on its time.
        crate::budget::renew();
        if let Some((attachment, scheme, (operation, error))) = failure {
            let portsc = a.with(|c| {
                let at = c.port_offset(attachment.root_port);
                c.registers.read32(at)
            });
            failures.push((
                format!(
                    "{location} speed={} root-portsc={portsc:#010x} {operation} (last of \
                     {tries} tries, {})",
                    attachment.speed,
                    scheme.name()
                ),
                error,
            ));
        }
        connected
    }

    /// A root port's device speed once the port is enabled, or `None` with
    /// nothing connected.
    #[cfg(test)]
    pub(super) fn root_port(&mut self, port: u8) -> Result<Option<u8>, BlockError> {
        block_on(Self::root_port_with(&Access::blocking(self, None), port))
    }

    pub(super) async fn root_port_with(a: &Access<'_>, port: u8) -> Result<Option<u8>, BlockError> {
        let unpowered = a.with(|c| {
            c.check_minimum()?;
            c.validate_current_graph(port)?;
            let at = c.port_offset(port);
            let unpowered = c.registers.read32(at) & PP == 0;
            if unpowered {
                c.write_port(port, PP);
            }
            Ok::<_, BlockError>(unpowered)
        })?;
        if unpowered {
            a.minimum_wait(PORT_POWER_US).await?;
        }
        let connected = debounce_with(a, async || Ok(a.with(|c| c.sample_root(port)))).await;
        let connected = a.with(|c| c.minimum_status(connected))?;
        if !connected {
            return Ok(None);
        }
        match Self::root_reset_with(a, port, false).await? {
            RootReset::Empty => Ok(None),
            RootReset::Enabled(speed) => Ok(Some(speed)),
            RootReset::Disabled { .. } => Err(NOT_ENABLED),
        }
    }

    /// Reset a debounced root port and say how that ended: enabled with its
    /// device's speed, empty, or, for a USB 2 port, left disabled.
    ///
    /// A USB 3 port's link trains and enables it without a reset, so the
    /// first try sends none. `retry` hot-resets it (PR on a USB 3 port,
    /// xHCI 1.2 4.19.5), as Linux `hub_port_init` resets the port before
    /// every try: that resets the device a failed try left in an unknown
    /// state and retires the failed try's upstream current reservation,
    /// which a USB 3 port's next Address Device was otherwise refused for.
    pub(super) async fn root_reset_with(
        a: &Access<'_>,
        port: u8,
        retry: bool,
    ) -> Result<RootReset, BlockError> {
        let started = a.with(|c| {
            c.check_minimum()?;
            c.validate_current_graph(port)?;
            let at = c.port_offset(port);
            let portsc = c.registers.read32(at);
            let warm = c.warm_reset_required(port, portsc);
            if portsc & CCS == 0 && !warm {
                return Ok(None);
            }
            // Clear the remaining changes, so later changes are this driver's.
            c.write_port(port, portsc & PORT_CHANGES);
            let usb3 = c.port_major[usize::from(port - 1)] == 3;
            let hot = usb3 && retry && !warm;
            if warm {
                // Linux `hub_port_reset` warm-resets a SuperSpeed link stuck in
                // SS.Inactive or Compliance Mode, or one that never trained.
                c.write_port(port, WPR);
            } else if !usb3 || hot {
                c.write_port(port, PR);
            }
            Ok::<_, BlockError>(Some((at, warm, usb3, hot)))
        })?;
        let Some((at, warm, usb3, hot)) = started else {
            return Ok(RootReset::Empty);
        };
        if warm {
            if !a
                .wait(PORT_RESET_US, |r| r.read32(at) & (WRC | PRC) == WRC | PRC)
                .await
            {
                return Err(BlockError::Timeout);
            }
            a.with(|c| c.write_port(port, WRC | PRC));
            a.minimum_wait(RESET_RECOVERY_US).await?;
        } else if !usb3 || hot {
            if !a.wait(PORT_RESET_US, |r| r.read32(at) & PRC != 0).await {
                return Err(BlockError::Timeout);
            }
            a.with(|c| c.write_port(port, PRC));
            a.minimum_wait(RESET_RECOVERY_US).await?;
        } else if !a.wait(PORT_RESET_US, |r| r.read32(at) & PED != 0).await {
            return Err(BlockError::Timeout);
        }
        a.with(|c| {
            let portsc = c.registers.read32(at);
            // Linux `hub_port_reset` returns -ENOTCONN for a warm reset that
            // leaves no connection, and the port stays disabled: it is empty,
            // not a failure. The warm reset cleared CAS, so the next look does
            // not reset it again.
            if warm && portsc & CCS == 0 {
                return Ok(RootReset::Empty);
            }
            if portsc & PED == 0 {
                return if usb3 {
                    Err(NOT_ENABLED)
                } else {
                    Ok(RootReset::Disabled { portsc })
                };
            }
            if !usb3 || warm || hot {
                c.current_port_reset(None, port)?;
            }
            Ok(RootReset::Enabled(
                (portsc >> PORT_SPEED_SHIFT & PORT_SPEED_FIELD) as u8,
            ))
        })
    }

    /// Choose an enumerated device's configuration and bring up a hub's
    /// ports; the device joins the inventory either way.
    /// `usb_choose_configuration` for a freshly identified device. A failed
    /// selection leaves the descriptor inventory with no configuration.
    async fn choose_with(
        a: &Access<'_>,
        device: &mut Device,
        location: &str,
        failures: &mut Vec<(String, BlockError)>,
    ) -> bool {
        // After boot no network adapter starts, so its chip is not asked
        // either.
        if !a.with(|c| c.after_boot)
            && let Err(error) = Self::preflight_vendor_ethernet_with(a, device).await
        {
            failures.push((format!("{location} RTL815x configuration preflight"), error));
        }
        if let Err(why) = a.with(|c| configuration::select_with_controller(device, Some(c))) {
            device.configuration.clear();
            failures.push((
                format!("{location} {} choose configuration", device.name()),
                BlockError::Unsupported(why),
            ));
            return false;
        }
        true
    }

    pub(super) fn choose(
        &mut self,
        device: &mut Device,
        location: &str,
        failures: &mut Vec<(String, BlockError)>,
    ) -> bool {
        block_on(Self::choose_with(
            &Access::blocking(self, None),
            device,
            location,
            failures,
        ))
    }

    async fn adopt_with(
        a: &Access<'_>,
        mut device: Device,
        attachment: Attachment,
        location: String,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) {
        if Self::choose_with(a, &mut device, &location, failures).await
            && device.descriptor[4] == HUB_CLASS
            && let Err(error) = Self::hub_with(a, &device, attachment, devices, failures).await
        {
            failures.push((format!("{location} {} enumerate hub", device.name()), error));
        }
        Self::initial_usb2_lpm_with(a, &device, attachment).await;
        // Selection failures still preserve the entire descriptor
        // inventory for diagnostics and future generic forwarding.
        a.with(|c| {
            if let Ok(slot) = c.slot(device.slot) {
                slot.inventory = Some(device.clone());
            }
        });
        devices.push(device);
    }

    #[cfg(test)]
    pub(crate) fn preflight_vendor_ethernet(
        &mut self,
        device: &mut Device,
    ) -> Result<(), BlockError> {
        block_on(Self::preflight_vendor_ethernet_with(
            &Access::blocking(self, None),
            device,
        ))
    }

    async fn preflight_vendor_ethernet_with(
        a: &Access<'_>,
        device: &mut Device,
    ) -> Result<(), BlockError> {
        if ethernet::matches(&device.descriptor) {
            use ethernet::rtl815x::Revision;
            let bytes = a
                .device_control(device.id, Revision::request(), &[])
                .await?;
            let revision = Revision::from_register(&bytes)?;
            device.vendor_ethernet_revision = Some(revision.0);
            device.vendor_ethernet_tcr = Some(u32::from_le_bytes(bytes.try_into().unwrap()));
        }
        Ok(())
    }

    /// Address a new device and read its descriptors. A device that fails
    /// gives its slot back.
    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn identify(
        &mut self,
        attachment: Attachment,
        location: String,
        dma: &mut dyn DmaAllocator,
    ) -> Result<Device, (String, BlockError)> {
        block_on(Self::identify_with(
            &Access::blocking(self, Some(dma)),
            attachment,
            None,
            location,
            Scheme::Old,
        ))
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn identify_parent(
        &mut self,
        attachment: Attachment,
        parent_id: Option<SlotId>,
        location: String,
        dma: &mut dyn DmaAllocator,
    ) -> Result<Device, (String, BlockError)> {
        block_on(Self::identify_with(
            &Access::blocking(self, Some(dma)),
            attachment,
            parent_id,
            location,
            Scheme::Old,
        ))
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn identify_with(
        a: &Access<'_>,
        attachment: Attachment,
        parent_id: Option<SlotId>,
        location: String,
        scheme: Scheme,
    ) -> Result<Device, (String, BlockError)> {
        let slot = Self::address_scheme_with(a, attachment, parent_id, scheme).await?;
        let described = Self::describe_with(a, slot, attachment, location, scheme).await;
        if described.is_err() {
            // Best effort: a slot that will not disable stays enabled.
            let _ = a.with(|c| c.disable_slot(slot, reset::Ownership::Vacant));
        }
        if let Ok(device) = &described {
            a.with(|c| c.slot(slot).unwrap().inventory = Some(device.clone()));
        }
        described
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn describe_with(
        a: &Access<'_>,
        slot: u8,
        attachment: Attachment,
        location: String,
        scheme: Scheme,
    ) -> Result<Device, (String, BlockError)> {
        let length = if scheme == Scheme::New { 64 } else { 8 };
        let first =
            Self::enumeration_descriptor_with(a, slot, DEVICE_DESCRIPTOR, 0, length).await?;
        if first.len() < 8 {
            return during(
                format!("slot {slot} device descriptor header"),
                Err(BlockError::Unsupported("short device descriptor")),
            );
        }
        let ep0 = u16::from(first[7]);
        let expected = match attachment.speed {
            LOW_SPEED | FULL_SPEED => 8,
            HIGH_SPEED => 64,
            _ => 512,
        };
        let full_speed_packet =
            attachment.speed == FULL_SPEED && ep0 != expected && [8, 16, 32, 64].contains(&ep0);
        if scheme == Scheme::New {
            let max_packet = if full_speed_packet { ep0 } else { expected };
            during(
                format!("slot {slot} Address Device (BSR=0) max_packet={max_packet}"),
                Self::set_address_with(a, slot, max_packet).await,
            )?;
        } else if full_speed_packet {
            during(
                format!("slot {slot} Evaluate Context EP0 max_packet={ep0}"),
                Self::set_control_packet_with(a, slot, ep0).await,
            )?;
        }
        let bytes = Self::enumeration_descriptor_with(a, slot, DEVICE_DESCRIPTOR, 0, 18).await?;
        let descriptor: [u8; 18] = during(
            format!("slot {slot} full device descriptor"),
            bytes
                .get(..18)
                .and_then(|b| b.try_into().ok())
                .ok_or(BlockError::Unsupported("short device descriptor")),
        )?;
        let identity = format!(
            "{:04x}:{:04x}",
            u16::from_le_bytes([descriptor[8], descriptor[9]]),
            u16::from_le_bytes([descriptor[10], descriptor[11]])
        );
        if descriptor[0] != 18 || descriptor[1] != DEVICE_DESCRIPTOR || descriptor[17] == 0 {
            return during(
                format!("{identity} slot {slot} device descriptor"),
                Err(BlockError::Unsupported(
                    "invalid USB device descriptor/configuration count",
                )),
            );
        }
        let configurations = Self::configurations_with(a, slot, descriptor[17])
            .await
            .map_err(|(operation, error)| (format!("{identity} {operation}"), error))?;
        let language = if descriptor[14..17].iter().any(|index| *index != 0) {
            Self::language_with(a, slot).await
        } else {
            None
        };
        let mut strings = [None, None, None];
        if let Some(language) = language {
            for (string, index) in strings.iter_mut().zip(&descriptor[14..17]) {
                *string = Self::string_with(a, slot, language, *index).await;
            }
        }
        let [manufacturer, product, serial] = strings;
        let device = Device {
            id: a
                .with(|c| c.device_id(slot))
                .map_err(|error| ("identify device generation".into(), error))?,
            vendor_ethernet_revision: None,
            vendor_ethernet_tcr: None,
            slot,
            speed: attachment.speed,
            location,
            descriptor,
            configurations,
            configuration: Vec::new(),
            manufacturer,
            product,
            serial,
            language,
        };
        Ok(device)
    }

    /// Read every descriptor index, keeping the complete original byte streams.
    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn configurations(
        &mut self,
        slot: u8,
        count: u8,
    ) -> Result<Vec<Vec<u8>>, (String, BlockError)> {
        block_on(Self::configurations_with(
            &Access::blocking(self, None),
            slot,
            count,
        ))
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn configurations_with(
        a: &Access<'_>,
        slot: u8,
        count: u8,
    ) -> Result<Vec<Vec<u8>>, (String, BlockError)> {
        if count == 0 {
            return during(
                format!("slot {slot} configuration inventory"),
                Err(BlockError::Unsupported("USB device has no configurations")),
            );
        }
        let mut configurations = Vec::new();
        let mut inventory_bytes = 0;
        for index in 0..count {
            let bytes = Self::configuration_with(a, slot, index).await?;
            inventory_bytes += bytes.len();
            if inventory_bytes > CONFIGURATION_INVENTORY_BYTES {
                return during(
                    format!("slot {slot} configuration {index}"),
                    Err(BlockError::Unsupported(
                        "USB configuration inventory exceeds 64 KiB",
                    )),
                );
            }
            // A device may answer two indices with one configuration value.
            // Linux keeps both and a value selects the first; so does this.
            configurations.push(bytes);
        }
        a.with(|c| c.current_descriptions(slot, &configurations))
            .map_err(|error| ("retain USB configuration current descriptors".into(), error))?;
        Ok(configurations)
    }

    /// Configuration descriptor `index`, whole.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn configuration_with(
        a: &Access<'_>,
        slot: u8,
        index: u8,
    ) -> Result<Vec<u8>, (String, BlockError)> {
        let head =
            Self::enumeration_descriptor_with(a, slot, CONFIGURATION_DESCRIPTOR, index, 9).await?;
        if head.len() < 9 {
            return during(
                format!("slot {slot} configuration {index} header"),
                Err(BlockError::Unsupported("short configuration descriptor")),
            );
        }
        let total = u16::from_le_bytes([head[2], head[3]]);
        if head[0] != 9
            || head[1] != CONFIGURATION_DESCRIPTOR
            || total < 9
            || usize::from(total) > CONTROL_BYTES
        {
            return during(
                format!("slot {slot} configuration {index} length={total}"),
                Err(BlockError::Unsupported(
                    "invalid or oversized USB configuration descriptor",
                )),
            );
        }
        let bytes =
            Self::enumeration_descriptor_with(a, slot, CONFIGURATION_DESCRIPTOR, index, total)
                .await?;
        during(
            format!(
                "slot {slot} configuration {index} value={} validate",
                head[5]
            ),
            // The second read may come back shorter than the first.
            if bytes.get(..9) != Some(&head[..9]) {
                Err(BlockError::Unsupported(
                    "USB configuration header changed during enumeration",
                ))
            } else {
                Ok(())
            },
        )?;
        Ok(bytes)
    }

    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn enumeration_descriptor(
        &mut self,
        slot: u8,
        kind: u8,
        index: u8,
        length: u16,
    ) -> Result<Vec<u8>, (String, BlockError)> {
        block_on(Self::enumeration_descriptor_with(
            &Access::blocking(self, None),
            slot,
            kind,
            index,
            length,
        ))
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    async fn enumeration_descriptor_with(
        a: &Access<'_>,
        slot: u8,
        kind: u8,
        index: u8,
        length: u16,
    ) -> Result<Vec<u8>, (String, BlockError)> {
        during(
            format!("slot {slot} EP0 GET_DESCRIPTOR type={kind} index={index} length={length}"),
            Self::descriptor_with(a, slot, kind, index, length).await,
        )
    }

    #[cfg(test)]
    pub(super) fn hub(
        &mut self,
        device: &Device,
        attachment: Attachment,
        dma: &mut dyn DmaAllocator,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) -> Result<(), BlockError> {
        block_on(Self::hub_with(
            &Access::blocking(self, Some(dma)),
            device,
            attachment,
            devices,
            failures,
        ))
    }

    async fn hub_with(
        a: &Access<'_>,
        device: &Device,
        attachment: Attachment,
        devices: &mut Vec<Device>,
        failures: &mut Vec<(String, BlockError)>,
    ) -> Result<(), BlockError> {
        if a.with(|c| c.validate_topology_id(device.id))? != device.slot {
            return Err(BlockError::Unsupported(
                "USB hub original descriptor slot changed",
            ));
        }
        if a.with(|c| Ok::<_, BlockError>(c.slot(device.slot)?.attachment))? != attachment {
            return Err(BlockError::Unsupported(
                "USB hub attachment is not its retained owner",
            ));
        }
        if matches!(attachment.speed, SUPER_SPEED | SUPER_SPEED_PLUS) {
            return Self::superspeed_hub_with(a, device, attachment, devices, failures).await;
        }
        if attachment.tier + 1 > MAX_TIERS {
            return Err(BlockError::Unsupported("hub more than five tiers deep"));
        }
        let slot = device.slot;
        // get_hub_descriptor: three tries for a reply holding the fixed
        // fields and the port count.
        let mut bytes = Vec::new();
        for _ in 0..3 {
            bytes = a
                .control(
                    slot,
                    setup(
                        DEVICE_TO_HOST | TYPE_CLASS,
                        GET_DESCRIPTOR,
                        u16::from(HUB_DESCRIPTOR) << 8,
                        0,
                        hub::descriptor::Usb2Descriptor::REQUEST,
                    ),
                    &[],
                )
                .await?;
            if bytes.len() >= hub::descriptor::Usb2Descriptor::MINIMUM {
                break;
            }
        }
        if bytes.len() < hub::descriptor::Usb2Descriptor::MINIMUM {
            return Err(BlockError::Unsupported("short USB2 hub descriptor"));
        }
        let original = device
            .configurations
            .iter()
            .find(|configuration| {
                configuration.get(5).copied() == Some(device.configuration_value())
            })
            .ok_or(BlockError::Unsupported(
                "USB2 hub selected original configuration absent",
            ))?;
        let endpoint = hub::usb2_status_endpoint(original, device.speed, 0, bytes[2])?;
        let descriptor = hub::descriptor::Usb2Descriptor::new(&bytes, &endpoint)?;
        let ports = descriptor.ports;
        let tt_think = if attachment.speed == HIGH_SPEED {
            descriptor.tt_think
        } else {
            0
        };
        Self::set_configuration_with(a, slot, device.configuration_value()).await?;
        // Device status describes the configuration the device acknowledged.
        let self_powered = Self::hub_power_source_with(a, slot).await?;
        a.with(|c| c.install_hub_current(slot, ports, descriptor.controller_ma, self_powered))?;
        Self::observe_hub_current_with(a, slot).await?;
        // Linux `hub_configure`: a multi-TT hub (device protocol 2) gets one
        // TT per port through interface 0's alternate setting 1; a refusal
        // leaves it a single-TT hub.
        let multi = device.descriptor[6] == HUB_MULTI_TT
            && a.control(
                slot,
                setup(
                    RECIPIENT_INTERFACE,
                    SET_INTERFACE,
                    u16::from(MULTI_TT_ALTERNATE),
                    0,
                    0,
                ),
                &[],
            )
            .await
            .is_ok();
        let alternate = if multi { MULTI_TT_ALTERNATE } else { 0 };
        // SET_INTERFACE success is physical permission for this setting. If its
        // original descriptor cannot supply a complete status bitmap, refuse
        // before Configure Endpoint, downstream power or child publication.
        let endpoint = hub::usb2_status_endpoint(original, device.speed, alternate, ports)?;
        Self::configure_with(a, slot, &[endpoint], Some((ports, tt_think, multi))).await?;
        let mut powered_ports = Vec::new();
        for port in 1..=ports {
            if let Err(error) = a.with(|c| c.reserve_port_current(slot, port)) {
                failures.push((
                    format!("{}.{port} reserve initial USB current", device.location),
                    error,
                ));
                continue;
            }
            a.control(
                slot,
                setup(
                    TYPE_CLASS | RECIPIENT_OTHER,
                    SET_FEATURE,
                    PORT_POWER,
                    u16::from(port),
                    0,
                ),
                &[],
            )
            .await?;
            powered_ports.push(port);
        }
        a.minimum_wait(descriptor.power_good_us).await?;
        for port in powered_ports {
            let location = format!("{}.{port}", device.location);
            crate::working(&location);
            let reset = Reset::Usb2 {
                hub: device.id,
                port,
                parent: attachment,
            };
            Box::pin(Self::connect_with(
                a,
                location,
                Some(device.id),
                reset,
                devices,
                failures,
            ))
            .await;
        }
        Ok(())
    }

    pub(super) fn hub_port_status_for(
        &mut self,
        id: SlotId,
        port: u8,
    ) -> Result<(u16, u16), BlockError> {
        let slot = self.validate_topology_id(id)?;
        self.hub_port_status_owned(slot, port)
    }

    #[cfg(test)]
    pub(super) fn hub_port_status(
        &mut self,
        id: impl DeviceRef,
        port: u8,
    ) -> Result<(u16, u16), BlockError> {
        let slot = id.current_slot(self)?;
        self.hub_port_status_owned(slot, port)
    }

    pub(super) fn hub_port_status_owned(
        &mut self,
        slot: u8,
        port: u8,
    ) -> Result<(u16, u16), BlockError> {
        block_on(Self::hub_port_status_with(
            &Access::blocking(self, None),
            slot,
            port,
        ))
    }

    pub(super) async fn hub_port_status_with(
        a: &Access<'_>,
        slot: u8,
        port: u8,
    ) -> Result<(u16, u16), BlockError> {
        let status = a
            .control(
                slot,
                setup(
                    DEVICE_TO_HOST | TYPE_CLASS | RECIPIENT_OTHER,
                    GET_STATUS,
                    0,
                    u16::from(port),
                    4,
                ),
                &[],
            )
            .await?;
        if status.len() != 4 {
            return Err(BlockError::Unsupported("short hub port status"));
        }
        let speed = a.with(|c| Ok::<_, BlockError>(c.slot(slot)?.attachment.speed))?;
        hub::validate_port_status(&status, speed)?;
        Ok((
            u16::from_le_bytes([status[0], status[1]]),
            u16::from_le_bytes([status[2], status[3]]),
        ))
    }
}

#[cfg(test)]
mod tests;
