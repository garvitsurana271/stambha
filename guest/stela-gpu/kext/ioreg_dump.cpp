/*
 * Logs the IORegistry entries that hold a busy state, which is what makes
 * IOKit wait for kernelmanagerd at IOService.cpp:6140. The report is short
 * enough for the console: only the root and entries with a nonzero busy
 * count are named, and the walk is bounded.
 */
#include "ioreg_dump.h"

#include <IOKit/IOLib.h>
#include <IOKit/IORegistryEntry.h>
#include <IOKit/IOService.h>
#include <kern/thread.h>
#include <libkern/c++/OSMetaClass.h>

OSDefineMetaClassAndStructors(StelaIOReg, IOService);

bool
StelaIOReg::start(IOService *provider)
{
	IOLog("StelaIOReg: start\n");
	stelaStartIORegDump();
	return IOService::start(provider);
}

namespace {

constexpr unsigned kRounds = 12;
constexpr unsigned kIntervalMs = 15000;
constexpr unsigned kMaxEntries = 4000;

void dump(unsigned round)
{
	IOLog("STELA-IOREG round=%u BEGIN\n", round);

	IOService *root = IOService::getServiceRoot();
	IOLog("STELA-IOREG root busy=%u\n", root ? root->getBusyState() : 0);

	IORegistryIterator *iterator =
	    IORegistryIterator::iterateOver(gIOServicePlane, kIORegistryIterateRecursively);
	if (!iterator) {
		IOLog("STELA-IOREG no iterator\n");
		return;
	}

	unsigned seen = 0;
	unsigned named = 0;
	IORegistryEntry *entry;
	while ((entry = iterator->getNextObject()) != nullptr) {
		if (++seen > kMaxEntries) {
			break;
		}
		IOService *service = OSDynamicCast(IOService, entry);
		UInt32 busy = service ? service->getBusyState() : 0;
		if (busy == 0) {
			continue;
		}
		const char *name = entry->getName();
		const OSMetaClass *meta = entry->getMetaClass();
		const char *cls = meta ? meta->getClassName() : "?";
		IOLog("STELA-IOREG class=%s name=%s busy=%u\n", cls ? cls : "?", name ? name : "?", busy);
		if (++named >= 200) {
			break;
		}
	}
	/* The pinned XNU iterator retains the entries it visited until it is
	 * released, on every finish or break path out of the loop above. */
	iterator->release();

	IOLog("STELA-IOREG round=%u END seen=%u busy=%u\n", round, seen, named);
}

void dumpThread(void *, wait_result_t)
{
	for (unsigned round = 0; round < kRounds; ++round) {
		dump(round);
		IOSleep(kIntervalMs);
	}
}

} // namespace

void stelaStartIORegDump()
{
	thread_t thread;
	if (kernel_thread_start(dumpThread, nullptr, &thread) != KERN_SUCCESS) {
		IOLog("StelaGPU: no IORegistry dump thread\n");
		return;
	}
	thread_deallocate(thread);
}
