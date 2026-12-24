use super::*;

#[test]
fn row_fill_failure_keeps_the_front_and_retries_the_hidden_buffer() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.busy = 2;
    card.pitches = vec![8, 16, 32];
    let hidden;
    {
        let mut display = Display::take(&mut card, (2, 2)).unwrap();
        let front = display.front();
        hidden = display.buffers[2].framebuffer;
        let failure = display
            .prepare_rows(None, |y, row| {
                row.fill(1);
                if y == 1 {
                    return Err(refuse!("second row failed"));
                }
                Ok(())
            })
            .err();
        assert_eq!(failure, Some(refuse!("second row failed")));
        assert_eq!(display.front(), front);
        assert!(display.drm.flips.is_empty());
        assert_eq!(display.drm.busy, 2);
        assert!(display.drm.memory[..2].iter().flatten().all(|&b| b == 0));
        assert_eq!(&display.drm.memory[2][..8], &[1; 8]);
        assert!(display.drm.memory[2][8..].iter().all(|&b| b == 0));

        let mut scratch = None;
        display
            .prepare_rows(None, |y, row| {
                assert_eq!(row.len(), 8);
                assert_eq!(*scratch.get_or_insert(row.as_ptr()), row.as_ptr());
                row.fill(if y == 0 { 2 } else { 3 });
                Ok(())
            })
            .unwrap()
            .present()
            .unwrap();
        // The busy engine keeps the flip queued until a flush finds it free.
        assert!(display.queued());
        display.flush().unwrap();
        display.flush().unwrap();
        assert_eq!(display.buffers[0].framebuffer, hidden);
    }
    assert_eq!(card.flips, [hidden]);
    let filled = &card.memory[2];
    assert_eq!(&filled[..8], &[2; 8]);
    assert_eq!(&filled[32..40], &[3; 8]);
    assert!(filled[8..32].iter().all(|&b| b == 0));
    assert!(filled[40..].iter().all(|&b| b == 0));
}

#[test]
fn a_failed_flip_keeps_the_front_and_retries_the_hidden_buffer() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.flip_error = Some(-5);
    let framebuffer;
    {
        let mut display = Display::take(&mut card, (2, 2)).unwrap();
        let front = display.front();
        framebuffer = display.buffers[2].framebuffer;
        assert_eq!(display.present(&[1; 16]), Err(Error::Request(-5)));
        assert_eq!(display.front(), front);
        display.present(&[2; 16]).unwrap();
        assert_eq!(display.buffers[0].framebuffer, framebuffer);
    }
    assert_eq!(card.flips, [framebuffer]);
    assert_eq!(&card.memory[2][..8], &[2; 8]);
}

#[test]
fn takeover_clears_every_scanout_buffer_before_modesetting() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    Display::take(&mut card, (2, 2)).unwrap();
    assert_eq!(card.memory.len(), 3);
    assert!(card.memory.iter().flatten().all(|byte| *byte == 0));
}

#[test]
fn each_buffer_keeps_its_own_pitch() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.pitches = vec![8, 16, 32];
    {
        let mut display = Display::take(&mut card, (2, 2)).unwrap();
        assert_eq!(display.front().1, 8);
        display.present(&[1; 16]).unwrap();
        assert_eq!(display.front().1, 32);
        display.present(&[2; 16]).unwrap();
        assert_eq!(display.front().1, 16);
    }
    assert_eq!(&card.memory[2][32..40], &[1; 8]);
    assert_eq!(&card.memory[1][16..24], &[2; 8]);
    assert!(card.memory[2][8..32].iter().all(|byte| *byte == 0));
}

#[test]
fn incomplete_or_oversized_frames_do_not_touch_or_flip_a_buffer() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    {
        let mut display = Display::take(&mut card, (2, 2)).unwrap();
        for actual in [0, 1, 15, 17, 32] {
            assert_eq!(
                display.present(&vec![1; actual]),
                Err(Error::FrameSize {
                    expected: 16,
                    actual
                })
            );
        }
    }
    assert!(card.flips.is_empty());
    assert!(card.memory.iter().flatten().all(|byte| *byte == 0));
}

#[test]
fn invalid_pitch_or_extent_prevents_mapping_and_modesetting() {
    for allocation in [(7, 16), (8, 15), (u32::MAX, 16)] {
        let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
        card.invalid_buffer = Some(allocation);
        assert_eq!(
            Display::take(&mut card, (2, 2)).err(),
            Some(Error::InvalidBuffer)
        );
        assert!(card.set.is_none());
        assert!(card.memory.is_empty());
    }
}

#[test]
fn enumeration_retries_hotplugged_resource_and_mode_lists() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.resource_changes = 2;
    card.mode_changes = 2;
    let display = Display::take(&mut card, (2, 2)).unwrap();
    assert_eq!(display.size(), (2, 2));
    assert_eq!(card.resource_changes, 0);
    assert_eq!(card.mode_changes, 0);
}

#[test]
fn unstable_resource_or_mode_lists_stop_without_modesetting() {
    for (resource_changes, mode_changes) in [(ENUMERATION_ATTEMPTS, 0), (0, ENUMERATION_ATTEMPTS)] {
        let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
        card.resource_changes = resource_changes;
        card.mode_changes = mode_changes;
        assert_eq!(Display::take(&mut card, (2, 2)).err(), Some(Error::Changed));
        assert!(card.set.is_none());
    }
}

#[test]
fn the_last_vblank_is_the_first_outputs_on_linuxs_clock() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.vblank = Some((1, 5_000_000_123));
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    assert_eq!(display.last_vblank_ns(), Some(5_000_000_123));
    assert_eq!(display.drm.sequences, [41]);
    // A controller that is off, a refusal, or no time: none.
    display.drm.vblank = Some((0, 5_000_000_123));
    assert_eq!(display.last_vblank_ns(), None);
    display.drm.vblank = Some((1, 0));
    assert_eq!(display.last_vblank_ns(), None);
    display.drm.vblank = None;
    assert_eq!(display.last_vblank_ns(), None);
    // Not asked where a request must wait, nor while the outputs are dark.
    display.drm.vblank = Some((1, 9));
    display.drm.immediate = false;
    assert_eq!(display.last_vblank_ns(), None);
    display.drm.immediate = true;
    display.dark = true;
    assert_eq!(display.last_vblank_ns(), None);
    assert_eq!(display.drm.sequences.len(), 4);
}

#[test]
fn the_display_switches_between_the_rates_of_its_size_the_guest_can_be_told_of() {
    use super::outputs::at;
    let interlaced = ModeInfo {
        flags: INTERLACED,
        ..at(2, 2, 0, 240)
    };
    let mut card = Card::new(vec![
        at(2, 2, PREFERRED, 60),
        at(2, 2, 0, 144),
        at(2, 2, 0, 120),
        interlaced,
        at(2, 2, 0, 60),
        at(4, 2, 0, 75),
    ]);
    let no_200: Fits<'_> = &|_, _, refresh| refresh != 200_000;
    let mut display = Display::take_fitting(&mut card, Wanted::Size((2, 2)), no_200).unwrap();
    assert_eq!(display.refresh_millihertz(), 144_000);
    assert_eq!(display.refresh_rates(), [144_000, 120_000, 60_000]);
    let sets = display.drm.mode_sets;
    display.set_refresh(60_000).unwrap();
    assert_eq!(display.refresh_millihertz(), 60_000);
    assert_eq!(display.drm.mode_sets, sets + 1);
    assert_eq!(display.drm.set.map(|(mode, _)| mode.vrefresh), Some(60));
    assert_eq!(display.set_refresh(75_000), Err(Error::NoRate));
    // Where a request must wait, the next flush that may sets it.
    display.drm.immediate = false;
    display.set_refresh(120_000).unwrap();
    assert_eq!(display.refresh_millihertz(), 60_000);
    assert!(display.queued());
    display.drm.immediate = true;
    display.flush().unwrap();
    assert!(!display.queued());
    assert_eq!(display.refresh_millihertz(), 120_000);
    assert_eq!(display.drm.set.map(|(mode, _)| mode.vrefresh), Some(120));
    // A refused set keeps the mode that ran.
    display.drm.set_error = Some(-22);
    assert_eq!(display.set_refresh(144_000), Err(Error::Request(-22)));
    assert_eq!(display.refresh_millihertz(), 120_000);
    assert_eq!(display.heads[0].mode.vrefresh, 120);
}

#[test]
fn the_gpu_composes_into_the_shared_hidden_buffer_and_its_frame_flips() {
    let mut card = Card::new(vec![mode(2, 4, PREFERRED)]);
    let mut display = Display::take(&mut card, (2, 4)).unwrap();
    let shared = display.share_buffers().unwrap().unwrap();
    let framebuffers: Vec<u32> = display.buffers.iter().map(|b| b.framebuffer).collect();
    assert_eq!(shared.map(|s| s.framebuffer).to_vec(), framebuffers);
    assert!(shared.iter().all(|s| s.fd >= 1000 && s.pitch >= 8));
    // A new display's hidden buffer lacks every row.
    let (hidden, rows) = display.draw_rows(Some(1..2));
    assert_eq!((hidden, rows), (framebuffers[2], 0..4));
    display.present_drawn().unwrap();
    assert_eq!(display.drm.flips, [framebuffers[2]]);
    // The next hidden buffer lacks the rows the frames since changed.
    let (hidden, rows) = display.draw_rows(Some(3..4));
    assert_eq!(hidden, display.buffers[2].framebuffer);
    assert_eq!(rows, 0..4);
    display.present_drawn().unwrap();
    // The third buffer never held a frame; once each has, only damage.
    let (_, rows) = display.draw_rows(Some(3..4));
    assert_eq!(rows, 0..4);
    display.present_drawn().unwrap();
    let (_, rows) = display.draw_rows(Some(3..4));
    assert_eq!(rows, 3..4);
    // Where a request must wait, nothing is shared, and a frame drawn
    // waits for its flip until a newer frame drawn over it replaces it.
    display.drm.immediate = false;
    assert!(display.share_buffers().is_none());
    display.present_drawn().unwrap();
    assert!(display.queued());
    let (_, rows) = display.draw_rows(Some(0..1));
    assert_eq!(rows, 0..1, "it holds the frame it replaces whole");
    assert!(!display.queued(), "no flip while the GPU draws");
    let flips = display.drm.flips.len();
    display.drm.immediate = true;
    display.flush().unwrap();
    assert_eq!(display.drm.flips.len(), flips);
}

/// A write the buffers' rows do not record, such as a GPU composition the
/// CPU drew over that ends after the CPU's frame flipped: each buffer is
/// drawn whole the next time it is the hidden one, by the GPU or the CPU,
/// and only damage after that.
#[test]
fn an_invalidated_display_draws_each_buffer_whole_once() {
    let mut card = Card::new(vec![mode(2, 4, PREFERRED)]);
    let mut display = Display::take(&mut card, (2, 4)).unwrap();
    display.share_buffers().unwrap().unwrap();
    // Each buffer is drawn whole once, then only damage.
    for _ in 0..3 {
        assert_eq!(display.draw_rows(Some(1..2)).1, 0..4);
        display.present_drawn().unwrap();
    }
    assert_eq!(display.draw_rows(Some(1..2)).1, 1..2);
    display.present_drawn().unwrap();
    display.invalidate();
    for _ in 0..3 {
        assert_eq!(display.draw_rows(Some(1..2)).1, 0..4);
        display.present_drawn().unwrap();
    }
    assert_eq!(display.draw_rows(Some(1..2)).1, 1..2);
    display.present_drawn().unwrap();
    // The CPU fills every row too.
    display.invalidate();
    let mut filled = Vec::new();
    let prepared = display
        .prepare_rows(Some(1..2), |y, _| {
            filled.push(y);
            Ok(())
        })
        .unwrap();
    prepared.present().unwrap();
    assert_eq!(filled, [0, 1, 2, 3]);
}

#[test]
fn flips_and_mode_sets_are_counted_as_the_first_output_takes_them() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    assert_eq!((display.flips(), display.mode_sets()), (0, 1));
    let rows = vec![0; 2 * 2 * 4];
    display.present(&rows).unwrap();
    assert_eq!(display.flips(), 1);
    // A flip the engine is busy with counts once it takes it.
    display.drm.busy = 1;
    display.present(&rows).unwrap();
    assert_eq!(display.flips(), 1);
    display.flush().unwrap();
    assert_eq!(display.flips(), 2);
    // Turning the output off sets no mode; lighting it again does.
    display.set_power(false).unwrap();
    assert_eq!(display.mode_sets(), 1);
    display.set_power(true).unwrap();
    assert_eq!((display.flips(), display.mode_sets()), (2, 2));
    // A refused set starts nothing.
    display.set_power(false).unwrap();
    display.drm.set_error = Some(-22);
    assert!(display.set_power(true).is_err());
    assert_eq!(display.mode_sets(), 2);
}

/// The flush that finds a composition complete queued its flip, which asked
/// for it, and then flushed the display, which asked again: with the last
/// flip yet to show, both requests were busy.
#[test]
fn a_flush_asks_once_for_the_flip_of_a_frame_it_finds_composed() {
    let mut card = Card::new(vec![mode(2, 4, PREFERRED)]);
    card.busy = 1;
    let mut display = Display::take(&mut card, (2, 4)).unwrap();
    let (hidden, _) = display.draw_rows(None);
    display.queue_drawn();
    assert!(display.queued());
    assert_eq!(display.drm.flip_requests, 0);
    display.flush().unwrap();
    assert!(display.queued());
    assert_eq!(display.drm.flip_requests, 1);
    display.flush().unwrap();
    assert!(!display.queued());
    assert_eq!(display.drm.flip_requests, 2);
    assert_eq!(display.buffers[0].framebuffer, hidden);
}

/// The flip the flush after [`Display::queue_drawn`] asks for is refused:
/// the flush says so.
#[test]
fn a_composed_frames_refused_flip_is_reported_by_the_flush_that_asked() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.flip_error = Some(-5);
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    display.draw_rows(None);
    display.queue_drawn();
    assert_eq!(display.flush(), Err(Error::Request(-5)));
    assert!(!display.queued());
    assert_eq!(display.drm.flip_requests, 1);
}

#[test]
fn a_held_flush_leaves_a_busy_flip_be_and_asks_for_a_new_frames() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.busy = 2;
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    display.draw_rows(None);
    display.queue_drawn();
    // Not asked for yet: a held flush asks.
    assert_eq!(display.flush_held(), Ok(false));
    assert_eq!((display.drm.flip_requests, display.busy_flips()), (1, 1));
    // Asked and busy: held back, and still queued.
    for _ in 0..3 {
        assert_eq!(display.flush_held(), Ok(true));
        assert!(display.queued());
    }
    assert_eq!(display.drm.flip_requests, 1);
    // Where a request must wait nothing is asked, so nothing is held back.
    display.drm.immediate = false;
    assert_eq!(display.flush_held(), Ok(false));
    display.drm.immediate = true;
    display.flush().unwrap();
    assert_eq!((display.drm.flip_requests, display.busy_flips()), (2, 2));
    assert_eq!(display.flush_held(), Ok(true));
    // A frame drawn over it is another flip.
    display.draw_rows(None);
    display.queue_drawn();
    assert_eq!(display.flush_held(), Ok(false));
    assert!(!display.queued());
    assert_eq!((display.drm.flip_requests, display.busy_flips()), (3, 2));
    assert_eq!(display.flush_held(), Ok(false));
}

#[test]
fn a_held_flush_still_applies_power_and_a_refresh_rate_and_then_asks() {
    use super::outputs::at;
    let mut card = Card::new(vec![at(2, 2, PREFERRED, 60), at(2, 2, 0, 120)]);
    card.busy = 1;
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    display.present(&[1; 16]).unwrap();
    assert_eq!(display.flush_held(), Ok(true));
    // Both are asked for off the boot processor and wait for a flush.
    let now = display.refresh_millihertz();
    let rates = display.refresh_rates();
    let rate = rates.into_iter().find(|&rate| rate != now).unwrap();
    display.drm.immediate = false;
    display.set_refresh(rate).unwrap();
    display.drm.immediate = true;
    assert_eq!(display.flush_held(), Ok(false));
    assert_eq!(display.refresh_millihertz(), rate);
    assert_eq!(
        display.drm.flip_requests, 2,
        "the mode set may have freed it"
    );
    assert!(!display.queued());

    display.drm.busy = 1;
    display.present(&[2; 16]).unwrap();
    display.drm.immediate = false;
    display.set_power(false).unwrap();
    display.drm.immediate = true;
    assert_eq!(display.flush_held(), Ok(false));
    assert!(display.dark && display.power.is_none());
    // Asleep, no flip is asked for, so none is held back.
    assert_eq!(display.flush_held(), Ok(false));
    display.drm.immediate = false;
    display.set_power(true).unwrap();
    display.drm.immediate = true;
    assert_eq!(display.flush_held(), Ok(false));
    assert!(!display.dark && !display.queued());
}

/// A composed frame whose flip only another processor could ask for, or
/// that the engine is too busy for, waits and is lost to the next frame:
/// only a flip the driver took counts as taken.
#[test]
fn only_a_flip_the_driver_took_counts_as_taken() {
    let mut card = Card::new(vec![mode(2, 2, PREFERRED)]);
    card.busy = 1;
    let mut display = Display::take(&mut card, (2, 2)).unwrap();
    display.draw_rows(None);
    assert!(!display.frame_queued(), "nothing is composed yet");
    // Seen complete where no request may be made, then drawn over.
    display.drm.immediate = false;
    display.queue_drawn();
    display.flush().unwrap();
    assert!(display.frame_queued());
    display.draw_rows(None);
    assert!(!display.frame_queued());
    display.drm.immediate = true;
    display.flush().unwrap();
    assert_eq!(display.drm.flip_requests, 0);
    assert_eq!(display.take_flips(), Flips::default());
    // Busy once, then taken.
    display.queue_drawn();
    display.flush().unwrap();
    assert!(display.frame_queued());
    display.flush().unwrap();
    assert!(!display.frame_queued());
    assert_eq!(display.take_flips(), Flips { taken: 1, busy: 1 });
    assert_eq!(display.take_flips(), Flips::default());
    // Power still to be applied is work for a flush, not a frame.
    display.drm.immediate = false;
    display.set_power(false).unwrap();
    assert!(display.queued() && !display.frame_queued());
}
