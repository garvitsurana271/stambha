use super::*;
use crate::usb::bluetooth::{Binding, Pipe, State};
use alloc::{collections::VecDeque, vec, vec::Vec};
use core::cell::Cell;

/// A controller whose clock moves 100 us at each look, answering from
/// scripted events and EP0 reads.
#[derive(Default)]
struct Model {
    control: Vec<([u8; 8], Vec<u8>)>,
    events: VecDeque<Vec<u8>>,
    reads: VecDeque<Vec<u8>>,
    clock: Cell<u64>,
    closed: usize,
}

impl Io for Model {
    fn validate(&self) -> Result<(), BlockError> {
        Ok(())
    }
    fn control(&mut self, setup: [u8; 8], packet: &[u8]) -> Result<(), BlockError> {
        self.control.push((setup, packet.to_vec()));
        Ok(())
    }
    fn control_read(&mut self, setup: [u8; 8]) -> Result<Vec<u8>, BlockError> {
        assert_eq!(setup, mediatek::WMT_EVENT_READ);
        Ok(self.reads.pop_front().unwrap_or_default())
    }
    fn receive(&mut self, pipe: Pipe) -> Result<Option<Vec<u8>>, BlockError> {
        Ok(match pipe {
            Pipe::Event => self.events.pop_front(),
            Pipe::Acl => None,
        })
    }
    fn write_acl(&mut self, _: &[u8]) -> Result<(), BlockError> {
        Ok(())
    }
    fn quiesce_bulk(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
    fn close(&mut self) -> Result<(), BlockError> {
        self.closed += 1;
        Ok(())
    }
    fn now_us(&self) -> u64 {
        let now = self.clock.get() + 100;
        self.clock.set(now);
        now
    }
}

fn binding() -> Binding {
    super::super::tests::binding(false)
}

#[test]
fn a_controller_without_a_linux_hook_is_only_closed() {
    assert_eq!(Plan::of(None), Plan::Nothing);
    let mut hci = Hci::from_io(binding(), Model::default());
    let done = hci.shutdown(1_000_000).unwrap();
    assert_eq!((done.plan, done.status), (Plan::Nothing, None));
    assert!(hci.io.control.is_empty());
    assert_eq!(hci.io.closed, 1);
    assert_eq!(hci.state(), State::Closed);
}

#[test]
fn hci_reset_waits_for_its_own_completion_like_btintel_shutdown_combined() {
    let mut model = Model::default();
    // A vendor event and a NOP credit grant come first.
    model.events.extend([
        vec![0xff, 1, 0],
        vec![0x0e, 3, 1, 0, 0],
        vec![0x0e, 4, 1, 0x03, 0x0c, 0x00],
    ]);
    let mut hci = Hci::from_io(binding(), model);
    let done = hci.shutdown_with(Plan::Reset, 1_000_000).unwrap();
    assert_eq!((done.plan, done.status), (Plan::Reset, Some(0)));
    assert_eq!(
        hci.io.control,
        vec![([0x20, 0, 0, 0, 0, 0, 3, 0], vec![0x03, 0x0c, 0])]
    );
    assert_eq!(hci.state(), State::Closed);
}

#[test]
fn a_controller_that_never_answers_is_left_at_the_budget() {
    let mut hci = Hci::from_io(binding(), Model::default());
    let error = hci.shutdown_with(Plan::Reset, 50_000).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Usb(BlockError::Timeout));
    // The clock moved past the budget and no further.
    assert!(hci.io.clock.get() < 60_000, "{}", hci.io.clock.get());
    let mut hci = Hci::from_io(binding(), Model::default());
    let error = hci.shutdown_with(Plan::FunctionOff, 50_000).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Usb(BlockError::Timeout));
}

#[test]
fn mediatek_turns_its_wmt_function_off_like_btmtk_usb_shutdown() {
    let mut model = Model::default();
    model.reads.extend([vec![], vec![0xe4, 5, 2, 6, 1, 0, 0]]);
    let mut hci = Hci::from_io(binding(), model);
    let done = hci.shutdown_with(Plan::FunctionOff, 1_000_000).unwrap();
    assert_eq!((done.plan, done.status), (Plan::FunctionOff, None));
    // WMT FUNC_CTRL (6), flag 0, one parameter byte 0, through 0xfc6f.
    assert_eq!(
        hci.io.control,
        vec![(
            [0x20, 0, 0, 0, 0, 0, 9, 0],
            vec![0x6f, 0xfc, 6, 1, 6, 2, 0, 0, 0]
        )]
    );
    assert_eq!(hci.state(), State::Closed);
}
