//! Binding each interface of a configured device to its class driver.
use super::*;

/// The advertised audio alternates and controls a bound function leaves
/// out, one unused entry each, so the boot reports every one once.
fn audio_unsupported<'a>(
    location: &'a str,
    unsupported: &'a [(u8, u8, &'static str)],
) -> impl Iterator<Item = (String, &'static str)> + 'a {
    unsupported.iter().map(move |&(interface, alternate, why)| {
        (
            format!("{location} interface {interface} alternate {alternate}"),
            why,
        )
    })
}

/// Why a device that arrived after boot is not started: the running system
/// takes only input devices, and a disk, network adapter, audio function or
/// Bluetooth controller starts at the next boot.
pub(crate) const AFTER_BOOT: &str =
    "added after boot, kept unused and not started until the next boot";

/// Why an iPhone's tethering interface that arrived after boot is not
/// started: the phone, like any other network adapter, must be there when
/// macOS starts, and this says what its owner can do about it.
pub(crate) const AFTER_BOOT_IPHONE: &str = "plugged in after macOS started — plug the \
     iPhone in before boot, or restart Stambha to use its internet, au revoir!";

/// Why an iPhone's tethering interface is not started when the boot line
/// did not ask for it: the driver is new and its option is off by default.
pub(crate) const NO_IPHONE_TETHERING: &str = "an iPhone's tethering is off for this boot: \
     add --iphone-tethering to the startup line to use its Personal Hotspot";

/// Why a disk is not started on a controller started without mass storage
/// ([`Started::without_mass_storage`]): its caller takes no disk from it.
pub(crate) const NO_MASS_STORAGE: &str =
    "mass storage, kept unused and not started: this controller was started for no disk";

/// Binds every interface of `device` a driver here takes: one
/// configuration, its endpoints configured together. A Bulk-Only disk is
/// discovered after its settle time, waited for here.
#[cfg(test)]
pub(crate) fn bind(shared: &Shared, device: Device, dma: &mut dyn DmaAllocator, found: &mut Found) {
    bind_with_provider(
        shared,
        device,
        dma,
        found,
        &crate::firmware::HandoffProvider::new(None),
    );
    if !found.settling.is_empty() && crate::test_clock::read().is_some() {
        crate::test_clock::advance(shared.borrow().clock, settle::SETTLE_US);
    }
    found.settle(dma);
}

#[expect(
    clippy::result_large_err,
    reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
)]
pub(crate) fn bind_with_provider(
    shared: &Shared,
    device: Device,
    dma: &mut dyn DmaAllocator,
    found: &mut Found,
    firmware: &dyn crate::firmware::Provider,
) {
    if device.slot != device.id.hardware_slot() {
        found.failures.push((
            device.location.clone(),
            BlockError::Unsupported("USB bind descriptor slot identity mismatch"),
        ));
        return;
    }
    let all = interfaces(&device.configuration);
    let mut endpoints = Vec::new();
    let mut plans = Vec::new();
    let mut selected_settings = Vec::new();
    let after_boot = shared.borrow().after_boot;
    let mass_storage_unused = shared.borrow().mass_storage_unused;
    let iphone_tethering = shared.borrow().iphone_tethering;
    for interface in all.iter().filter(|i| configuration::primary(i)) {
        let plan =
            configuration::plan_with_controller(&device, interface, &all, Some(&shared.borrow()));
        match plan {
            // The phone's driver stays off unless the boot line asked for
            // it, and its interface is reported unused, never configured.
            Ok(Plan::Iphone(_)) if !iphone_tethering => found.unused.push((
                format!(
                    "{} interface {} (Apple USB Ethernet)",
                    device.location, interface.number
                ),
                NO_IPHONE_TETHERING,
            )),
            // Nothing of a class the running system does not take starts
            // after boot: no configuration, transfer, firmware or wait. A
            // phone's tethering interface says what its owner can do.
            Ok(Plan::Iphone(_)) if after_boot => found.unused.push((
                format!(
                    "{} interface {} (Apple USB Ethernet)",
                    device.location, interface.number
                ),
                AFTER_BOOT_IPHONE,
            )),
            Ok(plan) if after_boot && !matches!(plan, Plan::Hid(..)) => found.unused.push((
                format!("{} interface {}", device.location, interface.number),
                AFTER_BOOT,
            )),
            // Neither a Bulk-Only nor a UAS disk gets a configuration,
            // command or settle wait on a controller started for no disk.
            Ok(Plan::Storage(_)) if mass_storage_unused => found.unused.push((
                format!("{} interface {}", device.location, interface.number),
                NO_MASS_STORAGE,
            )),
            // A vendor adapter's chip was not asked for its revision.
            Err(_) if after_boot && ethernet::listed(&device.descriptor) => found.unused.push((
                format!("{} interface {}", device.location, interface.number),
                AFTER_BOOT,
            )),
            Ok(plan) => {
                selected_settings.extend(plan.settings(interface.number));
                if !matches!(&plan, Plan::Storage(binding) if binding.uas()) {
                    endpoints.extend(plan.endpoints().iter().copied());
                }
                plans.push((interface.clone(), plan));
            }
            Err(why) => found.unused.push((
                format!(
                    "{} interface {} ({:02x}/{:02x}/{:02x})",
                    device.location,
                    interface.number,
                    interface.class,
                    interface.subclass,
                    interface.protocol
                ),
                why,
            )),
        }
    }
    if plans.is_empty() {
        return;
    }
    // Revalidate the plans immediately before SET_CONFIGURATION. A
    // controller error since inventory selection may now force UAS to BOT.
    if let Err(reason) = configuration::active_settings(&all, &selected_settings) {
        found
            .failures
            .push((device.location.clone(), BlockError::Unsupported(reason)));
        return;
    }
    if let Err(error) = shared.borrow_mut().claim_native(device.id) {
        found.failures.push((device.location.clone(), error));
        return;
    }
    let configured = {
        let mut controller = shared.borrow_mut();
        let value = device.configuration_value();
        during(
            format!("slot {} EP0 SET_CONFIGURATION value={value}", device.slot),
            controller
                .device(device.id)
                .and_then(|mut access| access.set_configuration(value)),
        )
        .and_then(|()| {
            if endpoints.is_empty() {
                Ok(())
            } else {
                during(
                    format!("slot {} Configure Endpoint", device.slot),
                    controller
                        .device(device.id)
                        .and_then(|mut access| access.configure(&endpoints, None, dma)),
                )
            }
        })
    };
    if let Err((operation, error)) = configured {
        found.failures.push((
            format!("{} {} {operation}", device.location, device.name()),
            error,
        ));
        return;
    }
    let configured = settle::configured(shared.borrow().clock);
    let mut hid_inputs = Vec::new();
    for (interface, plan) in plans {
        let location = format!("{} interface {}", device.location, interface.number);
        crate::working(&location);
        let result = match plan {
            // UAS has no settle time.
            Plan::Storage(binding) if binding.uas() => storage::discover_binding(
                shared.clone(),
                &device,
                binding,
                dma,
                &mut found.failures,
            )
            .map(|(owner, disks)| {
                found.storage.push(owner);
                found.disks.extend(disks);
            }),
            Plan::Storage(binding) => {
                let interface = settle::Configured::Xhci {
                    shared: shared.clone(),
                    device: device.clone(),
                    binding,
                };
                let entry = settle::Settling::new(configured, location.clone(), interface);
                found.settling.push(entry);
                Ok(())
            }
            Plan::Hid(endpoint, _) => {
                hid::UsbInput::new(shared.clone(), &device, &interface, endpoint, dma).map(
                    |input| match input {
                        Some(input) => hid_inputs.push(input),
                        None => found.unused.push((location.clone(), hid::NO_REPORTS)),
                    },
                )
            }
            Plan::Ethernet(plan) => cdc::UsbNet::new(shared.clone(), &device, plan, dma)
                .map(|link| found.links.push(link)),
            Plan::Iphone(binding) => iphone::UsbIphone::new(shared.clone(), &device, binding, dma)
                .map(|link| found.iphone_links.push(link)),
            Plan::VendorEthernet(binding) => {
                match ethernet::UsbEthernet::new(shared.clone(), &device, binding, dma, firmware) {
                    Ok(link) => found.vendor_links.push(link),
                    Err(error) => found.vendor_failures.push((location.clone(), error)),
                }
                Ok(())
            }
            Plan::Audio(binding) => audio::UsbAudio::attach(shared.clone(), &device, binding, dma)
                .map(|owner| {
                    found.unused.extend(audio_unsupported(
                        &device.location,
                        &owner.binding().unsupported,
                    ));
                    found.audio.push(owner);
                }),
            Plan::BluetoothBootloader(binding) => {
                bluetooth::ath3k::UsbBootloader::attach(shared.clone(), binding, dma).map(
                    |mut owner| {
                        let _ = owner.initialize_with_provider(firmware);
                        found.bootloaders.push(owner);
                    },
                )
            }
            Plan::Bluetooth(binding) => {
                bluetooth::UsbHci::attach(shared.clone(), &device, binding, dma)
                    .map(|transport| found.bluetooth.push(transport))
            }
        };
        if let Err(error) = result {
            found.failures.push((location, error));
        }
    }
    if let Err(error) = hid::receiver::transport::attach_group(shared, &device, &mut hid_inputs) {
        found
            .failures
            .push((format!("{} HID++ receiver", device.location), error));
    }
    found.inputs.extend(hid_inputs);
}

/// [`bind_with_provider`] for a device that arrived after boot, in steps:
/// only its input interfaces start, each request a step's control transfer,
/// and the storage device of a disk in use (`kept`) that left the bus and
/// came back ([`storage::resume`]); every other interface is reported unused.
pub(super) async fn bind_after_boot_with(
    a: &Access<'_>,
    device: &Device,
    found: &mut Found,
    kept: &[storage::UsbStorage],
) {
    let Some(shared) = a.shared().cloned() else {
        return;
    };
    if device.slot != device.id.hardware_slot() {
        found.failures.push((
            device.location.clone(),
            BlockError::Unsupported("USB bind descriptor slot identity mismatch"),
        ));
        return;
    }
    match a.with(|c| storage::resume::returning(kept, c, device)) {
        storage::resume::Return::Other => {}
        storage::resume::Return::Resume(returning) => {
            return resume_storage(a, shared, device, returning, found).await;
        }
        storage::resume::Return::Unused(why) => {
            found.unused.push((device.location.clone(), why));
            return;
        }
    }
    let all = interfaces(&device.configuration);
    let iphone_tethering = a.with(|c| c.iphone_tethering);
    let mut endpoints = Vec::new();
    let mut inputs = Vec::new();
    for interface in all.iter().filter(|i| configuration::primary(i)) {
        let plan =
            a.with(|c| configuration::plan_with_controller(device, interface, &all, Some(c)));
        let location = format!("{} interface {}", device.location, interface.number);
        match plan {
            Ok(Plan::Hid(input, output)) => {
                endpoints.extend([Some(input), output].into_iter().flatten());
                inputs.push((interface.clone(), input));
            }
            Ok(Plan::Iphone(_)) if !iphone_tethering => found.unused.push((
                format!("{location} (Apple USB Ethernet)"),
                NO_IPHONE_TETHERING,
            )),
            Ok(Plan::Iphone(_)) => found.unused.push((
                format!("{location} (Apple USB Ethernet)"),
                AFTER_BOOT_IPHONE,
            )),
            Ok(_) => found.unused.push((location, AFTER_BOOT)),
            Err(_) if ethernet::listed(&device.descriptor) => {
                found.unused.push((location, AFTER_BOOT))
            }
            Err(why) => found.unused.push((
                format!(
                    "{location} ({:02x}/{:02x}/{:02x})",
                    interface.class, interface.subclass, interface.protocol
                ),
                why,
            )),
        }
    }
    if inputs.is_empty() {
        return;
    }
    let configured = async {
        let slot = during(
            "claim native USB device",
            a.with(|c| {
                c.claim_native(device.id)?;
                c.validate_id(device.id)
            }),
        )?;
        let value = device.configuration_value();
        during(
            format!("slot {slot} EP0 SET_CONFIGURATION value={value}"),
            Controller::set_configuration_with(a, slot, value).await,
        )?;
        during(
            format!("slot {slot} Configure Endpoint"),
            Controller::configure_with(a, slot, &endpoints, None).await,
        )
    }
    .await;
    if let Err((operation, error)) = configured {
        found.failures.push((
            format!("{} {} {operation}", device.location, device.name()),
            error,
        ));
        return;
    }
    let mut hid_inputs = Vec::new();
    for (interface, endpoint) in inputs {
        let location = format!("{} interface {}", device.location, interface.number);
        let negotiated = hid::UsbInput::negotiate(&interface, async |request| {
            a.device_control(device.id, request, &[]).await
        })
        .await;
        let started = negotiated.and_then(|negotiated| {
            a.with_dma(|_, dma| {
                hid::UsbInput::start(
                    shared.clone(),
                    device,
                    &interface,
                    endpoint,
                    negotiated,
                    dma,
                )
            })?
        });
        match started {
            Ok(Some(input)) => hid_inputs.push(input),
            Ok(None) => found.unused.push((location, hid::NO_REPORTS)),
            Err(error) => found.failures.push((location, error)),
        }
    }
    if let Err(error) = hid::receiver::transport::attach_group(&shared, device, &mut hid_inputs) {
        found
            .failures
            .push((format!("{} HID++ receiver", device.location), error));
    }
    found.inputs.extend(hid_inputs);
}

/// Configure the storage device of a disk in use that came back after
/// boot with its Bulk-Only setting, each request a step's command or
/// control transfer, and start it again for the disk ([`storage::resume`]).
async fn resume_storage(
    a: &Access<'_>,
    shared: Shared,
    device: &Device,
    returning: storage::resume::Returning,
    found: &mut Found,
) {
    let configured = async {
        let slot = during(
            "claim native USB device",
            a.with(|c| {
                c.claim_native(device.id)?;
                c.validate_id(device.id)
            }),
        )?;
        let value = device.configuration_value();
        during(
            format!("slot {slot} EP0 SET_CONFIGURATION value={value}"),
            Controller::set_configuration_with(a, slot, value).await,
        )?;
        during(
            format!("slot {slot} Configure Endpoint"),
            Controller::configure_with(a, slot, &returning.endpoints, None).await,
        )?;
        let setting = &returning.interface;
        if setting.alternate != 0 {
            let request = setup(
                RECIPIENT_INTERFACE,
                SET_INTERFACE,
                u16::from(setting.alternate),
                u16::from(setting.number),
                0,
            );
            during(
                format!("slot {slot} SET_INTERFACE"),
                a.device_control(device.id, request, &[]).await,
            )?;
        }
        during(
            "Bulk-Only buffers",
            a.with_dma(|_, dma| storage::resume::buffers(dma))
                .and_then(|buffers| buffers),
        )
    }
    .await;
    let buffers = match configured {
        Ok(buffers) => buffers,
        Err((operation, error)) => {
            found.failures.push((
                format!("{} {} {operation}", device.location, device.name()),
                error,
            ));
            return;
        }
    };
    match storage::resume::resume(shared, device, returning, buffers).await {
        Ok(Ok(units)) => found.resumed.push((device.location.clone(), units)),
        Ok(Err(why)) => found.unused.push((device.location.clone(), why)),
        Err((operation, error)) => found
            .failures
            .push((format!("{} {operation}", device.location), error)),
    }
}

/// What a class driver will use of an interface.
pub enum Plan {
    /// Audio function plan, initially at zero-bandwidth streaming alternates.
    Audio(audio::Plan),
    /// Bulk IN, bulk OUT.
    Storage(storage::Binding),
    /// The interrupt IN endpoint and any interrupt OUT endpoint.
    Hid(Endpoint, Option<Endpoint>),
    /// A CDC Ethernet adapter's interfaces and endpoints.
    Ethernet(cdc::Binding),
    /// A vendor Ethernet candidate whose constructor validates chip startup.
    VendorEthernet(ethernet::Binding),
    /// An Apple iPhone's tethering interface (vendor class ff/fd/01).
    Iphone(iphone::Binding),
    /// Legacy Bluetooth HCI interrupt and bulk endpoints.
    Bluetooth(bluetooth::Binding),
    /// Pre-HCI raw firmware downloader, terminal until real reenumeration.
    BluetoothBootloader(bluetooth::ath3k::Binding),
}

impl Plan {
    pub(super) fn settings(&self, interface: u8) -> Vec<(u8, u8)> {
        match self {
            Self::Audio(binding) => binding.settings(),
            Self::Storage(binding) => vec![binding.setting()],
            Self::VendorEthernet(binding) => vec![binding.setting()],
            Self::Iphone(binding) => vec![binding.setting()],
            Self::Ethernet(binding) => vec![(interface, 0), binding.data_setting()],
            _ => vec![(interface, 0)],
        }
    }
    pub(super) fn endpoints(&self) -> Vec<Endpoint> {
        match self {
            Self::Audio(_) => Vec::new(),
            Self::Storage(binding) => binding.endpoints(),
            Self::Hid(input, output) => [Some(*input), *output].into_iter().flatten().collect(),
            Self::Ethernet(binding) => binding.endpoints(),
            Self::VendorEthernet(binding) => binding.endpoints(),
            Self::Iphone(binding) => binding.endpoints(),
            Self::Bluetooth(binding) => binding.endpoints(),
            Self::BluetoothBootloader(binding) => binding.endpoints(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_left_out_audio_alternate_is_one_unused_entry() {
        let unsupported = [
            (6, 11, "IEC 61937 Type III alternate"),
            (0, 0, "unit controls are not exposed"),
        ];
        let entries: Vec<_> =
            audio_unsupported("xhci 0000:0a:00.0 port 11", &unsupported).collect();
        assert_eq!(
            entries,
            [
                (
                    String::from("xhci 0000:0a:00.0 port 11 interface 6 alternate 11"),
                    "IEC 61937 Type III alternate"
                ),
                (
                    String::from("xhci 0000:0a:00.0 port 11 interface 0 alternate 0"),
                    "unit controls are not exposed"
                ),
            ]
        );
        assert_eq!(audio_unsupported("x", &[]).count(), 0);
    }
}
