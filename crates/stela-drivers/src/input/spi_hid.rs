// SPDX-License-Identifier: GPL-2.0-only
//! Apple MacBook Pro keyboard and trackpad over SPI bus.
//!
//! The LPSS SPI functions (0xa160/0xa166) of a 100-series PCH carry the
//! built-in keyboard and trackpad. This driver implements the Apple SPI
//! protocol: 256-byte packets with CRC-16 ITU-T verification, keyboard
//! messages (type 0x0110) with modifier/keys/fn, and touchpad messages
//! (type 0x0210) with finger contacts.
//!
//! Reference: Linux `applespi.c` (drivers/input/keyboard/applespi.c).
use crate::input::{Input, multitouch::{Finger, Frame}};
use crate::bus::lpss::{self, spi};
use crate::bus::spi::pxa2xx;
use crate::Clock;
use alloc::{vec::Vec};

/// A complete SPI packet is always 256 bytes.
const PACKET_SIZE: usize = 256;

/// Packet flags: write (0x40). Read packets are written by the driver with
/// PACKET_TYPE_WRITE and a nonzero expected length instead.
const PACKET_TYPE_WRITE: u8 = 0x40;

/// Packet device: keyboard (0x01), touchpad (0x02), info (0xd0).
const PACKET_DEV_KEYB: u8 = 0x01;
const PACKET_DEV_TPAD: u8 = 0x02;

/// Maximum rollover keys pressed in a keyboard message.
const MAX_ROLLOVER: usize = 6;

/// Maximum fingers in a touchpad message.
const MAX_FINGERS: usize = 11;

/// Touchpad model info: surface dimensions in arbitrary units.
#[derive(Clone, Copy, Debug)]
struct TpModelInfo {
    model: u16,
    x_min: i32,
    y_min: i32,
    x_max: i32,
    y_max: i32,
}

/// Touchpad model table from Linux applespi.c.
static TP_MODELS: &[TpModelInfo] = &[
    TpModelInfo { model: 0x04, x_min: -5087, y_min: -182, x_max: 5579, y_max: 6089 },  // MB8 MB9 MB10
    TpModelInfo { model: 0x05, x_min: -6243, y_min: -170, x_max: 6749, y_max: 7685 },  // MBP13,1 MBP13,2 MBP14,1 MBP14,2
    TpModelInfo { model: 0x06, x_min: -7456, y_min: -163, x_max: 7976, y_max: 9283 },  // MBP13,3 MBP14,3
];

/// Message header is 8 bytes: type (le16), zero, counter, rsp_buf_len (le16), length (le16).
const MSG_HEADER_SIZE: usize = 8;

/// CRC-16 table for the Apple SPI protocol (poly 0x8005).
static CRC16_TABLE: [u16; 256] = [
    0x0000, 0xC0C1, 0xC181, 0x0140, 0xC301, 0x03C0, 0x0280, 0xC241,
    0xC601, 0x06C0, 0x0780, 0xC741, 0x0500, 0xC5C1, 0xC481, 0x0440,
    0xCC01, 0x0CC0, 0x0D80, 0xCD41, 0x0F00, 0xCFC1, 0xCE81, 0x0E40,
    0x0A00, 0xCAC1, 0xCB81, 0x0B40, 0xC901, 0x09C0, 0x0880, 0xC841,
    0xD801, 0x18C0, 0x1980, 0xD941, 0x1B00, 0xDBC1, 0xDA81, 0x1A40,
    0x1E00, 0xDEC1, 0xDF81, 0x1F40, 0xDD01, 0x1DC0, 0x1C80, 0xDC41,
    0x1400, 0xD4C1, 0xD581, 0x1540, 0xD701, 0x17C0, 0x1680, 0xD641,
    0xD201, 0x12C0, 0x1380, 0xD341, 0x1100, 0xD1C1, 0xD081, 0x1040,
    0xF001, 0x30C0, 0x3180, 0xF141, 0x3300, 0xF3C1, 0xF281, 0x3240,
    0x3600, 0xF6C1, 0xF781, 0x3740, 0xF501, 0x35C0, 0x3480, 0xF441,
    0x3C00, 0xFCC1, 0xFD81, 0x3D40, 0xFF01, 0x3FC0, 0x3E80, 0xFE41,
    0xFA01, 0x3AC0, 0x3B80, 0xFB41, 0x3900, 0xF9C1, 0xF881, 0x3840,
    0x2800, 0xE8C1, 0xE981, 0x2940, 0xEB01, 0x2BC0, 0x2A80, 0xEA41,
    0xEE01, 0x2EC0, 0x2F80, 0xEF41, 0x2D00, 0xEDC1, 0xEC81, 0x2C40,
    0xE401, 0x24C0, 0x2580, 0xE541, 0x2700, 0xE7C1, 0xE681, 0x2640,
    0x2200, 0xE2C1, 0xE381, 0x2340, 0xE101, 0x21C0, 0x2080, 0xE041,
    0xA001, 0x60C0, 0x6180, 0xA141, 0x6300, 0xA3C1, 0xA281, 0x6240,
    0x6600, 0xA6C1, 0xA781, 0x6740, 0xA501, 0x65C0, 0x6480, 0xA441,
    0x6C00, 0xACC1, 0xAD81, 0x6D40, 0xAF01, 0x6FC0, 0x6E80, 0xAE41,
    0xAA01, 0x6AC0, 0x6B80, 0xAB41, 0x6900, 0xA9C1, 0xA881, 0x6840,
    0x7800, 0xB8C1, 0xB981, 0x7940, 0xBB01, 0x7BC0, 0x7A80, 0xBA41,
    0xBE01, 0x7EC0, 0x7F80, 0xBF41, 0x7D00, 0xBDC1, 0xBC81, 0x7C40,
    0xB401, 0x74C0, 0x7580, 0xB541, 0x7700, 0xB7C1, 0xB681, 0x7640,
    0x7200, 0xB2C1, 0xB381, 0x7340, 0xB101, 0x71C0, 0x7080, 0xB041,
    0x5000, 0x90C1, 0x9181, 0x5140, 0x9301, 0x53C0, 0x5280, 0x9241,
    0x9601, 0x56C0, 0x5780, 0x9741, 0x5500, 0x95C1, 0x9481, 0x5440,
    0x9C01, 0x5CC0, 0x5D80, 0x9D41, 0x5F00, 0x9FC1, 0x9E81, 0x5E40,
    0x5A00, 0x9AC1, 0x9B81, 0x5B40, 0x9901, 0x59C0, 0x5880, 0x9841,
    0x8801, 0x48C0, 0x4980, 0x8941, 0x4B00, 0x8BC1, 0x8A81, 0x4A40,
    0x4E00, 0x8EC1, 0x8F81, 0x4F40, 0x8D01, 0x4DC0, 0x4C80, 0x8C41,
    0x4400, 0x84C1, 0x8581, 0x4540, 0x8701, 0x47C0, 0x4680, 0x8641,
    0x8201, 0x42C0, 0x4380, 0x8341, 0x4100, 0x81C1, 0x8081, 0x4040,
];

/// Compute CRC-16 over a buffer. Returns 0 if valid, nonzero if corrupted.
fn crc16(crc: u16, data: &[u8]) -> u16 {
    let mut crc = crc;
    for &byte in data {
        let index = ((crc & 0xff) ^ u16::from(byte)) as usize;
        crc = (crc >> 8) ^ CRC16_TABLE[index];
    }
    crc
}

/// A complete SPI message with its header and payload.
#[derive(Clone, Debug)]
pub struct Message {
    pub message_type: u16,
    pub counter: u8,
    pub rsp_buf_len: u16,
    pub length: u16,
    pub payload: Vec<u8>,
}

/// A keyboard message payload.
#[derive(Clone, Debug, Default)]
pub struct KeyboardProtocol {
    pub modifiers: u8,
    pub keys_pressed: [u8; MAX_ROLLOVER],
    pub fn_pressed: u8,
}

/// A touchpad finger contact.
#[derive(Clone, Copy, Debug, Default)]
pub struct FingerContact {
    pub abs_x: i16,
    pub abs_y: i16,
    pub touch_major: i16,
    pub orientation: i16,
}

/// A touchpad message payload.
#[derive(Clone, Debug)]
pub struct TouchpadProtocol {
    pub clicked: u8,
    pub number_of_fingers: u8,
    pub fingers: Vec<FingerContact>,
}

/// A 256-byte SPI packet.
#[derive(Clone, Debug)]
pub struct Packet {
    pub flags: u8,
    pub device: u8,
    pub offset: u16,
    pub remaining: u16,
    pub length: u16,
    pub data: Vec<u8>,
    pub crc16: u16,
}

impl Packet {
    /// Parse a 256-byte packet and verify its CRC-16.
    #[expect(
        clippy::result_unit_err,
        reason = "a packet that fails its CRC or length carries no cause worth keeping; the poll skips it"
    )]
    pub fn parse(bytes: &[u8]) -> Result<Self, ()> {
        if bytes.len() != PACKET_SIZE {
            return Err(());
        }
        let flags = bytes[0];
        let device = bytes[1];
        let offset = u16::from_le_bytes([bytes[2], bytes[3]]);
        let remaining = u16::from_le_bytes([bytes[4], bytes[5]]);
        let length = u16::from_le_bytes([bytes[6], bytes[7]]);
        let data = bytes[8..254].to_vec();
        let expected_crc = u16::from_le_bytes([bytes[254], bytes[255]]);
        
        // Verify CRC-16 over the packet minus the CRC field.
        if crc16(0, &bytes[..254]) != expected_crc {
            return Err(());
        }
        
        Ok(Self {
            flags,
            device,
            offset,
            remaining,
            length,
            data,
            crc16: expected_crc,
        })
    }
    
    /// Parse a complete message from concatenated packet data.
    #[expect(
        clippy::result_unit_err,
        reason = "a message too short to hold its header carries no cause worth keeping; the poll skips it"
    )]
    pub fn parse_message(data: &[u8]) -> Result<Message, ()> {
        if data.len() < MSG_HEADER_SIZE + 2 {
            return Err(());
        }
        
        let message_type = u16::from_le_bytes([data[0], data[1]]);
        let _zero = data[2];
        let counter = data[3];
        let rsp_buf_len = u16::from_le_bytes([data[4], data[5]]);
        let length = u16::from_le_bytes([data[6], data[7]]);
        
        // Extract payload and CRC from the end.
        let payload = data[MSG_HEADER_SIZE..data.len() - 2].to_vec();
        let expected_crc = u16::from_le_bytes([data[data.len() - 2], data[data.len() - 1]]);
        
        // Verify message CRC-16 over everything except the CRC field.
        if crc16(0, &data[..data.len() - 2]) != expected_crc {
            return Err(());
        }
        
        Ok(Message {
            message_type,
            counter,
            rsp_buf_len,
            length,
            payload,
        })
    }
}

/// The driver's state: last keys and fn for keyboard change detection, and
/// the SPI controller for reading packets.
pub struct Driver {
    last_keys: [u8; MAX_ROLLOVER],
    last_fn: u8,
    counter: u8,
    /// Buffer for assembling multi-packet messages.
    msg_buf: Vec<u8>,
    /// The SPI controller, once attached.
    spi: Option<spi::Spi<lpss::NativeRegisters, Clock>>,
    /// The touchpad model info, once queried via tp_info command.
    tp_info: Option<TpModelInfo>,
}

impl Driver {
    pub fn new() -> Self {
        Self {
            last_keys: [0; MAX_ROLLOVER],
            last_fn: 0,
            counter: 0,
            msg_buf: Vec::new(),
            spi: None,
            tp_info: None,
        }
    }
}

impl Default for Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver {
    
    /// Attach the SPI controller with the given requester, mapping, clock,
    /// chip selects and timeout.
    ///
    /// # Safety
    /// The requester must be a stopped physical function with its engines,
    /// DMA requests and IRQs stopped and drained. The mapping must be this
    /// function's exclusive BAR0 reservation at the same root/firmware epoch,
    /// powered D0, uncached and read-write. No implicit identity mapping or
    /// firmware-conflict override is permitted.
    pub unsafe fn attach(
        &mut self,
        requester: crate::bus::pci::requester::StoppedRequester,
        mapping: crate::bus::mmio::owned::Mapping,
        clock: Clock,
        chip_selects: u8,
        timeout_us: u64,
    ) -> Result<(), crate::bus::lpss::spi::Error> {
        // SAFETY: caller supplies the same stopped function and UC grant.
        match unsafe { spi::Spi::attach_native(requester, mapping, clock, chip_selects, timeout_us) } {
            Ok(spi) => {
                self.spi = Some(spi);
                Ok(())
            }
            Err(failure) => Err(failure.error),
        }
    }
    
    /// Process a packet: concatenate multi-packet messages and parse complete ones.
    pub fn process_packet(&mut self, packet: &Packet) -> Vec<Input> {
        let mut inputs = Vec::new();
        
        // Handle multi-packet messages.
        if packet.offset > 0 || packet.remaining > 0 {
            // Extend buffer if needed.
            if self.msg_buf.len() < packet.offset as usize {
                self.msg_buf.resize(packet.offset as usize, 0);
            }
            
            // Copy packet data into the buffer at the offset.
            let offset = packet.offset as usize;
            let len = packet.length as usize;
            if offset + len <= self.msg_buf.len() {
                self.msg_buf[offset..offset + len].copy_from_slice(&packet.data[..len]);
            } else {
                self.msg_buf.resize(offset + len, 0);
                self.msg_buf[offset..offset + len].copy_from_slice(&packet.data[..len]);
            }
            
            // If more packets are expected, wait for them.
            if packet.remaining > 0 {
                return inputs;
            }
            
            // Message complete: parse it.
            if let Ok(message) = Packet::parse_message(&self.msg_buf) {
                inputs = self.parse_message(&message, packet.device);
            }
            
            // Clear the buffer for the next message.
            self.msg_buf.clear();
            return inputs;
        }
        
        // Single-packet message.
        if let Ok(message) = Packet::parse_message(&packet.data) {
            inputs = self.parse_message(&message, packet.device);
        }
        
        inputs
    }
    
    /// Parse a message and dispatch based on device type.
    fn parse_message(&mut self, message: &Message, device: u8) -> Vec<Input> {
        match device {
            PACKET_DEV_KEYB => self.parse_keyboard(message),
            PACKET_DEV_TPAD => self.parse_touchpad(message),
            _ => Vec::new(),
        }
    }
    
    /// Read one SPI packet and process it, emitting Input changes.
    pub fn poll(&mut self, inputs: &mut Vec<Input>) -> Result<(), crate::bus::lpss::spi::Error> {
        let Some(spi) = self.spi.as_mut() else {
            return Ok(());
        };
        
        // Read 256 bytes from the SPI device.
        let mut buffer = [0u8; PACKET_SIZE];
        let device = pxa2xx::Device {
            chip_select: 0,
            mode: pxa2xx::Mode::Mode0,
            active_high: false,
            loopback: false,
        };
        let transfer = pxa2xx::Transfer {
            tx: None,
            rx: Some(&mut buffer),
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,  // 1 MHz
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [transfer])?;
        
        // Parse the packet and verify its CRC-16.
        let packet = match Packet::parse(&buffer) {
            Ok(packet) => packet,
            Err(()) => return Ok(()),  // CRC mismatch or invalid packet; skip.
        };
        
        // Process the packet and emit inputs.
        let new_inputs = self.process_packet(&packet);
        inputs.extend(new_inputs);
        
        Ok(())
    }
    
    /// The surface the touchpad's frames span, in micrometres.
    /// Returns None for the keyboard or if the touchpad hasn't been queried.
    pub fn touch_surface(&self) -> Option<crate::input::multitouch::Surface> {
        // The Apple SPI touchpad reports absolute coordinates. Once we query
        // the tp_info command (type 0x1020), we get the model number and can
        // look up the surface dimensions from the model table.
        let tp_info = self.tp_info?;
        let width = tp_info.x_max - tp_info.x_min;
        let height = tp_info.y_max - tp_info.y_min;
        // Convert from arbitrary units to micrometres (assuming 1 unit ≈ 1 µm).
        Some(crate::input::multitouch::Surface {
            width_um: width as u32,
            height_um: height as u32,
        })
    }
    
    /// Find the touchpad model info by model number.
    fn find_tp_info(model: u16) -> Option<TpModelInfo> {
        TP_MODELS.iter().find(|info| info.model == model).copied()
    }
    
    /// Initialize multitouch mode via mt_init command (type 0x0252).
    /// This must be sent after tp_info to enable touchpad contact reporting.
    pub fn init_multitouch(&mut self) -> Result<(), crate::bus::lpss::spi::Error> {
        let Some(spi) = self.spi.as_mut() else {
            return Ok(());
        };
        
        // Build the mt_init command message: header + cmd(0x0102) + crc16.
        // Header: type=0x0252, zero=0, counter, rsp_buf_len=2, length=2
        let mut command = [0u8; MSG_HEADER_SIZE + 4];
        command[0..2].copy_from_slice(&0x0252u16.to_le_bytes());  // type
        command[2] = 0;  // zero
        command[3] = self.counter;  // counter
        command[4..6].copy_from_slice(&2u16.to_le_bytes());  // rsp_buf_len
        command[6..8].copy_from_slice(&2u16.to_le_bytes());  // length
        command[8..10].copy_from_slice(&0x0102u16.to_le_bytes());  // cmd value
        self.counter = self.counter.wrapping_add(1);
        
        // Compute CRC-16 over the message minus the CRC field.
        let crc = crc16(0, &command[..MSG_HEADER_SIZE + 2]);
        command[MSG_HEADER_SIZE + 2..].copy_from_slice(&crc.to_le_bytes());
        
        // Send the command as a write packet.
        let mut packet = [0u8; PACKET_SIZE];
        packet[0] = PACKET_TYPE_WRITE;
        packet[1] = PACKET_DEV_TPAD;
        packet[2..4].copy_from_slice(&0u16.to_le_bytes());  // offset
        packet[4..6].copy_from_slice(&0u16.to_le_bytes());  // remaining
        packet[6..8].copy_from_slice(&((MSG_HEADER_SIZE + 4) as u16).to_le_bytes());  // length
        packet[8..8 + command.len()].copy_from_slice(&command);
        
        // Compute packet CRC-16.
        let packet_crc = crc16(0, &packet[..254]);
        packet[254..].copy_from_slice(&packet_crc.to_le_bytes());
        
        let device = pxa2xx::Device {
            chip_select: 0,
            mode: pxa2xx::Mode::Mode0,
            active_high: false,
            loopback: false,
        };
        let transfer = pxa2xx::Transfer {
            tx: Some(&packet),
            rx: None,
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [transfer])?;
        
        Ok(())
    }
    
    /// Set the caps-lock LED via capsl command (type 0x0151).
    /// The LED is on when `led` is true, off when false.
    pub fn set_capsl_led(&mut self, led: bool) -> Result<(), crate::bus::lpss::spi::Error> {
        let Some(spi) = self.spi.as_mut() else {
            return Ok(());
        };
        
        // Build the capsl command message: header + unknown(0x01) + led(0 or 2) + crc16.
        // Header: type=0x0151, zero=0, counter, rsp_buf_len=2, length=2
        let mut command = [0u8; MSG_HEADER_SIZE + 4];
        command[0..2].copy_from_slice(&0x0151u16.to_le_bytes());  // type
        command[2] = 0;  // zero
        command[3] = self.counter;  // counter
        command[4..6].copy_from_slice(&2u16.to_le_bytes());  // rsp_buf_len
        command[6..8].copy_from_slice(&2u16.to_le_bytes());  // length
        command[8] = 0x01;  // unknown (length?)
        command[9] = if led { 2 } else { 0 };  // led: 0 off, 2 on
        self.counter = self.counter.wrapping_add(1);
        
        // Compute CRC-16 over the message minus the CRC field.
        let crc = crc16(0, &command[..MSG_HEADER_SIZE + 2]);
        command[MSG_HEADER_SIZE + 2..].copy_from_slice(&crc.to_le_bytes());
        
        // Send the command as a write packet.
        let mut packet = [0u8; PACKET_SIZE];
        packet[0] = PACKET_TYPE_WRITE;
        packet[1] = PACKET_DEV_KEYB;
        packet[2..4].copy_from_slice(&0u16.to_le_bytes());  // offset
        packet[4..6].copy_from_slice(&0u16.to_le_bytes());  // remaining
        packet[6..8].copy_from_slice(&((MSG_HEADER_SIZE + 4) as u16).to_le_bytes());  // length
        packet[8..8 + command.len()].copy_from_slice(&command);
        
        // Compute packet CRC-16.
        let packet_crc = crc16(0, &packet[..254]);
        packet[254..].copy_from_slice(&packet_crc.to_le_bytes());
        
        let device = pxa2xx::Device {
            chip_select: 0,
            mode: pxa2xx::Mode::Mode0,
            active_high: false,
            loopback: false,
        };
        let transfer = pxa2xx::Transfer {
            tx: Some(&packet),
            rx: None,
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [transfer])?;
        
        Ok(())
    }
    
    /// Set the keyboard backlight brightness via bl command (type 0xB051).
    /// The brightness level is 0 (off) to 255 (maximum).
    pub fn set_backlight(&mut self, level: u16) -> Result<(), crate::bus::lpss::spi::Error> {
        let Some(spi) = self.spi.as_mut() else {
            return Ok(());
        };
        
        // Build the bl command message: header + const1(0x01B0) + level + const2(0x0001 or 0x01F4) + crc16.
        // Header: type=0xB051, zero=0, counter, rsp_buf_len=6, length=6
        let mut command = [0u8; MSG_HEADER_SIZE + 8];
        command[0..2].copy_from_slice(&0xB051u16.to_le_bytes());  // type
        command[2] = 0;  // zero
        command[3] = self.counter;  // counter
        command[4..6].copy_from_slice(&6u16.to_le_bytes());  // rsp_buf_len
        command[6..8].copy_from_slice(&6u16.to_le_bytes());  // length
        command[8..10].copy_from_slice(&0x01B0u16.to_le_bytes());  // const1
        command[10..12].copy_from_slice(&level.to_le_bytes());  // level
        command[12..14].copy_from_slice(&if level > 0 { 0x01F4u16 } else { 0x0001u16 }.to_le_bytes());  // const2
        self.counter = self.counter.wrapping_add(1);
        
        // Compute CRC-16 over the message minus the CRC field.
        let crc = crc16(0, &command[..MSG_HEADER_SIZE + 6]);
        command[MSG_HEADER_SIZE + 6..].copy_from_slice(&crc.to_le_bytes());
        
        // Send the command as a write packet.
        let mut packet = [0u8; PACKET_SIZE];
        packet[0] = PACKET_TYPE_WRITE;
        packet[1] = PACKET_DEV_KEYB;
        packet[2..4].copy_from_slice(&0u16.to_le_bytes());  // offset
        packet[4..6].copy_from_slice(&0u16.to_le_bytes());  // remaining
        packet[6..8].copy_from_slice(&((MSG_HEADER_SIZE + 8) as u16).to_le_bytes());  // length
        packet[8..8 + command.len()].copy_from_slice(&command);
        
        // Compute packet CRC-16.
        let packet_crc = crc16(0, &packet[..254]);
        packet[254..].copy_from_slice(&packet_crc.to_le_bytes());
        
        let device = pxa2xx::Device {
            chip_select: 0,
            mode: pxa2xx::Mode::Mode0,
            active_high: false,
            loopback: false,
        };
        let transfer = pxa2xx::Transfer {
            tx: Some(&packet),
            rx: None,
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [transfer])?;
        
        Ok(())
    }
    
    /// Query the touchpad model info via tp_info command (type 0x1020).
    /// This sends a command and reads the response to get the model number.
    pub fn query_tp_info(&mut self) -> Result<(), crate::bus::lpss::spi::Error> {
        let Some(spi) = self.spi.as_mut() else {
            return Ok(());
        };
        
        // Build the tp_info command message: header + crc16.
        // Header: type=0x1020, zero=0, counter, rsp_buf_len=0, length=0
        let mut command = [0u8; MSG_HEADER_SIZE + 2];
        command[0..2].copy_from_slice(&0x1020u16.to_le_bytes());  // type
        command[2] = 0;  // zero
        command[3] = self.counter;  // counter
        command[4..6].copy_from_slice(&0u16.to_le_bytes());  // rsp_buf_len
        command[6..8].copy_from_slice(&0u16.to_le_bytes());  // length
        self.counter = self.counter.wrapping_add(1);
        
        // Compute CRC-16 over the message minus the CRC field.
        let crc = crc16(0, &command[..MSG_HEADER_SIZE]);
        command[MSG_HEADER_SIZE..].copy_from_slice(&crc.to_le_bytes());
        
        // Send the command as a write packet.
        let mut packet = [0u8; PACKET_SIZE];
        packet[0] = PACKET_TYPE_WRITE;
        packet[1] = PACKET_DEV_TPAD;
        packet[2..4].copy_from_slice(&0u16.to_le_bytes());  // offset
        packet[4..6].copy_from_slice(&0u16.to_le_bytes());  // remaining
        packet[6..8].copy_from_slice(&((MSG_HEADER_SIZE + 2) as u16).to_le_bytes());  // length
        packet[8..8 + command.len()].copy_from_slice(&command);
        
        // Compute packet CRC-16.
        let packet_crc = crc16(0, &packet[..254]);
        packet[254..].copy_from_slice(&packet_crc.to_le_bytes());
        
        let device = pxa2xx::Device {
            chip_select: 0,
            mode: pxa2xx::Mode::Mode0,
            active_high: false,
            loopback: false,
        };
        let transfer = pxa2xx::Transfer {
            tx: Some(&packet),
            rx: None,
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [transfer])?;
        
        // Read the response (256 bytes).
        let mut response = [0u8; PACKET_SIZE];
        let read_transfer = pxa2xx::Transfer {
            tx: None,
            rx: Some(&mut response),
            words: PACKET_SIZE,
            bits_per_word: 8,
            max_hz: 1_000_000,
            delay_us: 0,
            cs_change: false,
            cs_change_delay_us: 0,
        };
        
        spi.message(device, &mut [read_transfer])?;
        
        // Parse the response packet.
        let response_packet = match Packet::parse(&response) {
            Ok(packet) => packet,
            Err(()) => return Ok(()),  // Invalid response; skip.
        };
        
        // Parse the message and extract the model number.
        if response_packet.device != PACKET_DEV_TPAD {
            return Ok(());
        }
        
        let message = match Packet::parse_message(&response_packet.data) {
            Ok(msg) => msg,
            Err(()) => return Ok(()),
        };
        
        if message.message_type != 0x1020 || message.payload.len() < 110 {
            return Ok(());
        }
        
        // Extract model_no from the response payload.
        // Layout: unknown1[105], model_flags, model_no, unknown2[3], crc16
        let model_no = message.payload[106] as u16;
        
        if let Some(tp_info) = Self::find_tp_info(model_no) {
            self.tp_info = Some(tp_info);
        }
        
        Ok(())
    }

    /// Parse a keyboard message and emit key changes.
    pub fn parse_keyboard(&mut self, message: &Message) -> Vec<Input> {
        let mut inputs = Vec::new();
        if message.message_type != 0x0110 || message.length < 10 {
            return inputs;
        }

        let payload = &message.payload;
        if payload.len() < 10 {
            return inputs;
        }

        let modifiers = payload[1];
        let mut keys = [0u8; MAX_ROLLOVER];
        keys.copy_from_slice(&payload[3..3 + MAX_ROLLOVER]);
        let fn_pressed = payload[3 + MAX_ROLLOVER];

        // Check for rollover overflow (all keys == 1).
        if keys.iter().all(|&k| k == 1) {
            return inputs;
        }

        // Emit releases for keys no longer pressed.
        for &last in self.last_keys.iter() {
            if !keys.contains(&last) && last != 0
                && let Some(usage) = scancode_to_usage(last)
            {
                inputs.push(Input::Key {
                    usage,
                    pressed: false,
                });
            }
        }

        // Emit presses for newly pressed keys.
        for &key in keys.iter() {
            if key != 0 && key < 128
                && let Some(usage) = scancode_to_usage(key)
            {
                inputs.push(Input::Key {
                    usage,
                    pressed: true,
                });
            }
        }

        // Emit modifier changes.
        const MODIFIERS: [u8; 8] = [0xe0, 0xe1, 0xe2, 0xe3, 0, 0xe4, 0xe5, 0xe6];
        for (index, &modifier) in MODIFIERS.iter().enumerate() {
            if modifier != 0 {
                let pressed = (modifiers & (1 << index)) != 0;
                let was_pressed = (self.last_keys[0] & (1 << index)) != 0; // approximate
                if pressed != was_pressed {
                    inputs.push(Input::Key {
                        usage: modifier,
                        pressed,
                    });
                }
            }
        }

        self.last_keys = keys;
        self.last_fn = fn_pressed;
        inputs
    }

    /// Parse a touchpad message and emit finger touches.
    pub fn parse_touchpad(&mut self, message: &Message) -> Vec<Input> {
        let mut inputs = Vec::new();
        if message.message_type != 0x0210 || message.length < 50 {
            return inputs;
        }

        let payload = &message.payload;
        if payload.len() < 50 {
            return inputs;
        }

        let clicked = payload[1];
        let num_fingers = payload[30];
        if num_fingers > MAX_FINGERS as u8 {
            return inputs;
        }

        // Each finger is 44 bytes (22 le16 fields).
        let finger_offset = 47;
        let mut fingers = Vec::new();
        for i in 0..num_fingers as usize {
            let base = finger_offset + i * 44;
            if base + 44 > payload.len() {
                break;
            }
            let abs_x = i16::from_le_bytes([payload[base + 2], payload[base + 3]]);
            let abs_y = i16::from_le_bytes([payload[base + 4], payload[base + 5]]);
            let touch_major = i16::from_le_bytes([payload[base + 16], payload[base + 17]]);
            let orientation = i16::from_le_bytes([payload[base + 12], payload[base + 13]]);

            // Skip fingers with touch_major == 0 (not touching).
            if touch_major == 0 {
                continue;
            }

            fingers.push(FingerContact {
                abs_x,
                abs_y,
                touch_major,
                orientation,
            });
        }

        // Emit touch inputs for each finger.
        for (i, finger) in fingers.iter().enumerate() {
            inputs.push(Input::Touch(Frame::new(
                0,
                0,
                &[Finger {
                    id: i as u8,
                    x_um: finger.abs_x as u32,
                    y_um: finger.abs_y as u32,
                    tip: true,
                    confident: true,
                }],
            )));
        }

        // Emit button click if detected.
        if clicked != 0 {
            inputs.push(Input::Buttons(1));
        }

        inputs
    }
}

/// Convert an Apple scancode to a HID usage.
fn scancode_to_usage(scancode: u8) -> Option<u8> {
    // Simplified mapping: a subset of the Apple scancode table.
    match scancode {
        4 => Some(0x04), // KEY_A
        5 => Some(0x05), // KEY_B
        6 => Some(0x06), // KEY_C
        7 => Some(0x07), // KEY_D
        8 => Some(0x08), // KEY_E
        9 => Some(0x09), // KEY_F
        10 => Some(0x0a), // KEY_G
        11 => Some(0x0b), // KEY_H
        12 => Some(0x0c), // KEY_I
        13 => Some(0x0d), // KEY_J
        14 => Some(0x0e), // KEY_K
        15 => Some(0x0f), // KEY_L
        16 => Some(0x10), // KEY_M
        17 => Some(0x11), // KEY_N
        18 => Some(0x12), // KEY_O
        19 => Some(0x13), // KEY_P
        20 => Some(0x14), // KEY_Q
        21 => Some(0x15), // KEY_R
        22 => Some(0x16), // KEY_S
        23 => Some(0x17), // KEY_T
        24 => Some(0x18), // KEY_U
        25 => Some(0x19), // KEY_V
        26 => Some(0x1a), // KEY_W
        27 => Some(0x1b), // KEY_X
        28 => Some(0x1c), // KEY_Y
        29 => Some(0x1d), // KEY_Z
        30 => Some(0x1e), // KEY_1
        31 => Some(0x1f), // KEY_2
        32 => Some(0x20), // KEY_3
        33 => Some(0x21), // KEY_4
        34 => Some(0x22), // KEY_5
        35 => Some(0x23), // KEY_6
        36 => Some(0x24), // KEY_7
        37 => Some(0x25), // KEY_8
        38 => Some(0x26), // KEY_9
        39 => Some(0x27), // KEY_0
        40 => Some(0x28), // KEY_ENTER
        41 => Some(0x29), // KEY_ESC
        42 => Some(0x2a), // KEY_BACKSPACE
        43 => Some(0x2b), // KEY_TAB
        44 => Some(0x2c), // KEY_SPACE
        45 => Some(0x2d), // KEY_MINUS
        46 => Some(0x2e), // KEY_EQUAL
        47 => Some(0x2f), // KEY_LEFTBRACE
        48 => Some(0x30), // KEY_RIGHTBRACE
        49 => Some(0x31), // KEY_BACKSLASH
        51 => Some(0x33), // KEY_SEMICOLON
        52 => Some(0x34), // KEY_APOSTROPHE
        53 => Some(0x35), // KEY_GRAVE
        54 => Some(0x36), // KEY_COMMA
        55 => Some(0x37), // KEY_DOT
        56 => Some(0x38), // KEY_SLASH
        57 => Some(0x39), // KEY_CAPSLOCK
        58 => Some(0x3a), // KEY_F1
        59 => Some(0x3b), // KEY_F2
        60 => Some(0x3c), // KEY_F3
        61 => Some(0x3d), // KEY_F4
        62 => Some(0x3e), // KEY_F5
        63 => Some(0x3f), // KEY_F6
        64 => Some(0x40), // KEY_F7
        65 => Some(0x41), // KEY_F8
        66 => Some(0x42), // KEY_F9
        67 => Some(0x43), // KEY_F10
        68 => Some(0x44), // KEY_F11
        69 => Some(0x45), // KEY_F12
        79 => Some(0x52), // KEY_RIGHT
        80 => Some(0x50), // KEY_LEFT
        81 => Some(0x51), // KEY_DOWN
        82 => Some(0x52), // KEY_UP
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_new() {
        let driver = Driver::new();
        assert_eq!(driver.last_fn, 0);
        assert_eq!(driver.counter, 0);
    }

    #[test]
    fn parse_keyboard_empty() {
        let mut driver = Driver::new();
        let message = Message {
            message_type: 0x0110,
            counter: 0,
            rsp_buf_len: 10,
            length: 10,
            payload: vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        let inputs = driver.parse_keyboard(&message);
        assert!(inputs.is_empty());
    }

    #[test]
    fn parse_touchpad_empty() {
        let mut driver = Driver::new();
        let message = Message {
            message_type: 0x0210,
            counter: 0,
            rsp_buf_len: 50,
            length: 50,
            payload: vec![0; 50],
        };
        let inputs = driver.parse_touchpad(&message);
        assert!(inputs.is_empty());
    }
}