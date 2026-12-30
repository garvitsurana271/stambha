//! Native code mappings in x86-64 host processes.
#[cfg_attr(windows, path = "hosted/windows.rs")]
#[cfg_attr(not(windows), path = "hosted/posix.rs")]
mod memory;

use crate::Result;
use crate::execution::native_image::{ExecutableStorage, NativeImage};
use core::{convert::Infallible, ptr::NonNull};
use stela_compiler::GuestState;
use stela_contracts::require;

pub fn ensure_supported() -> Result<()> {
    // Every x86-64 CPU implements Stela's integer and SSE2 baseline.
    // Native calls explicitly use the compiler's System V ABI on every host.
    Ok(())
}

#[derive(Debug)]
pub struct Mapping {
    pointer: NonNull<u8>,
    length: usize,
}

impl Mapping {
    pub fn new(bytes: &[u8]) -> Result<Self> {
        require!(!bytes.is_empty(), "cannot map empty native code");
        let mapping = Self {
            pointer: memory::allocate(bytes.len())?,
            length: bytes.len(),
        };
        // SAFETY: allocate returned at least length fresh RW bytes, disjoint from
        // the input Vec, and this mapping has not escaped.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.pointer.as_ptr(), bytes.len());
        }
        // SAFETY: this is the full, initialized allocation, still uniquely
        // owned by mapping. Drop releases it if publication fails.
        unsafe { memory::protect_executable(mapping.pointer, mapping.length)? };
        Ok(mapping)
    }

    /// Address of the owned RX mapping. It remains valid only while this
    /// mapping is held; using it requires the caller's native ABI and
    /// source/target/memory/fault contracts.
    pub fn entry(&self) -> usize {
        self.pointer.as_ptr() as usize
    }

    /// Invoke this owned mapping with the compiler's leaf ABI.
    ///
    /// # Safety
    /// The bytes must implement the leaf ABI for the admitted host
    /// target. The caller keeps exclusive guest state and every accessed
    /// memory/service owner through return and any fault settlement.
    pub unsafe fn call(&self, state: &mut GuestState) -> Result<()> {
        // SAFETY: the mapping is still owned and the caller upholds the
        // leaf ABI.
        let reached = match unsafe { NativeImage::borrow(self).call(state) } {
            Ok(reached) => reached,
            Err(never) => match never {},
        };
        reached.into_infallible();
        Ok(())
    }

    /// Invoke this owned mapping with the compiler's context-block ABI.
    ///
    /// # Safety
    /// The code, target, source map and context requirements must describe the
    /// same checked compilation. The caller keeps exclusive state, the live
    /// context and all reachable memory/service owners through return, context
    /// finalization and recovered source-PC settlement; entry cannot reenter.
    pub unsafe fn call_context_block(
        &self,
        state: &mut GuestState,
        context: &mut stela_compiler::context::ExecutionContext,
    ) -> Result<stela_compiler::block::BlockExit> {
        // SAFETY: the mapping and the block's context stay borrowed for
        // this synchronous call.
        let reached = match unsafe { self.call_context_block_observed(state, context) } {
            Ok(reached) => reached,
            Err(never) => match never {},
        };
        Ok(reached.into_infallible())
    }

    /// Call the two-argument context-leaf ABI. Architectural failures are
    /// recorded in the memory view, never inferred from RAX.
    /// # Safety
    /// The bytes must implement the two-argument context-leaf ABI for the
    /// admitted target. The caller keeps exclusive state and a valid
    /// context with all borrowed memory/service owners until call completion
    /// and architectural failure finalization. No callback may reenter them.
    pub unsafe fn call_context(
        &self,
        state: &mut GuestState,
        context: &mut stela_compiler::context::ExecutionContext,
    ) -> Result<()> {
        // SAFETY: The context entry owns the checked source/profile and
        // validates its live borrowed views before this synchronous call.
        let function: unsafe extern "sysv64" fn(
            *mut GuestState,
            *mut stela_compiler::context::ExecutionContext,
        ) = unsafe { core::mem::transmute(self.pointer.as_ptr()) };
        // SAFETY: the caller upholds `call_context`'s contract above.
        unsafe { function(state, context) };
        Ok(())
    }

    /// Keep the native result alongside the storage check. Err is a refusal
    /// before the call; the borrowed RX allocation stays live across it.
    ///
    /// # Safety
    /// The source, native code, ABI, map, requirements and context must be
    /// bound. A PE may call only from its session, which holds the thread,
    /// system state, backend, source and domain through this call, the
    /// context finalization and PC settlement.
    pub(crate) unsafe fn call_context_block_observed(
        &self,
        state: &mut GuestState,
        context: &mut stela_compiler::context::ExecutionContext,
    ) -> core::result::Result<
        crate::execution::ObservedNativeCall<stela_compiler::block::BlockExit, Infallible>,
        Infallible,
    > {
        // SAFETY: the mapping stays borrowed, and the caller upholds the
        // execution contract.
        unsafe { NativeImage::borrow(self).call_context_block(state, context) }
    }

    /// Call the resident-budget block ABI. The budget bounds execution.
    ///
    /// # Safety
    /// The caller binds the source, ABI, target and register bank. Resident
    /// loops are non-faulting integer code; a fallback has the ordinary
    /// call's memory, fault and target requirements. Not for asynchronous
    /// producer domains or checked, system or threaded entry.
    pub unsafe fn call_budgeted_block(
        &self,
        state: &mut GuestState,
        budget: &mut stela_compiler::block::loop_budget::LoopBudget,
    ) -> Result<stela_compiler::block::BlockExit> {
        // SAFETY: the mapping, register bank and budget stay borrowed
        // through the call.
        let reached = match unsafe { NativeImage::borrow(self).call_budgeted_block(state, budget) }
        {
            Ok(reached) => reached,
            Err(never) => match never {},
        };
        Ok(reached.into_infallible())
    }

    /// The native result and storage check for the one-pointer block ABI.
    /// The PE's session must hold its state, source and domain through
    /// settlement.
    pub(crate) unsafe fn call_block_observed(
        &self,
        state: &mut GuestState,
    ) -> core::result::Result<
        crate::execution::ObservedNativeCall<stela_compiler::block::BlockExit, Infallible>,
        Infallible,
    > {
        // SAFETY: the caller upholds the source, profile, ABI and map, and
        // the session contract.
        unsafe { NativeImage::borrow(self).call_block(state) }
    }

    /// Invoke this owned mapping with the compiler's ordinary block ABI.
    ///
    /// # Safety
    /// The bytes must implement the struct-return block ABI for the
    /// admitted target. Every directly addressed guest range must remain
    /// mapped with the compiled rights, and the caller keeps exclusive
    /// state, memory/fault owners and source identity through full settlement.
    pub unsafe fn call_block(
        &self,
        state: &mut GuestState,
    ) -> Result<stela_compiler::block::BlockExit> {
        // SAFETY: the caller upholds the struct-return ABI and the
        // direct-RAM contract.
        let reached = match unsafe { self.call_block_observed(state) } {
            Ok(reached) => reached,
            Err(never) => match never {},
        };
        Ok(reached.into_infallible())
    }

    /// Call the AMX kernel at `offset` in this library image.
    ///
    /// # Safety
    /// As for `NativeImage::call_amx_kernel`.
    pub(crate) unsafe fn call_amx_kernel(
        &self,
        offset: usize,
        z: *mut u8,
        x: *const u8,
        y: *const u8,
        row: u64,
    ) -> Result<()> {
        require!(
            offset < self.length,
            "AMX kernel offset outside its library"
        );
        // SAFETY: the mapping stays borrowed and the caller upholds the
        // kernel ABI.
        let reached =
            match unsafe { NativeImage::borrow(self).call_amx_kernel(offset, z, x, y, row) } {
                Ok(reached) => reached,
                Err(never) => match never {},
            };
        reached.into_infallible();
        Ok(())
    }

    #[cfg(all(test, not(windows)))]
    pub fn address(&self) -> usize {
        self.pointer.as_ptr() as usize
    }
}

// SAFETY: Mapping::new exclusively owns fresh, initialized OS pages
// transitioned to RX. Calls borrow self, keeping those pages live and
// immutable until return. Raw entry users must uphold the same ownership.
unsafe impl ExecutableStorage for Mapping {
    type Error = Infallible;
    fn entry(&self) -> NonNull<u8> {
        self.pointer
    }
    fn revalidate(&self) -> core::result::Result<(), Self::Error> {
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this mapping uniquely owns the original allocation.
        unsafe { memory::release(self.pointer, self.length) };
    }
}
