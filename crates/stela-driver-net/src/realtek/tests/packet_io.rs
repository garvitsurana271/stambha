// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) 2026 Stela contributors
//! Packet io cases.
use super::*;

/// An RTL8169S over `registers` and `memory`, its rings in `memory`.
fn modelled(registers: &mut [u32], memory: &mut [u64], signalled: bool) -> Realtek {
    modelled_as(0x0080_0000, false, registers, memory, signalled)
}

/// The chip TxConfig `identity` names over `registers` and `memory`, its
/// rings in `memory`: the receive ring as the start lays it out
/// (`Ring::receive_ring`) when `started`, else packed.
fn modelled_as(
    identity: u32,
    started: bool,
    registers: &mut [u32],
    memory: &mut [u64],
    signalled: bool,
) -> Realtek {
    use crate::bus::dma::RegionAllocator;
    let start = memory.as_mut_ptr() as u64;
    // SAFETY: the caller owns both allocations for the driver's lifetime.
    let (device, mut dma) = unsafe {
        (
            Mmio::new(registers.as_mut_ptr() as u64, size_of_val(&registers[..])),
            RegionAllocator::new(start..start + (memory.len() * 8) as u64),
        )
    };
    let revision = revision::detect(identity).unwrap();
    let receive = match started {
        true => Ring::receive_ring(&mut dma, true),
        false => Ring::new(&mut dma, true),
    };
    Realtek {
        device,
        clock: crate::timing::model(Clock {
            ticks_per_microsecond: 1,
        }),
        receive: ManuallyDrop::new(receive.unwrap()),
        transmit: ManuallyDrop::new(Ring::new(&mut dma, true).unwrap()),
        mac: Mac([2, 0, 0, 0, 0, 1]),
        link: RuntimeLink::default(),
        revision,
        warnings: Vec::new(),
        function: 0,
        location: "model".into(),
        signalled,
        msix: None,
        events: Events::default(),
        fetch_left: false,
        jam: Jam::default(),
        link_per_run: false,
    }
}

/// The state line reads BMSR, whose latched link drop is what an RTL8125's
/// or RTL8126's link poll looks for, while an RTL8168H's link comes from the
/// MAC.
#[test]
fn only_a_chip_whose_link_poll_reads_no_bmsr_states_itself_while_its_link_is_up() {
    for (xid, states) in [
        (0x541u32, true),
        (0x609, false),
        (0x641, false),
        (0x649, false),
    ] {
        let mut registers = vec![0u32; 64];
        let mut memory = vec![0u64; 262_144];
        let net = modelled_as(xid << 20, false, &mut registers, &mut memory, true);
        assert_eq!(net.states_while_up(), states, "XID {xid:x}");
    }
}

/// The empty receive's acknowledgement counts the ring's exhaustion and the
/// FIFO's overflow, and the failure report's line carries them with the
/// interrupt registers and both rings' positions.
#[test]
fn the_diagnostic_counts_the_receive_events_an_empty_receive_acknowledged() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; 262_144];
    let pending = RX_DESCRIPTORS_EMPTY | RX_FIFO_OVERFLOW;
    registers[INTERRUPT_STATUS / 4] |= u32::from(pending) << 16;
    let mut net = modelled(&mut registers, &mut memory, true);
    net.receive.initialize(true);
    net.transmit.initialize(false);
    assert_eq!(net.receive(), Ok(None));
    let line = net.diagnostic().unwrap();
    for part in [
        "isr=0x50 ",
        "rx buffers=2048 next=0 own=dddd taken=0 dropped=0 misplaced=0 resyncs=0 skipped=0 device_owned=256",
        "tx next=0 device_owned=0",
        "descriptors_empty=1 fifo_overflow=1 receive_error=0 link_change=0",
        "signalled=true",
    ] {
        assert!(line.contains(part), "{part} in {line}");
    }
}

/// The acknowledgement an empty receive makes writes back the whole status
/// it read, as Linux's `rtl_ack_events` does: the receive ring's exhaustion
/// (RxDescUnavail, bit 4) and the receive FIFO's overflow (RxFIFOOver,
/// bit 6) among the events, so a receiver that ran out starts again. The
/// 2.5G chips' status is 32 bits wide. Nothing is written when no event is
/// pending, or when the function has left the bus and reads all ones.
#[test]
fn acknowledge_writes_back_the_whole_status_at_its_width() {
    let time = Time::default();
    for (version, register, width, pending) in [
        (
            46,
            INTERRUPT_STATUS,
            2,
            u32::from(RX_OK | LINK_CHANGE | 1 << 2 | 1 << 4 | 1 << 6),
        ),
        (61, NBASE_INTERRUPT_STATUS, 4, 0x0021_0051),
    ] {
        let model = Model::ready(&time);
        let status = |value: u32| {
            let mut s = model.state.borrow_mut();
            s.bytes[register..register + width].copy_from_slice(&value.to_le_bytes()[..width]);
            s.writes.clear();
        };
        let hardware = Hardware::new(&model, &time, revision(version), 0);
        status(pending);
        assert_eq!(hardware.acknowledge(), pending as u16, "{version}");
        assert_eq!(
            model.state.borrow().writes,
            [(register, pending, width as u8)],
            "{version}"
        );
        for quiet in [0, u32::MAX] {
            status(quiet);
            assert_eq!(hardware.acknowledge(), 0, "{version} {quiet:#x}");
            assert!(
                model.state.borrow().writes.is_empty(),
                "{version} {quiet:#x}"
            );
        }
    }
}

#[test]
fn transmit_without_carrier_is_refused_and_leaves_the_ring_untouched() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; 262_144];
    let mut net = modelled(&mut registers, &mut memory, false);
    net.transmit.initialize(false);
    let descriptors = net.transmit.descriptors.bytes().to_vec();
    assert_eq!(net.transmit(&[0; 60]), Err(LinkError::NoCarrier));
    assert_eq!(net.transmit.descriptors.bytes(), descriptors);
    assert_eq!(registers[TX_POLL / 4], 0);
}

/// A descriptor the controller still owns makes the next send busy at once,
/// and the ring is left as it was.
#[test]
fn a_descriptor_the_controller_still_owns_makes_a_send_busy() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; 262_144];
    let mut net = modelled(&mut registers, &mut memory, false);
    net.transmit.initialize(false);
    net.transmit.transmit(&[1; 60]).unwrap();
    let owned = net.transmit.descriptors.read::<u32>(0);
    net.transmit.descriptors.write(DESCRIPTOR, owned); // the next slot, after the one sent
    let descriptors = net.transmit.descriptors.bytes().to_vec();
    assert_eq!(net.transmit.transmit(&[2; 60]), Err(LinkError::Busy));
    assert_eq!(net.transmit.descriptors.bytes(), descriptors);
}

/// A dropped adapter closes its receive and asks for the MAC reset, as
/// `rtl8169_down` does; one whose function left the bus reads all ones and
/// gets no write.
#[test]
fn dropping_an_adapter_resets_it_and_a_lost_one_gets_no_write() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; 262_144];
    registers[RX_CONFIG / 4] = RX_FIFO_THRESHOLD | RX_ACCEPT_MASK;
    drop(modelled(&mut registers, &mut memory, false));
    assert_eq!(registers[RX_CONFIG / 4], RX_FIFO_THRESHOLD);
    assert_ne!(registers[COMMAND / 4].to_le_bytes()[COMMAND % 4] & RESET, 0);
    let mut registers = vec![u32::MAX; 64];
    drop(modelled(&mut registers, &mut memory, false));
    assert!(registers.iter().all(|&word| word == u32::MAX));
}

/// The stack's path refills its own buffer in place across the ring wrap,
/// and leaves it unchanged when nothing arrived or the link failed.
#[test]
fn receive_reusing_refills_the_callers_buffer_across_the_wrap() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; 262_144];
    let mut net = modelled(&mut registers, &mut memory, false);
    net.receive.initialize(true);
    let mut reused = Vec::with_capacity(MAX_FRAME);
    let storage = reused.as_ptr();
    let mut last = Vec::new();
    for sequence in 0..(DESCRIPTORS * 2 + 3) {
        let frame = vec![sequence as u8; 60 + sequence % 64];
        net.receive.deliver(&frame);
        if sequence % 2 == 0 {
            assert_eq!(net.receive(), Ok(Some(frame.clone())));
        } else {
            assert_eq!(net.receive_reusing(&mut reused), Ok(true));
            assert_eq!(reused, frame);
            assert_eq!(reused.as_ptr(), storage);
            last = frame;
        }
    }
    assert_eq!(net.receive_reusing(&mut reused), Ok(false));
    assert_eq!(reused, last);
    net.link.failure = Some(BlockError::Timeout);
    assert!(net.receive_reusing(&mut reused).is_err());
    assert_eq!(reused, last);
}

/// An RTL8168H (XID 541) starts in Linux's fetch mode on Linux's receive
/// layout. A descriptor that comes back complete and error-free while its
/// own buffer was never written is dropped and counted, and the driver
/// then clears `RX_MULTI_EN` once: the frames after it arrive in the mode
/// that received on a chip that misplaced them. A frame that did reach
/// its buffer changes nothing.
#[test]
fn a_frame_that_missed_its_buffer_is_dropped_and_ends_multiple_fetch() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; (DESCRIPTORS * (RECEIVE_BUFFER + BUFFER) + (1 << 16)) / 8];
    let linux = receive_config(46) | RX_ACCEPT;
    assert_eq!(linux, 0xcf0e);
    registers[RX_CONFIG / 4] = linux;
    let mut net = modelled_as(0x5410_0000, true, &mut registers, &mut memory, false);
    assert_eq!(net.revision.version, 46);
    assert!(net.receive.linux_layout());
    net.receive.initialize(true);
    net.receive.deliver(&[0x55; 60]);
    assert_eq!(net.receive(), Ok(Some(vec![0x55; 60])));
    assert_eq!(registers[RX_CONFIG / 4], linux);
    // Complete, error-free, 60 bytes and the FCS: the buffer as offered.
    let index = net.receive.next();
    net.receive
        .descriptors
        .write(index * DESCRIPTOR, FIRST | LAST | 64);
    assert_eq!(net.receive(), Ok(None));
    assert_eq!((net.receive.misplaced, net.receive.dropped), (1, 1));
    assert_eq!(registers[RX_CONFIG / 4], linux & !RX_MULTI_EN);
    // The switch is made once: a later write of the register stays.
    registers[RX_CONFIG / 4] = linux;
    net.receive.deliver(&[0x66; 60]);
    assert_eq!(net.receive(), Ok(Some(vec![0x66; 60])));
    let index = net.receive.next();
    net.receive
        .descriptors
        .write(index * DESCRIPTOR, FIRST | LAST | 64);
    assert_eq!(net.receive(), Ok(None));
    assert_eq!(net.receive.misplaced, 2);
    assert_eq!(registers[RX_CONFIG / 4], linux);
    let line = net.diagnostic().unwrap();
    assert!(
        line.contains("rx buffers=16384 next=4 own=dddd taken=4 dropped=2 misplaced=2"),
        "{line}"
    );
}

/// An RTL8168H (XID 541) that skipped the slot the driver waits on and
/// went on writing the slots after it (boot 1 of 0.6.0: the guest got its
/// frames in runs of exactly 256, a full ring late, and no DHCP answer).
/// The driver follows it at its second empty look and takes those frames
/// in order at once, where it waited until the chip came round to the
/// skipped slot after the other 255. The skipped slot stays offered.
#[test]
fn a_chip_that_skipped_the_drivers_slot_is_followed_without_waiting_a_full_ring() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; (DESCRIPTORS * (RECEIVE_BUFFER + BUFFER) + (1 << 16)) / 8];
    registers[RX_CONFIG / 4] = receive_config(46) | RX_ACCEPT;
    let mut net = modelled_as(0x5410_0000, true, &mut registers, &mut memory, false);
    assert_eq!(net.revision.version, 46);
    net.receive.initialize(true);
    net.transmit.initialize(false);
    // Broadcasts, as a DHCP offer or an ARP request arrives.
    let frame = |n: u8| {
        let mut frame = vec![0xff; 6];
        frame.extend_from_slice(&[2, 0, 0, 0, 0, n, 0x08, 0x00]);
        frame.resize(60, n);
        frame
    };
    // Slot 0 left with the chip, ten frames in the slots after it.
    for n in 1..=10u8 {
        net.receive.deliver_at(usize::from(n), &frame(n));
    }
    // The first empty look only notes it.
    assert_eq!(net.receive(), Ok(None));
    assert_eq!(net.receive.next(), 0);
    for n in 1..=10u8 {
        assert_eq!(net.receive(), Ok(Some(frame(n))), "frame {n}");
    }
    assert_eq!(net.receive(), Ok(None));
    assert_eq!((net.receive.resyncs, net.receive.skipped), (1, 1));
    assert_eq!(net.receive.next(), 11);
    // The skipped slot is still offered to the chip, as offered.
    assert_eq!(
        net.receive.descriptors.read::<u32>(0),
        OWN | (RECEIVE_BUFFER as u32 - 1)
    );
    // The fetch mode is left alone: no frame missed its buffer.
    assert_eq!(registers[RX_CONFIG / 4], receive_config(46) | RX_ACCEPT);
    let line = net.diagnostic().unwrap();
    assert!(
        line.contains("taken=10 dropped=0 misplaced=0 resyncs=1 skipped=1 "),
        "{line}"
    );
}

/// A completion that lands after a later one for an instant is not taken
/// for a skipped slot: one empty look sees it, the next takes both in
/// order, and the driver's slot never moves.
#[test]
fn an_out_of_order_completion_seen_once_moves_nothing() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; (DESCRIPTORS * (RECEIVE_BUFFER + BUFFER) + (1 << 16)) / 8];
    let mut net = modelled_as(0x5410_0000, true, &mut registers, &mut memory, false);
    net.receive.initialize(true);
    net.receive.deliver_at(1, &[0x22; 60]);
    assert_eq!(net.receive(), Ok(None));
    net.receive.deliver_at(0, &[0x11; 60]);
    assert_eq!(net.receive(), Ok(Some(vec![0x11; 60])));
    assert_eq!(net.receive(), Ok(Some(vec![0x22; 60])));
    assert_eq!(net.receive(), Ok(None));
    assert_eq!(net.receive(), Ok(None));
    assert_eq!((net.receive.resyncs, net.receive.skipped), (0, 0));
    assert_eq!(net.receive.next(), 2);
}

/// Pajerito79's RTL8168H (XID 541) on test 4 of 0.6.5: 17 slots taken,
/// six of them complete and error-free with their buffers never written
/// and one with the error summary. Each is offered back to the chip at the
/// driver's first look, and Linux's fetch mode is left at the first
/// unwritten one, as on test 3, where the same board received: no slot
/// the chip has handed back and the driver has looked at is kept from it.
/// Test 4 kept each unwritten slot from the chip for 2 ms (`late=0` on
/// every one of them: no data ever landed) and left the fetch mode only
/// after.
#[test]
fn an_unwritten_slot_goes_back_to_the_chip_at_the_first_look() {
    let mut registers = vec![0u32; 64];
    let mut memory = vec![0u64; (DESCRIPTORS * (RECEIVE_BUFFER + BUFFER) + (1 << 16)) / 8];
    let linux = receive_config(46) | RX_ACCEPT;
    registers[RX_CONFIG / 4] = linux;
    let mut net = modelled_as(0x5410_0000, true, &mut registers, &mut memory, false);
    net.receive.initialize(true);
    let unwritten = [1, 3, 4, 8, 11, 15];
    let mut frames = Vec::new();
    for index in 0..17usize {
        assert_eq!(net.receive.next(), index);
        if unwritten.contains(&index) || index == 16 {
            let error = if index == 16 { RX_RES } else { 0 };
            net.receive
                .descriptors
                .write(index * DESCRIPTOR, error | FIRST | LAST | 346);
            assert_eq!(net.receive(), Ok(None), "{index}");
            assert_eq!(net.receive.device_owned(), DESCRIPTORS, "{index}");
            assert_eq!(registers[RX_CONFIG / 4], linux & !RX_MULTI_EN, "{index}");
        } else {
            net.receive.deliver(&[index as u8; 60]);
            frames.push(net.receive().unwrap().unwrap());
        }
    }
    assert_eq!(frames.len(), 10);
    assert!(frames.iter().all(|frame| frame.len() == 60));
    let line = net.diagnostic().unwrap();
    assert!(
        line.contains(
            "rx buffers=16384 next=17 own=dddd taken=17 dropped=7 misplaced=6 resyncs=0 \
             skipped=0 device_owned=256"
        ),
        "{line}"
    );
}

/// An RTL8168H over `registers` and `memory` with its link up, on Linux's
/// receive layout, whose clock stands still: every frame a test delivers
/// arrives within one `RUN_LINK_US`.
fn rtl8168h(registers: &mut [u32], memory: &mut [u64], link_per_run: bool) -> Realtek {
    registers[RX_CONFIG / 4] = receive_config(46) | RX_ACCEPT;
    let up = LINK_STATUS | 0x10; // 1000BASE-T
    registers[PHY_STATUS / 4] = u32::from_le_bytes([up, 0, 0, 0]);
    let mut net = modelled_as(0x5410_0000, true, registers, memory, false);
    net.clock = crate::timing::model(Clock {
        ticks_per_microsecond: u64::MAX,
    });
    // The speed is already configured: only the looks themselves are here.
    net.link.status = Some(up);
    net.receive.initialize(true);
    net.transmit.initialize(false);
    net.link_per_run = link_per_run;
    net
}

/// The registers [`rtl8168h`] is over, and the rings' memory.
fn rtl8168h_memory() -> (Vec<u32>, Vec<u64>) {
    (
        vec![0; 64],
        vec![0; (DESCRIPTORS * (RECEIVE_BUFFER + BUFFER) + (1 << 16)) / 8],
    )
}

/// The registers `body` reads, in order.
fn reads_of(body: impl FnOnce()) -> Vec<usize> {
    let reads = Rc::new(RefCell::new(Vec::new()));
    let log = reads.clone();
    watch_reads(move |offset| log.borrow_mut().push(offset), body);
    reads.take()
}

/// What a run of received frames costs in register reads over PCIe: a
/// PHYstatus read per frame, or with `--realtek-link-per-run` one per run,
/// whatever its length, across the ring's wrap. The empty look that ends a
/// run costs the same two reads either way, the link and the events, and
/// the frames are the same.
#[test]
fn a_run_of_frames_reads_the_link_once_with_the_option_and_per_frame_without() {
    for frames in [1, 3, 8, 64, 200] {
        for (link_per_run, per_run) in [(false, frames), (true, 1)] {
            let (mut registers, mut memory) = rtl8168h_memory();
            let mut net = rtl8168h(&mut registers, &mut memory, link_per_run);
            for run in 0..3 {
                let first = net.receive.next();
                for n in 0..frames {
                    net.receive
                        .deliver_at((first + n) % DESCRIPTORS, &[(run * 7 + n) as u8; 60]);
                }
                let reads = reads_of(|| {
                    for n in 0..frames {
                        assert_eq!(net.receive(), Ok(Some(vec![(run * 7 + n) as u8; 60])));
                    }
                });
                assert_eq!(reads, vec![PHY_STATUS; per_run], "{frames} {link_per_run}");
                let empty = reads_of(|| assert_eq!(net.receive(), Ok(None)));
                assert_eq!(empty, [PHY_STATUS, INTERRUPT_STATUS], "{link_per_run}");
            }
            assert_eq!((net.receive.dropped, net.receive.misplaced), (0, 0));
        }
    }
}

/// With `--realtek-link-per-run` the link's read of a run comes after its
/// first descriptor was seen complete and before the frame is copied. Here
/// the frame's data is still on its way when the descriptor completes, and
/// lands ahead of the answer to the chip's next register read, as PCIe
/// orders the two: the frame is taken whole. A carrier look or a send
/// just before does not stand in for that read.
#[test]
fn the_first_frame_of_a_run_is_copied_after_a_read_that_followed_its_completion() {
    let (mut registers, mut memory) = rtl8168h_memory();
    let mut net = rtl8168h(&mut registers, &mut memory, true);
    for n in 1..=4u8 {
        assert!(net.carrier());
        assert_eq!(net.transmit(&[n; 60]), Ok(()));
        let index = net.receive.next();
        let buffer = net.receive.descriptors.read::<u64>(index * DESCRIPTOR + 8) as *mut u8;
        net.receive
            .descriptors
            .write(index * DESCRIPTOR, FIRST | LAST | 64);
        let received = watch_reads(
            // SAFETY: the slot's 16 KiB buffer in this test's memory, which
            // nothing borrows while the driver reads a register.
            move |_| unsafe { buffer.write_bytes(n, 64) },
            || net.receive(),
        );
        assert_eq!(received, Ok(Some(vec![n; 60])));
        assert_eq!(net.receive(), Ok(None));
    }
    assert_eq!((net.receive.dropped, net.receive.misplaced), (0, 0));
}

/// A frame that completes while a run goes on was not covered by the run's
/// read, so it gets one of its own, though no `RUN_LINK_US` has passed: here
/// its data too lands only ahead of the answer to a read. The frames of the
/// first read cost none.
#[test]
fn a_frame_that_completes_during_a_run_waits_for_a_read_of_its_own() {
    let (mut registers, mut memory) = rtl8168h_memory();
    let mut net = rtl8168h(&mut registers, &mut memory, true);
    for n in 0..3 {
        net.receive.deliver_at(n, &[n as u8; 60]);
    }
    let reads = reads_of(|| assert_eq!(net.receive(), Ok(Some(vec![0; 60]))));
    assert_eq!(reads, [PHY_STATUS]);
    let buffer = net.receive.descriptors.read::<u64>(3 * DESCRIPTOR + 8) as *mut u8;
    net.receive
        .descriptors
        .write(3 * DESCRIPTOR, FIRST | LAST | 64);
    let reads = reads_of(|| {
        assert_eq!(net.receive(), Ok(Some(vec![1; 60])));
        assert_eq!(net.receive(), Ok(Some(vec![2; 60])));
    });
    assert_eq!(reads, []);
    let received = watch_reads(
        // SAFETY: the slot's 16 KiB buffer in this test's memory, which
        // nothing borrows while the driver reads a register.
        move |_| unsafe { buffer.write_bytes(9, 64) },
        || net.receive(),
    );
    assert_eq!(received, Ok(Some(vec![9; 60])));
    assert_eq!((net.receive.dropped, net.receive.misplaced), (0, 0));
}

/// A chip that has completed a descriptor without writing its buffer is
/// read per frame again, option or not.
#[test]
fn a_misplaced_frame_ends_the_link_read_per_run() {
    let (mut registers, mut memory) = rtl8168h_memory();
    let mut net = rtl8168h(&mut registers, &mut memory, true);
    net.receive.descriptors.write(0, FIRST | LAST | 64);
    // The empty look after it is a full one: the link again, and the events.
    let reads = reads_of(|| assert_eq!(net.receive(), Ok(None)));
    assert_eq!(reads, [PHY_STATUS, PHY_STATUS, INTERRUPT_STATUS]);
    assert_eq!(net.receive.misplaced, 1);
    for n in 0..5 {
        net.receive.deliver_at(1 + n, &[n as u8; 60]);
    }
    let reads = reads_of(|| {
        for n in 0..5 {
            assert_eq!(net.receive(), Ok(Some(vec![n as u8; 60])));
        }
    });
    assert_eq!(reads, [PHY_STATUS; 5]);
}

/// Sends read the link each, with the option too, and a link that dropped
/// refuses the next one at once.
#[test]
fn a_send_still_looks_at_the_link_each_time_with_the_link_read_per_run() {
    let (mut registers, mut memory) = rtl8168h_memory();
    let link = registers.as_mut_ptr();
    let mut net = rtl8168h(&mut registers, &mut memory, true);
    net.receive.deliver(&[1; 60]);
    assert_eq!(net.receive(), Ok(Some(vec![1; 60])));
    let reads = reads_of(|| {
        for n in 0..4 {
            assert_eq!(net.transmit(&[n; 60]), Ok(()));
        }
    });
    assert_eq!(reads, [PHY_STATUS; 4]);
    // SAFETY: the model's own register memory.
    unsafe { link.add(PHY_STATUS / 4).write_volatile(0) };
    assert_eq!(net.transmit(&[9; 60]), Err(LinkError::NoCarrier));
}

/// A function that left the bus reads all ones: a run's first look and any
/// empty look say so, and every receive after it fails too.
#[test]
fn a_lost_chip_is_seen_at_a_runs_first_frame_with_the_link_read_per_run() {
    for frame in [true, false] {
        let (mut registers, mut memory) = rtl8168h_memory();
        let link = registers.as_mut_ptr();
        let mut net = rtl8168h(&mut registers, &mut memory, true);
        // SAFETY: the model's own register memory.
        unsafe { link.add(PHY_STATUS / 4).write_volatile(u32::MAX) };
        if frame {
            net.receive.deliver(&[1; 60]);
        }
        assert!(net.receive().is_err());
        net.receive.deliver(&[2; 60]);
        assert!(net.receive().is_err());
        assert_eq!(net.receive.taken, 0);
    }
}

/// The state line says the option is on and how often the link was read,
/// beside the frames taken; without it the line is as it was.
#[test]
fn the_state_line_counts_link_reads_only_with_the_link_read_per_run() {
    for link_per_run in [false, true] {
        let (mut registers, mut memory) = rtl8168h_memory();
        let mut net = rtl8168h(&mut registers, &mut memory, link_per_run);
        assert_eq!(net.link_per_run(), link_per_run);
        for n in 0..10 {
            net.receive.deliver_at(n, &[n as u8; 60]);
        }
        while net.receive().unwrap().is_some() {}
        // The PHY's words time out on the still clock's plain memory.
        let line = net.diagnostic().unwrap();
        assert!(line.contains(" taken=10 dropped=0 misplaced=0 "), "{line}");
        assert_eq!(
            line.ends_with(" link_per_run=true link_reads=2"),
            link_per_run,
            "{line}"
        );
        assert_eq!(line.contains("link_per_run"), link_per_run, "{line}");
    }
}

/// Moving the receive signal rewrites the entry the start kept and touches
/// no chip register; without a kept entry the signal stays and the driver
/// says so.
#[test]
fn a_retarget_rewrites_the_kept_msix_entry_and_no_chip_register() {
    let message = MsiMessage {
        address: 0xfee0_a000,
        data: 0x63,
    };
    let mut registers: Vec<u32> = (0..64).map(|n| 0x5a00_0000 | n).collect();
    let before = registers.clone();
    let mut memory = vec![0u64; 262_144];
    let mut table = [0xfee0_0000u32, 0, 0x63, 0];
    let mut net = modelled(&mut registers, &mut memory, true);
    assert!(!net.retarget(message));
    // SAFETY: `table` outlives the driver, which alone uses the entry.
    net.msix = Some(unsafe { Mmio::new(table.as_mut_ptr() as u64, MSIX_ENTRY_BYTES as usize) });
    assert!(net.retarget(message));
    let entry = net.msix.as_ref().unwrap();
    assert_eq!(
        [0, 4, 8, 12].map(|at| entry.read32(at)),
        [0xfee0_a000, 0, 0x63, 0]
    );
    assert_eq!(
        (0..64)
            .map(|n| net.device.read32(n * 4))
            .collect::<Vec<_>>(),
        before
    );
}

/// The entry kept is the table's first, in the BAR and at the offset the
/// capability names; a function with MSI alone, or whose table is not
/// mapped, keeps none. Without the boot option, or for a function that does
/// not signal, none is kept either and its capabilities are not read.
#[test]
fn the_kept_entry_is_the_one_the_msix_capability_names() {
    let mut table = vec![0u32; 1024];
    table[512 + 2] = 0x63;
    let start = table.as_mut_ptr() as u64;
    let bar = pci::Bar::Memory {
        address: start,
        size: 4096,
        prefetchable: false,
        wide: true,
    };
    let mut bars = [None; 6];
    bars[4] = Some(bar);
    let msi = pci::Msi {
        offset: 0x50,
        vectors: 1,
        wide: true,
    };
    let msix = pci::MsiX {
        offset: 0xb0,
        vectors: 4,
        table_bar: 4,
        table_offset: 2048,
        pending_bar: 4,
        pending_offset: 3072,
    };
    let interrupts = pci::Interrupts {
        msi: Some(msi),
        msix: Some(msix),
    };
    let mut handoff = Handoff {
        firmware: None,
        completion: None,
        network: None,
        ecam: Vec::new(),
        mapped: core::iter::once(start..start + 4096).collect(),
        dma: 0..0,
        clock: Clock {
            ticks_per_microsecond: 1,
        },
    };
    let entry = msix_entry(&handoff, &bars, interrupts).unwrap();
    assert_eq!((entry.read32(8), entry.len()), (0x63, 16));
    let kept = movable_entry(true, true, &handoff, &bars, || Some(interrupts)).unwrap();
    assert_eq!(kept.read32(8), 0x63);
    assert!(movable_entry(true, true, &handoff, &bars, || None).is_none());
    for (signalled, allowed) in [(true, false), (false, true), (false, false)] {
        let unread = || panic!("the capabilities were read");
        assert!(movable_entry(signalled, allowed, &handoff, &bars, unread).is_none());
    }
    let by_msi = pci::Interrupts {
        msix: None,
        ..interrupts
    };
    assert!(msix_entry(&handoff, &bars, by_msi).is_none());
    handoff.mapped.clear();
    assert!(msix_entry(&handoff, &bars, interrupts).is_none());
}
