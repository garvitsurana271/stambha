//! A scanout flush outside the devices' lock.
//!
//! A scanout's [`Scanout::flush`] can wait on another processor or do work of
//! its own (a page flip requested on the boot CPU, a deferred mode set, a GPU
//! read-back probe). Doing it under the devices' lock held every PE's device
//! access for as long as it took. The model instead hands the scanout to the
//! PE that releases the lock ([`ScanoutFlush::run`]) and takes it back, with
//! the flush's result, at the next transfer.
use super::super::scanout::Scanout;
use crate::Result;
use crate::handoff::Handoff;
use alloc::boxed::Box;
use alloc::sync::Arc;
use stela_contracts::dma::Memory;

/// What a scanout flush hands back: the scanout and its result.
pub(crate) struct Flushed {
    pub sink: Box<dyn Scanout>,
    pub result: Result<()>,
}

/// A scanout flush run outside the devices' lock ([`Self::run`]).
pub struct ScanoutFlush {
    sink: Box<dyn Scanout>,
    done: Arc<Handoff<Flushed>>,
}

impl ScanoutFlush {
    pub(crate) fn new(sink: Box<dyn Scanout>) -> (Self, Arc<Handoff<Flushed>>) {
        let done = Handoff::new();
        (
            Self {
                sink,
                done: Arc::clone(&done),
            },
            done,
        )
    }

    /// Flush the scanout on the PE that released the devices' lock.
    pub fn run(self, _memory: &mut dyn Memory) {
        let Self { mut sink, done } = self;
        let result = sink.flush();
        done.put(Flushed { sink, result });
    }
}
