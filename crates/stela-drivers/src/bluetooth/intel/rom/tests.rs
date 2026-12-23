//! A simulated Stone Peak: it keeps the state the patch procedure changes
//! (radio off, manufacturer mode, patch data taken, patch active) and answers
//! from it, so a wrong order shows as a wrong end state and not only as a
//! different list of commands. Its patch files are synthetic.
use super::*;
use crate::firmware::{Catalog, Provenance, Resource};
use alloc::{format, string::ToString, vec};
use core::cell::Cell;
use sha2::{Digest, Sha256};

const VERSION: [u8; 9] = [0x37, 0x08, 0x10, 0x22, 0x50, 0x19, 0x14, 0x0f, 0];
const EXACT: &str = "intel/ibt-hw-37.8.10-fw-22.50.19.14.f.bseq";
const DEFAULT: &str = "intel/ibt-hw-37.8.bseq";
const HARDWARE: &str = "usb:8087:0a2a:0001";
const REVISION: &str = "37:08:10:fw-22-50-19-14-0f";
const SETTINGS: u16 = 0xfc2f;
const DDC: u16 = 0xfc8b;

/// What the chip does wrong, at the command of the file it is told.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    Status(usize),
    Refuse(usize),
    Silence(usize),
    Disconnect(usize),
}

struct Chip {
    radio_off: bool,
    manufacturer: bool,
    loaded: usize,
    patch: u8,
    version: [u8; 9],
    address: [u8; 6],
    fault: Fault,
    /// Commands of the file seen.
    file_commands: usize,
    /// Every command, in order.
    sent: Vec<(u16, Vec<u8>)>,
    events: Vec<Vec<u8>>,
    /// Events a ROM adds before each answer.
    noise: Vec<Vec<u8>>,
    /// Credits given alone, after the completion.
    credits_apart: bool,
    time: Cell<u64>,
    failed: usize,
}

impl Chip {
    fn new() -> Self {
        Self {
            radio_off: true,
            manufacturer: false,
            loaded: 0,
            patch: 0,
            version: VERSION,
            address: [0x10, 0xa7, 0xb8, 0x30, 0x31, 0x32],
            fault: Fault::None,
            file_commands: 0,
            sent: Vec::new(),
            events: Vec::new(),
            noise: Vec::new(),
            credits_apart: false,
            time: Cell::new(0),
            failed: 0,
        }
    }
    fn complete(&mut self, opcode: u16, returned: &[u8]) {
        let credits = u8::from(!self.credits_apart);
        let mut event = vec![0x0e, 3 + returned.len() as u8, credits];
        event.extend_from_slice(&opcode.to_le_bytes());
        event.extend_from_slice(returned);
        self.events.push(event);
        if self.credits_apart {
            self.events.push(vec![0x0e, 3, 1, 0, 0]);
        }
    }
    fn opcodes(&self) -> Vec<u16> {
        self.sent.iter().map(|(opcode, _)| *opcode).collect()
    }
}

impl CommandIo for Chip {
    fn identity(&self) -> Result<TransportIdentity> {
        Ok(TransportIdentity::Usb((0x8087, 0x0a2a, 1)))
    }
    fn now_us(&self) -> u64 {
        self.time.set(self.time.get() + 100_000);
        self.time.get()
    }
    fn submit_command(&mut self, bytes: &[u8]) -> Result<()> {
        let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
        let parameters = &bytes[3..];
        assert_eq!(usize::from(bytes[2]), parameters.len());
        self.sent.push((opcode, parameters.to_vec()));
        self.events.extend(self.noise.iter().cloned());
        assert!(
            !self.radio_off || opcode == RESET,
            "a radio-off chip answers HCI Reset alone"
        );
        if matches!(opcode, PATCH_DATA | SETTINGS | DDC) {
            assert!(self.manufacturer, "{opcode:#06x} outside manufacturer mode");
            let at = self.file_commands;
            self.file_commands += 1;
            match self.fault {
                Fault::Status(n) if n == at => {
                    self.complete(opcode, &[0x12]);
                    return Ok(());
                }
                Fault::Refuse(n) if n == at => {
                    let [low, high] = opcode.to_le_bytes();
                    self.events.push(vec![0x0f, 4, 0x0c, 1, low, high]);
                    return Ok(());
                }
                Fault::Silence(n) if n == at => return Ok(()),
                Fault::Disconnect(n) if n == at => {
                    return Err(Error::Unsupported("the test's disconnect"));
                }
                _ => {}
            }
        }
        match opcode {
            RESET => {
                self.radio_off = false;
                self.complete(opcode, &[0]);
            }
            READ_VERSION => {
                assert!(!self.manufacturer);
                let mut returned = vec![0];
                returned.extend_from_slice(&self.version);
                returned[9] = self.patch;
                self.complete(opcode, &returned);
            }
            MANUFACTURER_MODE => {
                match *parameters {
                    [1, 0] => self.manufacturer = true,
                    [0, how] => {
                        assert!(self.manufacturer);
                        self.manufacturer = false;
                        match how {
                            0 => {}
                            1 => self.loaded = 0,
                            2 => self.patch = if self.loaded > 0 { 0x32 } else { 0 },
                            _ => panic!("unknown way out"),
                        }
                    }
                    _ => panic!("manufacturer mode parameters"),
                }
                self.complete(opcode, &[0]);
            }
            PATCH_DATA => {
                self.loaded += 1;
                self.complete(opcode, &[0]);
            }
            DDC => self.complete(opcode, &[0, 0, 0]),
            SETTINGS => {
                let [low, high] = opcode.to_le_bytes();
                self.events.push(vec![0x0f, 4, 0, 1, low, high]);
                self.events.push(vec![0xff, 2, 0x19, 0]);
            }
            READ_BD_ADDR => {
                assert!(!self.manufacturer);
                let mut returned = vec![0];
                returned.extend_from_slice(&self.address);
                self.complete(opcode, &returned);
            }
            other => panic!("a command Linux does not send: {other:#06x}"),
        }
        Ok(())
    }
    fn events(&mut self) -> Result<Vec<Vec<u8>>> {
        Ok(core::mem::take(&mut self.events))
    }
    fn intel_mode(&mut self, _: bool) -> Result<()> {
        panic!("a ROM has no boot loader framing")
    }
    fn finish_boot(&mut self) -> Result<()> {
        panic!("a ROM has no boot to finish")
    }
    fn fail(&mut self, cause: Error) -> Error {
        self.failed += 1;
        cause
    }
}

fn record(file: &mut Vec<u8>, opcode: u16, parameters: &[u8], events: &[&[u8]]) {
    file.push(COMMAND);
    file.extend_from_slice(&opcode.to_le_bytes());
    file.push(parameters.len() as u8);
    file.extend_from_slice(parameters);
    for event in events {
        file.push(EVENT);
        file.extend_from_slice(event);
    }
}
/// Patch data, then settings answered by a Command Status and a vendor
/// event, then a DDC: every kind of answer the four real files hold.
fn patch_file() -> Vec<u8> {
    let mut file = Vec::new();
    for n in 0..3u8 {
        let answer = [0x0e, 4, 1, 0x8e, 0xfc, 0];
        record(&mut file, PATCH_DATA, &[n; 250], &[&answer]);
    }
    settings(&mut file);
    let answer = [0x0e, 6, 1, 0x8b, 0xfc, 0, 0, 0];
    record(&mut file, DDC, &[4, 0x29, 1, 1, 0], &[&answer]);
    file
}
fn settings(file: &mut Vec<u8>) {
    record(
        file,
        SETTINGS,
        &[0; 80],
        &[&[0x0f, 4, 0, 1, 0x2f, 0xfc], &[0xff, 2, 0x19, 0]],
    );
}
fn settings_file() -> Vec<u8> {
    let mut file = Vec::new();
    settings(&mut file);
    file
}
fn catalog(files: &[(&str, Vec<u8>)]) -> Catalog {
    Catalog::from_handoff(
        files
            .iter()
            .map(|(name, bytes)| Resource {
                name,
                target: Target {
                    driver: "intel-bluetooth-usb-rom",
                    hardware: HARDWARE,
                    revision: REVISION,
                    board: None,
                },
                provenance: Provenance {
                    source: "Stela synthetic protocol model",
                    revision: "1",
                    member: "synthetic/intel-rom",
                    license: "MIT",
                },
                expected_length: bytes.len(),
                expected_sha256: Sha256::digest(bytes).into(),
                bytes: bytes.clone(),
            })
            .collect(),
    )
    .unwrap()
}
const ON: PlatformInputs = PlatformInputs {
    dsbr: DsbrInput::Unavailable,
    legacy_rom: true,
};
#[expect(
    clippy::result_large_err,
    reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
)]
fn set_up(chip: &mut Chip, catalog: &Catalog) -> Result<OwnedReport> {
    initialize_with_platform(chip, catalog, ON).map(Into::into)
}
fn patch_of(report: &OwnedReport) -> RomPatch {
    match &report.evidence {
        OwnedFirmwareEvidence::Rom { patch, .. } => *patch,
        other => panic!("{other:?}"),
    }
}

/// The whole procedure, command for command as `btintel_setup_combined` and
/// `btintel_legacy_rom_setup` send it, but for 0xfc52 at its end.
#[test]
fn a_patch_is_loaded_and_activated_in_linuxs_order() {
    let mut chip = Chip::new();
    let files = catalog(&[(EXACT, patch_file()), (DEFAULT, settings_file())]);
    let report = set_up(&mut chip, &files).unwrap();
    let mut expected = vec![
        (RESET, vec![]),
        (READ_VERSION, vec![0xff]),
        (MANUFACTURER_MODE, vec![1, 0]),
    ];
    expected.extend((0..3u8).map(|n| (PATCH_DATA, vec![n; 250])));
    expected.extend([
        (SETTINGS, vec![0; 80]),
        (DDC, vec![4, 0x29, 1, 1, 0]),
        (MANUFACTURER_MODE, vec![0, 2]),
        (READ_VERSION, vec![]),
        (READ_BD_ADDR, vec![]),
    ]);
    assert_eq!(chip.sent, expected);
    assert!(!chip.manufacturer && chip.failed == 0);
    assert_eq!(
        patch_of(&report),
        RomPatch {
            outcome: RomOutcome::Activated { commands: 5 },
            before: 0,
            after: 0x32,
        }
    );
    assert!(report.after.is_operational());
    assert_eq!(report.address, chip.address);
    let line = report.rom_line().unwrap();
    assert_eq!(
        line,
        format!(
            "hw 37.8.10 fw 22.50.19.14.f patch 00; file {EXACT}; patch 00 -> 32, activated \
             after 5 commands; address 32:31:30:..:..:10"
        )
    );
}

/// A restart without a power cut, or Windows before, leaves the patch in.
#[test]
fn a_patched_rom_is_sent_nothing_more() {
    let mut chip = Chip::new();
    chip.patch = 0x2a;
    let report = set_up(&mut chip, &catalog(&[(EXACT, patch_file())])).unwrap();
    assert_eq!(
        chip.opcodes(),
        [RESET, READ_VERSION, READ_VERSION, READ_BD_ADDR]
    );
    assert_eq!(patch_of(&report).outcome, RomOutcome::AlreadyPatched);
    assert_eq!(patch_of(&report).after, 0x2a);
}

#[test]
fn the_default_file_stands_in_and_leaves_with_no_reset() {
    let mut chip = Chip::new();
    let report = set_up(&mut chip, &catalog(&[(DEFAULT, settings_file())])).unwrap();
    assert_eq!(
        patch_of(&report).outcome,
        RomOutcome::Configured { commands: 1 }
    );
    assert_eq!(chip.sent[4], (MANUFACTURER_MODE, vec![0, 0]));
    assert!(report.rom_line().unwrap().contains(DEFAULT));
}

#[test]
fn a_rom_with_no_file_runs_as_it_is() {
    let mut chip = Chip::new();
    let report = set_up(&mut chip, &catalog(&[])).unwrap();
    assert_eq!(patch_of(&report).outcome, RomOutcome::NoFile);
    assert!(!chip.opcodes().contains(&MANUFACTURER_MODE));
}

/// Each way a command can fail, at each command: manufacturer mode is left
/// with the patch dropped, nothing of the file follows, and the controller
/// still comes up on its ROM.
#[test]
fn a_failed_command_drops_the_patch_and_the_rom_still_runs() {
    for at in 0..5 {
        for (fault, failed) in [
            (Fault::Status(at), None),
            (Fault::Refuse(at), Some(PatchFailure::Refused(0x0c))),
            (Fault::Silence(at), Some(PatchFailure::NoAnswer)),
        ] {
            let mut chip = Chip::new();
            chip.fault = fault;
            let report = set_up(&mut chip, &catalog(&[(EXACT, patch_file())])).unwrap();
            let RomOutcome::Deactivated {
                at: stopped,
                commands: 5,
                failure,
                ..
            } = patch_of(&report).outcome
            else {
                panic!("{:?}", patch_of(&report));
            };
            assert_eq!(stopped, at);
            if let Some(expected) = failed {
                assert_eq!(failure, expected);
            }
            assert_eq!(chip.file_commands, at + 1);
            assert_eq!(chip.sent[4 + at], (MANUFACTURER_MODE, vec![0, 1]));
            assert_eq!(chip.opcodes()[5 + at..], [READ_VERSION, READ_BD_ADDR]);
            assert!(!chip.manufacturer);
            assert_eq!((chip.patch, chip.failed), (0, 0));
        }
    }
}

/// A transport that fails ends the setup and closes the controller.
#[test]
fn a_lost_controller_is_an_error_and_is_closed() {
    let mut chip = Chip::new();
    chip.fault = Fault::Disconnect(1);
    assert!(set_up(&mut chip, &catalog(&[(EXACT, patch_file())])).is_err());
    assert_eq!(chip.failed, 1);
    assert_eq!(chip.opcodes().last(), Some(&PATCH_DATA));
}

/// Events of its own and credits given apart change nothing.
#[test]
fn unrelated_events_and_late_credits_are_taken() {
    let mut chip = Chip::new();
    chip.noise = vec![vec![0x10, 1, 0], vec![0x3e, 2, 1, 2]];
    chip.credits_apart = true;
    let mut file = patch_file();
    // This chip gives no credit in a completion, so its file says so too.
    for at in 0..file.len() - 6 {
        if file[at..at + 2] == [EVENT, 0x0e] {
            file[at + 3] = 0;
        }
    }
    let report = set_up(&mut chip, &catalog(&[(EXACT, file)])).unwrap();
    assert_eq!(
        patch_of(&report).outcome,
        RomOutcome::Activated { commands: 5 }
    );
}

/// A damaged file is refused whole: the controller never enters
/// manufacturer mode.
#[test]
fn a_cut_file_is_refused_before_the_controller_changes_mode() {
    let file = patch_file();
    let ends: Vec<usize> = {
        // The ends that leave whole records, which no length can tell apart.
        let mut ends = Vec::new();
        let mut at = 0;
        while at < file.len() {
            at += if file[at] == COMMAND {
                4 + usize::from(file[at + 3])
            } else {
                3 + usize::from(file[at + 2])
            };
            if file.get(at).is_none_or(|kind| *kind == COMMAND)
                || file[at - 6..at] == [0x0f, 4, 0, 1, 0x2f, 0xfc]
            {
                ends.push(at);
            }
        }
        ends
    };
    for end in 0..=file.len() {
        assert_eq!(
            parse(&file[..end]).is_ok(),
            ends.contains(&end),
            "cut at {end}"
        );
    }
    assert_eq!(parse(&file).unwrap().len(), 5);
    let mut chip = Chip::new();
    let cut = file[..file.len() - 1].to_vec();
    assert!(matches!(
        set_up(&mut chip, &catalog(&[(EXACT, cut)])),
        Err(Error::FirmwareFormat(_))
    ));
    assert_eq!(chip.opcodes(), [RESET, READ_VERSION]);
    assert_eq!(chip.failed, 1);
}

/// Another chip behind the same USB ID is refused, its version said in full.
#[test]
fn another_version_is_refused_and_named() {
    for (at, value, text) in [
        (0, 0x38, "hw 38.8.10 fw 22.50.19.14.f patch 00"),
        (1, 0x07, "hw 37.7.10 fw 22.50.19.14.f patch 00"),
    ] {
        let mut chip = Chip::new();
        chip.version[at] = value;
        let error = set_up(&mut chip, &catalog(&[(EXACT, patch_file())])).unwrap_err();
        assert!(error.to_string().contains(text), "{error}");
        assert_eq!(chip.opcodes(), [RESET, READ_VERSION]);
    }
}

/// Intel's shared default address would make two controllers one.
#[test]
fn the_default_address_is_refused() {
    let mut chip = Chip::new();
    chip.address = [0, 0x8b, 0x9e, 0x19, 0x03, 0];
    assert!(set_up(&mut chip, &catalog(&[(EXACT, patch_file())])).is_err());
}

#[test]
fn without_the_option_no_command_is_sent() {
    let mut chip = Chip::new();
    let files = catalog(&[(EXACT, patch_file())]);
    assert!(initialize(&mut chip, &files).is_err());
    assert!(chip.sent.is_empty());
}
