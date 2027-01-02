// SPDX-License-Identifier: GPL-2.0-or-later
// Stubs for the software-JIT path of Stela's LLVM archive. Kept outside the
// stela-driver-gpu crate so editing them does not re-run that crate's build
// script and recompile every Linux C unit.

/* Stela host log */
#include <cstddef>
extern "C" void stela_libc_log(const char *text, size_t size);

#include "llvm/CGData/CGDataPatchItem.h"
#include "llvm/CGData/CodeGenData.h"
#include "llvm/CGData/CodeGenDataWriter.h"
#include "llvm/CGData/OutlinedHashTree.h"
#include "llvm/CGData/StableFunctionMap.h"
#include "llvm/CGData/StableFunctionMapRecord.h"
#include "llvm/CodeGen/AssignmentTrackingAnalysis.h"
#include "llvm/DebugInfo/DWARF/LowLevel/DWARFCFIProgram.h"
#include "llvm/ExecutionEngine/JITSymbol.h"
#include "llvm/ExecutionEngine/RuntimeDyld.h"
#include "llvm/IR/Module.h"
#include "llvm/InitializePasses.h"
#include "llvm/Pass.h"
#include "llvm/Object/ModuleSymbolTable.h"
#include "llvm/Object/ArchiveWriter.h"
#include "llvm/ExecutionEngine/JITEventListener.h"
#include "llvm/Support/DynamicLibrary.h"
#include "llvm/Support/Errc.h"
#include "llvm/Support/ErrorHandling.h"
#include "llvm/Object/Archive.h"
#include "llvm/Object/BBAddrMap.h"
#include "llvm/Object/Binary.h"
#include "llvm/Object/COFF.h"
#include "llvm/Object/Decompressor.h"
#include "llvm/Object/DXContainer.h"
#include "llvm/Object/GOFFObjectFile.h"
#include "llvm/Object/IRObjectFile.h"
#include "llvm/Object/Minidump.h"
#include "llvm/Object/ObjectFile.h"
#include "llvm/Object/OffloadBinary.h"
#include "llvm/Object/TapiUniversal.h"
#include "llvm/Support/raw_ostream.h"
#include "llvm/TargetParser/Host.h"
#include "llvm/TargetParser/PPCTargetParser.h"
#include "llvm/TargetParser/RISCVISAInfo.h"
#include "llvm/TargetParser/Triple.h"
#include <memory>
#include <cstring>
#include <vector>

using namespace llvm;

char sys::DynamicLibrary::Invalid;

sys::DynamicLibrary sys::DynamicLibrary::getPermanentLibrary(const char *filename, std::string *message)
{
	// MCJIT asks for a handle to the main program before it creates an engine.
	// Refusing that makes EngineBuilder::create() return null, which callers
	// such as lavapipe dereference. The image resolves its symbols at link
	// time, so a non-null process handle is all this needs to be.
	if (filename == nullptr) {
		static char process;
		return sys::DynamicLibrary(&process);
	}
	if (message)
		*message = "the image loads no dynamic library";
	return DynamicLibrary();
}

/* The external symbols the software JIT resolves: the libcalls a lowered
 * shader can emit for bulk memory moves, which the image defines - an
 * unresolved call fails finalization - and nothing else, each asked for
 * logged. */
static void *stela_jit_symbol(const char *name) {
  if (name) {
    stela_libc_log("JIT sym: ", 9);
    size_t n = 0; while (name[n]) ++n;
    stela_libc_log(name, n);
    stela_libc_log("\n", 1);
  }
  if (!name)
    return nullptr;
  if (!strcmp(name, "memset"))
    return reinterpret_cast<void *>(&memset);
  if (!strcmp(name, "memcpy"))
    return reinterpret_cast<void *>(&memcpy);
  if (!strcmp(name, "memmove"))
    return reinterpret_cast<void *>(&memmove);
  return nullptr;
}

void *sys::DynamicLibrary::getAddressOfSymbol(const char *name) {
  return stela_jit_symbol(name);
}

void *sys::DynamicLibrary::SearchForAddressOfSymbol(const char *name) {
  return stela_jit_symbol(name);
}

JITEventListener *JITEventListener::createGDBRegistrationListener() { return nullptr; }

Expected<std::unique_ptr<RISCVISAInfo>> RISCVISAInfo::parseNormalizedArchString(StringRef)
{
	return createStringError(errc::not_supported, "the image reads no RISC-V features");
}

StringRef llvm::PPC::normalizeCPUName(StringRef CPUName) { return CPUName; }

char AssignmentTrackingAnalysis::ID = 0;
AnalysisKey DebugAssignmentTrackingAnalysis::Key;

/* lavapipe's MCJIT legacy pass manager lists AssignmentTrackingAnalysis as a
 * required analysis of X86 ISel.  The image has no debug-information
 * assignment tracking, so provide a minimal pass whose registration and
 * vtable let the legacy pass manager create it. */
AssignmentTrackingAnalysis::AssignmentTrackingAnalysis()
    : FunctionPass(ID) {}

bool AssignmentTrackingAnalysis::runOnFunction(Function &) {
  return false;
}

void llvm::initializeAssignmentTrackingAnalysisPass(PassRegistry &Registry) {
  static PassInfo PI("Assignment Tracking Analysis", "debug-ata",
                     &AssignmentTrackingAnalysis::ID,
                     PassInfo::NormalCtor_t(callDefaultCtor<AssignmentTrackingAnalysis>),
                     false, true);
  Registry.registerPass(PI, false);
}

void llvm::warnToStderr(Error Err) { consumeError(std::move(Err)); }

Error llvm::writeArchive(StringRef, ArrayRef<NewArchiveMember>, SymtabWritingMode,
                         object::Archive::Kind, bool, bool, std::unique_ptr<MemoryBuffer>,
                         std::optional<bool>, function_ref<void(Error)>)
{
	return createStringError(errc::not_supported, "the image writes no archives");
}

// DWARFCFIProgram.cpp is compiled into the archive; its operand readers are
// not stubbed here.

std::vector<std::string> RISCVISAInfo::toFeatures(bool, bool) const
{
	report_fatal_error("the image reads no RISC-V features");
}

// Archive.cpp, COFFObjectFile.cpp and MachOObjectFile.cpp are compiled into
// the archive; their definitions are not stubbed here.

Expected<std::unique_ptr<object::ObjectFile>>
object::ObjectFile::createGOFFObjectFile(MemoryBufferRef)
{
	return createStringError(errc::not_supported, "the image reads no GOFF images");
}

Expected<std::unique_ptr<object::ObjectFile>>
object::ObjectFile::createXCOFFObjectFile(MemoryBufferRef, unsigned)
{
	return createStringError(errc::not_supported, "the image reads no XCOFF images");
}

Expected<std::unique_ptr<object::WasmObjectFile>>
object::ObjectFile::createWasmObjectFile(MemoryBufferRef)
{
	return createStringError(errc::not_supported, "the image reads no Wasm images");
}

Expected<std::unique_ptr<object::DXContainerObjectFile>>
object::ObjectFile::createDXContainerObjectFile(MemoryBufferRef)
{
	return createStringError(errc::not_supported, "the image reads no DXContainer images");
}

Expected<std::vector<object::BBAddrMap>>
object::decodeBBAddrMapPayload(AddressExtractor &, std::vector<PGOAnalysisMap> *)
{
	return createStringError(errc::not_supported, "the image reads no basic-block address maps");
}

Expected<object::Decompressor> object::Decompressor::create(StringRef, StringRef, bool, bool)
{
	return createStringError(errc::not_supported, "the image reads no compressed sections");
}

Error object::Decompressor::decompress(MutableArrayRef<uint8_t>)
{
	return createStringError(errc::not_supported, "the image reads no compressed sections");
}

object::Binary::Binary(unsigned int Type, MemoryBufferRef Source) : Data(Source), TypeID(Type) {}
object::Binary::~Binary() = default;

Expected<MemoryBufferRef> object::IRObjectFile::findBitcodeInObject(const ObjectFile &)
{
	return createStringError(errc::not_supported, "the image reads no embedded bitcode");
}

Expected<std::unique_ptr<object::IRObjectFile>>
object::IRObjectFile::create(MemoryBufferRef, LLVMContext &)
{
	return createStringError(errc::not_supported, "the image reads no LLVM IR objects");
}

MemoryBufferRef object::Binary::getMemoryBufferRef() const { return Data; }

Expected<std::unique_ptr<object::Binary>>
object::createBinary(MemoryBufferRef, LLVMContext *, bool)
{
	return createStringError(errc::not_supported, "the image reads no binary containers");
}

Expected<SmallVector<std::unique_ptr<object::OffloadBinary>>>
object::OffloadBinary::create(MemoryBufferRef, std::optional<uint64_t>)
{
	return createStringError(errc::not_supported, "the image reads no offload binaries");
}

Expected<std::unique_ptr<object::TapiUniversal>> object::TapiUniversal::create(MemoryBufferRef, bool)
{
	return createStringError(errc::not_supported, "the image reads no TAPI files");
}

Expected<std::unique_ptr<object::MinidumpFile>> object::MinidumpFile::create(MemoryBufferRef)
{
	return createStringError(errc::not_supported, "the image reads no minidumps");
}

// Units left out of the image: codegen data, host triples and COFF/Mach-O
// loading. The JIT loads ELF objects only, on a known x86-64 host.
std::string llvm::getCodeGenDataSectionName(CGDataSectKind, Triple::ObjectFormatType, bool)
{
	return {};
}

void CGDataOStream::patch(ArrayRef<CGDataPatchItem>) {}

CodeGenData &CodeGenData::getInstance()
{
	static CodeGenData instance;
	return instance;
}

void ModuleSymbolTable::CollectAsmSymbols(
    const Module &, function_ref<void(StringRef, object::BasicSymbolRef::Flags)>)
{
}

NewArchiveMember::NewArchiveMember(MemoryBufferRef) {}

StringRef object::Binary::getData() const { return Data.getBuffer(); }
StringRef object::Binary::getFileName() const { return Data.getBufferIdentifier(); }

void OutlinedHashTree::insert(const HashSequencePair &) {}
size_t OutlinedHashTree::size(bool) const { return 0; }
void OutlinedHashTreeRecord::serialize(raw_ostream &) const {}

void StableFunctionMap::insert(const StableFunction &) {}
const StableFunctionMap::StableFunctionEntries &
StableFunctionMap::at(HashFuncsMapType::key_type) const
{
	static StableFunctionEntries empty;
	return empty;
}
size_t StableFunctionMap::size(SizeType) const { return 0; }
void StableFunctionMap::finalize(bool) {}
void StableFunctionMapRecord::serialize(raw_ostream &, const StableFunctionMap *,
                                        std::vector<CGDataPatchItem> &)
{
}

namespace llvm {

namespace sys {
std::string getDefaultTargetTriple() { return "x86_64-unknown-linux-gnu"; }
StringRef getHostCPUName() { return "x86-64"; }
std::string getProcessTriple() { return "x86_64-unknown-linux-gnu"; }
} // namespace sys

// These classes' private headers are not on the include path. Their names
// and method signatures are enough for the linker: the image loads no COFF
// or Mach-O object, so a null loader is never used. RuntimeDyldCOFF's real
// factory is built (the software JIT emits COFF objects); only MachO's
// source is skipped, so its factory is defined here alone.
struct RuntimeDyldMachO {
	static std::unique_ptr<RuntimeDyldMachO>
	create(Triple::ArchType, RuntimeDyld::MemoryManager &, JITSymbolResolver &);
};
std::unique_ptr<RuntimeDyldMachO>
RuntimeDyldMachO::create(Triple::ArchType, RuntimeDyld::MemoryManager &, JITSymbolResolver &)
{
	return nullptr;
}

} // namespace llvm

// The CFI operand readers live in a DWARF subdirectory this image omits.
Expected<uint64_t> llvm::dwarf::CFIProgram::Instruction::getOperandAsUnsigned(
    const llvm::dwarf::CFIProgram &, uint32_t) const
{
	return createStringError(errc::not_supported, "the image reads no CFI operands");
}
Expected<int64_t> llvm::dwarf::CFIProgram::Instruction::getOperandAsSigned(
    const llvm::dwarf::CFIProgram &, uint32_t) const
{
	return createStringError(errc::not_supported, "the image reads no CFI operands");
}

// Mesa's on-screen display and LLVM debug dumping are not used by lavapipe
// here: the image builds no HUD and skips lp_bld_debug.cpp.
extern "C" {
void hud_graph_add_value(void *graph, double value)
{
	(void)graph;
	(void)value;
}
void hud_pane_add_graph(void *pane, void *graph)
{
	(void)pane;
	(void)graph;
}
void hud_pane_set_max_value(void *pane, uint64_t value)
{
	(void)pane;
	(void)value;
}
void lp_debug_dump_value(void *value) { (void)value; }
void *lp_bld_debug_info_type(void *gallivm, void *type)
{
	(void)gallivm;
	(void)type;
	return nullptr;
}
void lp_function_add_debug_info(void *gallivm, void *function, void *type)
{
	(void)gallivm;
	(void)function;
	(void)type;
}
}
