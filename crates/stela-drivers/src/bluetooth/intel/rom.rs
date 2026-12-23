// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2015 Intel Corporation
//! Legacy ROM controllers: the Bluetooth of the Wireless 3165 and 7265
//! (8087:0a2a, Stone Peak), adapted from `btintel_legacy_rom_setup`,
//! `btintel_legacy_rom_patching` and `btintel_setup_combined` of the pinned
//! Linux btintel.c. Off unless the boot asks for it ([`ENABLED`]).
//!
//! These have no boot loader and no secure send. Their ROM runs as it is, and
//! a `.bseq` file, a list of vendor commands each followed by the events it
//! must be answered with, patches it in manufacturer mode:
//!
//! 1. HCI Reset, the only way out of the radio-off state another system's
//!    shutdown may have left (`INTEL_BROKEN_SHUTDOWN_LED`);
//! 2. the version: a patch number other than 0 is a ROM already patched,
//!    which a restart without a power cut keeps, and nothing is sent;
//! 3. the file named after that version, else the variant's default one; with
//!    neither, the ROM runs unpatched;
//! 4. manufacturer mode, each command, and each answer compared whole with the
//!    last event the file gives;
//! 5. out of manufacturer mode: with a reset that activates the patch when
//!    the file held patch data, with none when it held settings alone, and
//!    with a reset that drops the patch after any failure. As on Linux, the
//!    controller then runs its ROM unpatched.
//!
//! Unlike Linux, the whole file is read before the controller leaves its
//! normal mode, so a damaged one is refused with nothing sent. Linux's last
//! command, 0xfc52, asks for vendor events only its own diagnostics read; the
//! other Intel setups here leave it out too.
use super::*;
use crate::firmware::{ErrorKind, Target};
use core::sync::atomic::{AtomicBool, Ordering};

/// `--intel-bluetooth-rom`: set up the legacy ROM controllers. The boot sets
/// it once from its options, before any device starts.
pub static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether `--intel-bluetooth-rom` was given ([`ENABLED`]).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

const RESET: u16 = 0x0c03;
const MANUFACTURER_MODE: u16 = 0xfc11;
const PATCH_DATA: u16 = 0xfc8e;
const ENTER: [u8; 2] = [1, 0];
/// Leave manufacturer mode with no reset.
const LEAVE: [u8; 2] = [0, 0];
/// Leave it with a reset that drops the patch.
const LEAVE_DEACTIVATED: [u8; 2] = [0, 1];
/// Leave it with a reset that activates the patch.
const LEAVE_ACTIVATED: [u8; 2] = [0, 2];
/// A file's record types.
const COMMAND: u8 = 1;
const EVENT: u8 = 2;
/// The shortest record pair: a command and an event with no parameter.
const MINIMUM_BYTES: usize = 4 + 3;
const MAXIMUM_BYTES: usize = 256 * 1024;

/// One command of a `.bseq` file and the last event it must be answered with.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PatchCommand<'a> {
    pub opcode: u16,
    pub parameters: &'a [u8],
    pub event: u8,
    pub answer: &'a [u8],
}

/// Every command of a `.bseq` file, or the first thing wrong with it.
#[expect(
    clippy::result_large_err,
    reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
)]
pub(super) fn parse(bytes: &[u8]) -> Result<Vec<PatchCommand<'_>>> {
    if !(MINIMUM_BYTES..=MAXIMUM_BYTES).contains(&bytes.len()) {
        return Err(Error::FirmwareFormat("ROM patch size"));
    }
    let mut commands = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let [COMMAND, low, high, length, tail @ ..] = rest else {
            return Err(Error::FirmwareFormat("ROM patch command header"));
        };
        let (parameters, mut tail) = tail
            .split_at_checked(usize::from(*length))
            .ok_or(Error::FirmwareFormat("ROM patch command length"))?;
        let mut last = None;
        while let [EVENT, event, length, after @ ..] = tail {
            let (answer, after) = after
                .split_at_checked(usize::from(*length))
                .ok_or(Error::FirmwareFormat("ROM patch event length"))?;
            last = Some((*event, answer));
            tail = after;
        }
        let (event, answer) =
            last.ok_or(Error::FirmwareFormat("ROM patch command without an event"))?;
        commands.push(PatchCommand {
            opcode: u16::from_le_bytes([*low, *high]),
            parameters,
            event,
            answer,
        });
        rest = tail;
    }
    Ok(commands)
}

/// How the ROM's setup ended. Every one of them leaves a controller that
/// runs, patched or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RomOutcome {
    /// It already held a patch, which nothing replaced.
    AlreadyPatched,
    /// The boot has no file for it.
    NoFile,
    /// Every command was answered as the file says and the patch activated.
    Activated { commands: usize },
    /// The file held settings alone, all taken.
    Configured { commands: usize },
    /// Command `at` (from 0) of `commands` was not answered as the file
    /// says: the patch was dropped.
    Deactivated {
        at: usize,
        commands: usize,
        opcode: u16,
        failure: PatchFailure,
    },
}

/// Why a patch command counts as failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchFailure {
    /// The event came, with other bytes than the file's.
    Answer {
        expected_bytes: usize,
        bytes: usize,
        /// A Command Complete's status.
        status: Option<u8>,
    },
    /// A Command Status refused it.
    Refused(u8),
    /// No answer in time.
    NoAnswer,
    /// An answer that is not one to this command.
    Protocol(&'static str),
}

/// What the setup saw, for the boot log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RomPatch {
    pub outcome: RomOutcome,
    /// The patch number the version gave before and after.
    pub before: u8,
    pub after: u8,
}

impl fmt::Display for RomPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "patch {:02x} -> {:02x}, ", self.before, self.after)?;
        match self.outcome {
            RomOutcome::AlreadyPatched => f.write_str("already patched, nothing sent"),
            RomOutcome::NoFile => f.write_str("no patch file, its ROM runs as it is"),
            RomOutcome::Activated { commands } => {
                write!(f, "activated after {commands} commands")
            }
            RomOutcome::Configured { commands } => {
                write!(f, "settings alone, {commands} commands")
            }
            RomOutcome::Deactivated {
                at,
                commands,
                opcode,
                failure,
            } => write!(
                f,
                "dropped at command {} of {commands} ({opcode:#06x}): {failure:?}; its ROM runs \
                 as it is",
                at + 1
            ),
        }
    }
}

impl<B: CommandIo> Engine<'_, B> {
    /// The whole setup of a legacy ROM controller.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn run_rom<'p>(&mut self, provider: &'p dyn Provider) -> Result<Report<'p>> {
        self.rom_command(RESET, &[])?;
        let before = self.rom_version(&[0xff])?;
        let (firmware, outcome) = if before.firmware_patch != 0 {
            (None, RomOutcome::AlreadyPatched)
        } else {
            match rom_file(provider, &before)? {
                None => (None, RomOutcome::NoFile),
                Some(image) => {
                    let commands = parse(image.bytes())?;
                    (Some(image), self.patch(&commands)?)
                }
            }
        };
        let after = self.rom_version(&[])?;
        if !before.same_hardware(&after) {
            return Err(Error::Protocol("identity changed over the ROM patch"));
        }
        let address = self.rom_command(READ_BD_ADDR, &[])?;
        let address: [u8; 6] = address
            .get(1..)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(Error::Protocol("Read BD_ADDR length"))?;
        identity::valid_address(address)?;
        let patch = RomPatch {
            outcome,
            before: before.firmware_patch,
            after: after.firmware_patch,
        };
        Ok(Report {
            before: ControllerIdentity::Legacy(before),
            after: ControllerIdentity::Legacy(after),
            evidence: FirmwareEvidence::Rom { firmware, patch },
            boot_notification: None,
            address,
            dsbr: DsbrReport::new(self.dsbr),
            stages: Vec::new(),
        })
    }

    /// Send a file's commands in manufacturer mode, and always leave it. An
    /// error is one that leaves the controller's mode unknown: a transport
    /// that failed, or no answer to entering or leaving.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn patch(&mut self, commands: &[PatchCommand<'_>]) -> Result<RomOutcome> {
        self.rom_command(MANUFACTURER_MODE, &ENTER)?;
        for (at, command) in commands.iter().enumerate() {
            let failure = match self.exchange(command.opcode, command.parameters, command.event) {
                Ok(answer) if answer == command.answer => continue,
                Ok(answer) => PatchFailure::Answer {
                    expected_bytes: command.answer.len(),
                    bytes: answer.len(),
                    status: (command.event == command::COMMAND_COMPLETE)
                        .then(|| answer.get(3).copied())
                        .flatten(),
                },
                Err(Error::Controller { status, .. }) => PatchFailure::Refused(status),
                Err(Error::Timeout(_)) => PatchFailure::NoAnswer,
                Err(Error::Protocol(why)) => PatchFailure::Protocol(why),
                Err(error) => return Err(error),
            };
            // Linux gives a command that timed out its credit back
            // (`hci_cmd_timeout`), so the way out can still be sent.
            self.credits = self.credits.max(1);
            self.rom_command(MANUFACTURER_MODE, &LEAVE_DEACTIVATED)?;
            return Ok(RomOutcome::Deactivated {
                at,
                commands: commands.len(),
                opcode: command.opcode,
                failure,
            });
        }
        let patched = commands.iter().any(|command| command.opcode == PATCH_DATA);
        let commands = commands.len();
        Ok(if patched {
            self.rom_command(MANUFACTURER_MODE, &LEAVE_ACTIVATED)?;
            RomOutcome::Activated { commands }
        } else {
            self.rom_command(MANUFACTURER_MODE, &LEAVE)?;
            RomOutcome::Configured { commands }
        })
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn rom_version(&mut self, parameters: &[u8]) -> Result<Identity> {
        let payload = self.rom_command(READ_VERSION, parameters)?;
        let identity = Identity::parse_rom(self.hci.identity()?.usb()?, &payload)?;
        self.hci
            .validate_identity(&ControllerIdentity::Legacy(identity.clone()))?;
        Ok(identity)
    }

    /// A command answered by its Command Complete with success: its return
    /// parameters, from the status.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn rom_command(&mut self, opcode: u16, parameters: &[u8]) -> Result<Vec<u8>> {
        let mut answer = self.exchange(opcode, parameters, command::COMMAND_COMPLETE)?;
        // `command::response` took no completion without a status.
        let returned = answer.split_off(3);
        match returned[0] {
            0 => Ok(returned),
            status => Err(Error::Controller { opcode, status }),
        }
    }

    /// Send a command and return the parameters of the event `last` that ends
    /// it, as Linux `__hci_cmd_sync_ev` does: a Command Status before it only
    /// refuses the command or gives credits, and an event of another kind,
    /// which a ROM may send at any time, is passed over.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn exchange(&mut self, opcode: u16, parameters: &[u8], last: u8) -> Result<Vec<u8>> {
        let deadline = self.now().saturating_add(COMMAND_US);
        let mut sent = false;
        loop {
            if !sent && self.credits > 0 {
                self.submit(opcode, parameters)?;
                self.credits -= 1;
                sent = true;
            }
            // Every event read counts, the ones after the answer too: a
            // credit lost here would stall the next command.
            let mut answer = None;
            for event in self.hci.events()? {
                if event.len() < 2 || event.len() != 2 + usize::from(event[1]) {
                    return Err(Error::Protocol("malformed event"));
                }
                match command::response(&event, opcode).map_err(Error::Protocol)? {
                    Response::Credits(credits) => self.credits = credits,
                    Response::Complete { .. } | Response::Status { .. } if !sent => {
                        return Err(Error::Protocol("command event before its command"));
                    }
                    Response::Complete { credits, .. } => {
                        self.credits = credits;
                        if last != command::COMMAND_COMPLETE {
                            return Err(Error::Protocol("completion in place of another event"));
                        }
                        answer = Some(event[2..].to_vec());
                    }
                    Response::Status { credits, status } => {
                        self.credits = credits;
                        if status != 0 {
                            return Err(Error::Controller { opcode, status });
                        }
                        if last == command::COMMAND_STATUS {
                            answer = Some(event[2..].to_vec());
                        }
                    }
                    Response::Other if sent && event[0] == last && answer.is_none() => {
                        answer = Some(event[2..].to_vec());
                    }
                    Response::Other => {}
                }
            }
            if let Some(answer) = answer {
                return Ok(answer);
            }
            if self.now() >= deadline {
                return Err(Error::Timeout(if sent {
                    "command completion"
                } else {
                    "HCI command credits"
                }));
            }
            crate::waiting();
            core::hint::spin_loop();
        }
    }
}

/// The file for the ROM `identity` names: its own, else its variant's
/// default. None when the boot has neither; any other fault is an error.
#[expect(
    clippy::result_large_err,
    reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
)]
fn rom_file<'p>(provider: &'p dyn Provider, identity: &Identity) -> Result<Option<Image<'p>>> {
    let hardware = identity.hardware_label();
    let revision = identity.rom_revision_label();
    for name in [identity.rom_filename(), identity.rom_default_filename()] {
        match provider.load(Requirement {
            name: &name,
            target: Target {
                driver: "intel-bluetooth-usb-rom",
                hardware: &hardware,
                revision: &revision,
                board: None,
            },
            minimum_bytes: MINIMUM_BYTES,
        }) {
            Ok(image) => return Ok(Some(image)),
            Err(error) if matches!(error.kind, ErrorKind::Missing | ErrorKind::WrongTarget) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
