//! The last faults of the one guest process that drives a watched device
//! from EL0, as a DriverKit driver does its PCI function: when macOS says
//! the driver crashed, the boot log can name the instruction. The process
//! is known by its TTBR0, taken at its accesses to the device's window
//! ([`watch`]). Only addresses are kept, the frame chain's return addresses
//! among them, and the reason it gives the kernel when it ends itself
//! ([`Abort`]).
use super::*;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The return addresses kept for each fault.
pub const FRAMES: usize = 8;
const KEPT: usize = 4;
/// What a [`Fault`] packs into: its PC, LR, fault address and syndrome,
/// then the frames.
const WORDS: usize = 4 + FRAMES;
/// User addresses have 47 bits; the rest is a pointer's signature.
const USER: u64 = (1 << 47) - 1;
/// TTBR0's table: not its ASID, which a process may change.
const TABLE: u64 = (1 << 48) - 2;
/// The most of an [`Abort`]'s reason kept, in bytes.
const REASON: usize = 192;
/// The system calls a process ends itself with (xnu `syscalls.master`):
/// exit, kill, `__pthread_kill`, terminate_with_payload and
/// abort_with_payload, whose X4 is the reason string.
const ENDS: [u64; 5] = [1, 37, 328, 520, ABORT_WITH_PAYLOAD];
const ABORT_WITH_PAYLOAD: u64 = 521;
const TERMINATE_WITH_PAYLOAD: u64 = 520;

static WINDOW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static SPACE: AtomicU64 = AtomicU64::new(0);
static ACCESS_PC: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static FAULTS: [[AtomicU64; WORDS]; KEPT] = [const { [const { AtomicU64::new(0) }; WORDS] }; KEPT];

static ABORT: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];
static ABORT_REASON: [AtomicU8; REASON] = [const { AtomicU8::new(0) }; REASON];

/// Whether `before`, the instruction before an SVC, names one of the system
/// calls that end a process, as their libsystem stubs do (MOV X16 or W16).
pub(super) fn aborts(before: u32) -> bool {
    const MOVZ_W16: u32 = 0x5280_0010;
    before & 0x7fe0_001f == MOVZ_W16 && ENDS.contains(&u64::from(before >> 5 & 0xffff))
}

/// The system call the process ended itself with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Abort {
    pub call: u64,
    /// Where its stub was called, and the return addresses above.
    pub lr: u64,
    pub frames: [u64; FRAMES],
    /// X0 and X1: the reason's namespace and code, or the status or signal.
    pub arguments: [u64; 2],
    /// The reason's printable text, empty without one.
    pub reason: alloc::string::String,
}

/// The process's last [`Abort`], once.
pub fn take_abort() -> Option<Abort> {
    let call = ABORT[0].swap(0, Relaxed);
    let word = |at: usize| ABORT[at].load(Relaxed);
    (call != 0).then(|| Abort {
        call,
        lr: word(1),
        frames: core::array::from_fn(|frame| word(4 + frame)),
        arguments: [word(2), word(3)],
        reason: ABORT_REASON
            .iter()
            .map(|byte| byte.load(Relaxed))
            .take_while(|&byte| byte != 0)
            .map(char::from)
            .collect(),
    })
}

/// One fault taken from EL0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    pub pc: u64,
    pub lr: u64,
    pub address: u64,
    pub syndrome: u64,
    /// The return addresses up the frame chain, 0 past its end.
    pub frames: [u64; FRAMES],
}

/// Watch the process that accesses `bytes` at physical address `start`.
pub fn watch(start: u64, bytes: u64) {
    WINDOW[0].store(start, Relaxed);
    WINDOW[1].store(start.saturating_add(bytes), Relaxed);
}

/// The PC of the process's last access to the device, and its last faults,
/// oldest first; both start over.
pub fn take() -> (u64, impl Iterator<Item = Fault>) {
    SPACE.store(0, Relaxed);
    let next = NEXT.load(Relaxed);
    let faults = (0..KEPT).filter_map(move |index| {
        let slot = &FAULTS[next.wrapping_add(index) % KEPT];
        let pc = slot[0].swap(0, Relaxed);
        let word = |at: usize| slot[at].load(Relaxed);
        (pc != 0).then(|| Fault {
            pc,
            lr: word(1),
            address: word(2),
            syndrome: word(3),
            frames: core::array::from_fn(|frame| word(4 + frame)),
        })
    });
    (ACCESS_PC.swap(0, Relaxed), faults)
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// A device access at `physical`: from EL0 to the watched window, its
    /// process is the one whose faults are kept.
    pub(super) fn note_user_access(&self, physical: u64) {
        if physical < WINDOW[1].load(Relaxed)
            && physical >= WINDOW[0].load(Relaxed)
            && self.cpu.pstate.el == 0
        {
            SPACE.store(self.user_table(), Relaxed);
            ACCESS_PC.store(self.cpu.pc, Relaxed);
        }
    }

    fn user_table(&self) -> u64 {
        self.cpu.controls(self.cpu.regime()).ttbr0 & TABLE
    }

    /// An exception about to be taken: an abort, an undefined instruction,
    /// a pointer authentication or alignment fault, or a BRK of the watched
    /// process is kept, and the system call it ends itself with.
    pub(super) fn note_user_fault(&mut self, exception: &Exception) {
        let space = SPACE.load(Relaxed);
        if space == 0
            || self.cpu.pstate.el != 0
            || exception.vector != Vector::Synchronous
            || !matches!(
                exception.syndrome >> 26 & 0x3f,
                0x00 | 0x15 | 0x1c | 0x20 | 0x22 | 0x24 | 0x26 | 0x3c
            )
            || self.user_table() != space
        {
            return;
        }
        if exception.syndrome >> 26 & 0x3f == 0x15 {
            let call = self.cpu.state.x[16];
            if ENDS.contains(&call) {
                self.note_user_abort(call);
            }
            return;
        }
        let mut words = [0; WORDS];
        words[0] = exception.return_address;
        words[1] = self.cpu.state.x[30] & USER;
        words[2] = exception.fault_address.unwrap_or(0);
        words[3] = exception.syndrome;
        self.user_frames(&mut words[4..]);
        let slot = &FAULTS[NEXT.fetch_add(1, Relaxed) % KEPT];
        for (kept, word) in slot.iter().zip(words).rev() {
            kept.store(word, Relaxed);
        }
    }

    /// Keep the system call `call` the watched process ends itself with. A
    /// crash handler's later call does not replace the abort's reason.
    fn note_user_abort(&mut self, call: u64) {
        if ABORT[0].load(Relaxed) != 0 {
            return;
        }
        let x = self.cpu.state.x;
        let mut words = [call, x[30] & USER, x[0], x[1], 0, 0, 0, 0, 0, 0, 0, 0];
        self.user_frames(&mut words[4..]);
        let mut text = match call {
            ABORT_WITH_PAYLOAD => x[4],
            TERMINATE_WITH_PAYLOAD => x[5],
            _ => 0,
        } & USER;
        for kept in &ABORT_REASON {
            let mut byte = [0];
            if text != 0
                && let Translated::Mapped(mapped) = self.translate_data(text, Access::Read)
            {
                self.host.read_ram(mapped.physical, &mut byte);
                text += 1;
            }
            kept.store(
                match byte[0] {
                    0 => 0,
                    byte @ b' '..=b'~' => byte,
                    _ => b'?',
                },
                Relaxed,
            );
            if byte[0] == 0 {
                break;
            }
        }
        for (kept, word) in ABORT.iter().zip(words).rev() {
            kept.store(word, Relaxed);
        }
    }

    /// The return addresses up the PE's frame chain.
    fn user_frames(&mut self, words: &mut [u64]) {
        let mut frame = self.cpu.state.x[29] & USER;
        for word in words {
            // A frame record is 16 bytes, aligned, so in one page.
            if frame == 0 || !frame.is_multiple_of(16) {
                break;
            }
            let Translated::Mapped(mapped) = self.translate_data(frame, Access::Read) else {
                break;
            };
            let mut record = [[0u8; 8]; 2];
            if !self
                .host
                .read_ram(mapped.physical, record.as_flattened_mut())
            {
                break;
            }
            let [above, lr] = record.map(|half| u64::from_le_bytes(half) & USER);
            *word = lr;
            if above <= frame {
                break;
            }
            frame = above;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{BASE, FakeHost, machine};
    use super::*;
    use crate::machine::exception::{Class, Pstate};
    use alloc::vec::Vec;

    /// Only the process that accessed the window, only its faults, the last
    /// four of them, once.
    #[test]
    fn the_last_faults_of_the_device_s_process_are_kept() {
        const DEVICE: u64 = 0x6_c100_0000;
        type Guest = Machine<FakeHost, NoDevices>;
        let mut machine = machine(&[0]);
        let space = |machine: &mut Guest, table: u64| {
            machine
                .cpu
                .registers
                .set(SystemRegister::TTBR0_EL1, 0, table)
        };
        let fault = |machine: &mut Guest, class: Class, pc: u64| {
            machine.cpu.pstate = Pstate::reset(0);
            machine.cpu.state.x[30] = 0xabcd_0000_0000_0000 | (pc + 4);
            let mut exception = Exception::synchronous(class, 7, pc);
            exception.fault_address = Some(0x4000);
            machine.note_user_fault(&exception);
        };
        watch(DEVICE, 0x1_0000);
        space(&mut machine, 0x11_0000);
        fault(&mut machine, Class::DataAbortLower, 0x1000);
        // The kernel's own access names no process, nor does one elsewhere.
        machine.cpu.pstate = Pstate::reset(1);
        machine.note_user_access(DEVICE);
        machine.cpu.pstate = Pstate::reset(0);
        machine.note_user_access(DEVICE + 0x1_0000);
        fault(&mut machine, Class::DataAbortLower, 0x1000);
        assert_eq!(take().1.count(), 0);
        machine.cpu.pc = 0x7770;
        machine.note_user_access(DEVICE + 0xfffc);
        fault(&mut machine, Class::SupervisorCall, 0x1ffc);
        for pc in [0x2000, 0x3000, 0x4000, 0x5000, 0x6000] {
            fault(&mut machine, Class::DataAbortLower, pc);
        }
        space(&mut machine, 0x22_0000);
        fault(&mut machine, Class::DataAbortLower, 0x9000);
        let (access, faults) = take();
        let faults: Vec<Fault> = faults.collect();
        assert_eq!(access, 0x7770);
        let places: Vec<_> = faults.iter().map(|fault| (fault.pc, fault.lr)).collect();
        assert_eq!(
            places,
            [0x3000, 0x4000, 0x5000, 0x6000].map(|pc| (pc, pc + 4))
        );
        assert_eq!(
            (faults[3].address, faults[3].syndrome >> 26),
            (0x4000, 0x24)
        );
        assert_eq!(take().1.count(), 0);

        // The process ends itself: its first such call is kept, with the
        // reason; its other calls, and another process's, are not.
        space(&mut machine, 0x11_0000);
        machine.note_user_access(DEVICE);
        let text = BASE + 0x100;
        assert!(machine.host.write_ram(text, b"MSIEpoch 2\nover 1\0"));
        machine.cpu.state.x[0] = 9;
        machine.cpu.state.x[4] = text;
        let call = |machine: &mut Guest, number: u64| {
            machine.cpu.state.x[16] = number;
            fault(machine, Class::SupervisorCall, 0x8000);
        };
        call(&mut machine, 4);
        assert_eq!(take_abort(), None);
        space(&mut machine, 0x22_0000);
        call(&mut machine, 521);
        assert_eq!(take_abort(), None);
        // Its ASID changed meanwhile.
        space(&mut machine, 0x7_0000_0000_0000 | 0x11_0000);
        call(&mut machine, 521);
        call(&mut machine, 1);
        let abort = take_abort().expect("kept");
        assert_eq!((abort.call, abort.lr, abort.arguments[0]), (521, 0x8004, 9));
        assert_eq!(abort.reason, "MSIEpoch 2?over 1");
        assert_eq!((take_abort(), take().1.count()), (None, 0));
        watch(0, 0);
    }

    /// Only the stubs of the calls that end a process leave native code.
    #[test]
    fn the_stubs_that_end_a_process_are_known_by_their_number() {
        let x16 = |number: u32| 0xd280_0010 | number << 5;
        assert!(
            [1, 37, 328, 520, 521]
                .iter()
                .all(|&number| aborts(x16(number)))
        );
        assert!(aborts(0x5280_4130), "mov w16, #521");
        assert!(![3, 4, 515, 522].iter().any(|&number| aborts(x16(number))));
        assert!(!aborts(0xd280_4121) && !aborts(0x9280_4130) && !aborts(0));
    }
}
