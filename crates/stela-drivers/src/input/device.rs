// SPDX-License-Identifier: GPL-2.0-only
//! One host keyboard or pointer, whatever its transport: probe returns them
//! in one list and each is polled the same way for [`Input`] changes and sent
//! the guest's lock-key LEDs.
use super::{Input, hid_i2c, ish, ps2, spi_hid, touchpad, virtio::VirtioInput};
use crate::{Clock, block::BlockError, bus::i2c::Bus, usb::hid::UsbInput};
use alloc::boxed::Box;
use alloc::{format, string::String, vec::Vec};

/// A host keyboard or pointer.
pub enum InputDevice {
    Virtio(Box<VirtioInput>),
    Usb(Box<UsbInput>),
    /// A boot keyboard or mouse on an EHCI controller.
    Ehci(Box<crate::usb::ehci::input::BootInput>),
    /// The i8042 controller, for both of its ports, shared with the SMBus
    /// companion of its mouse port's touchpad.
    Ps2(ps2::Shared),
    I2cHid(Box<I2cHid>),
    /// An ELAN or Cypress touchpad, read as a mouse.
    Touchpad(Box<touchpad::TouchpadInput>),
    /// An Intel ISH with a keyboard or pointer client.
    Ish(Box<ish::IshInput>),
    /// An Apple SPI keyboard/trackpad on LPSS SPI functions.
    SpiHid(Box<spi_hid::Driver>),
}

/// What [`InputDevice::ps2_counters`] reports of an i8042.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Ps2Counters {
    /// Bytes read from the keyboard port, then the mouse port.
    pub read: [u64; 2],
    pub dropped: u64,
    pub status: Option<u8>,
    pub config: Option<u8>,
    /// The configuration byte the firmware left.
    pub firmware_config: Option<u8>,
    /// Whether keyboard bytes arrive translated to set 1, as the firmware
    /// left the controller; `None` before the first start.
    pub translated: Option<bool>,
    /// How the start found the keyboard; `None` without a keyboard start.
    pub keyboard_presence: Option<super::ps2::KeyboardPresence>,
}

/// An I²C-HID device on whichever bus and interrupt pin probe found it.
pub type I2cHid = hid_i2c::HidInput<Box<dyn Bus>, Box<dyn hid_i2c::Interrupt>, Clock>;

/// Why polling an input device or setting its LEDs failed.
#[derive(Debug)]
pub enum InputError {
    Usb(BlockError),
    Ps2(ps2::Error),
    I2cHid(hid_i2c::Error),
    Touchpad(touchpad::Error),
    Ish(ish::Error),
    Spi(crate::bus::lpss::spi::Error),
}

impl core::fmt::Display for InputError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Usb(error) => write!(f, "{}", crate::usb::xhci::explain(error)),
            Self::Ps2(error) => write!(f, "{error}"),
            Self::I2cHid(error) => write!(f, "{error}"),
            Self::Touchpad(error) => write!(f, "{error}"),
            Self::Ish(error) => write!(f, "Intel ISH {error:?}"),
            Self::Spi(error) => write!(f, "SPI HID {error:?}"),
        }
    }
}

impl InputDevice {
    /// The device's name and location, for the boot log.
    pub fn name(&self) -> String {
        match self {
            Self::Virtio(device) => format!("virtio-input {:?}", device.name),
            Self::Usb(device) => format!("USB {}", device.name),
            Self::Ehci(device) => format!("USB {}", device.name),
            Self::Ps2(_) => String::from("i8042 PS/2"),
            Self::I2cHid(device) => device.name.clone(),
            Self::Touchpad(device) => device.name.clone(),
            Self::Ish(device) => device.name.clone(),
            Self::SpiHid(device) => device.name(),
        }
    }

    /// Append the device's input changes since the last poll to `inputs`.
    /// On an error, what the device decoded before it is still appended.
    pub fn poll(&mut self, inputs: &mut Vec<Input>) -> Result<(), InputError> {
        match self {
            Self::Virtio(device) => {
                for event in device.poll() {
                    inputs.extend(device.translator.translate(event));
                }
                Ok(())
            }
            // An interface whose transfer failed is tried again; its first
            // failure is the poll's error once, for the log.
            Self::Usb(device) => {
                inputs.extend(device.poll());
                device
                    .take_first_error()
                    .map_or(Ok(()), |error| Err(InputError::Usb(error)))
            }
            Self::Ehci(device) => {
                inputs.extend(device.poll());
                Ok(())
            }
            Self::Ps2(controller) => {
                let mut controller = controller.borrow_mut();
                match controller.poll_host() {
                    Ok(polled) => {
                        inputs.extend(polled);
                        Ok(())
                    }
                    Err(error) => {
                        inputs.extend(controller.drain_events());
                        Err(InputError::Ps2(error))
                    }
                }
            }
            Self::I2cHid(device) => device.poll(inputs).map_err(InputError::I2cHid),
            Self::Touchpad(device) => device.poll(inputs).map_err(InputError::Touchpad),
            Self::Ish(device) => device.poll(inputs).map_err(InputError::Ish),
            Self::SpiHid(device) => device.poll(inputs).map_err(InputError::Spi),
        }
    }

    /// Set frames mode on an I²C-HID precision touchpad: whole contact
    /// frames ([`Input::Touch`]) in place of mouse motion. Whether the
    /// device is one; every other device is left as it is.
    pub fn set_touch_frames(&mut self, on: bool) -> bool {
        match self {
            Self::I2cHid(device) => device.set_touch_frames(on),
            // The Apple SPI touchpad reports every contact in one frame already,
            // so it has no mode to switch into. Left out, a laptop's own pad is
            // refused here and never feeds the guest a frame at all.
            Self::SpiHid(device) => device.set_touch_frames(on),
            _ => false,
        }
    }

    /// What the device did on its own since the last call, for the log: an
    /// I²C-HID device's dropped reset response, its touchpad mode restored
    /// after a reset, or its touchpad read as a mouse.
    pub fn take_notices(&mut self) -> Vec<String> {
        match self {
            Self::I2cHid(device) => device
                .take_notices()
                .into_iter()
                .map(|notice| format!("{notice}"))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The surface an I²C-HID precision touchpad's frames span.
    pub fn touch_surface(&self) -> Option<super::multitouch::Surface> {
        match self {
            Self::I2cHid(device) => device.touch_surface(),
            Self::SpiHid(device) => device.touch_surface(),
            _ => None,
        }
    }

    /// Show `leds` on the device's keyboard LEDs: bit 0 Num Lock, bit 1
    /// Caps Lock, bit 2 Scroll Lock, then the other input LED codes. A
    /// device without LEDs ignores it.
    pub fn set_leds(&mut self, leds: u8) -> Result<(), InputError> {
        match self {
            Self::Virtio(_) | Self::Touchpad(_) => Ok(()),
            Self::SpiHid(device) => {
                // Bit 1 is Caps Lock.
                device
                    .set_capsl_led(leds & 0x02 != 0)
                    .map_err(InputError::Spi)?;
                Ok(())
            }
            Self::Usb(device) => device.set_leds(u16::from(leds)).map_err(InputError::Usb),
            Self::Ehci(device) => device.set_leds(u16::from(leds)).map_err(InputError::Usb),
            Self::Ps2(controller) if controller.borrow().has_keyboard() => controller
                .borrow_mut()
                .set_leds(ps2_leds(leds))
                .map_err(InputError::Ps2),
            Self::Ps2(_) => Ok(()),
            Self::I2cHid(device) => device.set_leds(u16::from(leds)).map_err(InputError::I2cHid),
            Self::Ish(device) => device.set_leds(u16::from(leds)).map_err(InputError::Ish),
        }
    }

    /// Set the keyboard backlight brightness for an SPI HID keyboard.
    /// Brightness is 0..=255; 0 turns the backlight off.
    pub fn set_backlight(&mut self, brightness: u8) -> Result<(), InputError> {
        match self {
            Self::SpiHid(device) => device
                .set_backlight(u16::from(brightness))
                .map_err(InputError::Spi),
            _ => Ok(()),
        }
    }

    /// For the i8042: the bytes read from the keyboard and the mouse port,
    /// the bytes dropped (a mouse byte with its parity or timeout bit, a
    /// byte that broke a sequence or packet, a byte before the start), and
    /// the controller's last status and configuration byte. `None` for any
    /// other device.
    pub fn ps2_counters(&self) -> Option<Ps2Counters> {
        let Self::Ps2(controller) = self else {
            return None;
        };
        let controller = controller.try_borrow().ok()?;
        let (status, config) = controller.controller_state();
        Some(Ps2Counters {
            read: controller.bytes_read(),
            dropped: controller
                .framing_errors()
                .saturating_add(controller.discarded_before_start()),
            status,
            config,
            firmware_config: controller.firmware_config(),
            translated: controller.translated(),
            keyboard_presence: controller.keyboard_presence(),
        })
    }

    /// The last HID report the device sent, as it arrived, for diagnostics;
    /// empty for a device that sends no HID reports.
    pub fn last_report(&self) -> &[u8] {
        match self {
            Self::Usb(device) => device.last_report(),
            Self::Ehci(device) => device.last_report(),
            Self::I2cHid(device) => device.last_report(),
            Self::Ish(device) => device.last_report(),
            Self::Virtio(_) | Self::Ps2(_) | Self::Touchpad(_) | Self::SpiHid(_) => &[],
        }
    }

    /// What a USB HID interface negotiated to be read as, said once at its
    /// start for the log; `None` for any other device.
    pub fn negotiation(&self) -> Option<&str> {
        match self {
            Self::Usb(device) => Some(device.negotiation()),
            _ => None,
        }
    }

    /// Reports decoded since the device started, for diagnostics; `0` for a
    /// device that sends no HID reports.
    pub fn received(&self) -> u64 {
        match self {
            Self::Usb(device) => device.received(),
            _ => 0,
        }
    }

    /// Reports the descriptor rejected since the device started, for
    /// diagnostics; `0` for a device that sends no HID reports.
    pub fn rejected(&self) -> u64 {
        match self {
            Self::Usb(device) => device.rejected(),
            _ => 0,
        }
    }

    /// Transfers answered with no descriptor to decode them against, for
    /// diagnostics; `0` for a device that is not a USB HID interface. Each one
    /// leaves the decoded and rejected counts both at zero, so an interface that
    /// decodes nothing because it has nothing to decode against is told apart
    /// from one whose endpoint transfers nothing only by this count.
    pub fn boot_reports(&self) -> u64 {
        match self {
            Self::Usb(device) => device.boot_reports(),
            _ => 0,
        }
    }

    /// Polls whose queued transfer the controller reported not yet complete,
    /// for diagnostics; `0` for a device that is not a USB HID interface. A
    /// device whose endpoint transfers nothing leaves its TD out and every poll
    /// counts one of these.
    pub fn incomplete(&self) -> u64 {
        match self {
            Self::Usb(device) => device.incomplete(),
            _ => 0,
        }
    }

    /// Transfers the controller completed with no payload, for diagnostics;
    /// `0` for a device that is not a USB HID interface. A transfer with nothing
    /// in it decodes to no report and leaves the decoded and rejected counts both
    /// at zero, so this tells an endpoint that completes empty from one that
    /// never completes at all.
    pub fn empty_completions(&self) -> u64 {
        match self {
            Self::Usb(device) => device.empty_completions(),
            _ => 0,
        }
    }

    /// Why the device stopped, when it holds the cause: the failure that
    /// ended its transfers, or that its device left.
    pub fn stop_cause(&self) -> Option<String> {
        match self {
            Self::Usb(device) => device.stop_cause().map(String::from),
            Self::Ehci(device) => device.stop_error().map(|error| format!("{error}")),
            Self::I2cHid(device) => device
                .device()
                .first_error()
                .map(|error| format!("{error}")),
            Self::Ish(device) => device.failure().map(|error| format!("Intel ISH {error:?}")),
            Self::Virtio(device) => device
                .broken
                .then(|| String::from("the virtio device asked for a reset")),
            Self::Ps2(_) | Self::Touchpad(_) | Self::SpiHid(_) => None,
        }
    }

    /// Whether the device stopped and is no longer read.
    pub fn stopped(&self) -> bool {
        match self {
            Self::Virtio(device) => device.broken,
            Self::Usb(device) => device.failed(),
            Self::Ehci(device) => device.failed(),
            Self::Ps2(controller) => controller.borrow().needs_reset(),
            Self::I2cHid(device) => device.device().needs_reset(),
            Self::Touchpad(device) => device.stopped(),
            Self::Ish(device) => device.stopped(),
            Self::SpiHid(_) => false,
        }
    }
}

/// The PS/2 keyboard's Set LEDs byte for input LED codes `leds`: Scroll,
/// Num and Caps Lock in bits 0, 1 and 2, as Linux `atkbd_set_leds` sends.
fn ps2_leds(leds: u8) -> u8 {
    (leds & 1) << 1 | (leds & 2) << 1 | (leds >> 2 & 1)
}

#[cfg(test)]
mod tests {
    use super::ps2_leds;

    #[test]
    fn lock_key_leds_take_their_ps2_bits() {
        assert_eq!(ps2_leds(0b001), 0b010, "Num Lock");
        assert_eq!(ps2_leds(0b010), 0b100, "Caps Lock");
        assert_eq!(ps2_leds(0b100), 0b001, "Scroll Lock");
        assert_eq!(ps2_leds(0b1000_0111), 0b111, "other LEDs are not sent");
    }
}
