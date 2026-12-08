use super::*;
use crate::scanout::{PixelFormat, Surface};
use alloc::boxed::Box;
use alloc::vec;
use stela_drivers::input::multitouch::{Finger, Frame};

const SCREEN: (u32, u32) = (2560, 1600);
const TSC_HZ: u64 = 1_000_000_000;

fn shared() -> &'static Shared {
    let shared = Box::leak(Box::new(Shared::new()));
    shared.enable();
    shared.set_screen(SCREEN.0, SCREEN.1);
    shared
}

/// The guest's pointer: a `size` square surface whose `source` shows at
/// `destination`'s origin, unscaled.
fn pointer(size: u32, source: (u32, u32, u32, u32), at: (u32, u32)) -> Layer {
    Layer {
        surface: Surface {
            width: size,
            height: size,
            stride: size * 4,
            format: PixelFormat::Bgra8888,
            iova: 0x8000,
        },
        source: Rect {
            x: source.0,
            y: source.1,
            width: source.2,
            height: source.3,
        },
        destination: Rect {
            x: at.0,
            y: at.1,
            width: source.2,
            height: source.3,
        },
        premultiplied: true,
        id: 7,
    }
}

/// The guest's 128 by 128 pointer with its whole surface at `origin`.
fn at(origin: (u32, u32)) -> Layer {
    pointer(128, (0, 0, 128, 128), origin)
}

#[test]
fn a_tablet_value_lands_in_its_pixel_whichever_scaling_the_guest_uses() {
    for size in [4u32, 1366, 1600, 1920, 2560, 3840] {
        for at in 0..size as i32 {
            let value = tablet(at, size);
            assert_eq!(pixel(value, size), at, "{at} of {size}");
            let by_max = u64::from(value) * u64::from(size) / u64::from(POINTER_MAX);
            assert_eq!(by_max, at as u64, "{at} of {size} scaled by the maximum");
        }
    }
    assert_eq!(tablet(-5, 100), tablet(0, 100));
    assert_eq!(tablet(500, 100), tablet(99, 100));
}

#[test]
fn without_the_host_cursor_or_a_screen_inputs_pass_unchanged() {
    let off = Box::leak(Box::new(Shared::new()));
    let mut pointer = Pointer::default();
    let inputs = vec![Input::Motion { dx: 3, dy: -2 }, Input::MouseButtons(1)];
    let mut read = inputs.clone();
    pointer.convert(off, &mut read, 1, TSC_HZ);
    assert_eq!(read, inputs);
    off.enable();
    pointer.convert(off, &mut read, 2, TSC_HZ);
    assert_eq!(read, inputs);
    assert_eq!(off.given(), 0);
}

#[test]
fn motion_becomes_one_absolute_move_per_run_and_buttons_go_with_the_tablet() {
    let shared = shared();
    let mut pointer = Pointer::default();
    assert_eq!(shared.position(), (1280, 800));
    let mut inputs = vec![
        Input::Motion { dx: 3, dy: 0 },
        Input::Motion { dx: 2, dy: -4 },
        Input::MouseButtons(0b0_1001),
        Input::Motion { dx: -1, dy: 0 },
        Input::MouseWheel(1),
    ];
    pointer.convert(shared, &mut inputs, 1, TSC_HZ);
    // Slow motion moves a pixel a count.
    assert_eq!(
        inputs,
        [
            Input::Move {
                x: tablet(1285, 2560),
                y: tablet(796, 1600)
            },
            Input::Buttons(0b001),
            Input::MouseButtons(0b0_1000),
            Input::Move {
                x: tablet(1284, 2560),
                y: tablet(796, 1600)
            },
            Input::MouseWheel(1),
        ]
    );
    assert_eq!(shared.recent(8), [(1284, 796), (1285, 796)]);
    // An unchanged tablet button and side button give no report again.
    let mut again = vec![Input::MouseButtons(0b0_1001)];
    pointer.convert(shared, &mut again, 2, TSC_HZ);
    assert!(again.is_empty());
    let mut released = vec![Input::MouseButtons(0)];
    pointer.convert(shared, &mut released, 3, TSC_HZ);
    assert_eq!(released, [Input::Buttons(0), Input::MouseButtons(0)]);
}

#[test]
fn the_pointer_stops_at_the_screen_edges_and_a_host_tablet_sets_it() {
    let shared = shared();
    let mut pointer = Pointer::default();
    let mut inputs = vec![Input::Motion {
        dx: -32000,
        dy: 32000,
    }];
    pointer.convert(shared, &mut inputs, 1, TSC_HZ);
    assert_eq!(shared.position(), (0, 1599));
    let mut inputs = vec![Input::Move {
        x: POINTER_MAX,
        y: 0,
    }];
    pointer.convert(shared, &mut inputs, 2, TSC_HZ);
    assert_eq!(shared.position(), (2559, 0));
    assert_eq!(
        inputs,
        [Input::Move {
            x: tablet(2559, 2560),
            y: tablet(0, 1600)
        }]
    );
}

#[test]
fn fast_motion_gains_up_to_four_pixels_a_count() {
    let shared = shared();
    let mut pointer = Pointer::default();
    // One count a millisecond or slower: a pixel a count.
    let mut slow = vec![Input::Motion { dx: 1, dy: 0 }];
    pointer.convert(shared, &mut slow, TSC_HZ, TSC_HZ);
    let mut slow = vec![Input::Motion { dx: 1, dy: 0 }];
    pointer.convert(shared, &mut slow, TSC_HZ + TSC_HZ / 1000, TSC_HZ);
    assert_eq!(shared.position(), (1282, 800));
    // Five counts a millisecond: three pixels a count.
    let mut faster = vec![Input::Motion { dx: 10, dy: 0 }];
    pointer.convert(shared, &mut faster, TSC_HZ + 3 * TSC_HZ / 1000, TSC_HZ);
    assert_eq!(shared.position(), (1312, 800));
    // Far faster: four.
    let mut fastest = vec![Input::Motion { dx: 100, dy: 0 }];
    pointer.convert(shared, &mut fastest, TSC_HZ + 4 * TSC_HZ / 1000, TSC_HZ);
    assert_eq!(shared.position(), (1712, 800));
}

fn finger(id: u8, x_um: u32, y_um: u32) -> Finger {
    Finger {
        id,
        x_um,
        y_um,
        tip: true,
        confident: true,
    }
}

fn frame(time_us: u64, buttons: u8, fingers: &[Finger]) -> Input {
    Input::Touch(Frame::new(time_us, buttons, fingers))
}

/// Convert one touch frame scanned at `time_us`.
fn touch(
    pointer: &mut Pointer,
    shared: &Shared,
    time_us: u64,
    buttons: u8,
    fingers: &[Finger],
) -> Vec<Input> {
    let mut inputs = vec![frame(time_us, buttons, fingers)];
    pointer.convert(shared, &mut inputs, time_us * 1000 + 1, TSC_HZ);
    inputs
}

#[test]
fn one_finger_moves_the_host_pointer_and_the_guest_trackpad_sees_none() {
    let shared = shared();
    let mut pointer = Pointer::default();
    // Landing moves nothing.
    let mut at = |time, x, y| touch(&mut pointer, shared, time, 0, &[finger(3, x, y)]);
    assert_eq!(at(1_000_000, 50_000, 40_000), []);
    // 320 um right and 160 um up over 50 ms: ten and five counts, slow, a
    // pixel a count.
    assert_eq!(
        at(1_050_000, 50_320, 39_840),
        [Input::Move {
            x: tablet(1290, 2560),
            y: tablet(795, 1600)
        }]
    );
    // A frame with the finger where it was gives no move.
    assert_eq!(at(1_060_000, 50_320, 39_840), []);
    assert_eq!(shared.position(), (1290, 795));
}

#[test]
fn a_fast_finger_follows_the_mouse_curve() {
    let shared = shared();
    let mut pointer = Pointer::default();
    touch(
        &mut pointer,
        shared,
        1_000_000,
        0,
        &[finger(1, 10_000, 50_000)],
    );
    touch(
        &mut pointer,
        shared,
        1_050_000,
        0,
        &[finger(1, 10_032, 50_000)],
    );
    assert_eq!(shared.position(), (1281, 800));
    // 1600 um in 10 ms: five counts a millisecond, three pixels a count.
    touch(
        &mut pointer,
        shared,
        1_060_000,
        0,
        &[finger(1, 11_632, 50_000)],
    );
    assert_eq!(shared.position(), (1431, 800));
}

#[test]
fn a_palm_beside_one_finger_does_not_stop_it_and_moves_nothing_alone() {
    let shared = shared();
    let mut pointer = Pointer::default();
    let palm = |x_um| Finger {
        confident: false,
        ..finger(9, x_um, 90_000)
    };
    touch(&mut pointer, shared, 1_000_000, 0, &[palm(10_000)]);
    touch(&mut pointer, shared, 1_050_000, 0, &[palm(20_000)]);
    assert_eq!(shared.given(), 0);
    touch(
        &mut pointer,
        shared,
        1_060_000,
        0,
        &[palm(20_000), finger(1, 50_000, 40_000)],
    );
    touch(
        &mut pointer,
        shared,
        1_110_000,
        0,
        &[palm(20_000), finger(1, 50_320, 40_000)],
    );
    assert_eq!(shared.position(), (1290, 800));
}

#[test]
fn a_mouse_and_a_touchpad_press_share_the_tablet_buttons() {
    let shared = shared();
    let mut pointer = Pointer::default();
    let mut inputs = vec![Input::MouseButtons(0b010)];
    pointer.convert(shared, &mut inputs, 1, TSC_HZ);
    // A press before any move takes the host's position with it.
    let middle = Input::Move {
        x: tablet(1280, 2560),
        y: tablet(800, 1600),
    };
    assert_eq!(inputs, [middle, Input::Buttons(0b010)]);
    touch(
        &mut pointer,
        shared,
        1_000_000,
        0,
        &[finger(1, 50_000, 40_000)],
    );
    assert_eq!(
        touch(
            &mut pointer,
            shared,
            1_010_000,
            1,
            &[finger(1, 50_000, 40_000)]
        )[0],
        Input::Buttons(0b011)
    );
    let mut inputs = vec![Input::MouseButtons(0)];
    pointer.convert(shared, &mut inputs, 2_000_000_000, TSC_HZ);
    assert_eq!(inputs, [Input::Buttons(0b001)]);
}

/// Give the guest each position, as the input service does.
fn give(shared: &Shared, positions: &[(i32, i32)]) {
    for &(x, y) in positions {
        shared.place(x, y);
    }
}

#[test]
fn a_still_pointer_finds_the_hotspot_and_then_shows_at_the_hosts_position() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(500, 400)]);
    tracker.tick(10);
    // The guest caught up: its pointer's origin is the position less the
    // hotspot (8, 6).
    tracker.observe(&at((492, 394)), SCREEN, 10 + STILL_TICKS);
    assert!(tracker.locked());
    give(shared, &[(510, 420)]);
    let shown = tracker.place(&at((492, 394)), SCREEN).unwrap();
    assert_eq!(
        (shown.source, shown.destination),
        (
            Rect {
                x: 0,
                y: 0,
                width: 128,
                height: 128
            },
            Rect {
                x: 502,
                y: 414,
                width: 128,
                height: 128
            }
        )
    );
    assert_eq!(shown.surface, at((0, 0)).surface);
    let counts = shared.take();
    assert_eq!(
        (counts.locks, counts.locked, counts.hotspot),
        (1, true, (8, 6))
    );
}

#[test]
fn a_pointer_past_the_top_left_shows_the_part_on_the_screen() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(300, 300)]);
    tracker.tick(0);
    tracker.observe(&at((290, 280)), SCREEN, STILL_TICKS + 1);
    assert!(tracker.locked());
    give(shared, &[(4, 2)]);
    let shown = tracker.place(&at((290, 280)), SCREEN).unwrap();
    assert_eq!(
        (shown.source, shown.destination),
        (
            Rect {
                x: 6,
                y: 18,
                width: 122,
                height: 110
            },
            Rect {
                x: 0,
                y: 0,
                width: 122,
                height: 110
            }
        )
    );
    // And past the bottom right, the part on the screen.
    give(shared, &[(2559, 1599)]);
    let shown = tracker.place(&at((290, 280)), SCREEN).unwrap();
    assert_eq!(
        shown.destination,
        Rect {
            x: 2549,
            y: 1579,
            width: 11,
            height: 21
        }
    );
}

#[test]
fn a_placement_the_guest_clipped_at_an_edge_is_read_as_its_whole_surface() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(3, 50)]);
    tracker.tick(0);
    // The pointer at x 3 with hotspot (10, 20): the guest leaves out the
    // seven columns left of the screen.
    let clipped = pointer(128, (7, 0, 121, 128), (0, 30));
    tracker.observe(&clipped, SCREEN, STILL_TICKS + 1);
    assert_eq!(shared.take().hotspot, (10, 20));
}

#[test]
fn a_lagging_guest_keeps_the_hotspot_and_its_distance_is_counted() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(500, 400)]);
    tracker.tick(0);
    tracker.observe(&at((492, 394)), SCREEN, STILL_TICKS + 1);
    shared.take();
    let path: Vec<(i32, i32)> = (1..=40).map(|step| (500 + 3 * step, 400 + step)).collect();
    give(shared, &path);
    // The guest shows the tenth position while the host is at the fortieth.
    tracker.observe(&at((530 - 8, 410 - 6)), SCREEN, STILL_TICKS + 2);
    assert!(tracker.locked());
    let counts = shared.take();
    assert_eq!(
        (counts.guest_moves, counts.diverged_samples, counts.misses),
        (1, 1, 0)
    );
    // From (530, 410) to (620, 440).
    assert_eq!(counts.diverged_most, 94);
}

#[test]
fn three_moving_placements_that_share_one_candidate_set_the_hotspot() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    let hotspot = (12, 9);
    // A curve: no two of its points stand the same way apart as another two.
    let path: Vec<(i32, i32)> = (0..60)
        .map(|step| (800 + 4 * step, 600 + step * step / 8))
        .collect();
    give(shared, &path[..20]);
    let origin = |at: (i32, i32)| ((at.0 - hotspot.0) as u32, (at.1 - hotspot.1) as u32);
    tracker.observe(&at(origin(path[12])), SCREEN, 1);
    give(shared, &path[20..]);
    tracker.observe(&at(origin(path[41])), SCREEN, 2);
    // Two placements may share a candidate by chance: a third confirms it.
    assert!(!tracker.locked());
    tracker.observe(&at(origin(path[55])), SCREEN, 3);
    assert!(tracker.locked());
    assert_eq!(shared.take().hotspot, hotspot);
}

#[test]
fn a_straight_line_leaves_the_hotspot_open_until_the_path_turns() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    let hotspot = (12, 9);
    let origin = |at: (i32, i32)| ((at.0 - hotspot.0) as u32, (at.1 - hotspot.1) as u32);
    let line: Vec<(i32, i32)> = (0..30).map(|step| (800 + 2 * step, 600)).collect();
    give(shared, &line);
    tracker.observe(&at(origin(line[10])), SCREEN, 1);
    tracker.observe(&at(origin(line[20])), SCREEN, 2);
    assert!(!tracker.locked());
    let turn: Vec<(i32, i32)> = (1..30).map(|step| (858, 600 + 2 * step)).collect();
    give(shared, &turn);
    tracker.observe(&at(origin(turn[15])), SCREEN, 3);
    assert!(tracker.locked());
    assert_eq!(shared.take().hotspot, hotspot);
}

#[test]
fn a_new_shape_at_rest_takes_its_own_hotspot() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(500, 400)]);
    tracker.tick(0);
    tracker.observe(&at((492, 394)), SCREEN, STILL_TICKS + 1);
    // An I-beam: its hotspot is its middle.
    tracker.observe(&at((436, 336)), SCREEN, STILL_TICKS + 2);
    assert!(tracker.locked());
    let counts = shared.take();
    assert_eq!(
        (counts.hotspot, counts.shapes, counts.locks, counts.misses),
        ((64, 64), 1, 2, 1)
    );
}

#[test]
fn a_move_the_guest_made_itself_becomes_the_hosts_position() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(500, 400)]);
    tracker.tick(0);
    tracker.observe(&at((492, 394)), SCREEN, STILL_TICKS + 1);
    // An app warps the pointer to (1500, 900).
    tracker.observe(&at((1492, 894)), SCREEN, 2 * STILL_TICKS + 2);
    assert!(tracker.locked());
    assert_eq!(shared.position(), (1500, 900));
    let counts = shared.take();
    assert_eq!((counts.warps, counts.hotspot), (1, (8, 6)));
}

#[test]
fn a_layer_that_is_no_pointer_shows_as_the_guest_placed_it_and_keeps_the_hotspot() {
    let shared = shared();
    let mut tracker = Tracker::new(shared);
    give(shared, &[(500, 400)]);
    tracker.tick(0);
    tracker.observe(&at((492, 394)), SCREEN, STILL_TICKS + 1);
    assert!(tracker.locked());
    // A video in layer 1: large, and scaled.
    let mut video = pointer(1024, (0, 0, 1024, 576), (100, 100));
    assert_eq!(tracker.place(&video, SCREEN), None);
    video.surface.width = 64;
    video.surface.height = 64;
    video.source = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };
    assert_eq!(tracker.place(&video, SCREEN), None);
    tracker.observe(&video, SCREEN, STILL_TICKS + 2);
    assert!(tracker.locked());
    assert_eq!(
        tracker
            .place(&at((492, 394)), SCREEN)
            .map(|shown| shown.destination.x),
        Some(492)
    );
    // A sprite cut from the middle of its surface is not a whole pointer.
    let sprite = pointer(128, (32, 32, 32, 32), (600, 600));
    assert_eq!(Shape::of(&sprite, SCREEN), None);
}

/// A 1920 by 1080 monitor at 1x, as Pajerito79's (0.6.5 test 3).
const MONITOR: (u32, u32) = (1920, 1080);

fn monitor() -> &'static Shared {
    let shared = Box::leak(Box::new(Shared::new()));
    shared.enable();
    shared.set_screen(MONITOR.0, MONITOR.1);
    shared
}

/// Where WindowServer puts its 128 by 128 pointer layer for position `p`
/// with `hotspot`: at `p - hotspot`, held whole on the screen, its image
/// drawn that much further across the surface. Near the bottom edge, where
/// the Dock is, the layer stays at y 952 whatever the position.
fn kept_on_screen(p: (i32, i32), hotspot: (i32, i32)) -> (u32, u32) {
    (
        (p.0 - hotspot.0).clamp(0, MONITOR.0 as i32 - 128) as u32,
        (p.1 - hotspot.1).clamp(0, MONITOR.1 as i32 - 128) as u32,
    )
}

/// Where the display shows the pointer's tip: the surface's origin on the
/// screen plus where the guest drew the tip in it, `guest - origin` for its
/// placement at `origin` for position `guest`.
fn tip(shown: &Layer, origin: (u32, u32), guest: (i32, i32)) -> (i32, i32) {
    (
        shown.destination.x as i32 - shown.source.x as i32 + guest.0 - origin.0 as i32,
        shown.destination.y as i32 - shown.source.y as i32 + guest.1 - origin.1 as i32,
    )
}

/// Run the guest along `path`, a position given each step, the guest
/// placing its pointer every second step for the position `lag` steps back
/// with the hotspot `hotspot(step)` of the image it shows then. After each
/// step, every step whose display showed the guest's own pointer, or the
/// tip anywhere but at the host's position.
fn follow(
    shared: &'static Shared,
    tracker: &mut Tracker,
    path: &[(i32, i32)],
    lag: usize,
    hotspot: impl Fn(usize) -> (i32, i32),
) -> Vec<(usize, String)> {
    let mut wrong = Vec::new();
    let mut now = 10 * STILL_TICKS;
    let mut last = None;
    for (step, &position) in path.iter().enumerate() {
        give(shared, &[position]);
        now += 1;
        tracker.tick(now);
        if step >= lag && step % 2 == 0 {
            let guest = path[step - lag];
            let origin = kept_on_screen(guest, hotspot(step - lag));
            tracker.observe(&at(origin), MONITOR, now);
            last = Some((origin, guest));
        }
        let Some((origin, guest)) = last else {
            continue;
        };
        match tracker.place(&at(origin), MONITOR) {
            None => wrong.push((
                step,
                alloc::format!(
                    "step {step}: the guest's own pointer shown at {guest:?}, the host's at {position:?}"
                ),
            )),
            Some(shown) => {
                let tip = tip(&shown, origin, guest);
                if !near(tip, position) {
                    wrong.push((
                        step,
                        alloc::format!(
                            "step {step}: the tip shown at {tip:?}, the host's at {position:?}"
                        ),
                    ));
                }
            }
        }
    }
    wrong
}

/// A tracker that learned `hotspot` with the pointer at rest at `at`.
fn learned(shared: &'static Shared, hotspot: (i32, i32), at: (i32, i32)) -> Tracker {
    let mut tracker = Tracker::new(shared);
    give(shared, &[at]);
    tracker.tick(0);
    tracker.observe(
        &self::at(kept_on_screen(at, hotspot)),
        MONITOR,
        STILL_TICKS + 1,
    );
    assert!(tracker.locked());
    shared.take();
    tracker
}

fn none_wrong(wrong: &[(usize, String)]) {
    let lines: Vec<&String> = wrong.iter().map(|(_, line)| line).take(8).collect();
    assert!(wrong.is_empty(), "{} steps wrong: {lines:?}", wrong.len());
}

#[test]
fn along_a_dock_at_the_bottom_edge_the_pointer_stays_at_the_hosts_position() {
    let shared = monitor();
    let arrow = (5, 5);
    let mut tracker = learned(shared, arrow, (900, 500));
    // Down into the Dock, along it one way and back with the hand's small
    // wobble, then up out of it again: the 0.6.5 tracker showed the
    // guest's own lagging pointer or the tip off by up to 80 pixels at 712
    // of these 810 steps, and read hotspots like (5, 93).
    let mut path: Vec<(i32, i32)> = (0..110).map(|step| (900 + step, 500 + 5 * step)).collect();
    path.extend((0..300).map(|step| (1010 - 3 * step, 1045 + step % 7)));
    path.extend((0..300).map(|step| (110 + 3 * step, 1045 - step % 5)));
    path.extend((0..100).map(|step| (1010 + step, 1040 - 6 * step)));
    none_wrong(&follow(shared, &mut tracker, &path, 6, |_| arrow));
    let counts = shared.take();
    assert_eq!(
        (counts.locked, counts.hotspot, counts.locks, counts.misses),
        (true, arrow, 0, 0)
    );
    assert!(counts.edges > 250, "{counts:?}");
}

#[test]
fn straight_down_and_up_inside_the_dock_the_pointer_stays_at_the_hosts_position() {
    let shared = monitor();
    let arrow = (5, 5);
    let mut tracker = learned(shared, arrow, (700, 900));
    // Every position in the band below y 957 places the layer at y 952:
    // the lag the guest showed away from the edge picks the one it drew.
    let mut path: Vec<(i32, i32)> = (0..40).map(|step| (700 + 2 * step, 900 + step)).collect();
    path.extend((0..30).map(|step| (780, 940 + 4 * step)));
    path.extend((0..30).map(|step| (780, 1060 - 4 * step)));
    path.extend((0..40).map(|step| (780 + 2 * step, 940 - step)));
    none_wrong(&follow(shared, &mut tracker, &path, 4, |_| arrow));
    assert_eq!(shared.take().hotspot, arrow);
}

#[test]
fn along_the_menu_bar_and_down_the_right_edge_the_pointer_stays_at_the_hosts_position() {
    let shared = monitor();
    let arrow = (5, 5);
    let mut tracker = learned(shared, arrow, (1000, 300));
    let mut path: Vec<(i32, i32)> = (0..100).map(|step| (1000 + step, 300 - 3 * step)).collect();
    path.extend((0..200).map(|step| (1100 + 4 * step, 2 + step % 3)));
    path.extend((0..80).map(|step| (1900 + step % 4, 3 + 5 * step)));
    path.extend((0..100).map(|step| (1900 - 4 * step, 400 + step)));
    none_wrong(&follow(shared, &mut tracker, &path, 6, |_| arrow));
    let counts = shared.take();
    assert_eq!((counts.hotspot, counts.locks, counts.misses), (arrow, 0, 0));
}

#[test]
fn a_new_shape_while_moving_keeps_the_pointer_at_the_hosts_position_until_its_hotspot_is_certain() {
    let shared = monitor();
    let arrow = (5, 5);
    // A pointing hand over a link: its tip is further in.
    let hand = (13, 2);
    let mut tracker = learned(shared, arrow, (400, 300));
    // A hand's path, never straight for long.
    let mut path = vec![(400, 300)];
    for step in 0..300 {
        let (x, y) = path[step];
        path.push((x + 2 + (step % 3) as i32, y + ((step * 7) % 5) as i32 - 1));
    }
    let wrong = follow(shared, &mut tracker, &path, 6, |step| {
        if (100..200).contains(&step) {
            hand
        } else {
            arrow
        }
    });
    // The display never shows the guest's own pointer, and the tip stands
    // off by the hotspots' difference at most until three of the new
    // shape's placements share its hotspot, both ways.
    assert!(
        wrong.iter().all(|(_, line)| !line.contains("own pointer")),
        "{wrong:?}"
    );
    let late: Vec<&(usize, String)> = wrong
        .iter()
        .filter(|&&(step, _)| !(106..=114).contains(&step) && !(206..=214).contains(&step))
        .collect();
    assert!(late.is_empty(), "{late:?}");
    let counts = shared.take();
    assert_eq!((counts.hotspot, counts.locks), (arrow, 2));
}

#[test]
fn a_stray_placement_moves_nothing() {
    let shared = monitor();
    let arrow = (5, 5);
    let mut tracker = learned(shared, arrow, (400, 300));
    let path: Vec<(i32, i32)> = (0..40)
        .map(|step| (400 + 3 * step, 300 + 2 * step))
        .collect();
    give(shared, &path);
    tracker.tick(10 * STILL_TICKS);
    // One placement no hotspot explains, while the pointer moves.
    tracker.observe(&at((1300, 700)), MONITOR, 10 * STILL_TICKS + 1);
    let shown = tracker.place(&at((1300, 700)), MONITOR).unwrap();
    assert_eq!((shown.destination.x, shown.destination.y), (512, 373));
    let counts = shared.take();
    assert_eq!(
        (counts.locked, counts.hotspot, counts.misses, counts.locks),
        (true, arrow, 1, 0)
    );
}
