//! Ordered cross-field rules over the complete record; no parsing or mutation.
use super::*;

pub(super) fn system(options: &System) -> Result<(), Error> {
    if let Some(aux) = &options.vma2_aux
        && (options.bundle || options.nor.is_some() || options.restore_source.is_some()
            || aux.partition.is_zero()
            || options.storage.as_ref().is_none_or(|root| root.partition == aux.partition))
    {
        return Err(Error::Vma2Aux);
    }
    restore(options)?;
    wifi(options)?;
    ipv4(options)?;
    install(options)?;
    boot_selection(options)?;
    dram(options)?;
    if options.hosted_reims_base.is_some_and(|base| {
        options.probe_hosted_reims || stela_contracts::reims_hosted::Apertures::at(base).is_none()
    }) {
        return Err(Error::HostedReimsBase);
    }
    if options.hosted_reims_irq.is_some() && options.hosted_reims_base.is_none() {
        return Err(Error::HostedReimsIrq);
    }
    if options.hosted_reims_irq_mode.is_some() && options.hosted_reims_irq.is_none() {
        return Err(Error::HostedReimsIrqMode);
    }
    if options.audio_own_hpet && options.audio_check.is_none() {
        return Err(Error::Constraint(Constraint::AudioHpetDependency));
    }
    if options.lid_sleep && options.lid() != Lid::Method {
        return Err(Error::Constraint(Constraint::LidSleepDependency));
    }
    if options.native_pci_own_ioapic
        && (options.audio_check.is_some()
            || options.native_bootstrap_check
            || options.native_shared_check)
    {
        return Err(Error::Constraint(Constraint::NativePciIoapicExclusive));
    }
    if options.trackpad.is_some() && !options.input {
        return Err(Error::Constraint(Constraint::TrackpadDependency));
    }
    core_trial(options)
}

/// A `--core-trial` boot reaches no disk: its guest disks are engine memory
/// and no option that opens a host disk, the NOR store, an install or
/// restore source, or a lent USB disk, or that writes the USB's saved
/// Wi-Fi networks, is admitted beside it. `--preboot` is refused, and with
/// it every option that chooses a Preboot boot (`boot_selection`).
fn core_trial(options: &System) -> Result<(), Error> {
    if options.core_trial
        && (!options.bundle
            || options.storage_ram.is_none()
            || options.native_cores.is_none()
            || options.storage.is_some()
            || options.nor.is_some()
            || options.preboot.is_some()
            || options.install.is_some()
            || options.install_source.is_some()
            || options.update_restore
            || options.restore
            || options.restore_source.is_some()
            || options.external_disks
            || !options.usb_storage.is_empty()
            || options.ssid.is_some())
    {
        return Err(Error::Constraint(Constraint::CoreTrial));
    }
    Ok(())
}

fn restore(options: &System) -> Result<(), Error> {
    let restore_inputs = options.restore_source.is_some()
        || options.restore_manifest
        || options.restore_identity.is_some();
    if options.restore
        && (!options.bundle
            || options.preboot.is_some()
            || options.storage.is_none()
            || options.restore_source.is_none()
            || !options.restore_manifest
            || options.restore_identity.is_none()
            || options.survey)
    {
        return Err(Error::Constraint(Constraint::RestoreConfiguration));
    }
    if !options.restore && restore_inputs {
        return Err(Error::Constraint(Constraint::UnexpectedRestoreInputs));
    }
    Ok(())
}

fn wifi(options: &System) -> Result<(), Error> {
    if options.ssid.is_none()
        && (options.wifi_key.is_some()
            || options.wifi_country.is_some()
            || options.wifi_prefer.is_some())
    {
        return Err(Error::Constraint(Constraint::WifiDependency));
    }
    Ok(())
}

fn ipv4(options: &System) -> Result<(), Error> {
    if let Some(gateway) = options.ipv4_gateway
        && !options.ipv4.is_some_and(|ipv4| ipv4.neighbors(gateway))
    {
        return Err(Error::Constraint(Constraint::Ipv4Gateway));
    }
    Ok(())
}

fn install(options: &System) -> Result<(), Error> {
    if options.install_source.is_some() && options.install.is_none() {
        return Err(Error::Constraint(Constraint::InstallSourceDependency));
    }
    if options.medium_read_ahead.is_some() && options.install.is_none() {
        return Err(Error::Constraint(Constraint::MediumReadAheadDependency));
    }
    if options.install.is_some()
        && (!options.bundle
            || options.preboot.is_some()
            || options.storage.is_none()
            || options.nor.is_none()
            || options.restore
            || options.survey)
    {
        return Err(Error::Constraint(Constraint::InstallConfiguration));
    }
    if options.update_restore && options.install.is_none() {
        return Err(Error::Constraint(Constraint::UpdateDependency));
    }
    if options.development_restore && (options.install.is_none() || options.update_restore) {
        return Err(Error::Constraint(Constraint::DevelopmentRestore));
    }
    if options.verify_on_read && options.install.is_none() && !options.restore {
        return Err(Error::Constraint(Constraint::VerifyDependency));
    }
    Ok(())
}

fn boot_selection(options: &System) -> Result<(), Error> {
    if options.preboot.is_none()
        && (options.boot_volume.is_some()
            || options.boot_command.is_some()
            || options.safe_boot
            || options.maintenance_write
            || options.single_user
            || options.bundle_repair
            || options.upgrade
            || options.recovery.is_some())
    {
        return Err(Error::Constraint(Constraint::PrebootSelection));
    }
    if options.bundle_repair && (options.upgrade || options.recovery.is_some()) {
        return Err(Error::Constraint(Constraint::BundleRepairSelection));
    }
    if options.upgrade && (options.recovery.is_some() || options.safe_boot) {
        return Err(Error::Constraint(Constraint::UpgradeSelection));
    }
    if options.recovery.is_some() && options.safe_boot {
        return Err(Error::Constraint(Constraint::RecoverySafeMode));
    }
    Ok(())
}

fn dram(options: &System) -> Result<(), Error> {
    if !options.dram_base.is_multiple_of(LARGE) {
        return Err(Error::Constraint(Constraint::DramAlignment));
    }
    Ok(())
}
