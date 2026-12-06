//! The firmware boot entry that starts Stambha from an EFI partition.
//!
//! A stick needs none: firmware starts a removable medium's
//! `\EFI\BOOT\BOOTX64.EFI` unasked. An internal disk's EFI partition is
//! reached through the firmware's own `Boot####` variables, so Stambha there
//! needs an entry that names `\EFI\stela\stela.efi`. This module writes one:
//! an `EFI_LOAD_OPTION` (UEFI 2.10 §3.1.3) whose device path is a hard-drive
//! node naming the partition — its GPT unique GUID and its first and last
//! LBA — followed by a file-path node naming the loader.
//!
//! Two rules keep this safe. A new entry is appended to `BootOrder`, never
//! put in front of the systems already there, so the worst a wrong entry
//! does is add one the user can pick or delete. And `detach` removes only
//! the entry it is given, leaving every other entry and the order of the
//! rest as they were.
use anyhow::{Context, Result, bail};
use std::path::Path;

/// `EFI_LOAD_OPTION.attributes`: the entry starts when chosen.
const ACTIVE: u32 = 1;
/// `LOAD_OPTION_HIDDEN`: the firmware leaves it out of its boot menu.
const HIDDEN: u32 = 0x8;
/// `LOAD_OPTION_CATEGORY`: zero for a boot entry, others are applications.
const CATEGORY: u32 = 0x1f00;
/// `MEDIA_DEVICE_PATH`.
const MEDIA: u8 = 0x04;
/// `MEDIA_HARDDRIVE_DP`.
const HARD_DRIVE: u8 = 0x01;
/// `MEDIA_FILEPATH_DP`.
const FILE_PATH: u8 = 0x04;
/// `END_DEVICE_PATH_TYPE` and its subtype.
const END: (u8, u8) = (0x7f, 0xff);
/// A GPT partition's signature.
const GUID: u8 = 2;
/// The loader's path, as the firmware spells it.
const LOADER: &str = "\\EFI\\stela\\stela.efi";

/// What [`attach`] did.
pub(super) struct Attached {
    /// A line for the report.
    pub(super) said: String,
    /// The entry's number, when one names the loader now.
    pub(super) number: Option<u16>,
}

/// An `EFI_LOAD_OPTION`, as this module reads one back.
struct Entry {
    attributes: u32,
    description: String,
    device_path: Vec<u8>,
}

/// An entry the firmware holds, as [`list`] reads it.
pub(super) struct Listed {
    /// Its `Boot####` number.
    pub(super) number: u16,
    /// Its description, which the firmware's menu shows.
    pub(super) description: String,
    /// The file it starts, when it names one.
    pub(super) file: Option<String>,
    /// Whether it starts Stambha's loader.
    pub(super) ours: bool,
    /// Its attributes, as `EFI_LOAD_OPTION` holds them.
    pub(super) attributes: u32,
    /// The GPT partition its device path names, when it names one.
    pub(super) partition: Option<[u8; 16]>,
}

impl Listed {
    /// Why the boot menu leaves this entry out, as the boot program decides
    /// it (`LoadOption::listed`): `None` when the menu shows it.
    pub(super) fn left_out(&self) -> Option<&'static str> {
        if self.attributes & ACTIVE == 0 {
            return Some("not active");
        }
        if self.attributes & HIDDEN != 0 {
            return Some("hidden");
        }
        if self.attributes & CATEGORY != 0 {
            return Some("an application, not a system");
        }
        None
    }
}

/// The load option's bytes for `description` and `device_path`, without the
/// end node, which this adds.
fn encode(description: &str, device_path: &[u8]) -> Vec<u8> {
    let mut list = device_path.to_vec();
    list.extend_from_slice(&[END.0, END.1, 4, 0]);
    let mut bytes = Vec::with_capacity(6 + 2 * description.len() + 2 + list.len());
    bytes.extend_from_slice(&ACTIVE.to_le_bytes());
    // The length the firmware trusts; the description follows it.
    bytes.extend_from_slice(&(list.len() as u16).to_le_bytes());
    for unit in description.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&list);
    bytes
}

/// A hard-drive node: partition `number`, its first LBA and its length in
/// sectors, and the GUID that names it on a GPT disk.
fn hard_drive(number: u32, start: u64, sectors: u64, guid: [u8; 16]) -> Vec<u8> {
    let mut node = Vec::with_capacity(42);
    node.extend_from_slice(&[MEDIA, HARD_DRIVE, 42, 0]);
    node.extend_from_slice(&number.to_le_bytes());
    node.extend_from_slice(&start.to_le_bytes());
    node.extend_from_slice(&sectors.to_le_bytes());
    node.extend_from_slice(&guid);
    node.push(0); // not an MBR partition
    node.push(GUID);
    debug_assert_eq!(node.len(), 42);
    node
}

/// A file-path node: `path` in UTF-16, its terminator included.
fn file_path(path: &str) -> Vec<u8> {
    let units: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let length = 4 + 2 * units.len();
    let mut node = Vec::with_capacity(length);
    node.extend_from_slice(&[MEDIA, FILE_PATH, length as u8, (length >> 8) as u8]);
    for unit in units {
        node.extend_from_slice(&unit.to_le_bytes());
    }
    node
}

/// A GUID's bytes as a device path holds them: its first three fields
/// little-endian, the rest as written, which is the order UEFI and GPT use.
fn guid_bytes(text: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = text
        .bytes()
        .filter(|byte| *byte != b'-' && *byte != b'{' && *byte != b'}')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    let mut raw = [0u8; 16];
    for (index, pair) in hex.chunks(2).enumerate() {
        let pair = std::str::from_utf8(pair).ok()?;
        raw[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
    bytes[4..6].copy_from_slice(&[raw[5], raw[4]]);
    bytes[6..8].copy_from_slice(&[raw[7], raw[6]]);
    bytes[8..16].copy_from_slice(&raw[8..16]);
    Some(bytes)
}

/// The GPT partition a device path's hard-drive node names, as the boot
/// program reads it, so a listing can say which entries share a partition.
fn partition_of(device_path: &[u8]) -> Option<[u8; 16]> {
    let mut at = 0;
    while let Some(header) = device_path.get(at..at + 4) {
        if header[0] == END.0 {
            break;
        }
        let length = u16::from_le_bytes([header[2], header[3]]) as usize;
        if length < 4 || at + length > device_path.len() {
            return None;
        }
        let node = &device_path[at..at + length];
        if header[0] == MEDIA && header[1] == HARD_DRIVE && length == 42 && node[41] == GUID {
            return node[24..40].try_into().ok();
        }
        at += length;
    }
    None
}

/// The file a device path names, when its last node is a file-path node.
fn file_path_of(device_path: &[u8]) -> Option<String> {
    let mut at = 0;
    let mut named = None;
    while let Some(header) = device_path.get(at..at + 4) {
        if header[0] == END.0 {
            break;
        }
        let length = u16::from_le_bytes([header[2], header[3]]) as usize;
        if length < 4 || at + length > device_path.len() {
            return None;
        }
        if header[0] == MEDIA && header[1] == FILE_PATH {
            let units: Vec<u16> = device_path[at + 4..at + length]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|unit| *unit != 0)
                .collect();
            named = Some(String::from_utf16(&units).ok()?);
        }
        at += length;
    }
    named
}

/// Read a load option back, through the parser the boot program uses.
fn parse(bytes: &[u8]) -> Option<Entry> {
    let option = stela_loader::firmware_boot::LoadOption::parse(bytes).ok()?;
    Some(Entry {
        attributes: option.attributes,
        description: option.description.clone(),
        device_path: option.device_path.clone(),
    })
}

/// Whether `path` names the loader this module writes, in the case the
/// firmware may have stored it: a FAT partition does not tell case.
fn names_loader(path: &str) -> bool {
    path.eq_ignore_ascii_case(LOADER)
}

/// The entry numbers `BootOrder` holds, first boot first.
fn numbers(order: &[u8]) -> Vec<u16> {
    order
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect()
}

/// Which of `entries` — those naming the loader, in `BootOrder` — to keep
/// and which to remove. The one `description` names is kept, so a list left
/// by an older install is reduced to the entry an install today writes;
/// otherwise the first is, as the firmware would start it first.
fn plan(entries: &[(u16, String)], description: &str) -> (Option<u16>, Vec<u16>) {
    let keep = entries
        .iter()
        .position(|(_, said)| said == description)
        .unwrap_or(0);
    let kept = entries.get(keep).map(|(number, _)| *number);
    let removed = entries
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != keep)
        .map(|(_, (number, _))| *number)
        .collect();
    (kept, removed)
}

/// The partition number an identifier ends with: `disk0s1` and `nvme0n1p1`
/// are 1, `sda2` is 2.
fn number_in(identifier: &str) -> u32 {
    let digits: String = identifier
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse().unwrap_or(1)
}

/// The entry `description` naming the loader on the partition `guid`, or the
/// entry already naming it; `root` names the partition in errors. `first`
/// puts the entry at the front of `BootOrder`, which a move from one
/// partition to another needs: the entry the firmware starts must name the
/// loader's new home.
pub(super) fn attach(
    root: &Path,
    guid: &str,
    description: &str,
    host: &dyn super::host::Host,
    partition: &str,
    first: bool,
) -> Result<Attached> {
    let guid = guid_bytes(guid).with_context(|| {
        format!("{guid} does not read as the partition's GPT GUID, which a boot entry needs")
    })?;
    let (start, sectors) = match host.partition_lba(partition)? {
        Some(geometry) => geometry,
        None => {
            bail!(
                "cannot read {}'s first sector and length, which a firmware boot entry names. \
                 The files are on {}, but this PC needs its entry made by hand: point the \
                 firmware's boot menu at \\EFI\\stela\\stela.efi.",
                root.display(),
                root.display()
            )
        }
    };
    let mut path = hard_drive(number_in(partition), start, sectors, guid);
    path.extend_from_slice(&file_path(LOADER));
    let bytes = encode(description, &path);
    platform::attach(description, &bytes, first)
}

/// Remove entry `number`, and its place in `BootOrder`.
pub(super) fn detach(number: u16) -> Result<()> {
    platform::detach(number)
}

/// Every entry the firmware holds, in the order it starts them.
pub(super) fn list() -> Result<Vec<Listed>> {
    platform::list()
}

/// Remove every entry naming the loader but one, keeping the one
/// `description` names when a list left by older installs holds several;
/// return a report.
pub(super) fn prune(description: &str, dry_run: bool) -> Result<String> {
    platform::prune(description, dry_run)
}

/// The firmware's variables, as the platform keeps them.
mod platform {
    use super::*;

    /// The vendor's GUID that owns the boot variables (`EFI_GLOBAL_VARIABLE`).
    #[cfg(all(unix, not(target_os = "macos")))]
    const GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

    pub(super) fn attach(description: &str, bytes: &[u8], first: bool) -> Result<Attached> {
        let order = read("BootOrder")?.unwrap_or_default();
        let mut numbers = numbers(&order);
        // An entry already naming the loader is rewritten where it stands,
        // so repeated installs do not fill the firmware's list.
        for number in numbers.clone() {
            let name = format!("Boot{number:04X}");
            let Some(existing) = read(&name)? else {
                continue;
            };
            if parse(&existing).is_some_and(|entry| {
                file_path_of(&entry.device_path)
                    .as_deref()
                    .is_some_and(names_loader)
            }) {
                write(&name, bytes)?;
                if first && numbers.first() != Some(&number) {
                    numbers.retain(|other| *other != number);
                    numbers.insert(0, number);
                    write_order(&numbers)?;
                }
                return Ok(Attached {
                    said: format!("rewritten (Boot{number:04X}, \"{description}\")"),
                    number: Some(number),
                });
            }
        }
        let number = (0u16..=0xFFFF)
            .find(|number| read(&format!("Boot{number:04X}")).ok().flatten().is_none())
            .context("the firmware's boot entries are all in use")?;
        write(&format!("Boot{number:04X}"), bytes)?;
        match first {
            true => numbers.insert(0, number),
            false => numbers.push(number),
        }
        write_order(&numbers)?;
        Ok(Attached {
            said: match first {
                true => format!("added first (Boot{number:04X}, \"{description}\")"),
                false => format!(
                    "added (Boot{number:04X}, \"{description}\"), after the systems already there"
                ),
            },
            number: Some(number),
        })
    }

    /// Write `BootOrder` as `numbers`, first boot first.
    fn write_order(numbers: &[u16]) -> Result<()> {
        let mut order = Vec::with_capacity(numbers.len() * 2);
        for number in numbers {
            order.extend_from_slice(&number.to_le_bytes());
        }
        write("BootOrder", &order)
    }

    pub(super) fn detach(number: u16) -> Result<()> {
        let name = format!("Boot{number:04X}");
        let order = read("BootOrder")?.unwrap_or_default();
        let kept: Vec<u16> = numbers(&order)
            .into_iter()
            .filter(|entry| *entry != number)
            .collect();
        if kept.len() != order.len() / 2 {
            let mut bytes = Vec::with_capacity(kept.len() * 2);
            for entry in kept {
                bytes.extend_from_slice(&entry.to_le_bytes());
            }
            write("BootOrder", &bytes)?;
        }
        remove(&name)
    }

    pub(super) fn list() -> Result<Vec<Listed>> {
        let order = read("BootOrder")?.unwrap_or_default();
        let mut listed = Vec::new();
        for number in numbers(&order) {
            let name = format!("Boot{number:04X}");
            let Some(bytes) = read(&name)? else {
                continue;
            };
            // An entry this module cannot read is one the firmware still
            // holds, so it is skipped rather than failing the list.
            let Some(entry) = parse(&bytes) else {
                continue;
            };
            let file = file_path_of(&entry.device_path);
            listed.push(Listed {
                number,
                ours: file.as_deref().is_some_and(names_loader),
                description: entry.description,
                file,
                attributes: entry.attributes,
                partition: partition_of(&entry.device_path),
            });
        }
        Ok(listed)
    }

    pub(super) fn prune(description: &str, dry_run: bool) -> Result<String> {
        let order = read("BootOrder")?.unwrap_or_default();
        let mut ours = Vec::new();
        for number in numbers(&order) {
            let name = format!("Boot{number:04X}");
            let Some(bytes) = read(&name)? else {
                continue;
            };
            let Some(entry) = parse(&bytes) else {
                continue;
            };
            if file_path_of(&entry.device_path)
                .as_deref()
                .is_some_and(names_loader)
            {
                ours.push((number, entry.description));
            }
        }
        if ours.is_empty() {
            return Ok(
                "The firmware holds no entry naming \\EFI\\stela\\stela.efi, so there is nothing to \
                 prune. `stambha esp install` writes one.\n"
                    .to_owned(),
            );
        }
        let (kept, removed) = plan(&ours, description);
        let mut report = String::new();
        if let Some((number, said)) = ours.iter().find(|(number, _)| Some(*number) == kept) {
            report.push_str(&format!("keeping    Boot{number:04X} \"{said}\"\n"));
        }
        for number in &removed {
            let said = ours
                .iter()
                .find(|(candidate, _)| candidate == number)
                .map_or("", |(_, said)| said.as_str());
            // The entries are removed one at a time, so a firmware that
            // refuses one leaves the others as they were.
            if !dry_run {
                detach(*number)?;
            }
            report.push_str(&format!(
                "{} Boot{number:04X} \"{said}\"\n",
                match dry_run {
                    true => "would drop",
                    false => "dropped   ",
                }
            ));
        }
        if removed.is_empty() {
            report.push_str("nothing to prune: one entry names the loader\n");
        }
        Ok(report)
    }

    /// Read firmware variable `name`; `None` when the firmware has none.
    fn read(name: &str) -> Result<Option<Vec<u8>>> {
        imp::read(name).with_context(|| format!("cannot read the firmware's {name}"))
    }

    fn write(name: &str, bytes: &[u8]) -> Result<()> {
        imp::write(name, bytes).with_context(|| format!("cannot write the firmware's {name}"))
    }

    fn remove(name: &str) -> Result<()> {
        imp::remove(name).with_context(|| format!("cannot remove the firmware's {name}"))
    }

    #[cfg(windows)]
    mod imp {
        use anyhow::{Result, bail};
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, LUID};
        use windows_sys::Win32::Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        use windows_sys::Win32::System::WindowsProgramming::{
            GetFirmwareEnvironmentVariableExW, SetFirmwareEnvironmentVariableExW,
        };

        /// `EFI_GLOBAL_VARIABLE`: the vendor that owns the boot variables,
        /// which these calls take as a string in braces.
        const GLOBAL: &str = "{8be4df61-93ca-11d2-aa0d-00e098032b8c}";
        /// `ERROR_ENVVAR_NOT_FOUND`: the firmware has no such variable.
        const NOT_FOUND: i32 = 203;
        /// `ERROR_NOT_ALL_ASSIGNED`: the token holds none of the privileges
        /// asked for, which a window that is not an administrator's is.
        const NOT_ALL_ASSIGNED: i32 = 1300;

        fn wide(text: &str) -> Vec<u16> {
            OsStr::new(text).encode_wide().chain(Some(0)).collect()
        }

        /// Enable `SeSystemEnvironmentPrivilege`, which writing firmware
        /// variables needs and which an administrator's token holds disabled.
        fn privilege() -> Result<()> {
            // SAFETY: every handle and buffer below is local to the call and
            // closed or dropped after it; the lengths passed are the lengths
            // of the buffers they name.
            unsafe {
                let mut token = std::ptr::null_mut();
                if OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token,
                ) == 0
                {
                    bail!(
                        "cannot open this process's token: {}",
                        std::io::Error::last_os_error()
                    );
                }
                let mut luid = LUID {
                    LowPart: 0,
                    HighPart: 0,
                };
                let name: Vec<u16> = wide("SeSystemEnvironmentPrivilege");
                if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) == 0 {
                    let error = std::io::Error::last_os_error();
                    CloseHandle(token);
                    bail!("cannot look up SeSystemEnvironmentPrivilege: {error}");
                }
                let state = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                let adjusted = AdjustTokenPrivileges(
                    token,
                    0,
                    &state,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                let error = std::io::Error::last_os_error();
                CloseHandle(token);
                if adjusted == 0 {
                    bail!("cannot enable SeSystemEnvironmentPrivilege: {error}");
                }
                // `AdjustTokenPrivileges` reports success while enabling
                // nothing when the token does not hold the privilege, which
                // is what a window that is not an administrator's looks
                // like: the calls after this would fail with a bare 1314.
                if error.raw_os_error() == Some(NOT_ALL_ASSIGNED) {
                    bail!(
                        "this window is not an administrator's, and the firmware's variables are \
                         out of reach without one. Open PowerShell with `Run as administrator` \
                         and run this again."
                    );
                }
                Ok(())
            }
        }

        pub(super) fn read(name: &str) -> Result<Option<Vec<u8>>> {
            // Reading a firmware variable needs the privilege as writing one
            // does: without it the call fails with ERROR_PRIVILEGE_NOT_HELD.
            privilege()?;
            let name = wide(name);
            let guid = wide(GLOBAL);
            let size = 4096u32;
            let mut buffer = vec![0u8; size as usize];
            let mut attributes = 0u32;
            // SAFETY: the buffer is as long as the size passed and lives
            // through the call; the name and GUID are terminated.
            let read = unsafe {
                GetFirmwareEnvironmentVariableExW(
                    name.as_ptr(),
                    guid.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                    &mut attributes,
                )
            };
            if read == 0 {
                let error = std::io::Error::last_os_error();
                // Not found is an answer: the firmware has no such variable.
                return match error.raw_os_error() {
                    Some(NOT_FOUND) => Ok(None),
                    _ => Err(error.into()),
                };
            }
            buffer.truncate(read as usize);
            Ok(Some(buffer))
        }

        pub(super) fn write(name: &str, bytes: &[u8]) -> Result<()> {
            privilege()?;
            let name = wide(name);
            let guid = wide(GLOBAL);
            // SAFETY: the buffer is as long as the size passed and lives
            // through the call; the name and GUID are terminated.
            let written = unsafe {
                SetFirmwareEnvironmentVariableExW(
                    name.as_ptr(),
                    guid.as_ptr(),
                    bytes.as_ptr().cast(),
                    bytes.len() as u32,
                    super::super::ACTIVE,
                )
            };
            match written {
                0 => Err(std::io::Error::last_os_error().into()),
                _ => Ok(()),
            }
        }

        pub(super) fn remove(name: &str) -> Result<()> {
            privilege()?;
            let name = wide(name);
            let guid = wide(GLOBAL);
            // SAFETY: an empty buffer with its true length removes the
            // variable, as the firmware's own interface defines.
            let removed = unsafe {
                SetFirmwareEnvironmentVariableExW(
                    name.as_ptr(),
                    guid.as_ptr(),
                    std::ptr::null(),
                    0,
                    super::super::ACTIVE,
                )
            };
            match removed {
                0 => {
                    let error = std::io::Error::last_os_error();
                    match error.raw_os_error() {
                        Some(NOT_FOUND) => Ok(()),
                        _ => Err(error.into()),
                    }
                }
                _ => Ok(()),
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    mod imp {
        use anyhow::{Context, Result, bail};
        use std::path::PathBuf;

        /// The firmware's variables, as efivarfs or the older efivars keep
        /// them: the attributes precede the value by four bytes.
        fn path(name: &str) -> PathBuf {
            let efivars = PathBuf::from("/sys/firmware/efi/efivars");
            if efivars.is_dir() {
                efivars.join(format!("{name}-8be4df61-93ca-11d2-aa0d-00e098032b8c"))
            } else {
                PathBuf::from(format!(
                    "/sys/firmware/efi/vars/{name}-8be4df61-93ca-11d2-aa0d-00e098032b8c"
                ))
            }
        }

        pub(super) fn read(name: &str) -> Result<Option<Vec<u8>>> {
            match std::fs::read(path(name)) {
                Ok(mut bytes) => {
                    if bytes.len() < 4 {
                        bail!("{} is shorter than its attributes", path(name).display());
                    }
                    Ok(Some(bytes.split_off(4)))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).context(format!("cannot read {}", path(name).display())),
            }
        }

        pub(super) fn write(name: &str, bytes: &[u8]) -> Result<()> {
            let path = path(name);
            let mut value = Vec::with_capacity(bytes.len() + 4);
            // NV, BS and RT: what a boot variable is kept across restarts for.
            value.extend_from_slice(&7u32.to_le_bytes());
            value.extend_from_slice(bytes);
            // efivarfs refuses a write to a file that still has its
            // immutable flag; the caller's `rm` of it is not ours to do.
            match std::fs::write(&path, &value) {
                Ok(()) => Ok(()),
                Err(error) => Err(error).context(format!(
                    "cannot write {}; on a Linux that marks these files immutable, clear the \
                     flag first: chattr -i {}",
                    path.display(),
                    path.display()
                )),
            }
        }

        pub(super) fn remove(name: &str) -> Result<()> {
            match std::fs::remove_file(path(name)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context(format!("cannot remove {}", path(name).display())),
            }
        }
    }

    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    mod imp {
        use anyhow::{Result, bail};

        pub(super) fn read(_: &str) -> Result<Option<Vec<u8>>> {
            bail!("this computer's firmware variables are not reachable")
        }

        pub(super) fn write(_: &str, _: &[u8]) -> Result<()> {
            bail!("this computer's firmware variables are not reachable")
        }

        pub(super) fn remove(_: &str) -> Result<()> {
            bail!("this computer's firmware variables are not reachable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GUID reads into the byte order a device path and GPT use: the
    /// first three fields little-endian.
    #[test]
    fn a_guid_reads_into_the_order_uefi_stores_it() {
        let bytes = guid_bytes("6467659F-0EB7-43B9-B9C3-2790B0BD1E75").unwrap();
        assert_eq!(
            bytes,
            [
                0x9F, 0x65, 0x67, 0x64, 0xB7, 0x0E, 0xB9, 0x43, 0xB9, 0xC3, 0x27, 0x90, 0xB0, 0xBD,
                0x1E, 0x75
            ]
        );
        assert!(guid_bytes("not a guid").is_none());
        assert!(guid_bytes("6467659F").is_none());
    }

    /// The loader's path reads back out of the device path that names it, so
    /// a second install rewrites the entry it made instead of adding one.
    #[test]
    fn the_loader_a_device_path_names_reads_back() {
        let mut path = hard_drive(1, 2048, 409_600, [0x11; 16]);
        path.extend_from_slice(&file_path(LOADER));
        assert_eq!(file_path_of(&path).as_deref(), Some(LOADER));
    }

    /// A hard-drive node is 42 bytes, as the firmware's own header says, and
    /// a file-path node holds its path terminated.
    #[test]
    fn the_nodes_are_as_long_as_their_headers_say() {
        let node = hard_drive(1, 2048, 409_600, [0; 16]);
        assert_eq!(node.len(), 42);
        assert_eq!(u16::from_le_bytes([node[2], node[3]]), 42);
        let path = file_path("\\EFI\\stela\\stela.efi");
        assert_eq!(u16::from_le_bytes([path[2], path[3]]) as usize, path.len());
        assert_eq!(path.len(), 4 + 2 * ("\\EFI\\stela\\stela.efi".len() + 1));
    }

    /// A partition's number reads out of the identifier each host uses:
    /// Windows' `disk0s1`, Linux's `nvme0n1p1` and `sda2`.
    #[test]
    fn a_partition_number_reads_out_of_its_identifier() {
        assert_eq!(number_in("disk0s1"), 1);
        assert_eq!(number_in("nvme0n1p1"), 1);
        assert_eq!(number_in("sda2"), 2);
        assert_eq!(number_in("disk3s12"), 12);
    }

    /// A list left by older installs is reduced to the entry an install
    /// today writes, and no other system's entry is ever among those.
    #[test]
    fn pruning_keeps_the_entry_an_install_writes() {
        let entries = vec![
            (0x0001, "Stela".to_owned()),
            (0x0002, "Stambha".to_owned()),
            (0x0003, "Stambha".to_owned()),
        ];
        let (kept, removed) = plan(&entries, "Stambha");
        assert_eq!(kept, Some(0x0002));
        assert_eq!(removed, vec![0x0001, 0x0003]);
        // One entry naming the loader is kept, and nothing is removed.
        let (kept, removed) = plan(&entries[..1], "Stambha");
        assert_eq!(kept, Some(0x0001));
        assert!(removed.is_empty());
        // None names it: nothing to keep and nothing to remove.
        assert_eq!(plan(&[], "Stambha"), (None, Vec::new()));
    }

    /// The loader's path is compared as a FAT partition holds it, where case
    /// does not tell two names apart, and a neighbouring file is not it.
    #[test]
    fn the_loaders_path_compares_without_case() {
        assert!(names_loader("\\EFI\\stela\\stela.efi"));
        assert!(names_loader("\\efi\\STELA\\Stela.EFI"));
        assert!(!names_loader("\\EFI\\Microsoft\\Boot\\bootmgfw.efi"));
        assert!(!names_loader("\\EFI\\stela\\stela.efi.bak"));
    }

    /// The load option's bytes read back through the boot program's parser
    /// with the description and the device path that went in.
    #[test]
    fn a_load_option_reads_back_as_what_was_written() {
        let mut path = hard_drive(1, 2048, 409_600, [0x22; 16]);
        path.extend_from_slice(&file_path(LOADER));
        let bytes = encode("Stambha", &path);
        let entry = parse(&bytes).unwrap();
        assert_eq!(entry.device_path, path);
        assert_eq!(file_path_of(&entry.device_path).as_deref(), Some(LOADER));
    }
}
