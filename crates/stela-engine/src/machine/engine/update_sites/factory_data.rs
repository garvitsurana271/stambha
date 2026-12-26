//! `--guest-hide-fdr-failure`: a software update tolerates the factory data a
//! Stambha install never had, as Apple's restore does for a development
//! board.
//!
//! FDR is the per-device factory data Apple seals at manufacture; an install
//! made here has none. Apple's restore ramdisks accept that on a development
//! board when asked to (`FDRIgnoreDevBoardFailures`). A software update never
//! asks, and each of its functions that verifies or copies the data fails
//! it: the brain's `_recover_fdr_data` finds none, asks Apple's service for
//! the machine's and is refused, and its `_copy_fdr_images_for_staged_ean`
//! finds no trust object; patchd's `_migrate_fdr_data_prepare`, its `_commit`
//! and its own copy of `_copy_fdr_images_for_staged_ean` fail the same way in
//! the ramdisk.
//!
//! With this option each returns no error, which is also what each returns
//! on a device without FDR sealing entries. The function itself still runs,
//! so its own log shows what it found.
//!
//! These sites act on every return, with no caller to check, so the code
//! alone must tell the function apart from every other of every program. Its
//! last instructions do so only with the fields the linker placed
//! ([`Function::known`]): without them they are a stack check and an epilogue
//! that recur. So a build whose ending is not known is recognized by the
//! whole function ([`Function::digest`]), and only when exactly one matches.
//! Known endings act without that, since the function may be partly paged
//! out.
//!
//! A function may span two of the guest's pages, and XNU may have reclaimed
//! the one its `retab` is not in. The guest is then given the data abort a
//! read of that page takes: XNU pages the text in and returns to the `retab`,
//! which comes here again. A PE gives a call [`PAGE_INS`] of them in a row,
//! and [`PAGE_IN_CAP`] a second to all calls together, and none unless what
//! can be read is the function's. A program made to use those up could make an
//! update fail, and do no more.
//!
//! An ending that recurs may end a function some program calls often, so a
//! `retab` found to be another's is not looked at again for a second
//! ([`Others`]).
use super::code::{Ending, Fields, Hasher, PACIBSP, hex};
use super::log::Kind;
use super::{Before, *};

/// How a function returns its error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Clear {
    /// In `x0`.
    Result,
    /// Through a pointer its frame saved at `sp + offset`, below the stack
    /// pointer once the frame is popped, as it is at the `retab`. Only a
    /// signal taken in the few instructions since could overwrite it; the
    /// write is one the program itself may make, wherever it goes.
    OutError { offset: i64 },
}

/// A function that fails an update without FDR data.
pub(super) struct Function {
    pub(super) image: &'static str,
    pub(super) name: &'static str,
    /// Bytes from its entry (`pacibsp`) to its end.
    pub(super) bytes: u16,
    /// Its `retab`'s offset from its entry.
    pub(super) retab_at: u16,
    /// The digest of all of it, but for what the linker placed.
    pub(super) digest: [u8; 32],
    /// The code before its `retab`, but for what the linker placed: which
    /// functions to digest at a `retab`, no more.
    pub(super) tail: Ending,
    /// The code before its `retab` in the builds known, whole.
    pub(super) known: &'static [Ending],
    pub(super) clear: Clear,
}

/// The functions; at most 32, a bit each in [`Site::Tails`].
pub(super) const FUNCTIONS: &[Function] = &[
    // At 0x2fc98 in 26B131 and 26C62.
    Function {
        image: "MacUpdateBrain",
        name: "_recover_fdr_data",
        bytes: 0xcb8,
        retab_at: 0x460,
        digest: hex(b"419beb72be0752a72c388be787b87fde986f4ba1c845655269138ab6a6b5f5b9"),
        tail: Ending::new(
            60,
            Fields::Placed,
            0x91f7_cd80_8a6c_4a5c,
            b"bd4b4d29e60c4c96b3df6e3f0179beb73412245cfa30c7bc50afd84721b53c96",
        ),
        known: &[
            // 26B131.
            Ending::new(
                60,
                Fields::Exact,
                0x91f7_cd80_8a6c_4a5c,
                b"3eb55830bbe5dcccc25ef90aa7b137e4f9a4560ab8d74331c715eb6caa385035",
            ),
            // 26C62 and 26C91.
            Ending::new(
                60,
                Fields::Exact,
                0x91f7_cd80_8a6c_4a5c,
                b"6af06e8e8d981e698a2bcf5217d48d2d4d33e849d202662d756844d83d6590cf",
            ),
        ],
        clear: Clear::Result,
    },
    // At 0x31068 in 26B131 and 26C62. It returns its images, and its error
    // through `x1`, which it saves at `[sp, #0x10]` of its 0xa0-byte frame.
    Function {
        image: "MacUpdateBrain",
        name: "_copy_fdr_images_for_staged_ean",
        bytes: 0x4f4,
        retab_at: 0x4c4,
        digest: hex(b"a41e495e4812b9ee91bb0780f0d24bb3217b18ff8e44c0ca1ad19c54fd7f0af5"),
        tail: Ending::new(
            60,
            Fields::Placed,
            0x7faa_5cef_bc8d_63ba,
            b"41ae1450ac6bbe4ea84979213aa832431a2db43975cc249d1b1d7b2be36f3f1c",
        ),
        known: &[
            // 26B131.
            Ending::new(
                60,
                Fields::Exact,
                0x7faa_5cef_bc8d_63ba,
                b"e9d2258ae441b414038c3664e2ab0d37859dd1a2c455b7a084266263fd98da37",
            ),
            // 26C62 and 26C91.
            Ending::new(
                60,
                Fields::Exact,
                0x7faa_5cef_bc8d_63ba,
                b"728431b3250b7ad248e90e59215452685656069ece14aa421e7596f8760a8644",
            ),
        ],
        clear: Clear::OutError { offset: -0x90 },
    },
    // At 0x71a0 in 26B131, as in 26C62 and 26C91.
    Function {
        image: "patchd",
        name: "_migrate_fdr_data_prepare",
        bytes: 0x944,
        retab_at: 0x1a4,
        digest: hex(b"31c7a6f28136e35c01525e421ee5ad97a208697dc0e3cef8be6af2d2ccb4436a"),
        tail: Ending::new(
            60,
            Fields::Placed,
            0x91f7_cd80_8a6c_4a5c,
            b"26ec7eeed00d4cad8c716fb9261546f89f0de081957d9d6f838d524b1b085857",
        ),
        known: &[Ending::new(
            60,
            Fields::Exact,
            0x91f7_cd80_8a6c_4a5c,
            b"cdfa4942e62f3a83fdaed2d3f4fa9bc61ad0f231bb30746980cba72c80e6b98c",
        )],
        clear: Clear::Result,
    },
    // At 0x7ce4.
    Function {
        image: "patchd",
        name: "_migrate_fdr_data_commit",
        bytes: 0x1b4,
        retab_at: 0x1b0,
        digest: hex(b"3ae3ad56273f99e016cc667afdaa819cd75119c6fec3c0cc329574143429ca38"),
        tail: Ending::new(
            52,
            Fields::Placed,
            0xbce3_7849_016b_c65f,
            b"0e75b3a6e8d465a22834405f31f1a919df26bc3f810978813a22d1249c7f927d",
        ),
        known: &[Ending::new(
            52,
            Fields::Exact,
            0xbce3_7849_016b_c65f,
            b"7cb03daa2460bc77634aaea82b8437e55b8e986a16495ee136b34e22760b1781",
        )],
        clear: Clear::Result,
    },
    // At 0x7e98: the brain's function, built into patchd.
    Function {
        image: "patchd",
        name: "_copy_fdr_images_for_staged_ean",
        bytes: 0x4f4,
        retab_at: 0x4c4,
        digest: hex(b"1c6dbbb83d66d54205dd974832be9ca16a448779165a86366fbfb6c8e95daad4"),
        tail: Ending::new(
            64,
            Fields::Placed,
            0x7faa_5cef_bc8d_63ba,
            b"19d10f1bc60fcdccbec2147da44c5f25e2e3e187b83d476aaa3e6acd84f42c5d",
        ),
        known: &[Ending::new(
            64,
            Fields::Exact,
            0x7faa_5cef_bc8d_63ba,
            b"502c4b36150e62313af271ac2df6ff9f365f27f23b7562b7c3ae37f4717a9921",
        )],
        clear: Clear::OutError { offset: -0x90 },
    },
];

/// What the code before a `retab` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Site {
    /// It is this function's in a build known.
    Known(usize),
    /// It may be these functions', a bit each.
    Tails(u32),
}

/// The site `before` ends in.
pub(super) fn site(functions: &'static [Function], before: &Before) -> Option<Site> {
    let known = |function: &Function| function.known.iter().any(|ending| before.is(ending));
    if let Some(index) = functions.iter().position(known) {
        return Some(Site::Known(index));
    }
    let tails = functions
        .iter()
        .enumerate()
        .filter(|(_, function)| before.is(&function.tail))
        .fold(0, |bits, (index, _)| bits | 1 << index);
    (tails != 0).then_some(Site::Tails(tails))
}

/// Why a function that could not be read was not paged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unread {
    /// The function clears an error through a pointer saved below the stack
    /// pointer, which paging in (a sleep, a signal) may overwrite.
    OutError,
    /// What can be read is not the function's.
    Other,
    /// Its page does not fault as one the guest pages in, or maps now and
    /// still cannot be read.
    NotPageable,
    /// This call had its [`PAGE_INS`], or this second its [`PAGE_IN_CAP`].
    GaveUp,
}

impl Unread {
    pub(super) fn why(self) -> &'static str {
        match self {
            Self::OutError => "paging it in could overwrite the pointer to its error",
            Self::Other => "what can be read is another function",
            Self::NotPageable => "its page is not one the guest pages in",
            Self::GaveUp => "the guest was asked for it too often",
        }
    }
}

/// What [`Machine::digest_function`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Digested {
    /// The function's digest.
    As([u8; 32]),
    /// The `len` bytes at `at` could not be read.
    Unread { at: u64, len: u16 },
    /// No function starts there.
    NotFunction,
}

/// The bytes [`Machine::digest_function`] reads at once.
const CHUNK: usize = 256;
/// The page-in aborts one call is given in a row: a function spans two pages,
/// so one would do; two more for a page reclaimed again meanwhile.
pub(super) const PAGE_INS: u8 = 3;
/// The page-in aborts a PE gives in one second at most, whatever the calls.
pub(super) const PAGE_IN_CAP: u32 = 16;
/// The calls [`PageIns`] remembers.
const CALLS: usize = 8;

/// A call that was given page-in aborts, by its `retab`'s address and the
/// stack pointer there: both are the same each time the guest returns to that
/// `retab`, and one differs in another thread or call.
#[derive(Debug, Clone, Copy)]
struct Call {
    at: (u64, u64),
    aborts: u8,
    last: u64,
}

/// The page-in aborts a PE gave the guest. A call not counted for a second is
/// forgotten.
#[derive(Debug, Default)]
pub(super) struct PageIns {
    calls: [Option<Call>; CALLS],
    /// The call replaced when all are taken.
    next: usize,
    /// The current second's start and its aborts.
    second: (u64, u32),
}

impl PageIns {
    /// Whether the call `at` may be given one more abort at `now`, a second
    /// being `second` counts; if so it is counted.
    fn count(&mut self, at: (u64, u64), now: u64, second: u64) -> bool {
        let old = |then: u64| now.saturating_sub(then) >= second;
        for call in &mut self.calls {
            *call = call.filter(|call| !old(call.last));
        }
        if old(self.second.0) {
            self.second = (now, 0);
        }
        if self.second.1 >= PAGE_IN_CAP {
            return false;
        }
        if let Some(call) = self.calls.iter_mut().flatten().find(|call| call.at == at) {
            if call.aborts >= PAGE_INS {
                return false;
            }
            call.aborts += 1;
            call.last = now;
        } else {
            let place = self.calls.iter().position(Option::is_none);
            self.calls[place.unwrap_or(self.next)] = Some(Call {
                at,
                aborts: 1,
                last: now,
            });
            if place.is_none() {
                self.next = (self.next + 1) % CALLS;
            }
        }
        self.second.1 += 1;
        true
    }

    fn forget(&mut self, at: (u64, u64)) {
        for call in &mut self.calls {
            *call = call.filter(|call| call.at != at);
        }
    }
}

/// The `retab`s [`Others`] remembers.
const OTHERS: usize = 8;

/// `retab`s that end other functions than the table's, by physical address,
/// each until a count. What lies there may change meanwhile, so none is
/// remembered long.
#[derive(Debug, Default)]
pub(super) struct Others {
    until: [(u64, u64); OTHERS],
    next: usize,
}

impl Others {
    fn has(&self, physical: u64, now: u64) -> bool {
        self.until
            .iter()
            .any(|&(at, until)| at == physical && now < until)
    }

    fn add(&mut self, physical: u64, until: u64) {
        self.until[self.next] = (physical, until);
        self.next = (self.next + 1) % OTHERS;
    }
}

/// What [`Machine::which_function`] decided.
enum Which {
    /// The `retab` ends this function.
    Function(usize),
    /// Another function.
    Another,
    /// It cannot be told.
    None,
    /// The guest takes this step's abort and comes back.
    PagedIn(Step),
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// At a `retab` at `physical` before which the code is `site`: clear the
    /// error the function returns. The return then completes as usual
    /// (`None`), unless the guest must page the function in first.
    pub(super) fn factory_data_site(&mut self, site: Site, physical: u64) -> Option<Step> {
        let now = self.now();
        let index = match site {
            Site::Known(index) => index,
            Site::Tails(_) if self.update_sites.others.has(physical, now) => return None,
            Site::Tails(tails) => match self.which_function(tails) {
                Which::Function(index) => index,
                Which::Another => {
                    let second = self.profile.counter_frequency.max(1);
                    self.update_sites
                        .others
                        .add(physical, now.saturating_add(second));
                    return None;
                }
                Which::None => return None,
                Which::PagedIn(step) => return Some(step),
            },
        };
        let kept = match self.update_sites.tables.factory_data[index].clear {
            Clear::Result => {
                self.cpu.state.x[0] = 0;
                None
            }
            Clear::OutError { offset } => {
                let saved = self.cpu.state.sp.wrapping_add_signed(offset);
                let mut pointer = [0; 8];
                let read = self.read_guest(saved, &mut pointer);
                // A caller may pass no pointer, and keeps its error where it
                // likes: its frame, another's or the heap.
                match u64::from_le_bytes(pointer) {
                    _ if !read => Some(saved),
                    0 => None,
                    error if error.is_multiple_of(8) && self.write_virtual(error, &[0; 8]) => None,
                    error => Some(error),
                }
            }
        };
        match kept {
            None => self.note_update_site(Kind::FactoryData(index), 0),
            Some(at) => self.note_update_site(Kind::FactoryDataKept(index), at),
        }
        None
    }

    /// Which of the functions `tails` (a bit each) the `retab` at the PC
    /// ends: the one whose digest matches in full, if only one does.
    fn which_function(&mut self, tails: u32) -> Which {
        let functions = self.update_sites.tables.factory_data;
        let call = (self.cpu.pc, self.cpu.state.sp);
        let candidates = || (0..functions.len()).filter(move |index| tails & 1 << index != 0);
        for last in [false, true] {
            let mut matched = None;
            let mut unread = None;
            for index in candidates() {
                let function = &functions[index];
                let entry = call.0.wrapping_sub(u64::from(function.retab_at));
                match self.digest_function(entry, function.bytes) {
                    Digested::As(digest) if digest == function.digest => {
                        if matched.replace(index).is_some() {
                            self.note_update_site(Kind::FactoryDataTwo, 0);
                            return Which::None;
                        }
                    }
                    Digested::As(_) | Digested::NotFunction => {}
                    Digested::Unread { at, len } => {
                        unread = unread.or(Some((index, entry, at, len)));
                    }
                }
            }
            if let Some(index) = matched {
                self.update_sites.page_ins.forget(call);
                return Which::Function(index);
            }
            let Some((index, entry, at, len)) = unread else {
                self.note_update_site(Kind::FactoryDataOther, 0);
                return Which::Another;
            };
            let why = match self.page_in(&functions[index], entry, at, len) {
                Ok(Some(step)) => {
                    self.note_update_site(Kind::FactoryDataPagedIn(index), at);
                    return Which::PagedIn(step);
                }
                // Another PE paged it in meanwhile: digest it once more.
                Ok(None) if !last => continue,
                Ok(None) => Unread::NotPageable,
                Err(why) => why,
            };
            self.note_update_site(Kind::FactoryDataUnread(index, why), at);
            return match why {
                Unread::Other => Which::Another,
                _ => Which::None,
            };
        }
        Which::None
    }

    /// The digest of the function of `len` bytes at `entry`.
    fn digest_function(&mut self, entry: u64, len: u16) -> Digested {
        if !entry.is_multiple_of(INSTRUCTION) {
            return Digested::NotFunction;
        }
        let mut hasher = Hasher::new(len, Fields::Placed);
        let mut chunk = [0; CHUNK];
        for start in (0..len).step_by(CHUNK) {
            let bytes = &mut chunk[..CHUNK.min(usize::from(len - start))];
            let at = entry.wrapping_add(u64::from(start));
            if !self.read_guest(at, bytes) {
                return Digested::Unread {
                    at,
                    len: bytes.len() as u16,
                };
            }
            for (index, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
                let word = u32::from_le_bytes(*word);
                if start == 0 && index == 0 && word != PACIBSP {
                    return Digested::NotFunction;
                }
                hasher.word(word);
            }
        }
        Digested::As(hasher.finish())
    }

    /// Read `bytes` at `address` in the current regime, across at most one
    /// fetch page boundary, whatever the access flags say.
    pub(super) fn read_guest(&mut self, address: u64, bytes: &mut [u8]) -> bool {
        let page_end = (address | (FETCH_PAGE - 1)).wrapping_add(1);
        let first = (page_end.wrapping_sub(address) as usize).min(bytes.len());
        let (head, tail) = bytes.split_at_mut(first);
        [(address, head), (page_end, tail)]
            .into_iter()
            .filter(|(_, part)| !part.is_empty())
            .all(|(at, part)| {
                self.aged(at, Access::Read)
                    .is_some_and(|physical| self.host.read_ram(physical, part))
            })
    }

    /// Give the guest the data abort a read of the `len` bytes at `at`, part
    /// of `function` at `entry`, takes, so that XNU pages them in and the
    /// `retab` at the PC runs again. `None` when they map now.
    fn page_in(
        &mut self,
        function: &Function,
        entry: u64,
        at: u64,
        len: u16,
    ) -> Result<Option<Step>, Unread> {
        if function.clear != Clear::Result {
            return Err(Unread::OutError);
        }
        if self.is_another(entry, function.bytes) {
            return Err(Unread::Other);
        }
        let pages = [at, at.wrapping_add(u64::from(len) - 1)];
        for address in pages {
            let fault = match self.translate_data(address, Access::Read) {
                Translated::Mapped(_) => continue,
                Translated::Fault(fault) => fault,
                Translated::Unsupported(_) => return Err(Unread::NotPageable),
            };
            if fault.second_stage.is_some()
                || !matches!(
                    fault.kind,
                    mmu::FaultKind::Translation | mmu::FaultKind::AccessFlag
                )
            {
                return Err(Unread::NotPageable);
            }
            let call = (self.cpu.pc, self.cpu.state.sp);
            let (now, second) = (self.now(), self.profile.counter_frequency.max(1));
            if !self.update_sites.page_ins.count(call, now, second) {
                return Err(Unread::GaveUp);
            }
            return Ok(Some(self.data_abort(address, fault, false, false)));
        }
        Ok(None)
    }

    /// Whether the words of the `len` bytes at `entry` that can be read are
    /// not one function's: the first no `pacibsp`, or another one a `pacibsp`.
    fn is_another(&mut self, entry: u64, len: u16) -> bool {
        (0..u64::from(len)).step_by(INSTRUCTION as usize).any(|at| {
            self.guest_word(entry.wrapping_add(at))
                .is_some_and(|word| (word == PACIBSP) != (at == 0))
        })
    }
}
