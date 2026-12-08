// SPDX-License-Identifier: GPL-2.0-or-later
//! What Linux sends a USB Bluetooth controller when it closes it, sent here
//! when the host lets the controller go, so the next system started on the
//! PC finds it as Linux leaves it rather than with its radio running.
//!
//! Linux `hci_dev_close_sync` (net/bluetooth/hci_sync.c) runs the driver's
//! `hdev->shutdown` whenever an open controller closes, which includes
//! bluetoothd powering it off as Linux shuts down or restarts. The hooks
//! btusb sets:
//! - Intel: `btintel_shutdown_combined` (drivers/bluetooth/btintel.c) sends
//!   HCI Reset to stop every activity the controller started. Its second
//!   command, 0xfc3f, goes only to the legacy controllers with
//!   `INTEL_BROKEN_SHUTDOWN_LED`, for their LED, and is not sent here.
//! - Realtek: `btrtl_shutdown_realtek` (btrtl.c) sends HCI Reset: "BT must
//!   be reset on close to avoid firmware crash".
//! - Qualcomm: `btusb_shutdown_qca` (btusb.c) sends HCI Reset.
//! - MediaTek: `btmtk_usb_shutdown` (btmtk.c) turns the WMT function off
//!   (`BTMTK_WMT_FUNC_CTRL`, parameter 0), its answer read on EP0 as setup
//!   reads it.
//! - Broadcom, Atheros and a controller no setup took: no hook, nothing.
//!
//! Linux waits `HCI_INIT_TIMEOUT` (10 s) for each answer. Here the whole
//! sequence has a budget the caller gives, and a controller that does not
//! answer in it is left as it is: a restart or power-off never waits on it.
use super::{
    Error, ErrorKind, Hci, InitializationReport, Io, Packet,
    command::{self, Response},
    error, mediatek,
};
use crate::block::BlockError;

/// HCI Reset (Bluetooth Core Vol 4 Part E 7.3.2).
const RESET: u16 = 0x0c03;

/// What the controller is sent ([`Plan::of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// HCI Reset, as Intel's, Realtek's and Qualcomm's hooks send.
    Reset,
    /// MediaTek's WMT function off.
    FunctionOff,
    /// Linux's driver has no shutdown hook for it.
    Nothing,
}

impl Plan {
    /// The plan for a controller whose setup gave `report`.
    pub fn of(report: Option<&InitializationReport>) -> Self {
        match report {
            Some(
                InitializationReport::Intel(_)
                | InitializationReport::Realtek(_)
                | InitializationReport::Qualcomm(_),
            ) => Self::Reset,
            Some(InitializationReport::MediaTek(_)) => Self::FunctionOff,
            _ => Self::Nothing,
        }
    }

    /// The plan as the log names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Reset => "HCI Reset",
            Self::FunctionOff => "WMT function off",
            Self::Nothing => "nothing",
        }
    }
}

/// What [`Hci::shutdown`] did: what it sent, the status the controller
/// answered with (HCI Reset's), and how long it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shutdown {
    pub plan: Plan,
    pub status: Option<u8>,
    pub took_us: u64,
}

impl<B: Io> Hci<B> {
    /// Send what Linux's driver sends this controller when it closes it
    /// ([`Plan::of`] its setup), wait at most `budget_us` for the answer,
    /// then close the transport. A controller that answers late, or not at
    /// all, is left as it is, closed by the drop.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub fn shutdown(&mut self, budget_us: u64) -> Result<Shutdown, Error> {
        let plan = Plan::of(self.initialization().and_then(Result::ok));
        self.shutdown_with(plan, budget_us)
    }

    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn shutdown_with(&mut self, plan: Plan, budget_us: u64) -> Result<Shutdown, Error> {
        self.open()?;
        let started = self.io.now_us();
        let deadline = started.saturating_add(budget_us);
        let status = match plan {
            Plan::Reset => Some(self.reset_until(deadline)?),
            Plan::FunctionOff => {
                self.function_off_until(deadline)?;
                None
            }
            Plan::Nothing => None,
        };
        let took_us = self.io.now_us().saturating_sub(started);
        self.close()?;
        Ok(Shutdown {
            plan,
            status,
            took_us,
        })
    }

    /// HCI Reset and its Command Complete's status. Other events, and a
    /// late completion of a command sent before, are passed over.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn reset_until(&mut self, deadline: u64) -> Result<u8, Error> {
        let packet =
            command::packet(RESET, &[]).map_err(|why| error(ErrorKind::InvalidPacket(why)))?;
        self.submit_command(&packet)?;
        loop {
            for packet in self.poll()? {
                let Packet::Event(event) = packet else {
                    continue;
                };
                match command::response(&event, RESET) {
                    Ok(Response::Complete { returned, .. }) => {
                        return Ok(returned.first().copied().unwrap_or(0xff));
                    }
                    Ok(Response::Status { status, .. }) => return Ok(status),
                    _ => {}
                }
            }
            if self.io.now_us() >= deadline {
                return Err(error(ErrorKind::Usb(BlockError::Timeout)));
            }
            crate::waiting();
            core::hint::spin_loop();
        }
    }

    /// MediaTek's WMT function off, its answer read on EP0 every 500 us as
    /// `btmtk_usb_wmt_recv` reads it.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    fn function_off_until(&mut self, deadline: u64) -> Result<(), Error> {
        let packet = mediatek::function_off_command();
        self.submit_command(&packet)?;
        loop {
            // Interrupt-pipe events (the WMT command's own completion among
            // them) are read and passed over; EP0 carries the WMT answer.
            self.poll()?;
            let bytes = self
                .io
                .control_read(mediatek::WMT_EVENT_READ)
                .map_err(|e| error(ErrorKind::Usb(e)))?;
            if !bytes.is_empty() {
                return mediatek::function_off_answered(bytes)
                    .then_some(())
                    .ok_or(error(ErrorKind::InvalidPacket(
                        "WMT function control event",
                    )));
            }
            let now = self.io.now_us();
            if now >= deadline {
                return Err(error(ErrorKind::Usb(BlockError::Timeout)));
            }
            while self.io.now_us() < now.saturating_add(500) && self.io.now_us() < deadline {
                crate::waiting();
                core::hint::spin_loop();
            }
        }
    }
}

#[cfg(test)]
mod tests;
