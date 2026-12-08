//! Stambha on a PC's own EFI system partition: the files that start the
//! installed macOS without the stick, and the firmware boot entry that
//! reaches them.
//!
//! A stick boots Stambha because a PC's firmware starts a removable medium's
//! `\EFI\BOOT\BOOTX64.EFI` unasked. An internal disk's EFI system partition
//! has no such fallback — a Windows ESP already holds its own
//! `\EFI\BOOT\BOOTX64.EFI`, and overwriting it would lose Windows' own
//! recovery path — so Stambha there is reached the way every other boot
//! manager on that disk is: through a firmware boot entry naming
//! `\EFI\stela\stela.efi`. `install` writes those files and that entry;
//! `remove` takes back exactly what `install` wrote, from the record it
//! leaves at [`RECORD`].
//!
//! The settings come from a working stick (`--from`) or from `--options`:
//! the internal loader boots what that stick boots, so a PC that starts
//! macOS from the stick starts it from its own disk instead.
use super::{
    Environment, assets,
    host::{self, FileSystem, Host},
};
use crate::efi;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use stela_loader::mount_interface;

/// The folder Stambha's loader and settings take on an EFI partition.
const MOUNT: &str = "EFI/stela";
/// The loader, inside that folder. Deliberately not `EFI/BOOT/BOOTX64.EFI`:
/// that is the removable-media fallback, which this disk's own boot manager
/// already occupies.
pub(super) const LOADER: &str = "EFI/stela/stela.efi";
const OPTIONS: &str = "EFI/stela/stela.cfg";
const CHOICES: &str = "EFI/stela/choices.cfg";
const DISK: &str = "EFI/stela/disk.cfg";
/// What `install` wrote here, so `remove` takes back exactly that.
const RECORD: &str = "EFI/stela/esp.json";
/// The record's schema; bump it when a field changes meaning.
const RECORD_SCHEMA: u32 = 1;
/// The name the firmware entry carries unless `--description` names another.
const DESCRIPTION: &str = "Stambha";

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Write Stambha's loader and settings to this EFI partition
    Install(Install),
    /// Take back what `install` put on an EFI partition
    Remove(Remove),
    /// List the firmware's boot entries, and prune Stambha's down to one
    Entries(Entries),
}

impl Command {
    pub(super) fn request(self) -> (super::Action, Option<PathBuf>) {
        match self {
            Self::Install(command) => (
                super::Action::EspInstall {
                    image: command.image,
                    from: command.from,
                    options: command.options,
                    description: command.description,
                    no_boot_entry: command.no_boot_entry,
                    any_partition: command.any_partition,
                    first: command.first,
                },
                Some(command.esp),
            ),
            Self::Remove(command) => (
                super::Action::EspRemove {
                    boot_entry: !command.keep_boot_entry,
                },
                Some(command.esp),
            ),
            // These read the firmware's variables, which name no partition.
            Self::Entries(command) => (
                super::Action::EspEntries {
                    prune: command.prune,
                    description: command.description,
                },
                None,
            ),
        }
    }
}

#[derive(Args)]
pub(crate) struct Install {
    /// The EFI system partition's drive letter or mount point, such as `R:`
    #[arg(value_name = "ESP")]
    pub(super) esp: PathBuf,
    /// The stick whose settings the internal loader boots (`Q:`)
    #[arg(long, conflicts_with = "options")]
    pub(super) from: Option<PathBuf>,
    /// The `stela.cfg` options, when there is no stick to copy them from
    #[arg(long, allow_hyphen_values = true, conflicts_with = "from")]
    pub(super) options: Option<String>,
    /// The `stela.efi` to install instead of the one built into `stambha`
    #[arg(long)]
    pub(super) image: Option<PathBuf>,
    /// The firmware boot entry's name
    #[arg(long, default_value = DESCRIPTION)]
    pub(super) description: String,
    /// Write the files only; add no firmware boot entry
    #[arg(long)]
    pub(super) no_boot_entry: bool,
    /// Accept a partition that is not an EFI system partition, such as a
    /// FAT32 volume holding the firmware bundle Stambha boots with
    #[arg(long)]
    pub(super) any_partition: bool,
    /// Put the boot entry first in the firmware's order, which a move from
    /// one partition to another needs
    #[arg(long)]
    pub(super) first: bool,
}

#[derive(Args)]
pub(crate) struct Remove {
    /// The EFI system partition's drive letter or mount point, such as `R:`
    #[arg(value_name = "ESP")]
    pub(super) esp: PathBuf,
    /// Leave the firmware boot entry in place
    #[arg(long)]
    pub(super) keep_boot_entry: bool,
}

#[derive(Args)]
pub(crate) struct Entries {
    /// Remove every entry naming Stambha's loader but one
    #[arg(long)]
    pub(super) prune: bool,
    /// The entry `--prune` keeps when several name the loader
    #[arg(long, default_value = DESCRIPTION, requires = "prune")]
    pub(super) description: String,
}

/// The EFI partition a command acts on, checked to be one.
struct Target {
    root: PathBuf,
    /// The partition's identifier, such as `disk0s1`, for its geometry.
    partition: String,
    /// The GPT unique partition GUID, which a firmware boot entry names.
    guid: String,
    free: u64,
}

/// What `install` wrote, for `remove` to take back.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    schema_version: u32,
    /// The loader's path on the partition, as written.
    loader: String,
    /// Every other file written, relative to the partition.
    files: Vec<String>,
    /// The firmware boot entry `install` made, when it made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<u16>,
    description: String,
}

/// Run the command line's `esp install`, `esp remove` or `esp entries`;
/// return its report.
pub(super) fn run(
    environment: &Environment<'_>,
    esp: &Path,
    action: &super::Action,
    dry_run: bool,
) -> Result<String> {
    match action {
        super::Action::EspInstall { .. } => install(environment, esp, action, dry_run),
        super::Action::EspRemove { .. } => remove(environment, esp, action, dry_run),
        super::Action::EspEntries { prune, description } => entries(*prune, description, dry_run),
        _ => bail!("not an EFI partition command"),
    }
}

/// The firmware's boot entries, or the ones naming the loader pruned down to
/// one. Neither reads a partition: the firmware's variables name every one.
fn entries(prune: bool, description: &str, dry_run: bool) -> Result<String> {
    if prune {
        return super::esp_boot::prune(description, dry_run);
    }
    let listed = super::esp_boot::list()?;
    if listed.is_empty() {
        return Ok("The firmware holds no boot entries.\n".to_owned());
    }
    let width = listed
        .iter()
        .map(|entry| entry.description.chars().count())
        .max()
        .unwrap_or(0);
    let mut report = String::from("The firmware's boot entries, in the order it starts them:\n");
    // The partition Stambha's own loader sits on: the boot program leaves
    // out every entry that shares it, which is how another system beside
    // Stambha on one EFI partition falls out of its menu.
    let ours_on = listed
        .iter()
        .find(|entry| entry.ours)
        .and_then(|entry| entry.partition);
    let mut hidden = Vec::new();
    for entry in &listed {
        // The description is quoted, so the padding that lines the files up
        // goes after the closing quote rather than inside it.
        let quoted = format!("\"{}\"", entry.description);
        let note = match (entry.ours, entry.left_out()) {
            (true, _) => "   <- Stambha's loader",
            (false, Some(why)) => {
                hidden.push(entry.number);
                note_of(why)
            }
            (false, None) if entry.partition.is_some() && entry.partition == ours_on => {
                hidden.push(entry.number);
                "   <- left out of the boot menu: it shares Stambha's partition"
            }
            (false, None) => "",
        };
        report.push_str(&format!(
            "  Boot{:04X}  {:<width$}  {}{}\n",
            entry.number,
            quoted,
            entry.file.as_deref().unwrap_or("(the whole device)"),
            note,
            width = width + 2,
        ));
    }
    let ours = listed.iter().filter(|entry| entry.ours).count();
    if ours > 1 {
        report.push_str(&format!(
            "\n{ours} entries name Stambha's loader, which starts the same macOS whichever the \
             firmware picks. `stambha esp entries --prune` keeps one and leaves every other \
             entry as it is.\n"
        ));
    }
    if !hidden.is_empty() {
        report.push_str(&format!(
            "\n{} entries the boot menu does not offer: Stambha hides the one that started it by \
             its partition, so another system on the same partition as its own loader is left \
             out. They stay in the firmware's menu (F9 at power-on).\n",
            hidden.len()
        ));
    }
    Ok(report)
}

/// Write `bytes` to `root/name` and read them back, as every write to a disk
/// is: a FAT partition that accepts a write and keeps another's bytes is a
/// loader that does not start, or worse, one that starts half written.
fn write_checked(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = root.join(name);
    efi::write_atomic(&path, bytes, false)?;
    ensure!(
        std::fs::read(&path)? == bytes,
        "{} did not read back as written",
        path.display()
    );
    Ok(())
}

/// The note a listing puts beside an entry the boot menu leaves out.
fn note_of(why: &str) -> &'static str {
    match why {
        "not active" => "   <- left out of the boot menu: not active",
        "hidden" => "   <- left out of the boot menu: hidden",
        _ => "   <- left out of the boot menu: an application, not a system",
    }
}

/// Install the loader, its settings and the boot entry; return a report.
pub(super) fn install(
    environment: &Environment<'_>,
    esp: &Path,
    action: &super::Action,
    dry_run: bool,
) -> Result<String> {
    let super::Action::EspInstall {
        image,
        from,
        options,
        description,
        no_boot_entry,
        any_partition,
        first,
    } = action
    else {
        bail!("not an install");
    };
    let target = target(environment.host, &volume_path(esp), *any_partition)?;
    let loader = loader(environment, image.as_deref())?;
    let settings = settings(environment.host, from.as_deref(), options.as_deref())?;
    // The write is atomic: the new loader is written beside the one it
    // replaces, so the peak use is both at once and the old loader's bytes
    // are not room. `free` must hold the new loader with the margin an
    // update needs for its own copy.
    ensure!(
        fits(target.free, loader.len() as u64),
        "{} has {} free, and this loader needs {}: it is written beside the loader it replaces, \
         so the old one's space is not free until the swap. Delete \\EFI\\stela\\boot.log to \
         free the boot log's room, or install a smaller --image.",
        target.root.display(),
        host::bytes_text(target.free),
        host::bytes_text(loader.len() as u64 + (4 << 20))
    );
    if dry_run {
        return Ok(plan(
            &target,
            &loader,
            &settings,
            description,
            *no_boot_entry,
            *first,
        ));
    }
    // The settings go first and the loader last, so the firmware never
    // starts a loader whose settings are not there yet. Each is read back
    // before the next, as every write to a disk is.
    std::fs::create_dir_all(target.root.join(MOUNT))?;
    for (name, bytes) in &settings {
        write_checked(&target.root, name, bytes)?;
    }
    let log = efi::keep_boot_log(environment.host, &target.root, loader.len() as u64);
    write_checked(&target.root, LOADER, &loader)?;
    let mut written = vec![OPTIONS.to_owned()];
    written.extend(settings.iter().map(|(name, _)| (*name).to_owned()));
    let mut record = Record {
        schema_version: RECORD_SCHEMA,
        loader: LOADER.to_owned(),
        files: written,
        entry: None,
        description: description.clone(),
    };
    let attached = match no_boot_entry {
        true => Ok(super::esp_boot::Attached {
            said: "not written (--no-boot-entry)".to_owned(),
            number: None,
        }),
        false => super::esp_boot::attach(
            &target.root,
            &target.guid,
            description,
            environment.host,
            &target.partition,
            *first,
        ),
    };
    // The record goes in whatever the entry did, so `remove` can take the
    // files back even when the firmware refused the entry.
    record.entry = attached.as_ref().ok().and_then(|attached| attached.number);
    efi::write_atomic(
        &target.root.join(RECORD),
        &serde_json::to_vec_pretty(&record)?,
        false,
    )?;
    let entry = match &attached {
        Ok(attached) => attached.said.clone(),
        Err(error) => format!("NOT written: {error:#}"),
    };
    let mut report = format!(
        "Stambha on {} (partition {}):\n  loader         {} ({})\n  settings       {}\n  \
         boot entry     {}\n  boot log       {}\n",
        target.root.display(),
        target.guid,
        LOADER,
        host::bytes_text(loader.len() as u64),
        settings
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", "),
        entry,
        log.said().unwrap_or_else(|| "as it was".to_owned()),
    );
    // The files are in place either way: a refused entry is reported after
    // them, not instead of them, so the caller knows what is installed and
    // what is left to do.
    if let Err(error) = attached {
        bail!(
            "the loader and its settings are on {}, but the firmware boot entry was not written: \
             {error:#}. The files stay; add the entry by hand, or run `stambha esp remove` to \
             take them back.\n{report}",
            target.root.display()
        );
    }
    report.push_str(
        "\nThis PC now starts Stambha from its own disk. Keep the stick: it holds the macOS \
         installer and the boot bundles an install needs.\n",
    );
    Ok(report)
}

/// Take back what `install` wrote; return a report.
pub(super) fn remove(
    environment: &Environment<'_>,
    esp: &Path,
    action: &super::Action,
    dry_run: bool,
) -> Result<String> {
    let super::Action::EspRemove { boot_entry } = action else {
        bail!("not a removal");
    };
    let target = target(environment.host, &volume_path(esp), false)?;
    let path = target.root.join(RECORD);
    let record: Record = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("{} does not read as a record", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
            "{} holds no Stambha on its EFI partition (no {RECORD}): nothing to remove. \
             `stambha esp install` writes one.",
            target.root.display()
        ),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut removed = Vec::new();
    let mut files = vec![record.loader.clone()];
    files.extend(record.files.iter().cloned());
    files.push(RECORD.to_owned());
    if !dry_run {
        for name in &files {
            let file = target.root.join(name);
            match std::fs::remove_file(&file) {
                Ok(()) => removed.push(name.clone()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot remove {}", file.display()));
                }
            }
        }
        // The folder goes only when nothing else is left in it.
        let folder = target.root.join(MOUNT);
        if std::fs::read_dir(&folder).is_ok_and(|mut entries| entries.next().is_none()) {
            let _ = std::fs::remove_dir(&folder);
        }
    }
    let entry = match (record.entry, *boot_entry) {
        (Some(number), true) if !dry_run => {
            super::esp_boot::detach(number)?;
            format!("removed (Boot{number:04X})")
        }
        (Some(number), true) => format!("would be removed (Boot{number:04X})"),
        (Some(number), false) => format!("kept (Boot{number:04X})"),
        (None, _) => "none was written".to_owned(),
    };
    let files = match dry_run {
        true => format!("would remove {}", files.join(", ")),
        false => format!("removed {}", removed.join(", ")),
    };
    Ok(format!(
        "Stambha on {}:\n  files          {files}\n  boot entry     {entry}\n",
        target.root.display()
    ))
}

/// The EFI partition at `path`, checked to be a mounted FAT32 volume that is
/// the disk's EFI system partition.
fn target(host: &dyn Host, path: &Path, any_partition: bool) -> Result<Target> {
    let volume = host
        .volume(path)
        .with_context(|| format!("cannot read the volume at {}", path.display()))?;
    ensure!(
        matches!(volume.filesystem, FileSystem::Fat),
        "{} is not FAT32. An EFI system partition is FAT32: mount it and name its drive letter \
         or mount point, such as R:.",
        path.display()
    );
    let disk = volume.disk.as_deref().with_context(|| {
        format!(
            "cannot tell which disk {} is on, so cannot check it is an EFI partition",
            path.display()
        )
    })?;
    let disks = host.disks()?;
    let disk = disks
        .iter()
        .find(|d| d.identifier == disk)
        .with_context(|| format!("{disk} is not among this computer's disks"))?;
    let partition = disk
        .partitions
        .iter()
        .find(|p| {
            p.mount
                .as_deref()
                .is_some_and(|mount| same_volume(mount, path))
        })
        .with_context(|| {
            format!(
                "{} is not a partition of {} that setup can name",
                path.display(),
                disk.identifier
            )
        })?;
    // `--any-partition` is for a FAT32 volume that holds Stambha's firmware
    // bundle: the firmware starts a loader from any partition a boot entry
    // names, and one that is not the ESP puts Stambha on a partition of its
    // own, which the boot menu's filter of its own entry then leaves alone.
    if !any_partition {
        ensure!(
            partition.content == "EFI",
            "{} is {}, a partition of {} holding {}. Stambha goes on the disk's EFI system \
             partition, the one the firmware reads. Pass --any-partition to put it on another \
             FAT32 partition, such as one that holds its firmware bundle.",
            path.display(),
            partition.identifier,
            disk.identifier,
            type_text(&partition.content)
        );
    }
    let info = host.partition(&partition.identifier)?;
    Ok(Target {
        root: path.to_owned(),
        partition: partition.identifier.clone(),
        guid: info.guid.clone(),
        free: volume.free_bytes,
    })
}

/// Whether a `loader`-byte loader fits on a partition with `free` bytes free,
/// with the margin an update needs for its own copy of the loader. The
/// loader it replaces is written beside it before the swap
/// ([`efi::write_atomic`]), so that loader's bytes are not counted: a
/// 196 MB EFI partition holding a 52.7 MB loader and 79 MB free cannot take
/// an 88.9 MB one, and can once the 32 MB boot log goes.
fn fits(free: u64, loader: u64) -> bool {
    free >= loader + (4 << 20)
}

/// A volume a user typed, with a bare drive letter given its root. `E:` alone
/// names the volume only through that drive's current directory, which need
/// not exist, so `E:` is not a directory where `E:\` is.
fn volume_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.len() == 2 && text.ends_with(':') {
        true => PathBuf::from(format!("{text}\\")),
        false => path.to_owned(),
    }
}

/// How a partition's type reads in a message: a plain name for the types a
/// PC's disks hold, else the host's own word for it, which Windows gives as
/// the type's GUID.
fn type_text(content: &str) -> String {
    match content.to_ascii_uppercase().as_str() {
        "EFI" | "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "an EFI system partition".to_owned(),
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Microsoft basic data".to_owned(),
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem data".to_owned(),
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS".to_owned(),
        "" => "an unnamed type".to_owned(),
        other => other.to_owned(),
    }
}

/// Whether `a` and `b` name the same mounted volume, ignoring the case and
/// the trailing separator a drive letter takes.
fn same_volume(a: &Path, b: &Path) -> bool {
    let key = |path: &Path| {
        path.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    };
    let (a, b) = (key(a), key(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    match (
        std::fs::canonicalize(a.as_str()),
        std::fs::canonicalize(b.as_str()),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The loader's bytes, which must be the `stela.efi` this `stambha` writes
/// for. A loader of another version is refused with the field that differs,
/// which is what a stick's loader copied here by hand always is.
fn loader(environment: &Environment<'_>, image: Option<&Path>) -> Result<Vec<u8>> {
    let path = match image {
        Some(path) => path.to_owned(),
        None => assets::resolve()?,
    };
    let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(
        bytes.starts_with(b"MZ"),
        "{} is not a UEFI application",
        path.display()
    );
    if let Some(reason) =
        mount_interface::mismatch(environment.interface, mount_interface::find(&bytes))
    {
        bail!(
            "{} is not the stela.efi this stambha installs: {reason}. This is what a stick's own \
             loader looks like when it is copied here by hand: it was built for another stambha. \
             Omit --image to install the loader built into this stambha.",
            path.display()
        );
    }
    Ok(bytes)
}

/// The settings files to write, each with its path on the partition: the
/// `stela.cfg` and, when the stick has them, its startup choices and chosen
/// disk, so the internal loader boots what the stick boots.
fn settings(
    host: &dyn Host,
    from: Option<&Path>,
    options: Option<&str>,
) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let mut files: Vec<(&'static str, Vec<u8>)> = Vec::new();
    match (from, options) {
        (Some(from), _) => {
            let source = super::locate_esp(host, &volume_path(from))?;
            let read = |name: &str| -> Result<Vec<u8>> {
                let path = source.join(name);
                std::fs::read(&path)
                    .with_context(|| format!("cannot read {} from the stick", path.display()))
            };
            files.push((OPTIONS, read(OPTIONS)?));
            for name in [CHOICES, DISK] {
                if source.join(name).is_file() {
                    files.push((name, read(name)?));
                }
            }
        }
        (None, Some(options)) => {
            let line = format!("{}\n", options.trim());
            files.push((OPTIONS, line.into_bytes()));
        }
        (None, None) => bail!(
            "pass --from to copy a working stick's settings, or --options with the stela.cfg line \
             the loader boots (see `stambha status` for the stick's own)."
        ),
    }
    Ok(files)
}

/// What `install` would write, for `--dry-run`.
fn plan(
    target: &Target,
    loader: &[u8],
    settings: &[(&'static str, Vec<u8>)],
    description: &str,
    no_boot_entry: bool,
    first: bool,
) -> String {
    let mut text = format!(
        "Stambha on {} (partition {}):\n  loader         {} ({})\n  settings       {}\n",
        target.root.display(),
        target.guid,
        LOADER,
        host::bytes_text(loader.len() as u64),
        settings
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", "),
    );
    match no_boot_entry {
        true => text.push_str("  boot entry     not written (--no-boot-entry)\n"),
        false => text.push_str(&format!(
            "  boot entry     \"{description}\" naming \\EFI\\stela\\stela.efi, {}\n",
            match first {
                true => "first in the firmware's order",
                false => "after the systems already there",
            }
        )),
    }
    text.push_str("\nDry run: nothing was changed.\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare drive letter is given its root, which is what `is_dir` and the
    /// volume lookup need; every other path is left as typed.
    #[test]
    fn a_bare_drive_letter_is_given_its_root() {
        assert_eq!(volume_path(Path::new("E:")), PathBuf::from("E:\\"));
        assert_eq!(volume_path(Path::new("E:\\")), PathBuf::from("E:\\"));
        assert_eq!(volume_path(Path::new("E:\\EFI")), PathBuf::from("E:\\EFI"));
        assert_eq!(
            volume_path(Path::new("/Volumes/STELA")),
            PathBuf::from("/Volumes/STELA")
        );
    }

    /// A drive letter, its trailing separator and its case name one volume;
    /// two different letters do not.
    #[test]
    fn a_volume_is_named_the_same_with_or_without_its_separator() {
        assert!(same_volume(Path::new("R:"), Path::new("R:\\")));
        assert!(same_volume(Path::new("r:"), Path::new("R:\\")));
        assert!(!same_volume(Path::new("R:"), Path::new("Q:\\")));
        assert!(!same_volume(Path::new(""), Path::new("")));
    }

    /// The options line is written as `stela.cfg` holds it, trimmed and
    /// ended by one newline, whatever spacing the caller typed.
    #[test]
    fn the_options_line_is_written_trimmed_and_newline_ended() {
        let files = settings(&Unused, None, Some("  --system --storage @disk  ")).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, OPTIONS);
        assert_eq!(files[0].1, b"--system --storage @disk\n");
    }

    /// Without a stick and without options there is nothing to boot, and the
    /// command says so instead of writing a loader that starts nothing.
    #[test]
    fn no_settings_names_what_to_pass() {
        let error = settings(&Unused, None, None).unwrap_err().to_string();
        assert!(error.contains("--from"), "{error}");
        assert!(error.contains("--options"), "{error}");
    }

    /// The plan names the loader, the settings and the entry, and says that
    /// nothing was changed.
    #[test]
    fn the_plan_says_what_would_be_written() {
        let target = Target {
            root: PathBuf::from("R:"),
            partition: "disk0s1".to_owned(),
            guid: "6467659F-0EB7-43B9-B9C3-2790B0BD1E75".to_owned(),
            free: 100 << 20,
        };
        let files = settings(&Unused, None, Some("--system")).unwrap();
        let text = plan(&target, b"MZ..", &files, DESCRIPTION, false, false);
        assert!(text.contains("EFI/stela/stela.efi"), "{text}");
        assert!(text.contains("EFI/stela/stela.cfg"), "{text}");
        assert!(
            text.contains("6467659F-0EB7-43B9-B9C3-2790B0BD1E75"),
            "{text}"
        );
        assert!(text.contains("Dry run: nothing was changed."), "{text}");
    }

    /// A partition type reads as a plain name, not as Windows' type GUID.
    #[test]
    fn a_partition_type_reads_as_a_plain_name() {
        assert_eq!(type_text("EFI"), "an EFI system partition");
        assert_eq!(
            type_text("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"),
            "Microsoft basic data"
        );
        assert_eq!(
            type_text("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"),
            "Microsoft basic data"
        );
        assert_eq!(type_text(""), "an unnamed type");
    }

    /// The loader is written beside the one it replaces, so that one's bytes
    /// are not room: an ESP with 79 MB free refuses an 88.9 MB loader and
    /// takes it once the 32 MB boot log frees that much.
    #[test]
    fn a_loader_needs_its_own_room_beside_the_one_it_replaces() {
        assert!(!fits(79 << 20, 88_921_600));
        assert!(fits(111 << 20, 88_921_600));
        // Exactly the loader with no margin for the next update's copy does
        // not fit.
        assert!(!fits(88_921_600, 88_921_600));
    }

    /// No host is asked for anything by these.
    struct Unused;

    impl Host for Unused {
        fn volume(&self, _: &Path) -> Result<host::Volume> {
            bail!("unused")
        }
        fn disks(&self) -> Result<Vec<host::Disk>> {
            bail!("unused")
        }
        fn partition(&self, _: &str) -> Result<host::PartitionInfo> {
            bail!("unused")
        }
        fn serial(&self, _: &str) -> Result<Option<String>> {
            bail!("unused")
        }
        fn read(&self, _: &str, _: u64, _: usize) -> Result<Vec<u8>> {
            bail!("unused")
        }
        fn write(&self, _: &str, _: u64, _: &[u8]) -> Result<()> {
            bail!("unused")
        }
        fn unmount(&self, _: &host::PartitionInfo) -> Result<()> {
            bail!("unused")
        }
        fn mount(&self, _: &str) -> Result<PathBuf> {
            bail!("unused")
        }
        fn cpu(&self) -> Result<host::Cpu> {
            bail!("unused")
        }
    }
}
