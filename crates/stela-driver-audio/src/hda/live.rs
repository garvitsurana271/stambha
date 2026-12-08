// SPDX-License-Identifier: GPL-2.0-only
//! Live analog playback: PCM written into a running stream's cyclic buffer
//! ahead of the controller, the analog counterpart of the HDMI owner's
//! completed-period refill (`hdmi/playback.rs`). The writer keeps one byte
//! coordinate ahead of LPIB, as an ALSA application pointer runs ahead of
//! sound/hda/core/stream.c's hardware pointer, and leaves the FIFO's
//! capacity plus one link packet in front of LPIB untouched, the same guard
//! the HDMI owner keeps.
//!
//! What the controller has played is zeroed behind it at each look, so the
//! ring outside the queued span is always silence: a writer that falls
//! behind, or stops, makes the stream play silence instead of replaying old
//! sound. A look that comes after so long that LPIB may have lapped the ring
//! (an independent monotonic clock bounds how far it can have moved) cannot
//! tell where the queued span ended; the whole ring is zeroed and writing
//! starts again past the guard.
use super::super::{Direction, Error};
use super::{Controller, Registers, StreamId, registers::*};
use crate::Timer;
use core::sync::atomic::{Ordering, fence};

/// A running stream's writer state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Live {
    ring: usize,
    frame: usize,
    /// Bytes in front of LPIB that are never written: the FIFO's capacity
    /// and one link packet, rounded up to whole frames.
    guard: usize,
    bytes_per_second: u64,
    /// LPIB, normalized, at the last look.
    position: usize,
    /// The clock at the last look, in microseconds.
    time: u64,
    /// Where the next PCM goes.
    write: usize,
    /// Bytes from LPIB to `write` the controller has yet to play.
    queued: usize,
    /// Looks that found the ring possibly lapped, and zeroed it.
    resyncs: u64,
}

/// What a running live stream holds, for its owner's accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveStatus {
    /// Bytes written and not yet played.
    pub queued_bytes: usize,
    /// Bytes that could be written now.
    pub room_bytes: usize,
    /// Times a late look zeroed the ring and started writing again.
    pub resyncs: u64,
}

impl Live {
    /// A look at `position` at `now`: zero what was played since the last.
    /// Returns the byte range (start, length, wrapping) to zero, or the
    /// whole ring when the lap is ambiguous.
    fn observe(&mut self, position: usize, now: u64) -> (usize, usize) {
        let elapsed = now.wrapping_sub(self.time);
        let possible = elapsed
            .saturating_mul(self.bytes_per_second)
            .div_ceil(1_000_000)
            .saturating_add(self.guard as u64);
        let previous = self.position;
        self.position = position;
        self.time = now;
        if possible >= self.ring as u64 {
            // LPIB may have passed every byte any number of times.
            self.resyncs += 1;
            self.queued = 0;
            self.write = position;
            return (0, self.ring);
        }
        let played = (position + self.ring - previous) % self.ring;
        if played >= self.queued {
            // Past the queued span: the controller plays silence.
            self.queued = 0;
            self.write = position;
        } else {
            self.queued -= played;
        }
        (previous, played)
    }

    /// Move the write coordinate past the guard when the queued span is
    /// shorter than it: what lies in between is silence.
    fn clear_guard(&mut self) {
        if self.queued >= self.guard {
            return;
        }
        let ahead = self.guard.next_multiple_of(self.frame);
        let start = (self.position + ahead) % self.ring;
        // Whole frames from the start of the ring.
        let start = start.next_multiple_of(self.frame) % self.ring;
        self.queued = (start + self.ring - self.position) % self.ring;
        self.write = start;
    }

    fn room(&self) -> usize {
        self.ring
            .saturating_sub(self.queued)
            .saturating_sub(2 * self.guard.next_multiple_of(self.frame))
            / self.frame
            * self.frame
    }

    fn status(&self) -> LiveStatus {
        LiveStatus {
            queued_bytes: self.queued,
            room_bytes: self.room(),
            resyncs: self.resyncs,
        }
    }
}

impl<R: Registers, T: Timer> Controller<R, T> {
    /// Start a stopped playback stream whose route is configured, for PCM
    /// written while it runs ([`Self::write_live_playback`]). Its buffer is
    /// zeroed first, so the controller starts on silence.
    pub fn start_live_playback(&mut self, id: StreamId) -> Result<(), Error> {
        self.minimum_guard()?;
        let stream = self.stream(id)?;
        if stream.direction != Direction::Playback {
            return Err(Error::InvalidStream);
        }
        if stream.running {
            return Err(Error::StreamRunning);
        }
        if self.hdmi_stream_port(id).is_some() {
            return Err(Error::RouteInUse);
        }
        let (ring, format) = (stream.buffer.len(), stream.format);
        let frame = format.frame_bytes()?;
        let index = usize::from(id.descriptor_index());
        let buffer = &mut self.streams[index].as_mut().unwrap().buffer;
        for offset in 0..ring {
            buffer.write(offset, 0u8);
        }
        fence(Ordering::SeqCst);
        let fifo = self
            .registers
            .read16(stream_base(id.descriptor_index()) + 0x10);
        if fifo == u16::MAX {
            return Err(Error::RegisterUnavailable {
                offset: stream_base(id.descriptor_index()) + 0x10,
            });
        }
        let guard = (usize::from(fifo) + 1 + format.packet_bytes()?).next_multiple_of(frame);
        // The queued span, the guard in front of LPIB and the same behind
        // the written end must fit with room for PCM.
        if ring < 4 * guard || !ring.is_multiple_of(frame) {
            return Err(Error::InvalidBuffer);
        }
        self.start(id)?;
        let position = self.status(id)?.position_bytes as usize;
        let mut live = Live {
            ring,
            frame,
            guard,
            bytes_per_second: u64::from(format.rate) * frame as u64,
            position,
            time: self.timer.now_us(),
            write: position,
            queued: 0,
            resyncs: 0,
        };
        live.clear_guard();
        self.streams[index].as_mut().unwrap().live = Some(live);
        Ok(())
    }

    /// Look at a live stream: zero what it played since the last look and
    /// say what it holds.
    pub fn live_playback_status(&mut self, id: StreamId) -> Result<LiveStatus, Error> {
        self.minimum_guard()?;
        self.live_observe(id)?;
        Ok(self.live(id)?.status())
    }

    /// Queue `pcm`, whole frames of the stream's format, behind what the
    /// stream holds; returns how many bytes fitted, the rest left out.
    pub fn write_live_playback(&mut self, id: StreamId, pcm: &[u8]) -> Result<usize, Error> {
        self.minimum_guard()?;
        let frame = self.live(id)?.frame;
        if !pcm.len().is_multiple_of(frame) {
            return Err(Error::InvalidBuffer);
        }
        self.live_observe(id)?;
        let index = usize::from(id.descriptor_index());
        let stream = self.streams[index].as_mut().unwrap();
        let live = stream.live.as_mut().unwrap();
        live.clear_guard();
        let take = pcm.len().min(live.room());
        let (ring, mut at) = (live.ring, live.write);
        // Checked volatile stores, not a slice over RAM the device reads.
        for &byte in &pcm[..take] {
            stream.buffer.write(at, byte);
            at = (at + 1) % ring;
        }
        fence(Ordering::SeqCst);
        live.write = at;
        live.queued += take;
        Ok(take)
    }

    fn live(&self, id: StreamId) -> Result<&Live, Error> {
        let stream = self.stream(id)?;
        if !stream.running {
            return Err(Error::StreamStopped);
        }
        stream.live.as_ref().ok_or(Error::InvalidStream)
    }

    fn live_observe(&mut self, id: StreamId) -> Result<(), Error> {
        self.live(id)?;
        // Also refuses a stream whose DMA failed, stopping it.
        let position = self.status(id)?.position_bytes as usize;
        let now = self.timer.now_us();
        let index = usize::from(id.descriptor_index());
        let stream = self.streams[index].as_mut().unwrap();
        let live = stream.live.as_mut().unwrap();
        if position >= live.ring {
            return Err(Error::InvalidPosition(position as u32));
        }
        let (start, bytes) = live.observe(position, now);
        let ring = live.ring;
        for step in 0..bytes {
            stream.buffer.write((start + step) % ring, 0u8);
        }
        fence(Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Live;

    fn live() -> Live {
        Live {
            ring: 1024,
            frame: 4,
            guard: 8,
            bytes_per_second: 192_000,
            position: 0,
            time: 0,
            write: 0,
            queued: 0,
            resyncs: 0,
        }
    }

    #[test]
    fn the_write_coordinate_starts_past_the_guard() {
        let mut live = live();
        live.clear_guard();
        assert_eq!((live.write, live.queued), (8, 8));
        live.position = 1022;
        live.queued = 0;
        live.clear_guard();
        // 1022 + 8 wraps to 6, then whole frames: 8.
        assert_eq!((live.write, live.queued), (8, 10));
    }

    #[test]
    fn played_bytes_are_handed_back_to_zero_and_leave_the_queue() {
        let mut live = live();
        live.write = 400;
        live.queued = 400;
        assert_eq!(live.observe(100, 1_000), (0, 100));
        assert_eq!(live.queued, 300);
        // Wrapping: from 100 round to 50.
        live.write = 90;
        live.queued = 1014;
        assert_eq!(live.observe(50, 6_000), (100, 974));
        assert_eq!(live.queued, 40);
    }

    #[test]
    fn a_controller_past_the_queue_plays_silence_and_writing_restarts_there() {
        let mut live = live();
        live.write = 40;
        live.queued = 40;
        assert_eq!(live.observe(60, 1_000), (0, 60));
        assert_eq!((live.queued, live.write), (0, 60));
        live.clear_guard();
        assert_eq!((live.write, live.queued), (68, 8));
    }

    #[test]
    fn a_late_look_zeroes_the_whole_ring() {
        let mut live = live();
        live.write = 500;
        live.queued = 500;
        // 1024 bytes at 192000 per second take 5.3 ms.
        assert_eq!(live.observe(10, 6_000), (0, 1024));
        assert_eq!((live.queued, live.write, live.resyncs), (0, 10, 1));
    }

    #[test]
    fn room_keeps_a_guard_on_both_sides() {
        let mut live = live();
        live.queued = 100;
        assert_eq!(live.room(), 1024 - 100 - 16);
        live.queued = 1020;
        assert_eq!(live.room(), 0);
    }
}
