use super::*;
impl<K: KernelThreadPlatform + 'static, P: Provider + 'static, const N: usize> Request<K, P, N> {
    pub(super) fn mutation(&self) -> Result<Mutation<'_, K, P, N>, Error> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Error::Busy)?;
        Ok(Mutation { request: self })
    }
    pub(super) fn notify(&self, event: u8) {
        self.events.fetch_or(event, Ordering::Release);
        self.broker.delivery.record();
    }
    pub(super) fn binding(&self) -> &Arc<TaskBinding<N>> {
        // SAFETY: immutable after LIVE publication until real final joins.
        unsafe { (&*self.binding.get().cast::<Option<Arc<TaskBinding<N>>>>()).as_ref() }
            .unwrap_or_else(|| fatal("a live request had no task binding"))
    }
    pub(super) fn record(&self) -> *mut CTask {
        self.record.load(Ordering::Acquire)
    }
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub(super) fn check(&self, owner: *const RawOwner, generation: Option<u64>) -> bool {
        owner == self.broker.kernel.raw()
            && generation.is_none_or(|v| v != 0 && v == self.generation())
    }
    pub(super) fn fault(&self, error: factory::Error) {
        // SAFETY: short exclusive mutation. Retain earlier diagnostics too;
        // none of their possible owners may finally drop in source/IF0 hooks.
        let old = unsafe { &mut **self.fault.get() }.replace(error);
        let _old = ManuallyDrop::new(old);
    }
    /// What a failed check names of `error`: behind a wrong phase, the
    /// factory's refusal the request recorded.
    pub(super) fn failure(&self, error: &Error) -> Detail {
        if matches!(error, Error::WrongPhase) {
            // SAFETY: one read for the stop that follows it; the request is
            // retained and its recorded refusal is never dropped.
            if let Some(fault) = unsafe { &**self.fault.get() } {
                return fault.detail();
            }
        }
        error.detail()
    }
    pub(super) fn errno(&self) -> i32 {
        let Ok(_mutation) = self.mutation() else {
            fatal("a request's failure was read while it was being changed")
        };
        // Project the recorded failure for the source. Its errno alone gives
        // no publication, cancellation, or lifetime receipt.
        // SAFETY: the mutation guard pins this diagnostic for the errno projection.
        let fault = unsafe { &**self.fault.get() };
        match fault {
            Some(factory::Error::Admission(reason)) => work_errno(reason.error()),
            Some(
                factory::Error::Work(error)
                | factory::Error::Pages(crate::pages::AdmissionError::Work(error)),
            ) => work_errno(*error),
            Some(factory::Error::Source(value)) if *value < 0 => *value,
            Some(factory::Error::WrongPhase) => -22,
            _ => -5,
        }
    }
    fn advance(
        &self,
        step: impl FnOnce(&mut OwnedChild<K, P, N>) -> Result<(), factory::Error>,
    ) -> Result<(), Error> {
        let mut mutation = self.mutation()?;
        let child = match mutation.take() {
            Owned::Child(child) => child,
            state => fatal_with(
                "a request advanced a child it did not own",
                Detail::Text("state", state.name()),
            ),
        };
        // Keep the affine owner in one local through the entire step. Each
        // factory transition restores its lease before returning an error.
        let mut child = ManuallyDrop::new(child);
        let result = step(&mut child);
        mutation.put(Owned::Child(ManuallyDrop::into_inner(child)));
        result.map_err(|error| {
            self.fault(error);
            Error::WrongPhase
        })
    }
    pub(super) unsafe fn prefix(&self) -> Result<(), Error> {
        // One bounded native metadata loan. No original resource, fork,
        // kthread or WQ body can park or wait inside any of these leaf steps.
        // SAFETY: every transition in this loan is bounded metadata work.
        let result = unsafe {
            self.broker
                .kernel
                .platform()
                .with_process(|entered| self.advance(|child| child.prepare_prefix(entered)))
        };
        match result {
            Ok(outcome) => outcome,
            Err(error) => {
                let _mutation = self.mutation()?;
                self.fault(factory::Error::Work(error));
                Err(Error::Work(error))
            }
        }
    }
    pub(super) unsafe fn cancel(&self) -> Result<(), Error> {
        let mut mutation = self.mutation()?;
        let state = mutation.take();
        if let Owned::NoPublication(receipt) = state {
            mutation.put(Owned::NoPublication(receipt));
            return Ok(());
        }
        let child = match state {
            Owned::Child(child) => child,
            state => fatal_with(
                "a request cancelled a child it did not own",
                Detail::Text("state", state.name()),
            ),
        };
        // Keep the child outside the closure so admission refusal returns the
        // same owner to the request without consuming the cancellation state.
        let mut kept = ManuallyDrop::new(Some(child));
        // SAFETY: the same creator holds the mutation guard. Cancellation is
        // bounded metadata work and checks the source unwind receipt itself.
        let result = unsafe {
            self.broker.kernel.platform().with_process(|entered| {
                let child = kept
                    .take()
                    .unwrap_or_else(|| fatal("a cancelled child was gone before its cancellation"));
                match child.cancel_unpublished(entered) {
                    Ok(receipt) => {
                        mutation.put(Owned::NoPublication(receipt));
                        Ok(())
                    }
                    Err(factory::Failure { error, child }) => {
                        self.fault(error);
                        mutation.put(Owned::Child(child));
                        Err(Error::WrongPhase)
                    }
                }
            })
        };
        match result {
            Ok(outcome) => outcome,
            Err(error) => {
                let child = kept
                    .take()
                    .unwrap_or_else(|| fatal("a child whose cancellation never ran was gone"));
                mutation.put(Owned::Child(child));
                Err(Error::Work(error))
            }
        }
    }
    pub(super) unsafe fn prepare_thread(
        &self,
        entry: Option<SourceEntry>,
        argument: *mut c_void,
    ) -> i32 {
        let Ok(_mutation) = self.mutation() else {
            return -16;
        };
        if entry.is_none() || self.prepared.load(Ordering::Acquire) {
            return -22;
        }
        // SAFETY: source-authenticated callback/argument ownership is retained
        // through actual original child/module lifetime. No call/publication.
        unsafe {
            *self.entry.get() = entry.map(|run| (run, argument));
        }
        self.prepared.store(true, Ordering::Release);
        0
    }
    pub(super) unsafe fn reserve_rank(&self, rank: &Rank) -> i32 {
        let snapshot = match rank.snapshot() {
            Ok(rank) => rank,
            Err(error) => {
                let Ok(_mutation) = self.mutation() else {
                    return -16;
                };
                self.fault(factory::Error::Work(error));
                return work_errno(error);
            }
        };
        // SAFETY: this takes one native metadata loan. Reserving the row neither
        // queues the callback nor waits for any original source operation.
        let result = unsafe {
            self.broker.kernel.platform().with_process(|entered| {
                self.advance(|child| child.reserve_child_rank(entered, snapshot))
            })
        };
        match result {
            Ok(Ok(())) => 0,
            Ok(Err(Error::WrongPhase)) => self.errno(),
            Ok(Err(Error::Busy)) => -16,
            Ok(Err(_)) => -5,
            Err(error) => {
                let Ok(_mutation) = self.mutation() else {
                    return -16;
                };
                self.fault(factory::Error::Work(error));
                work_errno(error)
            }
        }
    }

    pub(super) unsafe fn publish(&self, rank: &Rank) {
        if !self.prepared.load(Ordering::Acquire) {
            fatal("Linux published a child before its thread was prepared");
        }
        let snapshot = match rank.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => fatal_with(
                "Linux published a child with an unreadable rank",
                Detail::Work("error", error),
            ),
        };
        // SAFETY: separate heap Context exists BEFORE any native/C publication,
        // never the address of movable Child; no owning backpointer.
        let context = unsafe { &**self.context.get() }
            .as_deref()
            .unwrap_or_else(|| fatal("a published request had no callback context"));
        let pointer = ptr::from_ref(context).cast_mut().cast::<c_void>();
        // SAFETY: the exact callback context is retained and publication performs bounded metadata work.
        let result = unsafe {
            self.broker.kernel.platform().with_process(|entered| {
                self.advance(|child| {
                    child.publish_dormant(entered, snapshot, run::<K, P, N> as Callback, pointer)
                })
            })
        };
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => fatal_with(
                "a child Linux published could not be published dormant",
                self.failure(&error),
            ),
            Err(error) => fatal_with(
                "a child Linux published had no process loan",
                Detail::Work("error", error),
            ),
        }
    }
    pub(super) unsafe fn activate(&self) {
        // SAFETY: the process segment is borrowed only for the bounded activation transition.
        let result = unsafe {
            self.broker
                .kernel
                .platform()
                .with_process(|entered| self.advance(|child| child.activate(entered)))
        };
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => fatal_with(
                "a child Linux woke could not be activated",
                self.failure(&error),
            ),
            Err(error) => fatal_with(
                "a child Linux woke had no process loan",
                Detail::Work("error", error),
            ),
        }
    }
}
fn work_errno(error: WorkError) -> i32 {
    match error {
        WorkError::Full => -12,
        WorkError::Unavailable => -95,
        WorkError::Busy | WorkError::Pending => -16,
        WorkError::Closed => -108,
        _ => -5,
    }
}
unsafe extern "C" fn run<
    K: KernelThreadPlatform + 'static,
    P: Provider + 'static,
    const N: usize,
>(
    context: *mut c_void,
) {
    if context.is_null() {
        fatal("a child's callback ran with no context");
    }
    // SAFETY: stable Box retained by registry through actual native return and
    // every source/IRQ callback-tail join; no self owning Arc/reference cycle.
    let request = unsafe {
        (&*context.cast::<CallbackContext<K, P, N>>())
            .request
            .as_ref()
    };
    if request.entered.swap(true, Ordering::AcqRel) {
        fatal("a child's callback entered twice");
    }
    if !request.prepared.load(Ordering::Acquire) {
        fatal("a child's callback entered before its thread was prepared");
    }
    let binding = request.binding();
    if let Err(error) = binding.bind_current(request.broker.runtime) {
        fatal_with(
            "a child could not bind itself as current",
            Detail::Work("error", error),
        );
    }
    // No mutation guard, registry reader, RefCell/queue borrow or transient
    // EnteredProcess survives this genuine original possibly-waiting body.
    // SAFETY: the original callback retains the request and has bound the exact current context.
    let result = unsafe {
        binding.run_scoped(
            request.broker.runtime,
            stela_linux_task_run_original,
            request.record().cast(),
        )
    };
    let _ = result;
    // Real do_exit/native terminate must never return.
    fatal("a child's original body returned instead of exiting");
}
