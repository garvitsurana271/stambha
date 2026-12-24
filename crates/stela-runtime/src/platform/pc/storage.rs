//! Selecting, among the disks the drivers found (`stela_drivers::probe`),
//! the one partition Stela may use.
//!
//! Nothing is guessed: `stela.cfg` names the disk by its serial number, or
//! by its GPT's disk GUID when its firmware reports no serial
//! ([`DiskKey`]), and the partition by its unique GPT GUID. Exactly one
//! disk must be the one named and exactly one of its partitions must carry
//! that GUID, and the EFI system partition is refused.
//!
//! Each disk's table is read as boot selection reads it ([`gpt::read`]):
//! the primary GPT, or the backup when an interrupted write left the
//! primary damaged. So a disk the mount selected is a disk it can open.
use super::gpt::{self, GptError, Guid, PartitionDevice};
use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;
use stela_contracts::masked::Tail;
use stela_drivers::block::{BlockDevice, BlockError, Identity, Shared, Window};

/// The disk and partition `stela.cfg` names, as `SERIAL:GUID`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The disk's key ([`DiskKey`]): its serial number, or `GPT-` and its
    /// GPT's disk GUID.
    pub serial: String,
    pub partition: Guid,
}

/// The start of a key that names a disk by its GPT's disk GUID
/// ([`DiskKey::DiskGuid`]).
const DISK_GUID_KEY: &str = "GPT-";

/// What names a disk where `SERIAL:GUID` holds a serial ([`Target`], a
/// disk plan, the USB's record of the chosen disk): the serial number its
/// controller reports, as the firmware read it before boot and Stela's
/// driver reads it after, or, for a disk whose firmware reported none,
/// `GPT-` and the disk GUID its GPT headers hold ([`disk_guid_key`]),
/// which Stela's drivers read from the disk itself. The picker names a
/// disk by its disk GUID only when no other disk's GPT holds that GUID; a
/// cloned disk's copy does, and two disks named alike are refused here as
/// two disks reporting one serial are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskKey<'a> {
    Serial(&'a str),
    DiskGuid(Guid),
}

impl<'a> DiskKey<'a> {
    /// The key `key` holds: a disk GUID key, or else a serial.
    pub fn of(key: &'a str) -> Self {
        key.strip_prefix(DISK_GUID_KEY)
            .and_then(Guid::parse)
            .map_or(Self::Serial(key), Self::DiskGuid)
    }

    /// Whether this names the disk reporting `serial` whose GPT's disk
    /// GUID `disk_guid` reads; the GPT is read only for a disk GUID key.
    pub fn names(self, serial: Option<&str>, disk_guid: impl FnOnce() -> Option<Guid>) -> bool {
        match self {
            Self::Serial(key) => serial == Some(key),
            Self::DiskGuid(guid) => disk_guid() == Some(guid),
        }
    }
}

impl fmt::Display for DiskKey<'_> {
    /// For the log and the screen, with the last four characters only
    /// ([`Tail`]): `serial ..1A2B` or `GPT disk GUID ..0588`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serial(serial) => write!(f, "serial {}", Tail(serial)),
            Self::DiskGuid(guid) => write!(f, "GPT disk GUID {}", Tail(&alloc::format!("{guid}"))),
        }
    }
}

/// The key that names a disk by its GPT's disk GUID ([`DiskKey`]).
pub fn disk_guid_key(guid: Guid) -> String {
    alloc::format!("{DISK_GUID_KEY}{guid}")
}

impl core::str::FromStr for Target {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (serial, partition) = text
            .rsplit_once(':')
            .ok_or("storage target must be SERIAL:PARTITION-GUID")?;
        if serial.is_empty() {
            return Err("storage target has an empty serial");
        }
        Ok(Self {
            serial: String::from(serial),
            partition: partition.parse()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// No disk reports `serial`; `found` lists the serials the disks found
    /// do report.
    NoDisk {
        serial: String,
        found: Vec<String>,
    },
    AmbiguousDisk(String, usize),
    Table(GptError),
    NoPartition(Guid),
    AmbiguousPartition(Guid),
    SystemPartition(Guid),
    Device(BlockError),
    Mismatch {
        offset: usize,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDisk { serial, found } => {
                write!(f, "no disk has {}", DiskKey::of(serial))?;
                if found.is_empty() {
                    return f.write_str("; no disk was found");
                }
                f.write_str("; found")?;
                for (index, found) in found.iter().enumerate() {
                    let separator = if index == 0 { " " } else { ", " };
                    write!(f, "{separator}{}", Tail(found))?;
                }
                Ok(())
            }
            Self::AmbiguousDisk(serial, count) => {
                write!(f, "{count} disks have {}", DiskKey::of(serial))
            }
            Self::Table(error) => error.fmt(f),
            Self::NoPartition(guid) => write!(f, "no partition {guid}"),
            Self::AmbiguousPartition(guid) => write!(f, "several partitions are {guid}"),
            Self::SystemPartition(guid) => {
                write!(f, "partition {guid} is an EFI system partition")
            }
            Self::Device(error) => error.fmt(f),
            Self::Mismatch { offset } => write!(f, "read back differs at byte {offset}"),
        }
    }
}

impl From<BlockError> for StorageError {
    fn from(error: BlockError) -> Self {
        Self::Device(error)
    }
}

/// The index of the one disk in `devices` that `serial`, a disk key
/// ([`DiskKey`]), names: the disk reporting that serial, or the disk whose
/// GPT holds that disk GUID.
fn find(devices: &mut [Box<dyn BlockDevice>], serial: &str) -> Result<usize, StorageError> {
    let key = DiskKey::of(serial);
    let matching: Vec<usize> = (0..devices.len())
        .filter(|&index| match key {
            DiskKey::Serial(serial) => devices[index].identity().serial == serial,
            DiskKey::DiskGuid(guid) => {
                gpt::read(&mut *devices[index]).is_ok_and(|table| table.disk_guid == guid)
            }
        })
        .collect();
    match matching[..] {
        [index] => Ok(index),
        [] => Err(StorageError::NoDisk {
            serial: String::from(serial),
            found: devices
                .iter()
                .map(|device| device.identity().serial.clone())
                .collect(),
        }),
        _ => Err(StorageError::AmbiguousDisk(
            String::from(serial),
            matching.len(),
        )),
    }
}

/// Take the whole disk with `serial` out of `devices`, as the guest's USB
/// mass storage sees it: every block, its partition table included.
pub fn take(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    serial: &str,
) -> Result<Box<dyn BlockDevice>, StorageError> {
    let index = find(devices, serial)?;
    Ok(devices.swap_remove(index))
}

/// Take the disk with `target`'s serial out of `devices` and confine it to
/// `target`'s partition.
pub fn open(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    target: &Target,
) -> Result<PartitionDevice<Box<dyn BlockDevice>>, StorageError> {
    let (index, partition) = find_target(devices, target)?;
    if partition.type_guid == Guid::ESP {
        return Err(StorageError::SystemPartition(target.partition));
    }
    Ok(PartitionDevice::new(devices.swap_remove(index), partition))
}

/// Take the one disk in `devices` whose GPT holds partition `guid` and
/// confine it to that partition: a partition named by its unique GUID
/// alone, such as the install medium's on the USB `stela.efi` started from,
/// whose serial the host that wrote it could not read. Every disk's table
/// is read; a disk without one is passed over. No disk, or several, holding
/// that GUID is refused, as is an EFI system partition.
pub fn open_unique(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    guid: Guid,
) -> Result<PartitionDevice<Box<dyn BlockDevice>>, StorageError> {
    let (index, partition) = find_unique(devices, guid)?;
    Ok(PartitionDevice::new(devices.swap_remove(index), partition))
}

/// A partition to open: by its disk's serial and its GUID, as `stela.cfg`
/// names a target, or by its unique GUID alone, as the install medium and
/// the translation store are named. An EFI system partition is refused,
/// except as [`Named::Host`]: a partition where Stela keeps a file of its
/// own, such as the USB's boot log, which never reaches the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Named {
    Disk(Target),
    Unique(Guid),
    Host(Guid),
}

impl Named {
    /// How the translation and pipeline store partition is named: [`Self::Unique`]
    /// by default (refusing an EFI system partition), or [`Self::Host`] when
    /// `--store-esp` explicitly opts into opening the store on an ESP.
    pub fn store(guid: Guid, allow_esp: bool) -> Self {
        if allow_esp {
            Self::Host(guid)
        } else {
            Self::Unique(guid)
        }
    }
}

/// Open every partition of `named`, each disk taken once and shared by the
/// partitions found on it: the Mac's internal SSD, the install medium and
/// the translation store `stela.efi` rewrites are partitions of one USB, and
/// one partition may be named twice. When any is refused, no disk is taken
/// and the refused one's index comes back with the reason.
#[expect(
    clippy::result_large_err,
    reason = "preserve the exact partition index and typed device failure without allocating on the error path"
)]
pub fn open_shared(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    named: &[Named],
) -> Result<Vec<PartitionDevice<Window>>, (usize, StorageError)> {
    let found = named
        .iter()
        .enumerate()
        .map(|(at, named)| locate(devices, named).map_err(|error| (at, error)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut indices: Vec<usize> = found.iter().map(|(index, _)| *index).collect();
    indices.sort_unstable();
    indices.dedup();
    // Highest first, so each swap_remove leaves the lower indices in place.
    let disks: Vec<(usize, Shared)> = indices
        .iter()
        .rev()
        .map(|&index| (index, Shared::new(devices.swap_remove(index))))
        .collect();
    Ok(found
        .into_iter()
        .map(|(index, partition)| {
            let (_, disk) = disks
                .iter()
                .find(|(taken, _)| *taken == index)
                .expect("every found disk is taken");
            PartitionDevice::new(disk.whole(), partition)
        })
        .collect())
}

/// The index of the disk holding `named` and its partition, refusing an
/// EFI system partition unless it is [`Named::Host`].
fn locate(
    devices: &mut [Box<dyn BlockDevice>],
    named: &Named,
) -> Result<(usize, gpt::Partition), StorageError> {
    let (index, partition) = match named {
        Named::Unique(guid) | Named::Host(guid) => find_any(devices, *guid)?,
        Named::Disk(target) => find_target(devices, target)?,
    };
    if partition.type_guid == Guid::ESP && !matches!(named, Named::Host(_)) {
        return Err(StorageError::SystemPartition(partition.unique_guid));
    }
    Ok((index, partition))
}

/// The index in `devices` of the disk holding the partition `target` names,
/// and that partition, as [`open_shared`] finds a [`Named::Disk`]; no disk
/// is taken.
pub fn find_partition(
    devices: &mut [Box<dyn BlockDevice>],
    target: &Target,
) -> Result<(usize, gpt::Partition), StorageError> {
    locate(devices, &Named::Disk(target.clone()))
}

/// The disk and partition `target` names. The serial was read through the
/// firmware when the target was chosen; Stela's own driver may report the
/// same disk under another serial (a USB bridge's INQUIRY serial against
/// its USB string, NVMe padding) or none. When no disk has the serial, the
/// partition's unique GUID, which the chooser drew fresh and Stela's drivers
/// wrote (`disk_plan`), finds it: on
/// exactly one disk, and never an EFI system partition.
fn find_target(
    devices: &mut [Box<dyn BlockDevice>],
    target: &Target,
) -> Result<(usize, gpt::Partition), StorageError> {
    let index = match find(devices, &target.serial) {
        Ok(index) => index,
        Err(error @ StorageError::NoDisk { .. }) => {
            return match find_unique(devices, target.partition) {
                Err(StorageError::NoPartition(_)) => Err(error),
                found => found,
            };
        }
        Err(error) => return Err(error),
    };
    let table = gpt::read(&mut *devices[index]).map_err(StorageError::Table)?;
    let mut matching = table
        .partitions
        .into_iter()
        .filter(|partition| partition.unique_guid == target.partition);
    let partition = matching
        .next()
        .ok_or(StorageError::NoPartition(target.partition))?;
    if matching.next().is_some() {
        return Err(StorageError::AmbiguousPartition(target.partition));
    }
    Ok((index, partition))
}

/// Each of `named`'s disk targets that [`find_target`] finds by its
/// partition GUID on a disk reporting another serial: the serial named and
/// the one the disk reports, for the log.
pub fn serial_fallbacks(
    devices: &mut [Box<dyn BlockDevice>],
    named: &[Named],
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for named in named {
        let Named::Disk(target) = named else {
            continue;
        };
        if find(devices, &target.serial).is_ok() {
            continue;
        }
        if let Ok((index, _)) = find_target(devices, target) {
            found.push((
                target.serial.clone(),
                devices[index].identity().serial.clone(),
            ));
        }
    }
    found
}

/// Each of `named`'s disk targets named by its GPT's disk GUID
/// ([`DiskKey::DiskGuid`]), as the picker names a disk its firmware
/// reported no serial for, that [`find`] finds: the key and the serial the
/// disk reports to Stela's own driver, for the log.
pub fn disk_guid_names(
    devices: &mut [Box<dyn BlockDevice>],
    named: &[Named],
) -> Vec<(String, String)> {
    named
        .iter()
        .filter_map(|named| match named {
            Named::Disk(target) if matches!(DiskKey::of(&target.serial), DiskKey::DiskGuid(_)) => {
                let index = find(devices, &target.serial).ok()?;
                Some((
                    target.serial.clone(),
                    devices[index].identity().serial.clone(),
                ))
            }
            _ => None,
        })
        .collect()
}

/// The index of the one disk in `devices` whose GPT holds partition `guid`,
/// and that partition, as [`open_unique`] requires them.
fn find_unique(
    devices: &mut [Box<dyn BlockDevice>],
    guid: Guid,
) -> Result<(usize, gpt::Partition), StorageError> {
    let (index, partition) = find_any(devices, guid)?;
    if partition.type_guid == Guid::ESP {
        return Err(StorageError::SystemPartition(guid));
    }
    Ok((index, partition))
}

/// The index of the one disk whose GPT holds partition `guid`, of any type,
/// and that partition.
fn find_any(
    devices: &mut [Box<dyn BlockDevice>],
    guid: Guid,
) -> Result<(usize, gpt::Partition), StorageError> {
    let mut found = None;
    for (index, device) in devices.iter_mut().enumerate() {
        let Ok(table) = gpt::read(&mut **device) else {
            continue;
        };
        let mut matching = table
            .partitions
            .into_iter()
            .filter(|p| p.unique_guid == guid);
        let Some(partition) = matching.next() else {
            continue;
        };
        if matching.next().is_some() || found.is_some() {
            return Err(StorageError::AmbiguousPartition(guid));
        }
        found = Some((index, partition));
    }
    found.ok_or(StorageError::NoPartition(guid))
}

/// How long [`wait_for`] keeps looking for a missing partition or disk: a USB
/// device can connect, train its link and answer its first commands well
/// after its controller started, as Linux finds it later through a port
/// change. The wait goes on while devices keep arriving or failing, ends
/// `quiet_us` after the last such news, and never passes `total_us`.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    pub quiet_us: u64,
    pub total_us: u64,
    /// The pause between two looks at the USB hosts.
    pub poll_us: u64,
}

/// 10 s without news, 25 s in all, a look every 50 ms. A stick that
/// answers its first READ CAPACITY in a few seconds after its port settles
/// is found; a port that never connects ends the wait in 10 s.
pub const PATIENCE: Patience = Patience {
    quiet_us: 10_000_000,
    total_us: 25_000_000,
    poll_us: 50_000,
};

/// The bound for partitions the boot goes on without, the translation store
/// and the boot log ([`wait_for_optional`]): 5 s without news, 10 s in all.
/// Both are a judgement, not a measurement. In the one boot logged without
/// them, a device, most likely the stick, was reported on another port 3.5 s
/// after they were looked up; when it connected is not known, only that it
/// was no later. Below [`PATIENCE`], as a boot without them is slower, not
/// stopped, and one whose stick was pulled out pays the 5 s.
pub const OPTIONAL_PATIENCE: Patience = Patience {
    quiet_us: 5_000_000,
    total_us: 10_000_000,
    poll_us: 50_000,
};

/// What one look at the USB hosts brought: disks that arrived, and whether
/// anything else changed (a device added, removed or failed).
#[derive(Default)]
pub struct Arrival {
    pub disks: Vec<Box<dyn BlockDevice>>,
    pub news: bool,
}

/// How [`wait_for`] ended. `M` is what is still missing: for
/// [`wait_for_named`], the first partition, by its index in `named`.
#[derive(Debug, PartialEq, Eq)]
pub struct Waited<M = (usize, StorageError)> {
    pub missing: Option<M>,
    pub waited_us: u64,
    pub arrived: usize,
    pub looks: usize,
}

/// The first of `named` that no disk holds. Any other refusal, such as two
/// disks holding one GUID, is not waited for.
fn missing(devices: &mut [Box<dyn BlockDevice>], named: &[Named]) -> Option<(usize, StorageError)> {
    named
        .iter()
        .enumerate()
        .find_map(|(at, named)| match locate(devices, named) {
            Err(error @ (StorageError::NoDisk { .. } | StorageError::NoPartition(_))) => {
                Some((at, error))
            }
            _ => None,
        })
}

/// Wait until every one of `named` is on a disk of `devices`
/// ([`wait_for`]).
pub fn wait_for_named(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    named: &[Named],
    patience: Patience,
    now_us: &mut dyn FnMut() -> u64,
    look: &mut dyn FnMut() -> Arrival,
    pause: &mut dyn FnMut(u64),
) -> Waited {
    wait_for(
        devices,
        &mut |devices| missing(devices, named),
        patience,
        now_us,
        look,
        pause,
    )
}

/// How [`wait_for_optional`] ended.
pub struct OptionalWait {
    /// The wait, over the optional partitions `devices` did not hold.
    pub waited: Waited,
    /// Each optional partition that cannot be opened now, by its index, and
    /// why: it never arrived, or it did and is refused.
    pub refused: Vec<(usize, StorageError)>,
    /// The disks that arrived with none of them, not added to `devices`.
    pub unrelated: Vec<Box<dyn BlockDevice>>,
    /// The disks that arrived with one and were not added either, as a disk
    /// or partition this boot had already found would have become ambiguous.
    pub copies: Vec<Box<dyn BlockDevice>>,
}

/// Wait, by [`OPTIONAL_PATIENCE`], for those of `optional` that no disk of
/// `devices` holds, once every one of `required` was found. Nothing is
/// looked at, and no time passes, when `devices` holds them all or none is
/// named; one that is there and refused, as a store on an EFI system
/// partition is, is not waited for either.
///
/// Only the disks that hold one of them join `devices`, where they are
/// opened or refused as if they had been there from the start: two with one
/// GUID are both there to be refused. Any other disk is kept out, as the
/// boot had all it needs without it, and in `devices` it would become a USB
/// disk of the guest's (`--external-disks`).
///
/// None joins when one of `required`, of `usb_disks` (the disks the guest
/// is given whole, by [`DiskKey`]) or of `optional` that was found would no
/// longer be found on the same disk, as with a copy of that disk: a late
/// disk never takes from a boot what it had.
pub fn wait_for_optional(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    required: &[Named],
    usb_disks: &[String],
    optional: &[Named],
    now_us: &mut dyn FnMut() -> u64,
    look: &mut dyn FnMut() -> Arrival,
    pause: &mut dyn FnMut(u64),
) -> OptionalWait {
    let absent: Vec<Named> = optional
        .iter()
        .filter(|named| missing(devices, core::slice::from_ref(*named)).is_some())
        .cloned()
        .collect();
    let mut late = Vec::new();
    let waited = wait_for_named(&mut late, &absent, OPTIONAL_PATIENCE, now_us, look, pause);
    let (mut holders, mut unrelated) = (Vec::new(), Vec::new());
    for mut disk in late {
        let holds = absent.iter().any(|named| {
            missing(
                core::slice::from_mut(&mut disk),
                core::slice::from_ref(named),
            )
            .is_none()
        });
        if holds {
            holders.push(disk);
        } else {
            unrelated.push(disk);
        }
    }
    let mut copies = Vec::new();
    if !holders.is_empty() {
        let places = |devices: &mut [Box<dyn BlockDevice>]| -> Vec<Option<usize>> {
            let mut places: Vec<_> = required
                .iter()
                .chain(optional)
                .map(|named| locate(devices, named).ok().map(|(index, _)| index))
                .collect();
            places.extend(usb_disks.iter().map(|serial| find(devices, serial).ok()));
            places
        };
        let before = places(devices);
        let count = devices.len();
        devices.append(&mut holders);
        let kept = before
            .iter()
            .zip(places(devices))
            .all(|(before, after)| before.is_none() || *before == after);
        if !kept {
            copies = devices.split_off(count);
        }
    }
    let refused = optional
        .iter()
        .enumerate()
        .filter_map(|(at, named)| locate(devices, named).err().map(|error| (at, error)))
        .collect();
    OptionalWait {
        waited,
        refused,
        unrelated,
        copies,
    }
}

/// What [`wait_for`] asks after each arrival: what is still missing among
/// the disks, if anything.
pub type Missing<'a, M> = dyn FnMut(&mut [Box<dyn BlockDevice>]) -> Option<M> + 'a;

/// Wait until `missing` finds nothing missing among `devices`, taking the
/// disks each `look` brings, by [`Patience`]. Nothing is looked at, and no
/// time passes, when nothing is missing already.
pub fn wait_for<M>(
    devices: &mut Vec<Box<dyn BlockDevice>>,
    missing: &mut Missing<'_, M>,
    patience: Patience,
    now_us: &mut dyn FnMut() -> u64,
    look: &mut dyn FnMut() -> Arrival,
    pause: &mut dyn FnMut(u64),
) -> Waited<M> {
    let mut waited = Waited {
        missing: missing(devices),
        waited_us: 0,
        arrived: 0,
        looks: 0,
    };
    if waited.missing.is_none() {
        return waited;
    }
    let start = now_us();
    let mut news_at = start;
    loop {
        let now = now_us();
        waited.waited_us = now.wrapping_sub(start);
        if waited.waited_us >= patience.total_us || now.wrapping_sub(news_at) >= patience.quiet_us {
            return waited;
        }
        pause(patience.poll_us);
        let arrival = look();
        waited.looks += 1;
        if arrival.news || !arrival.disks.is_empty() {
            news_at = now_us();
        }
        if !arrival.disks.is_empty() {
            waited.arrived += arrival.disks.len();
            devices.extend(arrival.disks);
            waited.missing = missing(devices);
            if waited.missing.is_none() {
                waited.waited_us = now_us().wrapping_sub(start);
                return waited;
            }
        }
    }
}

/// The most partitions [`disk_account`] names on one disk; the rest are
/// counted.
const ACCOUNT_PARTITIONS: usize = 6;

/// A disk as the screen names it: the bus, model, size and block size, and
/// the serial's last four characters ([`tail`]).
pub fn describe(identity: &Identity) -> String {
    let bytes = identity
        .blocks
        .saturating_mul(u64::from(identity.block_size));
    alloc::format!(
        "{} {:?} {} {}-byte blocks serial {}",
        bus(identity.transport),
        identity.model.trim(),
        size(bytes),
        identity.block_size,
        tail(&identity.serial)
    )
}

/// One line per disk of `devices` for the account of a failed search, so a
/// photo of the screen tells what Stela's drivers saw: the disk
/// ([`describe`]) and the partitions its GPT holds, each by its GUID's last
/// four characters, size and type, or why it has none. The disk `chosen`
/// names ([`DiskKey`]) is marked.
pub fn disk_account(devices: &mut [Box<dyn BlockDevice>], chosen: Option<&Target>) -> Vec<String> {
    devices
        .iter_mut()
        .map(|device| {
            let identity = device.identity().clone();
            let mut line = describe(&identity);
            let table = gpt::read(&mut **device);
            let named = chosen.is_some_and(|target| match DiskKey::of(&target.serial) {
                DiskKey::Serial(serial) => serial.trim() == identity.serial.trim(),
                DiskKey::DiskGuid(guid) => {
                    table.as_ref().is_ok_and(|table| table.disk_guid == guid)
                }
            });
            if named {
                line.push_str(" (the chosen disk)");
            }
            match table {
                Ok(table) => {
                    let count = table.partitions.len();
                    line.push_str(&alloc::format!(
                        ": GPT {count} partition{}",
                        if count == 1 { "" } else { "s" }
                    ));
                    for (index, partition) in table.partitions.iter().enumerate() {
                        if index == ACCOUNT_PARTITIONS {
                            line.push_str(&alloc::format!(", +{}", count - index));
                            break;
                        }
                        let guid = tail(&alloc::format!("{}", partition.unique_guid));
                        let kind = partition.role().map_or("other", |role| role.name());
                        line.push_str(&alloc::format!(
                            "{}{guid} {} {kind}",
                            if index == 0 { ": " } else { ", " },
                            size(
                                partition
                                    .blocks()
                                    .saturating_mul(u64::from(identity.block_size))
                            )
                        ));
                    }
                }
                Err(error) => line.push_str(&alloc::format!(": {error}")),
            }
            line
        })
        .collect()
}

/// The bus a disk is on, as the firmware-side chooser names it.
fn bus(transport: stela_drivers::block::Transport) -> &'static str {
    use stela_drivers::block::Transport;
    match transport {
        Transport::VirtioBlk => "virtio",
        Transport::Nvme => "NVMe",
        Transport::Ahci => "SATA",
        Transport::Usb => "USB",
        Transport::Ram => "RAM",
        Transport::Firmware => "firmware",
        Transport::SdMmc => "SD/MMC",
    }
}

/// `bytes` in decimal GB as disks are sold, or MB below a GB.
fn size(bytes: u64) -> String {
    match bytes {
        bytes if bytes >= 1_000_000_000 => alloc::format!("{} GB", bytes / 1_000_000_000),
        bytes => alloc::format!("{} MB", bytes / 1_000_000),
    }
}

/// The last four characters of an identifier (a serial number, a GUID),
/// after any padding, or `none`: enough to tell two apart on one PC, too
/// little to identify the hardware ([`Tail`]), as the log names it too.
fn tail(identifier: &str) -> String {
    alloc::format!("{}", Tail(identifier))
}

/// The byte at `offset` of the storage check's pattern.
pub fn pattern(offset: u64) -> u8 {
    let mixed = offset.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ offset >> 7;
    (mixed >> 56) as u8
}

/// Write `bytes` of the pattern at the start of `device`, flush, read them
/// back, compare, and confirm the first block past the end is refused.
/// Returns the SHA-256 of what was read.
pub fn check(device: &mut dyn BlockDevice, bytes: usize) -> Result<String, StorageError> {
    let identity: Identity = device.identity().clone();
    let data: Vec<u8> = (0..bytes as u64).map(pattern).collect();
    device.write(0, &data)?;
    device.flush()?;
    let mut read = vec![0u8; bytes];
    device.read(0, &mut read)?;
    if let Some(offset) = read.iter().zip(&data).position(|(a, b)| a != b) {
        return Err(StorageError::Mismatch { offset });
    }
    let mut block = vec![0u8; identity.block_size as usize];
    match device.read(identity.blocks, &mut block) {
        Err(BlockError::OutOfRange { .. }) => {}
        Ok(()) => {
            return Err(StorageError::Device(BlockError::Unsupported(
                "a read past the partition succeeded",
            )));
        }
        Err(error) => return Err(error.into()),
    }
    Ok(stela_formats::sha256(&read))
}

#[cfg(test)]
mod tests {
    use super::super::gpt::tests as table;
    use super::*;
    use stela_drivers::block::RamDisk;

    const TARGET: &str = "AAAAAAAA-0000-0000-0000-000000000002";

    fn disks() -> Vec<Box<dyn BlockDevice>> {
        let data: Guid = table::DATA.parse().unwrap();
        let layout = [
            table::partition(Guid::ESP, "AAAAAAAA-0000-0000-0000-000000000001", 34, 99),
            table::partition(data, TARGET, 100, 199),
        ];
        vec![
            Box::new(table::formatted("disk-a", &layout)),
            Box::new(table::formatted("disk-b", &layout)),
            Box::new(RamDisk::new("blank", 256, 512)),
        ]
    }

    fn target(text: &str) -> Target {
        text.parse().unwrap()
    }

    #[test]
    fn targets_name_a_serial_and_a_partition_guid() {
        let parsed = target("S4EV:NX0R-1:AAAAAAAA-0000-0000-0000-000000000002");
        assert_eq!(parsed.serial, "S4EV:NX0R-1");
        assert_eq!(parsed.partition, TARGET.parse().unwrap());
        assert!(
            "AAAAAAAA-0000-0000-0000-000000000002"
                .parse::<Target>()
                .is_err()
        );
        assert!(
            ":AAAAAAAA-0000-0000-0000-000000000002"
                .parse::<Target>()
                .is_err()
        );
        assert!("disk:not-a-guid".parse::<Target>().is_err());
    }

    #[test]
    fn selection_requires_one_disk_and_one_non_system_partition() {
        let mut devices = disks();
        let mut device = open(&mut devices, &target(&format!("disk-b:{TARGET}"))).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(device.disk().serial, "disk-b");
        assert_eq!(device.identity().blocks, 100);
        let hash = check(&mut device, 4096).unwrap();
        let expected: Vec<u8> = (0..4096).map(pattern).collect();
        assert_eq!(hash, stela_formats::sha256(&expected));

        let mut devices = disks();
        assert_eq!(
            open(
                &mut devices,
                &target("disk-c:BBBBBBBB-0000-0000-0000-000000000000")
            )
            .err(),
            Some(StorageError::NoDisk {
                serial: String::from("disk-c"),
                found: vec![
                    String::from("disk-a"),
                    String::from("disk-b"),
                    String::from("blank")
                ],
            })
        );
        assert_eq!(
            StorageError::NoDisk {
                serial: String::from("disk-c"),
                found: vec![String::from("disk-a"), String::from("blank")],
            }
            .to_string(),
            "no disk has serial ..sk-c; found ..sk-a, ..lank"
        );
        assert_eq!(
            StorageError::NoDisk {
                serial: String::from("disk-c"),
                found: Vec::new(),
            }
            .to_string(),
            "no disk has serial ..sk-c; no disk was found"
        );
        let esp = "AAAAAAAA-0000-0000-0000-000000000001";
        assert_eq!(
            open(&mut devices, &target(&format!("disk-a:{esp}"))).err(),
            Some(StorageError::SystemPartition(esp.parse().unwrap()))
        );
        let other = "BBBBBBBB-0000-0000-0000-000000000000";
        assert_eq!(
            open(&mut devices, &target(&format!("disk-a:{other}"))).err(),
            Some(StorageError::NoPartition(other.parse().unwrap()))
        );
        assert_eq!(
            open(&mut devices, &target(&format!("blank:{TARGET}"))).err(),
            Some(StorageError::Table(GptError::NoTable))
        );
        devices.push(Box::new(RamDisk::new("disk-a", 8, 512)));
        assert_eq!(
            open(&mut devices, &target(&format!("disk-a:{TARGET}"))).err(),
            Some(StorageError::AmbiguousDisk(String::from("disk-a"), 2))
        );
        assert_eq!(devices.len(), 4);
    }

    /// A fake clock and USB host for [`wait_for_named`]: the pause moves
    /// time, and the stick arrives at `arrives_us` (never with `None`).
    struct Late {
        now: u64,
        arrives_us: Option<u64>,
        news_every_us: Option<u64>,
        stick: Option<Box<dyn BlockDevice>>,
    }

    fn stick(medium: &str) -> Box<dyn BlockDevice> {
        let data: Guid = table::DATA.parse().unwrap();
        Box::new(table::formatted(
            "",
            &[table::partition(data, medium, 40, 139)],
        ))
    }

    fn wait_late(
        late: &core::cell::RefCell<Late>,
        devices: &mut Vec<Box<dyn BlockDevice>>,
        named: &[Named],
    ) -> Waited {
        wait_for_named(
            devices,
            named,
            PATIENCE,
            &mut || late.borrow().now,
            &mut || look_late(late),
            &mut |us| late.borrow_mut().now += us,
        )
    }

    fn look_late(late: &core::cell::RefCell<Late>) -> Arrival {
        let mut late = late.borrow_mut();
        let news = late
            .news_every_us
            .is_some_and(|every| late.now % every < PATIENCE.poll_us);
        let disks = match late.arrives_us {
            Some(at) if late.now >= at => late.stick.take().into_iter().collect(),
            _ => Vec::new(),
        };
        Arrival { disks, news }
    }

    /// [`wait_for_optional`] on [`Late`]'s clock from 0, the stick arriving
    /// at `arrives_us`, and the time when it ended.
    fn wait_late_optional(
        devices: &mut Vec<Box<dyn BlockDevice>>,
        usb_disks: &[String],
        optional: &[Named],
        (arrives_us, news_every_us): (Option<u64>, Option<u64>),
        stick: Option<Box<dyn BlockDevice>>,
    ) -> (OptionalWait, u64) {
        let late = core::cell::RefCell::new(Late {
            now: 0,
            arrives_us,
            news_every_us,
            stick,
        });
        let wait = wait_for_optional(
            devices,
            &needed(),
            usb_disks,
            optional,
            &mut || late.borrow().now,
            &mut || look_late(&late),
            &mut |us| late.borrow_mut().now += us,
        );
        let now = late.borrow().now;
        (wait, now)
    }

    const STORE: &str = "CCCCCCCC-0000-0000-0000-000000000003";
    const LOG: &str = "CCCCCCCC-0000-0000-0000-000000000004";

    fn needed() -> [Named; 1] {
        [Named::Disk(target(&alloc::format!("disk-a:{TARGET}")))]
    }

    /// The store and the log, as a boot names them.
    fn store_and_log() -> [Named; 2] {
        [
            Named::store(STORE.parse().unwrap(), false),
            Named::Host(LOG.parse().unwrap()),
        ]
    }

    fn stick_with_store_and_log() -> Box<dyn BlockDevice> {
        let data: Guid = table::DATA.parse().unwrap();
        Box::new(table::formatted(
            "stick",
            &[
                table::partition(data, STORE, 40, 139),
                table::partition(Guid::ESP, LOG, 140, 199),
            ],
        ))
    }

    #[test]
    fn a_store_and_a_log_whose_stick_arrives_late_are_waited_for_and_opened() {
        let mut devices = disks();
        let (wait, _) = wait_late_optional(
            &mut devices,
            &[],
            &store_and_log(),
            (Some(3_500_000), None),
            Some(stick_with_store_and_log()),
        );
        assert_eq!(wait.waited.missing, None);
        assert!((3_500_000..3_600_000).contains(&wait.waited.waited_us));
        assert!(wait.refused.is_empty() && wait.unrelated.is_empty() && wait.copies.is_empty());
        let named = [&needed()[..], &store_and_log()[..]].concat();
        assert_eq!(open_shared(&mut devices, &named).unwrap().len(), 3);
    }

    #[test]
    fn a_stick_that_never_brings_the_store_ends_the_wait_at_its_short_bounds() {
        let quiet = OPTIONAL_PATIENCE.quiet_us;
        let total = OPTIONAL_PATIENCE.total_us;
        assert!(quiet < PATIENCE.quiet_us && total < PATIENCE.total_us);
        // No news at all, then a port whose reset fails every second.
        for (news, bound) in [(None, quiet), (Some(1_000_000), total)] {
            let mut devices = disks();
            let (wait, _) =
                wait_late_optional(&mut devices, &[], &store_and_log(), (None, news), None);
            assert!(wait.waited.missing.is_some());
            assert_eq!(wait.refused.len(), 2);
            assert!((bound..bound + 100_000).contains(&wait.waited.waited_us));
            // The boot goes on with what it needs.
            assert_eq!(devices.len(), 3);
            assert!(open_shared(&mut devices, &needed()).is_ok());
        }
    }

    #[test]
    fn no_store_or_log_is_waited_for_when_both_are_there_or_none_is_named() {
        let mut there = disks();
        there.push(stick_with_store_and_log());
        for (mut devices, optional) in [(there, &store_and_log()[..]), (disks(), &[][..])] {
            let (wait, now) = wait_late_optional(&mut devices, &[], optional, (None, None), None);
            assert_eq!((wait.waited.missing, wait.waited.looks, now), (None, 0, 0));
        }
    }

    #[test]
    fn a_store_refused_on_an_efi_system_partition_is_not_waited_for() {
        let mut devices = disks();
        // The log's partition is an EFI system partition: a store there is
        // opened only with `--store-esp`.
        devices.push(stick_with_store_and_log());
        let store = Named::store(LOG.parse().unwrap(), false);
        let (wait, now) = wait_late_optional(&mut devices, &[], &[store], (None, None), None);
        assert_eq!((wait.waited.looks, now), (0, 0));
    }

    #[test]
    fn a_late_disk_without_the_store_or_the_log_is_put_aside() {
        let mut devices = disks();
        let (wait, _) = wait_late_optional(
            &mut devices,
            &[],
            &store_and_log(),
            (Some(1_000_000), None),
            Some(stick("DDDDDDDD-0000-0000-0000-000000000009")),
        );
        assert_eq!((wait.unrelated.len(), wait.copies.len()), (1, 0));
        assert_eq!(devices.len(), 3);
    }

    /// The store alone, on a disk reporting `serial`, in a partition of
    /// `type_guid`.
    fn store_on(serial: &str, type_guid: Guid) -> Box<dyn BlockDevice> {
        Box::new(table::formatted(
            serial,
            &[table::partition(type_guid, STORE, 40, 139)],
        ))
    }

    #[test]
    fn a_late_store_that_is_refused_says_why() {
        let guid: Guid = STORE.parse().unwrap();
        let mut devices = disks();
        let (wait, _) = wait_late_optional(
            &mut devices,
            &[],
            &store_and_log()[..1],
            (Some(1_000_000), None),
            Some(store_on("esp", Guid::ESP)),
        );
        assert_eq!(wait.refused, [(0, StorageError::SystemPartition(guid))]);
    }

    #[test]
    fn a_late_stick_and_its_clone_are_both_refused() {
        let guid: Guid = STORE.parse().unwrap();
        let data: Guid = table::DATA.parse().unwrap();
        let mut devices = disks();
        let mut now = 0;
        let mut sticks = Some(vec![store_on("stick", data), store_on("clone", data)]);
        let wait = wait_for_optional(
            &mut devices,
            &needed(),
            &[],
            &store_and_log()[..1],
            &mut || 0,
            &mut || Arrival {
                disks: sticks.take().unwrap_or_default(),
                news: false,
            },
            &mut |us| now += us,
        );
        assert_eq!(wait.waited.looks, 1);
        let refused = (0, StorageError::AmbiguousPartition(guid));
        assert_eq!(wait.refused, core::slice::from_ref(&refused));
        // The open that follows leaves the store out for the same reason.
        let opened = open_shared(&mut devices, &store_and_log()[..1]);
        assert_eq!(opened.err(), Some(refused));
    }

    #[test]
    fn a_late_stick_that_would_make_a_disk_already_found_ambiguous_is_put_aside() {
        let data: Guid = table::DATA.parse().unwrap();
        // It reports the serial of the disk macOS is on, then of the disk
        // `--usb-disk` gives the guest.
        for serial in ["disk-a", "blank"] {
            let mut devices = disks();
            let (wait, _) = wait_late_optional(
                &mut devices,
                &[String::from("blank")],
                &store_and_log()[..1],
                (Some(1_000_000), None),
                Some(store_on(serial, data)),
            );
            assert_eq!((wait.unrelated.len(), wait.copies.len()), (0, 1));
            assert_eq!(wait.refused.len(), 1);
            assert!(take(&mut devices, "blank").is_ok());
            assert!(open_shared(&mut devices, &needed()).is_ok());
        }
    }

    #[test]
    fn a_late_stick_with_the_log_and_a_copy_of_the_store_leaves_the_store_found() {
        let data: Guid = table::DATA.parse().unwrap();
        let mut devices = disks();
        devices.push(store_on("store", data));
        let (wait, _) = wait_late_optional(
            &mut devices,
            &[],
            &store_and_log(),
            (Some(1_000_000), None),
            Some(stick_with_store_and_log()),
        );
        assert_eq!(wait.copies.len(), 1);
        // The log alone stays missing.
        assert!(matches!(
            wait.refused[..],
            [(1, StorageError::NoPartition(_))]
        ));
        assert!(open_shared(&mut devices, &store_and_log()[..1]).is_ok());
    }

    #[test]
    fn a_late_disk_with_the_serial_of_a_disk_found_by_its_partition_does_not_replace_it() {
        let data: Guid = table::DATA.parse().unwrap();
        // The driver reports another serial than the firmware did, so the
        // needed disk was found by its partition's GUID.
        let layout = [table::partition(data, TARGET, 100, 199)];
        let mut devices: Vec<Box<dyn BlockDevice>> =
            vec![Box::new(table::formatted("as-driven", &layout))];
        let (wait, _) = wait_late_optional(
            &mut devices,
            &[],
            &store_and_log()[..1],
            (Some(1_000_000), None),
            Some(store_on("disk-a", data)),
        );
        assert_eq!(wait.copies.len(), 1);
        assert!(open_shared(&mut devices, &needed()).is_ok());
    }

    #[test]
    fn a_stick_that_arrives_late_is_waited_for_and_found() {
        const MEDIUM: &str = "CCCCCCCC-0000-0000-0000-000000000003";
        let named = [Named::Unique(MEDIUM.parse().unwrap())];
        let late = core::cell::RefCell::new(Late {
            now: 1_000,
            arrives_us: Some(1_000 + 5_000_000),
            news_every_us: None,
            stick: Some(stick(MEDIUM)),
        });
        let mut devices = disks();
        let waited = wait_late(&late, &mut devices, &named);
        assert_eq!(waited.missing, None);
        assert_eq!(waited.arrived, 1);
        assert!(
            (5_000_000..5_100_000).contains(&waited.waited_us),
            "{waited:?}"
        );
        assert!(open_shared(&mut devices, &named).is_ok());
    }

    #[test]
    fn nothing_is_waited_for_when_every_partition_is_there() {
        let named = [Named::Disk(target(&alloc::format!("disk-a:{TARGET}")))];
        let late = core::cell::RefCell::new(Late {
            now: 7,
            arrives_us: None,
            news_every_us: None,
            stick: None,
        });
        let mut devices = disks();
        let waited = wait_late(&late, &mut devices, &named);
        assert_eq!(
            waited,
            Waited {
                missing: None,
                waited_us: 0,
                arrived: 0,
                looks: 0
            }
        );
        assert_eq!(late.borrow().now, 7);
    }

    #[test]
    fn a_stick_that_never_arrives_ends_the_wait_quietly_or_at_the_total_bound() {
        const MEDIUM: &str = "CCCCCCCC-0000-0000-0000-000000000003";
        let guid: Guid = MEDIUM.parse().unwrap();
        let named = [Named::Unique(guid)];
        // No news at all: the quiet bound ends it.
        let late = core::cell::RefCell::new(Late {
            now: 0,
            arrives_us: None,
            news_every_us: None,
            stick: None,
        });
        let waited = wait_late(&late, &mut disks(), &named);
        assert_eq!(waited.missing, Some((0, StorageError::NoPartition(guid))));
        assert!((PATIENCE.quiet_us..PATIENCE.quiet_us + 100_000).contains(&waited.waited_us));
        // A port that keeps failing its reset brings news every second:
        // the total bound ends it.
        let late = core::cell::RefCell::new(Late {
            now: 0,
            arrives_us: None,
            news_every_us: Some(1_000_000),
            stick: None,
        });
        let waited = wait_late(&late, &mut disks(), &named);
        assert_eq!(waited.missing, Some((0, StorageError::NoPartition(guid))));
        assert!((PATIENCE.total_us..PATIENCE.total_us + 100_000).contains(&waited.waited_us));
    }

    /// The chooser read the disk's serial through the firmware; Stela's
    /// driver reports another. The fresh partition GUID still finds it,
    /// once; on two disks it is refused; on none the serial's error stands.
    #[test]
    fn a_target_whose_serial_differs_is_found_by_its_partition_guid_on_one_disk() {
        let data: Guid = table::DATA.parse().unwrap();
        const FRESH: &str = "DDDDDDDD-0000-0000-0000-000000000005";
        let mut devices = disks();
        devices.push(Box::new(table::formatted(
            "INQUIRY-SERIAL",
            &[table::partition(data, FRESH, 40, 139)],
        )));
        let chosen = target(&alloc::format!("FIRMWARE-SERIAL:{FRESH}"));
        let named = [Named::Disk(chosen.clone())];
        assert_eq!(
            serial_fallbacks(&mut devices, &named),
            [(
                String::from("FIRMWARE-SERIAL"),
                String::from("INQUIRY-SERIAL")
            )]
        );
        let opened = open_shared(&mut devices, &named).unwrap();
        assert_eq!(opened[0].identity().blocks, 100);
        // The same GUID on two disks is refused.
        let mut devices = disks();
        for serial in ["one", "two"] {
            devices.push(Box::new(table::formatted(
                serial,
                &[table::partition(data, FRESH, 40, 139)],
            )));
        }
        assert_eq!(
            open_shared(&mut devices, &named).err(),
            Some((0, StorageError::AmbiguousPartition(FRESH.parse().unwrap())))
        );
        assert!(open(&mut devices, &chosen).is_err());
        // Neither the serial nor the GUID: the serial's error, with the
        // serials found, which the account and the wait use.
        let mut devices = disks();
        assert!(matches!(
            open_shared(&mut devices, &named).err(),
            Some((0, StorageError::NoDisk { .. }))
        ));
        assert!(serial_fallbacks(&mut devices, &named).is_empty());
        // An EFI system partition is never taken by its GUID.
        let esp = "AAAAAAAA-0000-0000-0000-000000000001";
        let mut devices = disks();
        devices.remove(1);
        let named = [Named::Disk(target(&alloc::format!("other:{esp}")))];
        assert_eq!(
            open_shared(&mut devices, &named).err(),
            Some((0, StorageError::SystemPartition(esp.parse().unwrap())))
        );
    }

    #[test]
    fn a_key_is_a_serial_or_a_gpt_disk_guid() {
        let guid: Guid = "0EA945E5-819A-47F5-8737-C44453170588".parse().unwrap();
        let key = disk_guid_key(guid);
        assert_eq!(key, "GPT-0EA945E5-819A-47F5-8737-C44453170588");
        assert_eq!(DiskKey::of(&key), DiskKey::DiskGuid(guid));
        assert_eq!(
            DiskKey::of("GPT-0ea945e5-819a-47f5-8737-c44453170588"),
            DiskKey::DiskGuid(guid)
        );
        for serial in ["24514D270F1A", "WD-WCC4E1234567", "GPT-1", "GPT-"] {
            assert_eq!(DiskKey::of(serial), DiskKey::Serial(serial));
        }
        // The record holds it as it holds a serial.
        let chosen = target(&alloc::format!("{key}:{TARGET}"));
        assert_eq!(
            (chosen.serial.as_str(), chosen.partition),
            (key.as_str(), TARGET.parse().unwrap())
        );
        // A serial is matched alone; a disk GUID by the disk's GPT, whatever
        // serial the disk reports.
        let unread = || -> Option<Guid> { panic!("a serial key reads no GPT") };
        assert!(DiskKey::of("S1").names(Some("S1"), unread));
        assert!(!DiskKey::of("S1").names(None, unread));
        assert!(DiskKey::of(&key).names(None, || Some(guid)));
        assert!(DiskKey::of(&key).names(Some("ST4000NE001-BH49"), || Some(guid)));
        assert!(!DiskKey::of(&key).names(Some(key.as_str()), || None));
        assert_eq!(
            alloc::format!("{}", DiskKey::of(&key)),
            "GPT disk GUID ..0588"
        );
        assert_eq!(
            alloc::format!("{}", DiskKey::of("24514D270F1A")),
            "serial ..0F1A"
        );
    }

    /// Schwarzbardt's 4 TB SATA disk behind Intel RST: the firmware
    /// reported no serial, so the picker named it by its GPT's disk GUID,
    /// and Stela's AHCI driver reads its serial. The disk GUID finds it,
    /// where the partition GUID alone finds two disks once a copy of the
    /// partition's entry is on another disk.
    #[test]
    fn a_disk_the_firmware_reported_no_serial_for_is_found_by_its_gpt_disk_guid() {
        const DISK: &str = "EEEEEEEE-0000-0000-0000-000000000007";
        const FRESH: &str = "DDDDDDDD-0000-0000-0000-000000000005";
        let data: Guid = table::DATA.parse().unwrap();
        let fresh = [table::partition(data, FRESH, 40, 139)];
        let key = disk_guid_key(DISK.parse().unwrap());
        let chosen = target(&alloc::format!("{key}:{FRESH}"));
        let named = [Named::Disk(chosen.clone())];
        let mut devices = disks();
        devices.push(Box::new(table::formatted_on(
            DISK,
            "ST4000NE001-BH49",
            &fresh,
        )));
        devices.push(Box::new(table::formatted("CLONE", &fresh)));
        assert!(serial_fallbacks(&mut devices, &named).is_empty());
        assert_eq!(
            disk_guid_names(&mut devices, &named),
            [(key.clone(), String::from("ST4000NE001-BH49"))]
        );
        let lines = disk_account(&mut devices, Some(&chosen));
        let marked: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("(the chosen disk)"))
            .collect();
        assert_eq!(marked.len(), 1, "{lines:?}");
        assert!(marked[0].contains("serial ..BH49"), "{lines:?}");
        let device = open(&mut devices, &chosen).unwrap();
        assert_eq!(device.disk().serial, "ST4000NE001-BH49");
        assert_eq!(device.identity().blocks, 100);
        // Two disks with that disk GUID, as a cloned disk has: refused.
        let mut devices = disks();
        for serial in ["one", "two"] {
            devices.push(Box::new(table::formatted_on(DISK, serial, &fresh)));
        }
        assert_eq!(
            open(&mut devices, &chosen).err(),
            Some(StorageError::AmbiguousDisk(key.clone(), 2))
        );
        assert_eq!(
            StorageError::AmbiguousDisk(key.clone(), 2).to_string(),
            "2 disks have GPT disk GUID ..0007"
        );
        // No disk with it: the partition GUID still finds the disk its
        // copy alone is on, as for a serial no disk reports.
        let mut devices = disks();
        let error = open(&mut devices, &chosen).err().unwrap();
        assert_eq!(
            error.to_string(),
            "no disk has GPT disk GUID ..0007; found ..sk-a, ..sk-b, ..lank"
        );
        devices.push(Box::new(table::formatted("MOVED", &fresh)));
        assert_eq!(open(&mut devices, &chosen).unwrap().disk().serial, "MOVED");
    }

    #[test]
    fn a_partition_is_found_by_its_guid_alone_on_exactly_one_disk() {
        let data: Guid = table::DATA.parse().unwrap();
        let medium = "CCCCCCCC-0000-0000-0000-000000000003";
        let mut devices = disks();
        devices.push(Box::new(table::formatted(
            "",
            &[table::partition(data, medium, 40, 139)],
        )));
        let device = open_unique(&mut devices, medium.parse().unwrap()).unwrap();
        assert_eq!((device.identity().blocks, devices.len()), (100, 3));
        // The target GUID is on both disk-a and disk-b.
        assert_eq!(
            open_unique(&mut devices, TARGET.parse().unwrap()).err(),
            Some(StorageError::AmbiguousPartition(TARGET.parse().unwrap()))
        );
        assert_eq!(
            open_unique(&mut devices, medium.parse().unwrap()).err(),
            Some(StorageError::NoPartition(medium.parse().unwrap()))
        );
        let esp = "AAAAAAAA-0000-0000-0000-000000000001";
        devices.remove(0);
        assert_eq!(
            open_unique(&mut devices, esp.parse().unwrap()).err(),
            Some(StorageError::SystemPartition(esp.parse().unwrap()))
        );
        assert_eq!(devices.len(), 2);
        // Stela's own files may sit on the ESP; a guest partition may not.
        let esp: Guid = esp.parse().unwrap();
        assert_eq!(
            open_shared(&mut devices, &[Named::Unique(esp)]).err(),
            Some((0, StorageError::SystemPartition(esp)))
        );
        let opened = open_shared(&mut devices, &[Named::Host(esp)]).unwrap();
        assert_eq!((opened.len(), devices.len()), (1, 1));
    }

    #[test]
    fn the_store_opens_on_an_esp_only_with_store_esp() {
        let esp: Guid = "AAAAAAAA-0000-0000-0000-000000000001".parse().unwrap();
        let mut devices = disks();
        devices.remove(0);
        assert_eq!(
            open_shared(&mut devices, &[Named::store(esp, false)]).err(),
            Some((0, StorageError::SystemPartition(esp)))
        );
        let opened = open_shared(&mut devices, &[Named::store(esp, true)]).unwrap();
        assert_eq!((opened.len(), devices.len()), (1, 1));
    }

    #[test]
    fn partitions_of_one_disk_share_it_and_a_refusal_takes_no_disk() {
        let data: Guid = table::DATA.parse().unwrap();
        let (medium, store) = (
            "CCCCCCCC-0000-0000-0000-000000000003",
            "CCCCCCCC-0000-0000-0000-000000000004",
        );
        let mut devices = disks();
        devices.push(Box::new(table::formatted(
            "usb",
            &[
                table::partition(data, medium, 40, 139),
                table::partition(data, store, 140, 179),
            ],
        )));
        let guids: Vec<Named> = [medium, store, store]
            .iter()
            .map(|guid| Named::Unique(guid.parse().unwrap()))
            .collect();
        assert_eq!(
            open_shared(
                &mut devices,
                &[guids[0].clone(), Named::Unique(TARGET.parse().unwrap())]
            )
            .err(),
            Some((1, StorageError::AmbiguousPartition(TARGET.parse().unwrap())))
        );
        assert_eq!(devices.len(), 4, "a refusal takes no disk");
        let mut opened = open_shared(&mut devices, &guids).unwrap();
        assert_eq!(devices.len(), 3, "the USB is taken once");
        let blocks: Vec<u64> = opened
            .iter()
            .map(|device| device.identity().blocks)
            .collect();
        assert_eq!(blocks, [100, 40, 40]);
        opened[1].write(0, &[7; 512]).unwrap();
        let mut read = [0; 512];
        opened[2].read(0, &mut read).unwrap();
        assert_eq!(read, [7; 512], "one partition opened twice is one");
        opened[0].read(99, &mut read).unwrap();
        assert_ne!(read, [7; 512], "the medium ends before the store");
    }

    #[test]
    fn a_target_shares_its_disk_with_partitions_named_by_guid() {
        let data: Guid = table::DATA.parse().unwrap();
        let (medium, ssd) = (
            "CCCCCCCC-0000-0000-0000-000000000003",
            "CCCCCCCC-0000-0000-0000-000000000005",
        );
        let mut devices = disks();
        devices.push(Box::new(table::formatted(
            "usb",
            &[
                table::partition(data, medium, 40, 139),
                table::partition(data, ssd, 140, 199),
            ],
        )));
        let ssd = Named::Disk(Target {
            serial: "usb".into(),
            partition: ssd.parse().unwrap(),
        });
        let opened =
            open_shared(&mut devices, &[ssd, Named::Unique(medium.parse().unwrap())]).unwrap();
        assert_eq!(devices.len(), 3, "the USB is taken once");
        let blocks: Vec<u64> = opened
            .iter()
            .map(|device| device.identity().blocks)
            .collect();
        assert_eq!(blocks, [60, 100]);
        // A serial no disk reports refuses before any disk is taken.
        let missing = Named::Disk(Target {
            serial: "none".into(),
            partition: TARGET.parse().unwrap(),
        });
        assert_eq!(
            open_shared(
                &mut devices,
                &[Named::Unique(TARGET.parse().unwrap()), missing]
            )
            .err(),
            Some((0, StorageError::AmbiguousPartition(TARGET.parse().unwrap())))
        );
        assert_eq!(devices.len(), 3);
    }

    #[test]
    fn whole_disks_are_taken_by_one_serial() {
        let mut devices = disks();
        let disk = take(&mut devices, "blank").unwrap();
        assert_eq!((disk.identity().blocks, devices.len()), (256, 2));
        assert!(matches!(
            take(&mut devices, "blank"),
            Err(StorageError::NoDisk { .. })
        ));
        devices.push(Box::new(RamDisk::new("disk-a", 8, 512)));
        assert!(matches!(
            take(&mut devices, "disk-a"),
            Err(StorageError::AmbiguousDisk(_, 2))
        ));
    }

    #[test]
    fn a_damaged_primary_gpt_opens_through_the_backup_as_selection_finds_it() {
        let mut devices = disks();
        // An interrupted write: the primary header's CRC no longer matches.
        let mut header = [0; 512];
        devices[1].read(1, &mut header).unwrap();
        header[16] ^= 0xff;
        devices[1].write(1, &header).unwrap();
        let mut device = open(&mut devices, &target(&format!("disk-b:{TARGET}"))).unwrap();
        assert_eq!(device.disk().serial, "disk-b");
        assert_eq!(device.identity().blocks, 100);
        check(&mut device, 4096).unwrap();
        // A damaged primary and backup is still refused.
        let mut devices = disks();
        let mut block = [0; 512];
        for lba in [1, 255] {
            devices[0].read(lba, &mut block).unwrap();
            block[16] ^= 0xff;
            devices[0].write(lba, &block).unwrap();
        }
        assert!(matches!(
            open(&mut devices, &target(&format!("disk-a:{TARGET}"))),
            Err(StorageError::Table(GptError::Invalid(_)))
        ));
    }

    /// The account names each disk without its whole serial, and the
    /// partitions each GPT holds, so a missing partition shows on screen
    /// next to the ones that are there.
    #[test]
    fn the_disk_account_names_each_disk_and_its_partitions_without_serials() {
        let mut devices = disks();
        let mut sata = table::formatted(
            "  SN-0001-A7Z9  ",
            &[table::partition(
                stela_formats::payload::gpt::Role::AppleRegion.type_guid(),
                "3BB00000-0000-0000-0000-000000000009",
                40,
                199,
            )],
        );
        sata.identity.transport = stela_drivers::block::Transport::Ahci;
        sata.identity.model = String::from("SATA SSD  ");
        devices.push(Box::new(sata));
        let mut damaged = table::formatted("XY", &[]);
        let mut block = [0; 512];
        for lba in [1, 255] {
            damaged.read(lba, &mut block).unwrap();
            block[16] ^= 0xff;
            damaged.write(lba, &block).unwrap();
        }
        devices.push(Box::new(damaged));
        let chosen = target("SN-0001-A7Z9:3BB00000-0000-0000-0000-000000000009");
        let lines = disk_account(&mut devices, Some(&chosen));
        assert_eq!(
            lines,
            [
                "virtio \"RAM\" 0 MB 512-byte blocks serial ..sk-a: GPT 2 partitions: \
                 ..0001 0 MB EFI System, ..0002 0 MB other",
                "virtio \"RAM\" 0 MB 512-byte blocks serial ..sk-b: GPT 2 partitions: \
                 ..0001 0 MB EFI System, ..0002 0 MB other",
                "virtio \"RAM\" 0 MB 512-byte blocks serial ..lank: no GPT",
                "SATA \"SATA SSD\" 0 MB 512-byte blocks serial ..A7Z9 (the chosen disk): \
                 GPT 1 partition: ..0009 0 MB Stela Apple region",
                "virtio \"RAM\" 0 MB 512-byte blocks serial ..XY: invalid GPT: \
                 GPT header CRC mismatch",
            ]
        );
        assert!(lines.iter().all(|line| !line.contains("SN-0001")));
        assert_eq!(tail(""), "none");
        assert_eq!(size(256_060_514_304), "256 GB");
    }

    #[test]
    fn the_pattern_is_not_trivially_periodic() {
        let first: Vec<u8> = (0..512).map(pattern).collect();
        let second: Vec<u8> = (512..1024).map(pattern).collect();
        assert_ne!(first, second);
        assert!(first.iter().any(|byte| *byte != first[0]));
    }
}
