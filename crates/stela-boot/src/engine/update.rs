//! The engine's part of a macOS update in place (`--undo-journal`).
//!
//! The journal ([`stela_runtime::pc::undo_journal`]) lives in files of the
//! stick's data partition (`--undo-journal` names it), which `stambha update`
//! makes: [`journal`] joins their clusters into one device. Every
//! boot of a stick that has them first settles an unfinished journal
//! ([`settle`]) before it reads the Mac's disk: an update or trial that did
//! not end is undone, a commit that was cut is finished. An update restore
//! runs with the Mac's area guarded ([`guard`]); the new system's next start
//! is its trial, and it is kept when it shuts down or restarts by itself
//! after [`TRIAL_MILLIS`] ([`guest_stopped`]).
use super::bundle::Bytes;
use crate::output;
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::cell::RefCell;
use stela_drivers::block::{BlockDevice, Runs, Shared};
use stela_runtime::pc::{
    boot_log,
    fat32::Fat32,
    machine_state,
    undo_journal::{self, Outcome, Unsealed},
    update_guard::{self, Plan, Trial, Update},
};

/// The journal's files: `journal-0.bin`, `journal-1.bin` and on, each under
/// FAT32's 4 GiB, in this directory of the stick's data partition.
pub const DIRECTORY: &str = "stambha/update";
pub const MAX_FILES: usize = 16;
/// How long the new system runs before its own shutdown or restart keeps it.
pub const TRIAL_MILLIS: u64 = 60_000;
/// The least journal an update starts with: what one update of a 27.x
/// system is expected to change past free space, with room to spare.
const LEAST_CHUNKS: u64 = (4 << 30) / undo_journal::CHUNK as u64;

type Disk = Box<dyn BlockDevice>;

enum Active {
    Update(Update<Disk, Runs>),
    Trial(Trial<Disk, Runs>, u64),
}

static STICK: output::Global<Option<Shared>> = output::Global(RefCell::new(None));
static ACTIVE: output::Global<Option<Active>> = output::Global(RefCell::new(None));
/// The last start found the new system waiting for its trial.
static TRIAL_NEXT: output::Global<bool> = output::Global(RefCell::new(false));

/// Keep the stick's data partition for the journal.
pub fn keep_stick(partition: Disk) {
    *STICK.0.borrow_mut() = Some(Shared::new(partition));
}

/// The journal's device: its files' clusters, joined in order.
pub fn journal() -> Result<Runs, String> {
    let stick = STICK
        .0
        .borrow()
        .clone()
        .ok_or("the USB stick's data partition is not open")?;
    let block = u64::from(stick.whole().identity().block_size);
    let mut volume = Fat32::open(Bytes::new(Box::new(stick.whole()) as Disk))
        .map_err(|error| format!("the USB stick's volume: {error}"))?;
    let mut runs = Vec::new();
    for index in 0..MAX_FILES {
        let Ok(file) = volume.file(&format!("{DIRECTORY}/journal-{index}.bin")) else {
            break;
        };
        let file_runs = boot_log::file_runs(&file, block, file.bytes)
            .map_err(|error| format!("journal-{index}.bin: {error}"))?;
        runs.extend(file_runs);
    }
    if runs.is_empty() {
        return Err(String::from("the USB stick holds no update journal files"));
    }
    stick
        .runs(runs)
        .map_err(|error| format!("the update journal's files: {error}"))
}

/// Settle the journal before anything reads `disk`, the Mac's whole area.
/// Returns the view to read the boot files through when the new system's
/// trial is next. Stops the boot when it cannot settle: booting a disk with
/// an unfinished journal would change what it would put back.
pub fn settle(disk: Disk) -> Disk {
    let mut disk = disk;
    let opened = || {
        journal().unwrap_or_else(|why| {
            output::fatal(format_args!(
                "{why}. This stick was set up to update macOS: put back the stick the update ran \
                 from, or run `stambha repair` on this one"
            ))
        })
    };
    let outcome = undo_journal::recover(&mut *disk, opened()).unwrap_or_else(|error| {
        output::fatal(format_args!(
            "the unfinished macOS update could not be settled: {error}. Nothing was changed; \
             keep this stick and send its boot log"
        ))
    });
    match outcome {
        Outcome::Nothing => disk,
        Outcome::Restored => {
            output::arguments(format_args!(
                "UPDATE undone: the macOS that was there before the update is back\n"
            ));
            crate::status::info(
                "The macOS update did not finish, so the macOS from before it is back",
            );
            disk
        }
        Outcome::Committed => {
            output::arguments(format_args!("UPDATE kept: the cut commit is finished\n"));
            disk
        }
        Outcome::Trial => {
            let seals = undo_journal::sealed(&mut opened())
                .unwrap_or_else(|error| output::fatal(format_args!("the update journal: {error}")));
            output::arguments(format_args!(
                "UPDATE trial: the new macOS starts for the first time under the journal\n"
            ));
            *TRIAL_NEXT.0.borrow_mut() = true;
            Box::new(Unsealed::new(disk, seals))
        }
    }
}

/// The Mac's area for its guest, `backing`, the whole partition with the
/// machine state in its tail: guarded during an update restore and the new
/// system's trial, as is.
pub fn guard(backing: Disk, update_restore: bool, to: Option<&str>) -> Disk {
    let trial = core::mem::take(&mut *TRIAL_NEXT.0.borrow_mut());
    if !update_restore && !trial {
        return backing;
    }
    let target = journal().unwrap_or_else(|why| output::fatal(format_args!("{why}")));
    if trial {
        // Stambha.app downloads no other update meanwhile: it would fill the
        // journal, and be undone with a trial that ends early.
        crate::host_inventory::text("UpdateTrial", "yes");
        let trial = Trial::resume(backing, target).unwrap_or_else(|error| {
            output::fatal(format_args!("the new macOS's first start: {error}"))
        });
        let device = trial.device();
        *ACTIVE.0.borrow_mut() = Some(Active::Trial(trial, output::now()));
        return Box::new(device);
    }
    let mut backing = backing;
    let mut target = target;
    let bytes = backing.identity().bytes();
    let disk_bytes = machine_state::split(bytes)
        .map(|split| split.namespace_bytes)
        .unwrap_or_else(|error| output::fatal(format_args!("the Mac's area: {error}")));
    let from = update_guard::installed_build(&mut *backing, disk_bytes)
        .unwrap_or_else(|error| output::fatal(format_args!("{error}")));
    let to = to.unwrap_or_else(|| output::fatal("the update's macOS build is not known"));
    crate::status::begin("Measuring the USB stick for the update's undo files");
    let start = output::now();
    let speed = undo_journal::measure(&mut target, bytes, 4, || output::millis_since(start))
        .unwrap_or_else(|error| output::fatal(format_args!("{error}")));
    crate::status::done(&format!("{} MB/s", speed.bytes_per_second / 1_000_000));
    let mut id = [0u8; 16];
    super::bundle::entropy(&mut id).unwrap_or_else(|error| output::fatal(&error));
    let plan = Plan {
        id,
        disk_bytes,
        state_inside: true,
        from: &from,
        to,
        speed,
        chunks: LEAST_CHUNKS,
    };
    let update = Update::begin(backing, target, &plan).unwrap_or_else(|refused| {
        output::fatal(format_args!(
            "macOS was not updated: {refused}. Nothing was changed"
        ))
    });
    output::arguments(format_args!(
        "UPDATE guarded: macOS {from} to {to}, the Mac's containers sealed, the undo journal on \
         the USB stick\n"
    ));
    let device = update.device();
    *ACTIVE.0.borrow_mut() = Some(Active::Update(update));
    Box::new(device)
}

/// The update restore reported success: check what it left, and let the
/// next start be the new system's trial. A refusal leaves the journal for
/// the next start to undo.
pub fn restore_finished() {
    let active = ACTIVE.0.borrow();
    let Some(Active::Update(update)) = active.as_ref() else {
        return;
    };
    match update.finish() {
        Ok(()) => output::arguments(format_args!(
            "UPDATE checked: the user's volumes are all there; the next start is the new macOS's \
             first, and it is kept once it shuts down or restarts by itself\n"
        )),
        Err(refused) => output::arguments(format_args!(
            "UPDATE refused after the restore: {refused}; the next start puts the old macOS back\n"
        )),
    }
}

/// The guest asked to shut down or restart: a trial that ran long enough is
/// kept; a shorter one, like a crash, is undone at the next start.
pub fn guest_stopped() {
    let active = ACTIVE.0.borrow();
    let Some(Active::Trial(trial, since)) = active.as_ref() else {
        return;
    };
    if output::millis_since(*since) < TRIAL_MILLIS {
        output::arguments(format_args!(
            "UPDATE trial ended early; the next start puts the old macOS back\n"
        ));
        return;
    }
    match trial.commit() {
        Ok(()) => output::arguments(format_args!(
            "UPDATE kept: the new macOS is the Mac's now\n"
        )),
        Err(refused) => output::arguments(format_args!(
            "UPDATE not kept yet: {refused}; the next start tries again\n"
        )),
    }
}
