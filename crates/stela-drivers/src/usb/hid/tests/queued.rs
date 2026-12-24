//! An interface with several interrupt transfers queued: order, recovery,
//! stop and the slots' buffer.
use super::*;

const TRANSACTION_ERROR: u32 = 4;

fn keys(usage: u8) -> Vec<u8> {
    vec![1, 0, 0, usage, 0, 0, 0, 0, 0]
}

fn key(usage: u8, pressed: bool) -> Input {
    Input::Key { usage, pressed }
}

/// A keyboard whose first poll queued its transfers.
fn waiting_keyboard() -> (
    UsbInput,
    Rc<RefCell<model::CancelModel>>,
    Shared,
    TestRegion,
) {
    let (mut input, hardware, shared, dma) = numbered_keyboard();
    assert!(input.poll().is_empty());
    assert_eq!(input.queued.len(), QUEUED_REPORTS);
    (input, hardware, shared, dma)
}

#[test]
fn a_press_and_a_release_between_two_polls_both_arrive() {
    let (mut input, hardware, _shared, _dma) = waiting_keyboard();
    hardware
        .borrow_mut()
        .extend_events([keys(4), keys(0), keys(5)]);
    assert_eq!(
        hardware.borrow().incoming_events.len(),
        0,
        "the device gave all three before the poll"
    );
    assert_eq!(input.poll(), [key(4, true), key(4, false), key(5, true)]);
    assert_eq!(input.received(), 3);
    assert_eq!(input.queued.len(), QUEUED_REPORTS, "each is queued again");
}

/// Past the transfer ring's 255 entries, its Link TRB and every slot.
#[test]
fn reports_stay_in_order_across_many_ring_wraps() {
    let (mut input, hardware, _shared, _dma) = waiting_keyboard();
    let usages: Vec<u8> = (0..1_000u32).map(|n| 4 + (n % 26) as u8).collect();
    let mut polled = Vec::new();
    for burst in usages.chunks(7) {
        for usage in burst {
            hardware.borrow_mut().extend_events([keys(*usage), keys(0)]);
        }
        polled.extend(input.poll());
    }
    let expected: Vec<Input> = usages
        .iter()
        .flat_map(|usage| [key(*usage, true), key(*usage, false)])
        .collect();
    assert_eq!(polled, expected);
    assert!(input.first_error().is_none());
}

#[test]
fn one_poll_takes_a_bounded_number_of_reports_and_leaves_the_rest() {
    let (mut input, hardware, _shared, _dma) = waiting_keyboard();
    hardware
        .borrow_mut()
        .extend_events((0..40).map(|n| keys(if n % 2 == 0 { 4 } else { 0 })));
    let taken: Vec<usize> = (0..4).map(|_| input.poll_hid().reports.len()).collect();
    assert_eq!(taken, [REPORTS_PER_POLL, REPORTS_PER_POLL, 8, 0]);
}

/// A failed transfer ends every one behind it; those before it hold
/// reports the device will not send again.
#[test]
fn an_error_after_two_good_reports_delivers_both_and_queues_again() {
    for code in [TRANSACTION_ERROR, STALL] {
        let (mut input, hardware, shared, _dma) = waiting_keyboard();
        {
            let mut hardware = hardware.borrow_mut();
            hardware.extend_events([keys(4), keys(0)]);
            // More than the controller's soft retries absorb.
            hardware.transaction_errors[3] = 5;
            hardware.fail_waiting(3, code);
        }
        let mut polled = Vec::new();
        for _ in 0..16 {
            polled.extend(input.poll());
            if input.retry.is_some() {
                break;
            }
        }
        assert_eq!(polled, [key(4, true), key(4, false)], "code {code}");
        assert_eq!(
            input.first_error(),
            Some(BlockError::Device { status: code })
        );
        assert_eq!(input.state(), State::Running);
        assert!(input.queued.is_empty(), "the reset ended all of them");
        hardware.borrow_mut().transaction_errors[3] = 0;
        let clock = shared.borrow().clock;
        crate::test_clock::advance(clock, 20_000);
        assert!(input.poll().is_empty());
        assert_eq!(input.queued.len(), QUEUED_REPORTS);
        hardware.borrow_mut().extend_events([keys(5), keys(0)]);
        assert_eq!(input.poll(), [key(5, true), key(5, false)]);
    }
}

/// The controller refuses new transfers from the moment it notes a failed
/// one, which can be while the report before that one is taken.
#[test]
fn a_failure_noted_before_new_transfers_are_queued_does_not_stop_the_interface() {
    let (mut input, hardware, shared, _dma) = waiting_keyboard();
    {
        let mut hardware = hardware.borrow_mut();
        hardware.push_event(keys(4));
        hardware.fail_waiting(3, STALL);
    }
    // The last report this poll may take.
    let mut taken = REPORTS_PER_POLL - 1;
    assert_eq!(input.take_reports(0, &mut taken), Some(true));
    assert!(input.queue_reports());
    assert_eq!(
        input.queued.len(),
        QUEUED_REPORTS - 1,
        "the controller refused the transfer"
    );
    assert_eq!(input.state(), State::Running);
    assert_eq!(input.poll(), [key(4, true)]);
    assert!(input.retry.is_some() && !input.failed());
    let clock = shared.borrow().clock;
    crate::test_clock::advance(clock, 20_000);
    assert!(input.poll().is_empty());
    hardware.borrow_mut().push_event(keys(0));
    assert_eq!(input.poll(), [key(4, false)]);
}

/// Without the acknowledgement the controller may still write the slots.
#[test]
fn a_failed_recovery_keeps_every_queued_transfer_and_its_buffer() {
    let (mut input, hardware, _shared, _dma) = waiting_keyboard();
    let mut queued = input.queued.clone();
    let buffer = input.buffer.physical();
    {
        let mut hardware = hardware.borrow_mut();
        hardware.push_event(keys(4));
        hardware.fail = Some((xhci::SET_DEQUEUE, 19));
        hardware.fail_waiting(3, STALL);
    }
    assert_eq!(input.poll(), [key(4, true)]);
    assert_eq!(input.state(), State::Faulted);
    queued.pop_front();
    assert_eq!(input.queued, queued);
    assert_eq!(input.buffer.physical(), buffer);
    assert!(input.poll().is_empty());
    assert_eq!(input.queued, queued, "nothing is queued behind them");
}

#[test]
fn a_stop_forgets_every_queued_transfer_and_a_restart_queues_them_again() {
    let (mut input, hardware, _shared, _dma) = waiting_keyboard();
    hardware.borrow_mut().push_event(keys(4));
    assert_eq!(input.poll(), [key(4, true)]);
    assert_eq!(input.stop().unwrap(), [key(4, false)]);
    assert!(input.queued.is_empty());
    input.restart().unwrap();
    assert!(input.poll().is_empty());
    assert_eq!(input.queued.len(), QUEUED_REPORTS);
    hardware.borrow_mut().extend_events([keys(5), keys(0)]);
    assert_eq!(input.poll(), [key(5, true), key(5, false)]);
}

#[test]
fn a_keyboard_unplugged_with_its_transfers_queued_keeps_their_buffer() {
    let (mut input, hardware, shared, _dma) = waiting_keyboard();
    hardware.borrow_mut().push_event(keys(4));
    assert_eq!(input.poll(), [key(4, true)]);
    let queued = input.queued.clone();
    shared.borrow_mut().quarantine_slot(1);
    assert_eq!(input.poll(), [key(4, false)], "what it held is released");
    assert!(input.failed());
    assert_eq!(input.queued, queued);
}

/// An allocator that has no block larger than `most`.
struct Short(TestRegion, usize);

impl DmaAllocator for Short {
    fn allocate(&mut self, bytes: usize, align: usize) -> Result<DmaBuffer, BlockError> {
        if bytes > self.1 {
            return Err(BlockError::NoDmaMemory);
        }
        self.0.allocate(bytes, align)
    }
}

#[test]
fn short_dma_memory_gives_fewer_slots_down_to_one() {
    for (most, slots) in [(1024, 16), (1023, 8), (128, 2), (127, 1), (64, 1)] {
        let mut dma = Short(TestRegion::new(64 * 1024), most);
        let (_, stride, got) = report_slots(&mut dma, 64).unwrap();
        assert_eq!((stride, got), (64, slots), "at most {most} bytes");
    }
    let mut dma = Short(TestRegion::new(64 * 1024), 63);
    assert_eq!(
        report_slots(&mut dma, 64).err(),
        Some(BlockError::NoDmaMemory)
    );
}

#[test]
fn no_report_slot_crosses_64_kib() {
    for length in [1, 8, 9, 64, 3_000, 4_096, 5_000, 40_000, MAX_TD] {
        let mut dma = TestRegion::new(256 * 1024);
        // Whatever was allocated before leaves the next address unaligned.
        dma.allocate(8, 8).unwrap();
        let (buffer, stride, slots) = report_slots(&mut dma, length).unwrap();
        assert!(stride >= length && slots >= 1);
        for slot in 0..slots {
            let first = buffer.physical() + (slot * stride) as u64;
            let last = first + length as u64 - 1;
            assert_eq!(first / MAX_TD as u64, last / MAX_TD as u64);
            assert!(last < buffer.physical() + buffer.bytes().len() as u64);
        }
    }
}

/// A mouse that has moved in every millisecond answers each one in which a
/// transfer waits. With polls 4 ms apart one transfer took a quarter of
/// its reports, the last poll's motion among those still unread.
#[test]
fn a_device_with_a_report_every_millisecond_is_read_at_that_rate_between_polls() {
    for (slots, received) in [(1, 100), (QUEUED_REPORTS, 400)] {
        let (mut input, hardware, _shared, _dma) = numbered_keyboard();
        input.slots = slots;
        input.poll();
        for _poll in 0..100 {
            for millisecond in 0..4 {
                let mut hardware = hardware.borrow_mut();
                if hardware.active[3].is_some() {
                    hardware.complete(3, &keys(4 + millisecond));
                }
            }
            input.poll();
        }
        assert_eq!(input.received(), received, "{slots} slots");
    }
}
