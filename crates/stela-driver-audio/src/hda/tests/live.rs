// SPDX-License-Identifier: GPL-2.0-only
//! Live analog playback: PCM written while the stream runs reaches the
//! controller once, in order, and the ring plays silence, never old sound,
//! once the writer stops or falls behind.
use super::*;

/// A playback stream on the analog model's route from pin 4 to converter
/// 2, with an 8-period ring of 1 KiB.
fn routed(fixture: &mut Fixture, model: &Rc<RefCell<Model>>) -> (Host, StreamId) {
    let mut controller = create(model, fixture, config()).unwrap();
    let graph = controller.enumerate_codec(0).unwrap();
    let route = graph.analog_route(Direction::Playback, 4, 2).unwrap();
    let stream = controller
        .allocate_stream(
            Direction::Playback,
            stereo(),
            128,
            8,
            &mut fixture.allocator,
        )
        .unwrap();
    controller
        .configure_analog_route(
            &graph,
            &route,
            stream,
            0,
            PinOptions::Playback {
                headphone: false,
                eapd: None,
            },
        )
        .unwrap();
    (controller, stream)
}

/// Run the model's clock `us` microseconds, the controller looking every
/// `every`.
fn run(model: &Rc<RefCell<Model>>, controller: &mut Host, stream: StreamId, us: u64, every: u64) {
    let mut ran = 0;
    while ran < us {
        advance(model, every);
        controller.live_playback_status(stream).unwrap();
        ran += every;
    }
}

#[test]
fn written_pcm_plays_once_and_then_silence() {
    let mut fixture = Fixture::new();
    let model = analog_model();
    let (mut controller, stream) = routed(&mut fixture, &model);
    // Old sound left in the ring before the start is never played.
    controller.write_pcm(stream, 0, &[0xee; 1024]).unwrap();
    model.borrow_mut().dma_step_bytes = 4;
    controller.start_live_playback(stream).unwrap();
    let status = controller.live_playback_status(stream).unwrap();
    // The guard: FIFO size 0, plus one, plus a 4-byte packet, in frames.
    assert!(status.queued_bytes <= 8, "{status:?}");
    // 1 to 200: none is the old sound's 0xee.
    let pcm: Vec<u8> = (1..=200).collect();
    assert_eq!(controller.write_live_playback(stream, &pcm).unwrap(), 200);
    // Three laps of the ring, looking every 100 us (400 bytes).
    run(&model, &mut controller, stream, 800, 100);
    let status = controller.live_playback_status(stream).unwrap();
    assert_eq!(status.queued_bytes, 0);
    assert_eq!(status.resyncs, 0);
    let played = model.borrow().playback.clone();
    assert!(played.len() >= 3 * 1024, "{}", played.len());
    assert!(!played.contains(&0xee));
    let sound: Vec<u8> = played.iter().copied().filter(|byte| *byte != 0).collect();
    assert_eq!(sound, pcm);
    let first = played.iter().position(|byte| *byte != 0).unwrap();
    assert_eq!(&played[first..first + 200], &pcm[..]);
}

#[test]
fn a_writer_that_keeps_up_is_played_without_a_gap() {
    let mut fixture = Fixture::new();
    let model = analog_model();
    let (mut controller, stream) = routed(&mut fixture, &model);
    model.borrow_mut().dma_step_bytes = 4;
    controller.start_live_playback(stream).unwrap();
    let mut sent = Vec::new();
    for chunk in 0..12u8 {
        // 50 us of the model's DMA is 200 bytes: write them ahead.
        let pcm = [chunk + 1; 200];
        let status = controller.live_playback_status(stream).unwrap();
        assert!(status.room_bytes >= 200, "{status:?}");
        assert_eq!(controller.write_live_playback(stream, &pcm).unwrap(), 200);
        sent.extend_from_slice(&pcm);
        advance(&model, 40);
    }
    run(&model, &mut controller, stream, 600, 100);
    let played = model.borrow().playback.clone();
    let first = played.iter().position(|byte| *byte != 0).unwrap();
    assert_eq!(&played[first..first + sent.len()], &sent[..]);
    assert!(played[first + sent.len()..].iter().all(|byte| *byte == 0));
}

#[test]
fn a_late_look_zeroes_the_ring_and_writing_starts_again() {
    let mut fixture = Fixture::new();
    let model = analog_model();
    let (mut controller, stream) = routed(&mut fixture, &model);
    controller.start_live_playback(stream).unwrap();
    assert_eq!(
        controller
            .write_live_playback(stream, &[0x55; 400])
            .unwrap(),
        400
    );
    // 1 KiB of 48 kHz stereo 16-bit is 5.3 ms: 10 ms later LPIB may have
    // lapped it, unseen.
    let now = model.borrow().clock.now_us();
    model.borrow().clock.0.set(now + 10_000);
    let status = controller.live_playback_status(stream).unwrap();
    assert_eq!(status.resyncs, 1);
    assert!(status.queued_bytes <= 8, "{status:?}");
    assert!(
        controller
            .stream(stream)
            .unwrap()
            .buffer
            .bytes()
            .iter()
            .all(|byte| *byte == 0)
    );
    assert_eq!(
        controller.write_live_playback(stream, &[1; 64]).unwrap(),
        64
    );
}

#[test]
fn live_writes_need_a_started_playback_stream_and_whole_frames() {
    let mut fixture = Fixture::new();
    let model = analog_model();
    let (mut controller, stream) = routed(&mut fixture, &model);
    assert_eq!(
        controller.write_live_playback(stream, &[0; 4]),
        Err(Error::StreamStopped)
    );
    assert_eq!(
        controller.live_playback_status(stream),
        Err(Error::StreamStopped)
    );
    let capture = controller
        .allocate_stream(Direction::Capture, stereo(), 128, 8, &mut fixture.allocator)
        .unwrap();
    assert_eq!(
        controller.start_live_playback(capture),
        Err(Error::InvalidStream)
    );
    controller.start_live_playback(stream).unwrap();
    assert_eq!(
        controller.start_live_playback(stream),
        Err(Error::StreamRunning)
    );
    assert_eq!(
        controller.write_live_playback(stream, &[0; 6]),
        Err(Error::InvalidBuffer)
    );
    // The stopped-stream writer stays refused while the stream runs.
    assert_eq!(
        controller.write_pcm(stream, 0, &[0; 4]),
        Err(Error::StreamRunning)
    );
    controller.stop(stream).unwrap();
    assert_eq!(
        controller.write_live_playback(stream, &[0; 4]),
        Err(Error::StreamStopped)
    );
}
