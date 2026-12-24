//! When the host reads its monitor's last vertical blank, which the DCP
//! model keeps its own vblanks on.
//!
//! The read is DRM's `CRTC_GET_SEQUENCE`, which takes a vblank reference
//! (`drm_crtc_get_sequence_ioctl`, `drivers/gpu/drm/drm_vblank.c`). With the
//! vblank interrupt off, that turns it on, and dropping the reference turns
//! it off again a few frames later. amdgpu takes the display engine out of
//! its idle state for the first and puts it back after the second
//! (`amdgpu_dm_crtc_vblank_control_worker`). On a screen where nothing
//! moved, a read every second made one such round every second, and a
//! Radeon RX 9060 XT's took 9.6 ms of Linux's work, up to 5 ms at a time.
//!
//! A flip needs the interrupt on anyway. So the blank is read as a frame
//! flips, and on a still screen only often enough that the monitor's clock
//! and the counter do not drift apart.

/// Seconds between two reads while frames flip, and between tries after one
/// that gave no time.
pub const SECONDS: u64 = 1;
/// Seconds between two reads while nothing flips. Two crystals 100 parts in
/// a million apart drift 0.8 ms meanwhile; the model's vblanks fall half a
/// period from the monitor's blanks, 8.3 ms at 60 Hz and 2.1 ms at 240 Hz.
pub const STILL_SECONDS: u64 = 8;

/// The reads of one display.
#[derive(Debug, Default)]
pub struct Dating {
    /// The counter at the last read, 0 before the first.
    at: u64,
    /// The display's flips when last asked.
    flips: u64,
}

impl Dating {
    /// Whether the blank is read now, at `now` of a counter of `hz`: the
    /// display made `flips` flips in all, and `dated` says that the last
    /// read's answer still holds, which a mode set ends. Asked after every
    /// flush, so a flip it made is the newest. A `true` counts as read.
    pub fn due(&mut self, now: u64, hz: u64, flips: u64, dated: bool) -> bool {
        let flipped = core::mem::replace(&mut self.flips, flips) != flips;
        let seconds = if flipped || !dated {
            SECONDS
        } else {
            STILL_SECONDS
        };
        let due = self.at == 0 || now.saturating_sub(self.at) >= seconds.saturating_mul(hz);
        if due {
            self.at = now;
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: u64 = 1000;

    /// The reads over `seconds` of looks 16 ticks apart, a flip before each
    /// look `flips` names.
    fn reads(seconds: u64, dated: bool, flips: impl Fn(u64) -> bool) -> Vec<u64> {
        let mut dating = Dating::default();
        let mut made = 0;
        (0..seconds * HZ / 16)
            .filter(|&look| {
                made += u64::from(flips(look));
                dating.due(1 + look * 16, HZ, made, dated)
            })
            .collect()
    }

    #[test]
    fn a_display_is_dated_at_its_first_look() {
        assert!(Dating::default().due(5, HZ, 0, false));
    }

    #[test]
    fn a_still_screen_is_dated_every_eight_seconds() {
        assert_eq!(reads(41, true, |_| false).len(), 6);
    }

    #[test]
    fn a_screen_whose_frames_flip_is_dated_every_second() {
        // The first look past each second, 63 looks of 16 ticks apart.
        assert_eq!(reads(10, true, |_| true).len(), 10);
    }

    #[test]
    fn the_blank_is_read_as_a_frame_flips_not_between_two() {
        // A frame every 640 ticks, as a cursor blinks.
        let blinks = |look: u64| look.is_multiple_of(40);
        let read = reads(20, true, blinks);
        assert!(read.iter().all(|&look| blinks(look)), "{read:?}");
        // Every second blink: the first at least a second after the last.
        assert_eq!(read.len(), 16);
    }

    #[test]
    fn a_blank_not_known_is_asked_for_again_every_second() {
        assert_eq!(reads(10, false, |_| false).len(), 10);
    }

    #[test]
    fn a_mode_set_has_a_still_screen_dated_within_a_second() {
        let mut dating = Dating::default();
        assert!(dating.due(1, HZ, 3, false));
        assert!(!dating.due(1500, HZ, 3, true));
        assert!(dating.due(1516, HZ, 3, false));
    }
}
