// SPDX-License-Identifier: GPL-2.0-or-later
// LLVM's mapped-memory API for the opt-in software JIT. LLVM's Unix
// implementation asks the C library for mmap/mprotect, but the image's C
// library has no executable mappings: its heap and file windows are NX. The
// image does have a code allocator, in stela-boot's GPU page window, so this
// unit answers LLVM directly and leaves the C library's semantics alone.
#include "llvm/Support/Memory.h"
#include <cerrno>
#include <unistd.h>

// The hooks are declared here rather than in stela/host.h: adding them to
// that header would make every Mesa C unit that reads it compile again. The
// image supplies the definitions in stela-boot's GPU code module, which is
// part of the companion split PR (#130); the hosted harnesses supply them in
// their own hosts. A standalone #131 SWRAST image (without #130) has no
// definitions for these three symbols and does not link a usable image.
extern "C" {
void *stela_libc_code_alloc(size_t size);
int stela_libc_code_release(void *address, size_t size);
int stela_libc_code_protect(void *address, size_t size, int executable, int writable);
}

using namespace llvm;

static std::error_code code_error(void *result)
{
	uintptr_t value = reinterpret_cast<uintptr_t>(result);
	if (value < static_cast<uintptr_t>(-4095))
		return std::error_code();
	return std::error_code(-static_cast<int>(static_cast<intptr_t>(value)),
			       std::generic_category());
}

sys::MemoryBlock sys::Memory::allocateMappedMemory(size_t NumBytes,
						  const sys::MemoryBlock *NearBlock,
						  unsigned Flags, std::error_code &EC)
{
	// The code window allocates whole pages. LLVM asks for a multiple of its
	// page-size estimate, so report exactly what the hook reserved.
	EC = std::error_code();
	(void)NearBlock;
	if (!NumBytes)
		return MemoryBlock();
	void *address = stela_libc_code_alloc(NumBytes);
	EC = code_error(address);
	if (EC)
		return MemoryBlock();
	size_t page = static_cast<size_t>(getpagesize());
	sys::MemoryBlock block(address, (NumBytes + page - 1) / page * page);
	// The code window reserves executable, writable pages: apply what the
	// caller asked for (a read-only or writable data section, for one)
	// before handing the block out.
	EC = protectMappedMemory(block, Flags);
	if (EC) {
		releaseMappedMemory(block);
		return MemoryBlock();
	}
	return block;
}

std::error_code sys::Memory::releaseMappedMemory(MemoryBlock &Block)
{
	if (!Block.base() || !Block.allocatedSize())
		return std::error_code();
	std::error_code error = code_error(
	    reinterpret_cast<void *>(static_cast<intptr_t>(stela_libc_code_release(
		Block.base(), Block.allocatedSize()))));
	Block.Address = nullptr;
	Block.AllocatedSize = 0;
	return error;
}

std::error_code sys::Memory::protectMappedMemory(const MemoryBlock &Block, unsigned Flags)
{
	if (!Block.base() || !Block.allocatedSize())
		return std::error_code(EINVAL, std::generic_category());
	int executable = (Flags & MF_EXEC) != 0;
	int writable = (Flags & MF_WRITE) != 0;
	int result = stela_libc_code_protect(Block.base(), Block.allocatedSize(), executable,
					     writable);
	if (result == 0)
		return std::error_code();
	// The hook answers a positive value for a rejected request and a
	// negative errno for an error; LLVM treats only zero as success.
	if (result > 0)
		return std::error_code(EINVAL, std::generic_category());
	return std::error_code(-result, std::generic_category());
}

void sys::Memory::InvalidateInstructionCache(const void *Addr, size_t Len)
{
	// serialize_code() runs in stela_libc_code_protect when code becomes
	// executable, after every relocation has been written. x86 has a
	// coherent instruction cache, so there is nothing to flush here.
	(void)Addr;
	(void)Len;
}
