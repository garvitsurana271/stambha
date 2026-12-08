//! An HD Audio controller firmware left powered down or not decoding is
//! brought to D0 with memory decode on before its cold preflight, as Linux
//! `pci_enable_device` does, with Bus Master left as it was.
use super::*;
use crate::bus::pci::{Address, ConfigError, ConfigSpace, Function, power, regs};
use alloc::boxed::Box;

const PM: u16 = 0x50;

struct Config {
    words: Box<[u32; 64]>,
}

impl ConfigSpace for Config {
    fn read8(&self, offset: u16) -> Result<u8, ConfigError> {
        Ok((self.read32(offset & !3)? >> (8 * (offset & 3))) as u8)
    }
    fn read16(&self, offset: u16) -> Result<u16, ConfigError> {
        Ok((self.read32(offset & !3)? >> (8 * (offset & 3))) as u16)
    }
    fn write8(&mut self, offset: u16, value: u8) -> Result<(), ConfigError> {
        let shift = 8 * (offset & 3);
        let word = self.read32(offset & !3)?;
        self.write32(
            offset & !3,
            (word & !(0xff << shift)) | (u32::from(value) << shift),
        )
    }
    fn write16(&mut self, offset: u16, value: u16) -> Result<(), ConfigError> {
        let shift = 8 * (offset & 3);
        let word = self.read32(offset & !3)?;
        self.write32(
            offset & !3,
            (word & !(0xffff << shift)) | (u32::from(value) << shift),
        )
    }
    fn read32(&self, offset: u16) -> Result<u32, ConfigError> {
        Ok(self.words[usize::from(offset / 4)])
    }
    fn write32(&mut self, offset: u16, value: u32) -> Result<(), ConfigError> {
        self.words[usize::from(offset / 4)] = value;
        Ok(())
    }
}

struct Waits;
// SAFETY: a host test's software timer; no device depends on real time.
unsafe impl power::Timer for Waits {
    fn check(&self) -> Result<(), power::Error> {
        Ok(())
    }
    fn wait_us(&self, _: u64) -> Result<(), power::Error> {
        Ok(())
    }
}

/// AMD's 1022:15e3 with its power management capability, in `state` with
/// Command `command`.
fn controller(state: u32, command: u16) -> Function<Config> {
    let mut words = [0; 64];
    words[0] = 0x15e3_1022;
    words[1] = 0x0010_0000 | u32::from(command);
    words[2] = 0x0403_0000;
    words[4] = 0xfe80_0000;
    words[0x34 / 4] = u32::from(PM);
    words[usize::from(PM / 4)] = 0x0003_0001; // PM, version 3, end of list
    words[usize::from(PM / 4) + 1] = state | 1 << 3; // No_Soft_Reset
    Function::new(
        Address {
            segment: 0,
            bus: 0xc1,
            device: 0,
            function: 6,
        },
        Config {
            words: Box::new(words),
        },
    )
    .unwrap()
}

#[test]
fn a_controller_left_in_d3hot_without_decode_reaches_d0_decoding() {
    let mut function = controller(3, 0);
    enable_memory(&mut function, &Waits).unwrap();
    let config = function.config();
    assert_eq!(config.read16(PM + 4).unwrap() & 3, 0);
    let command = config.read16(regs::COMMAND).unwrap();
    assert_ne!(command & regs::COMMAND_MEMORY, 0);
    // Bus Master stays off until the cold stage has stopped old engines.
    assert_eq!(command & regs::COMMAND_MASTER, 0);
}

#[test]
fn a_decoding_controller_in_d0_is_left_as_it_is() {
    let command = regs::COMMAND_MEMORY | regs::COMMAND_INTX_DISABLE;
    let mut function = controller(0, command);
    enable_memory(&mut function, &Waits).unwrap();
    assert_eq!(function.config().read16(regs::COMMAND).unwrap(), command);
}

#[test]
fn a_controller_that_does_not_answer_is_refused() {
    let mut function = controller(0, 0);
    function.config().words[1] = u32::MAX;
    assert!(enable_memory(&mut function, &Waits).is_err());
}

/// [`controller`] with an MSI capability after power management, its
/// Message Control `msi`.
fn with_msi(command: u16, msi: u16) -> Function<Config> {
    let mut function = controller(0, command);
    let words = &mut function.config().words;
    words[usize::from(PM / 4)] = 0x0003_6001; // PM, next 60h
    words[0x60 / 4] = (u32::from(msi) << 16) | 5; // MSI, end of list
    function
}

#[test]
fn a_function_that_could_still_interrupt_is_refused_before_bind() {
    let off = regs::COMMAND_MEMORY | regs::COMMAND_INTX_DISABLE;
    assert_eq!(
        lifetime::interrupts_off(with_msi(off, 0x80).config()),
        Ok(())
    );
    for (command, msi) in [
        // INTx not disabled.
        (regs::COMMAND_MEMORY, 0x80),
        // Bus Master on: an MSI write could leave.
        (off | regs::COMMAND_MASTER, 0x80),
        // MSI enabled.
        (off, 0x81),
        // A function that stopped answering.
        (u16::MAX, 0x80),
    ] {
        let mut function = with_msi(command, msi);
        assert_eq!(
            lifetime::interrupts_off(function.config()),
            Err(RetirementError::InterruptsLive {
                command,
                msi: Some(msi),
                msix: None,
            }),
            "{command:#x} {msi:#x}"
        );
    }
}

fn alc256(sense: Option<bool>, speaker: Option<u8>) -> CodecSetup {
    CodecSetup::Alc256(hda::RealtekAlc256Report {
        common: hda::RealtekCommonReport {
            codec_id: 0x10ec_0256,
            revision_id: 0x10_0002,
            subsystem_id: 0x1043_11c4,
            coefficients: alloc::vec::Vec::new(),
        },
        headphone_pin: 0x21,
        headphone_sense: sense.map(|present| hda::PinSense {
            raw: if present { 1 << 31 } else { 0 },
            present,
            impedance_code: None,
        }),
        speaker_pin: speaker,
        eapd_pins: alloc::vec![0x14],
    })
}

#[test]
fn an_alc256_laptop_plays_on_its_speaker_unless_headphones_are_in() {
    let pins = hda::OutputPins {
        headphone: Some(0x21),
        speaker: Some(0x14),
        line: None,
    };
    let never = |_| panic!("an ALC256's jack was sensed at its init");
    assert_eq!(
        output_order(pins, &alc256(Some(false), Some(0x14)), never),
        [(OutputRole::Speaker, 0x14), (OutputRole::Headphone, 0x21)]
    );
    assert_eq!(
        output_order(pins, &alc256(None, Some(0x14)), never),
        [(OutputRole::Speaker, 0x14), (OutputRole::Headphone, 0x21)]
    );
    assert_eq!(
        output_order(pins, &alc256(Some(true), Some(0x14)), never),
        [(OutputRole::Headphone, 0x21), (OutputRole::Speaker, 0x14)]
    );
}

#[test]
fn a_desktop_plays_on_its_line_out_and_a_plugged_headphone_first() {
    let pins = hda::OutputPins {
        headphone: Some(0x1b),
        speaker: None,
        line: Some(0x14),
    };
    assert_eq!(
        output_order(pins, &CodecSetup::Standard, |_| false),
        [(OutputRole::LineOut, 0x14), (OutputRole::Headphone, 0x1b)]
    );
    assert_eq!(
        output_order(pins, &CodecSetup::Standard, |pin| pin == 0x1b),
        [(OutputRole::Headphone, 0x1b), (OutputRole::LineOut, 0x14)]
    );
    // An HDMI codec names no analog pin.
    assert!(output_order(hda::OutputPins::default(), &CodecSetup::Standard, |_| true).is_empty());
}

#[test]
fn without_an_observer_asking_no_hd_audio_controller_is_bound() {
    use crate::probe::Observer;
    // `--audio` off: `attach` gets no original users and refuses
    // (`OriginalUsersUnavailable`) after stopping the inherited engines.
    assert!(!crate::probe::Unobserved.host_audio());
}

/// An Intel controller found in a DSP class runs as plain HD Audio, and the
/// log says so once, naming the class and what only the DSP reaches; one
/// whose link holds no analog codec says its speakers need the DSP.
#[test]
fn a_dsp_class_controller_says_what_it_runs_as_and_what_it_loses() {
    assert_eq!(
        dsp_mode_line("0000:00:1f.3", [0x04, 0x01, 0x00]),
        "HOST HD AUDIO 0000:00:1f.3: Intel audio in DSP mode (class 040100), run as plain HD \
         Audio as Linux runs it without SoundWire: the codec on the HD Audio link plays the \
         speakers and the headphone jack; the digital microphones, if the PC has them, need the \
         DSP and are not available\n"
    );
    assert!(dsp_mode_line("0000:00:1f.3", [0x04, 0x03, 0x80]).contains("(class 040380)"));
    assert_eq!(
        dsp_no_output_line("0000:00:1f.3"),
        "HOST HD AUDIO 0000:00:1f.3: no analog codec answers on this DSP-mode controller's HD \
         Audio link, so its speakers are on SoundWire or I2S, which need the DSP: no sound from \
         it\n"
    );
}
