//! Semantic syntax and configuration failures for the shared option grammar.
use super::{BootCommand, Guid, Target};
use core::fmt;

/// The partition argument whose producer rejected its syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetArgument {
    Storage,
    Nor,
    Preboot,
    RestoreSource,
}

/// The GUID argument whose producer rejected its syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuidArgument {
    InstallSource,
    HostNorFile,
}

/// An option syntax/value failure or an invalid complete configuration.
/// Upstream partition/GUID/origin causes remain explicit producer leaves until
/// their owning modules expose typed errors; owned grammar errors are variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    AudioMode,
    DumpRegister,
    Number,
    UrlScheme,
    UrlPath,
    UrlHost,
    Url(stela_runtime::net::http::UrlError),
    SystemPrefix,
    DuplicateNativeCores,
    NativeCoreCount,
    NativeCoreCapacity,
    DuplicateGuestPes,
    GuestPeCount,
    CodeWindow,
    DuplicateCodeWindow,
    TimerDelay,
    DuplicateTimerDelay,
    DisplaySize,
    MissingRestoreSource,
    DuplicateRestoreSource,
    MissingRestoreManifest,
    DuplicateRestoreManifest,
    MissingInstallManifest,
    DuplicateInstallMedium,
    MissingInstallSource,
    DuplicateInstallSource,
    MediumReadAhead,
    DuplicateMediumReadAhead,
    MissingRestoreIdentity,
    RestoreIdentityCapacity,
    DuplicateRestoreIdentity,
    MissingBundleDirectory,
    MissingUsbStorage,
    DuplicateUsbStorage,
    MissingWifiNetwork,
    DuplicateWifi,
    MissingWifiKey,
    DuplicateWifiKey,
    MissingWifiPrefer,
    DuplicateWifiPrefer,
    WifiCountry,
    DuplicateWifiCountry,
    Trackpad,
    DuplicateTrackpad,
    DuplicateBattery,
    TestBattery,
    Usb4Approve,
    DuplicateUsb4Approve,
    Ipv4,
    DuplicateIpv4,
    Ipv4Gateway,
    DuplicateIpv4Gateway,
    Dns,
    DuplicateDns,
    DuplicateAudioCheck,
    Lid,
    DuplicateLid,
    Laptop,
    DuplicateLaptop,
    HybridScanout,
    DuplicateHybridScanout,
    EarlyFlip,
    DuplicateEarlyFlip,
    VblankHold,
    DuplicateVblankHold,
    HoldSwaps,
    DuplicateHoldSwaps,
    PromptJobs,
    DuplicatePromptJobs,
    PaceFlips,
    DuplicatePaceFlips,
    AsusMode,
    DuplicateAsusMode,
    TlbiKeep,
    DuplicateTlbiKeep,
    ShadowWindow,
    DuplicateShadowWindow,
    ShareAliases,
    DuplicateShareAliases,
    RefillCap,
    DuplicateRefillCap,
    RefillLearn,
    DuplicateRefillLearn,
    DuplicateTlbiVerifyCheck,
    HostCore,
    DuplicateHostCore,
    GpuAspm,
    DuplicateGpuAspm,
    Tier2,
    DuplicateTier2,
    Tier2CheckOff,
    PackPreload,
    DuplicatePackPreload,
    HostCursor,
    DuplicateHostCursor,
    I915Guc,
    DuplicateI915Guc,
    IntelGpuDriver,
    DuplicateIntelGpuDriver,
    DuplicateAudioHpet,
    DuplicateNativePciIoapic,
    MissingAudioMode,
    MissingNetworkUrl,
    DuplicateNetworkCheck,
    MissingEcid,
    Ecid,
    MissingStorage,
    AnsBacking,
    MissingRamStorage,
    MissingNor,
    DuplicateNor,
    MissingPreboot,
    MissingWatchRange,
    WatchRange,
    MissingBootVolume,
    BootVolume,
    DuplicateBootVolume,
    MissingBootCommand,
    BootCommandByte,
    DuplicateBootCommand,
    RecoverySelection,
    MissingDumpRange,
    DumpRange,
    MissingNumericValue,
    UnknownSystemOption,
    HostSeconds,
    HostPrefix,
    HostNorSpecification,
    UnknownHostOption,
    WifiNetwork,
    DuplicateNativeShared,
    DuplicateNativeBootstrap,
    AmxNative,
    DuplicateAmxNative,
    DuplicateHle,
    DuplicateAudio,
    DuplicateUsbAudio,
    DuplicateNoAudio,
    DuplicateNoBluetoothLend,
    HleId,
    Constraint(Constraint),
    Target {
        argument: TargetArgument,
        source: <Target as core::str::FromStr>::Err,
    },
    Guid {
        argument: GuidArgument,
        source: <Guid as core::str::FromStr>::Err,
    },
    BootCommandOrigin {
        value: u8,
        source: <BootCommand as TryFrom<u8>>::Error,
    },
}

/// A rule checked against the complete typed record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Constraint {
    UnresolvedDisk,
    RestoreConfiguration,
    UnexpectedRestoreInputs,
    WifiDependency,
    Ipv4Gateway,
    InstallSourceDependency,
    MediumReadAheadDependency,
    InstallConfiguration,
    UpdateDependency,
    DevelopmentRestore,
    VerifyDependency,
    PrebootSelection,
    UpgradeSelection,
    BundleRepairSelection,
    RecoverySafeMode,
    DramAlignment,
    AudioHpetDependency,
    NativePciIoapicExclusive,
    LidSleepDependency,
    TrackpadDependency,
    UsbAudioDependency,
    CoreTrial,
}
impl Error {
    /// The established stela.cfg diagnostic at presentation-only callers.
    pub const fn message(self) -> &'static str {
        match self {
            Self::AudioMode => {
                "audio check mode must be playback, duplex, transport-playback or transport-duplex"
            }
            Self::DumpRegister => "a dump register is x0 to x30",
            Self::Number => "invalid number in system options",
            Self::UrlScheme => "URL scheme must be http or https",
            Self::UrlPath => "URL without a path",
            Self::UrlHost => "URL without a host",
            Self::Url(error) => error.message(),
            Self::SystemPrefix => "system options must start with --system",
            Self::DuplicateNativeCores => "--native-cores must occur once",
            Self::NativeCoreCount => "--native-cores needs a processor count",
            Self::NativeCoreCapacity => {
                "--native-cores is outside the supported processor capacity"
            }
            Self::DuplicateGuestPes => "--guest-pes must occur once",
            Self::GuestPeCount => "--guest-pes needs a processor count",
            Self::CodeWindow => {
                "--code-window needs MiB in steps of 16, from 64 to 2048, such as 1536"
            }
            Self::DuplicateCodeWindow => "--code-window must occur once",
            Self::TimerDelay => "--timer-delay-us needs microseconds from 100 to 100000",
            Self::DuplicateTimerDelay => "--timer-delay-us must occur once",
            Self::DisplaySize => "--display-size needs WIDTHxHEIGHT, such as 1920x1080, or native",
            Self::MissingRestoreSource => "missing restore source partition",
            Self::DuplicateRestoreSource => "duplicate restore source",
            Self::MissingRestoreManifest => "missing restore manifest path",
            Self::DuplicateRestoreManifest => "duplicate restore manifest",
            Self::MissingInstallManifest => "missing install medium manifest",
            Self::DuplicateInstallMedium => "duplicate install medium",
            Self::MissingInstallSource => "missing install medium partition",
            Self::DuplicateInstallSource => "duplicate install medium partition",
            Self::MediumReadAhead => {
                "--medium-read-ahead needs a count of 1 MiB chunks from 0 to 16"
            }
            Self::DuplicateMediumReadAhead => "--medium-read-ahead must occur once",
            Self::MissingRestoreIdentity => "missing restore identity index",
            Self::RestoreIdentityCapacity => "restore identity too large",
            Self::DuplicateRestoreIdentity => "duplicate restore identity",
            Self::MissingBundleDirectory => "missing bundle directory",
            Self::MissingUsbStorage => "missing USB storage disk serial",
            Self::DuplicateUsbStorage => "duplicate USB storage disk",
            Self::MissingWifiNetwork => "--wifi needs a network name",
            Self::DuplicateWifi => "duplicate --wifi",
            Self::MissingWifiKey => "--wifi-key needs an ESP path",
            Self::DuplicateWifiKey => "duplicate --wifi-key",
            Self::MissingWifiPrefer => "--wifi-prefer needs a network name",
            Self::DuplicateWifiPrefer => "duplicate --wifi-prefer",
            Self::WifiCountry => "--wifi-country needs a two-letter country",
            Self::DuplicateWifiCountry => "duplicate --wifi-country",
            Self::Trackpad => "--trackpad takes mt2 or builtin",
            Self::DuplicateTrackpad => "duplicate --trackpad",
            Self::DuplicateBattery => "duplicate --battery or --test-battery",
            Self::TestBattery => {
                "--test-battery needs PERCENT,STATE: 1 to 100, then charging, discharging (at 5 or more) or full (at 100 only)"
            }
            Self::Usb4Approve => "--usb4-approve needs a device UUID",
            Self::DuplicateUsb4Approve => "duplicate --usb4-approve",
            Self::Ipv4 => "--ipv4 needs a host ADDRESS/PREFIX, such as 192.168.1.20/24",
            Self::DuplicateIpv4 => "duplicate --ipv4",
            Self::Ipv4Gateway => "--ipv4-gateway needs an IPv4 address",
            Self::DuplicateIpv4Gateway => "duplicate --ipv4-gateway",
            Self::Dns => "--dns needs 1 to 3 distinct server addresses separated by commas",
            Self::DuplicateDns => "duplicate --dns",
            Self::DuplicateAudioCheck => "duplicate audio check",
            Self::Lid => "--lid takes ignore or method",
            Self::DuplicateLid => "duplicate --lid",
            Self::Laptop => "--laptop takes auto or off",
            Self::DuplicateLaptop => "duplicate --laptop",
            Self::HybridScanout => "--hybrid-scanout takes on or off",
            Self::DuplicateHybridScanout => "duplicate --hybrid-scanout",
            Self::EarlyFlip => "--early-flip takes on or off",
            Self::DuplicateEarlyFlip => "duplicate --early-flip",
            Self::VblankHold => "--vblank-hold takes on or off",
            Self::DuplicateVblankHold => "duplicate --vblank-hold",
            Self::HoldSwaps => "--hold-swaps takes on or off",
            Self::DuplicateHoldSwaps => "duplicate --hold-swaps",
            Self::PromptJobs => "--prompt-jobs takes on or off",
            Self::DuplicatePromptJobs => "duplicate --prompt-jobs",
            Self::PaceFlips => "--pace-flips takes on or off",
            Self::DuplicatePaceFlips => "duplicate --pace-flips",
            Self::AsusMode => "--asus-mode takes performance, turbo, silent or off",
            Self::DuplicateAsusMode => "duplicate --asus-mode",
            Self::TlbiKeep => "--tlbi-keep takes on or off",
            Self::DuplicateTlbiKeep => "duplicate --tlbi-keep",
            Self::ShadowWindow => "--shadow-window takes 64, 128 or 256 (KiB)",
            Self::DuplicateShadowWindow => "duplicate --shadow-window",
            Self::ShareAliases => "--share-aliases takes on or off",
            Self::DuplicateShareAliases => "duplicate --share-aliases",
            Self::RefillCap => "--refill-cap needs pages from 0 to 8192",
            Self::DuplicateRefillCap => "duplicate --refill-cap",
            Self::RefillLearn => "--refill-learn takes on or off",
            Self::DuplicateRefillLearn => "duplicate --refill-learn",
            Self::DuplicateTlbiVerifyCheck => "duplicate --tlbi-verify-check",
            Self::HostCore => "--host-core takes on or off",
            Self::DuplicateHostCore => "duplicate --host-core",
            Self::GpuAspm => "--gpu-aspm takes off or firmware",
            Self::DuplicateGpuAspm => "duplicate --gpu-aspm",
            Self::Tier2 => "--tier2 takes on or off",
            Self::DuplicateTier2 => "duplicate --tier2",
            Self::Tier2CheckOff => "--tier2-check runs tier 2, which --tier2 off turns off",
            Self::PackPreload => "--pack-preload takes on or off",
            Self::DuplicatePackPreload => "duplicate --pack-preload",
            Self::HostCursor => "--host-cursor takes on or off",
            Self::DuplicateHostCursor => "duplicate --host-cursor",
            Self::I915Guc => "--i915-guc takes auto, off or on",
            Self::DuplicateI915Guc => "duplicate --i915-guc",
            Self::IntelGpuDriver => "--intel-gpu-driver takes auto, i915 or xe",
            Self::DuplicateIntelGpuDriver => "duplicate --intel-gpu-driver",
            Self::DuplicateAudioHpet => "duplicate audio HPET handoff",
            Self::DuplicateNativePciIoapic => "duplicate native PCI IOAPIC handoff",
            Self::MissingAudioMode => "missing audio check mode",
            Self::MissingNetworkUrl => "missing network check URL",
            Self::DuplicateNetworkCheck => "duplicate network check",
            Self::MissingEcid => "missing ECID",
            Self::Ecid => "--ecid takes one nonzero ECID",
            Self::MissingStorage => "missing ANS storage partition",
            Self::AnsBacking => "system mode accepts exactly one ANS backing",
            Self::MissingRamStorage => "missing RAM storage size",
            Self::MissingNor => "missing NOR partition",
            Self::DuplicateNor => "duplicate NOR partition",
            Self::MissingPreboot => "missing Preboot disk",
            Self::MissingWatchRange => "missing watch range",
            Self::WatchRange => "a watch is BASE,BYTES",
            Self::MissingBootVolume => "missing boot volume",
            Self::BootVolume => "--boot-volume is not TYPE:PARTITION:GROUP",
            Self::DuplicateBootVolume => "duplicate boot volume",
            Self::MissingBootCommand => "missing boot command",
            Self::BootCommandByte => "boot command is not a byte",
            Self::DuplicateBootCommand => "duplicate boot command",
            Self::RecoverySelection => {
                "--paired-recovery and --system-recovery name one recoveryOS"
            }
            Self::MissingDumpRange => "missing dump range",
            Self::DumpRange => "a dump is BASE,BYTES",
            Self::MissingNumericValue => "missing system option value",
            Self::UnknownSystemOption => "unknown system option",
            Self::HostSeconds => "host check: a time option takes a positive number of seconds",
            Self::HostPrefix => "host check: stela.cfg must start with --host-check",
            Self::HostNorSpecification => "host check: --nor-file takes GUID:/PATH",
            Self::UnknownHostOption => "host check: unknown option",
            Self::WifiNetwork => "--wifi needs a 1 to 32 byte network name, with %XX escapes",
            Self::DuplicateNativeShared => "duplicate native shared check",
            Self::DuplicateNativeBootstrap => "duplicate native bootstrap check",
            Self::AmxNative => {
                "--amx-native takes on, off, or off: and AMX register operations such as fma32,vecfp"
            }
            Self::DuplicateAmxNative => "duplicate --amx-native",
            Self::DuplicateHle => "--hle and --hle-off each occur once",
            Self::DuplicateAudio => "--audio occurs once",
            Self::DuplicateUsbAudio => "--usb-audio occurs once",
            Self::DuplicateNoAudio => "--no-audio occurs once",
            Self::DuplicateNoBluetoothLend => "--no-bluetooth-lend occurs once",
            Self::HleId => {
                "--hle-off needs distinct routines separated by commas: memmove, bzero, memset, memcmp or strlen"
            }
            Self::Constraint(rule) => rule.message(),
            Self::Target { source, .. } | Self::Guid { source, .. } => source,
            Self::BootCommandOrigin { source, .. } => source,
        }
    }
}
impl Constraint {
    pub const fn message(self) -> &'static str {
        match self {
            Self::UnresolvedDisk => "@disk names a disk Install macOS has not chosen",
            Self::RestoreConfiguration => {
                "--restore-study requires --bundle, --storage, --restore-source, --restore-manifest and --restore-identity; refuses --preboot/--survey"
            }
            Self::UnexpectedRestoreInputs => "restore inputs require explicit --restore-study",
            Self::WifiDependency => {
                "--wifi-key, --wifi-country and --wifi-prefer configure a --wifi network"
            }
            Self::Ipv4Gateway => "--ipv4-gateway needs --ipv4 and another address of its subnet",
            Self::InstallSourceDependency => {
                "--install-source names the partition of an --install medium"
            }
            Self::MediumReadAheadDependency => "--medium-read-ahead applies to --install",
            Self::InstallConfiguration => {
                "--install requires --bundle, --storage and --nor; refuses --restore-study, --preboot and --survey"
            }
            Self::UpdateDependency => "--update-restore applies to --install",
            Self::DevelopmentRestore => "--development-restore requires --install",
            Self::VerifyDependency => "--verify-on-read applies to --install and --restore-study",
            Self::PrebootSelection => {
                "--boot-volume, --boot-command, --safe-boot, --maintenance-write, --upgrade, --paired-recovery and --system-recovery \
                 choose a --preboot boot"
            }
            Self::UpgradeSelection => "--upgrade is neither a safe-mode boot nor a recoveryOS",
            Self::BundleRepairSelection => {
                "--bundle-repair is a macOS boot, neither an update nor a recoveryOS"
            }
            Self::RecoverySafeMode => "a recoveryOS boot is not a safe-mode boot",
            Self::DramAlignment => "guest DRAM base must be 2 MiB aligned",
            Self::AudioHpetDependency => "--audio-own-hpet requires --audio-check",
            Self::NativePciIoapicExclusive => {
                "--native-pci-own-ioapic requires the normal system platform path"
            }
            Self::LidSleepDependency => "--lid-sleep requires --lid method",
            Self::UsbAudioDependency => "--usb-audio requires --audio or --input",
            Self::TrackpadDependency => {
                "--trackpad needs --input: the trackpad sits on the native keyboard and pointer's hub"
            }
            Self::CoreTrial => {
                "--core-trial writes nothing: it needs --bundle, --storage-ram and --native-cores, and \
                 refuses --storage, --nor, --preboot, --install, --restore-study, --external-disks, \
                 --usb-storage and --wifi, each of which can write a disk"
            }
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl fmt::Display for Constraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl core::error::Error for Error {}
impl core::error::Error for Constraint {}
