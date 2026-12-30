#include <IOKit/IODeviceMemory.h>
#include <IOKit/IOInterruptEventSource.h>
#include <IOKit/IOLib.h>
#include <IOKit/IOService.h>
#include <IOKit/IOWorkLoop.h>

namespace {

// Reims graphics wire v2/v3 and Stela's hosted IRQ token.
constexpr unsigned kMagic = 0x58464752;
constexpr unsigned kMinVersion = 2;
constexpr unsigned kMaxVersion = 3;
constexpr unsigned kRegisterBytes = 2048;
constexpr unsigned kRegionBytes = 1U << 30;
constexpr unsigned kDoorbellBytes = 4U << 20;
constexpr unsigned kRingSpan = 65536;
constexpr unsigned kRingData = 256;
constexpr unsigned kProducer = 0;
constexpr unsigned kConsumer = 64;
constexpr unsigned kArmed = 192;
constexpr unsigned kStatus = 16;
constexpr unsigned kRingDoorbell = 32;
constexpr unsigned kIrqToken = kRegisterBytes - 4;
constexpr unsigned kGetDisplays = 1;
constexpr unsigned kDisplaysReply = 257;
constexpr unsigned kMessageBytes = 16;

template<typename T>
T read(volatile unsigned char *base, unsigned offset)
{
	return *reinterpret_cast<volatile T *>(base + offset);
}

template<typename T>
void write(volatile unsigned char *base, unsigned offset, T value)
{
	*reinterpret_cast<volatile T *>(base + offset) = value;
}

void deviceBarrier()
{
	__asm__ volatile("dmb sy" ::: "memory");
}

} // namespace

class ReimsHostedDevice final : public IOService {
	OSDeclareDefaultStructors(ReimsHostedDevice);

public:
	bool start(IOService *provider) override;
	void stop(IOService *provider) override;
	void free() override;

private:
	static void interruptOccurred(OSObject *owner, IOInterruptEventSource *, int);
	void complete();
	void releaseTransport();

	IOMemoryMap *registerMap = nullptr;
	IOMemoryMap *controlMap = nullptr;
	IOWorkLoop *workLoop = nullptr;
	IOInterruptEventSource *interrupt = nullptr;
	volatile unsigned char *registers = nullptr;
	volatile unsigned char *control = nullptr;
	bool started = false;
};

OSDefineMetaClassAndStructors(ReimsHostedDevice, IOService);

__attribute__((constructor))
static void
logModuleInitialization()
{
	IOLog("ReimsHostedDevice: module initialized\n");
}

bool
ReimsHostedDevice::start(IOService *provider)
{
	IOLog("ReimsHostedDevice: matching provider %s\n", provider->getName());
	if (!IOService::start(provider))
		return false;
	auto registersMemory = provider->getDeviceMemoryWithIndex(0);
	auto region = provider->getDeviceMemoryWithIndex(1);
	auto doorbells = provider->getDeviceMemoryWithIndex(2);
	if (!registersMemory || registersMemory->getLength() != kRegisterBytes ||
	    !region || region->getLength() != kRegionBytes ||
	    !doorbells || doorbells->getLength() != kDoorbellBytes) {
		IOLog("ReimsHostedDevice: provider memory layout differs\n");
		return false;
	}

	registerMap = registersMemory->map(kIOMapInhibitCache);
	if (!registerMap) {
		IOLog("ReimsHostedDevice: cannot map registers\n");
		return false;
	}
	registers = reinterpret_cast<volatile unsigned char *>(registerMap->getVirtualAddress());
	auto magic = read<unsigned>(registers, 0);
	auto version = read<unsigned>(registers, 4);
	auto status = read<unsigned>(registers, kStatus);
	if (magic != kMagic ||
	    (version != kMinVersion && version != kMaxVersion) ||
	    status != 0) {
		IOLog("ReimsHostedDevice: wire mismatch, magic=%x version=%u status=%u\n",
		    magic, version, status);
		goto fail;
	}

	if (auto memory = IODeviceMemory::withSubRange(region, 0, 2 * kRingSpan)) {
		controlMap = memory->map(kIOMapInhibitCache);
		memory->release();
	}
	if (!controlMap) {
		IOLog("ReimsHostedDevice: cannot map control rings\n");
		goto fail;
	}
	control = reinterpret_cast<volatile unsigned char *>(controlMap->getVirtualAddress());
	if (read<UInt64>(control, kProducer) || read<UInt64>(control, kRingSpan + kProducer))
		goto fail;
	workLoop = IOWorkLoop::workLoop();
	if (!workLoop)
		goto fail;
	interrupt = IOInterruptEventSource::interruptEventSource(this, interruptOccurred, provider, 0);
	if (!interrupt || workLoop->addEventSource(interrupt) != kIOReturnSuccess) {
		IOLog("ReimsHostedDevice: cannot enable provider interrupt\n");
		OSSafeReleaseNULL(interrupt);
		goto fail;
	}
	interrupt->enable();
	setProperty("ReimsWireVersion", version, 32);
	started = true;
	write<unsigned>(registers, kStatus, 1);
	write<unsigned>(control, kRingData, kGetDisplays);
	write<unsigned>(control, kRingData + 4, kMessageBytes);
	write<UInt64>(control, kRingData + 8, 1);
	write<unsigned>(control, kRingSpan + kArmed, 1);
	deviceBarrier();
	write<UInt64>(control, kProducer, kMessageBytes);
	deviceBarrier();
	write<unsigned>(registers, kRingDoorbell, 0);
	IOLog("ReimsHostedDevice: display query submitted\n");
	registerService();
	return true;

fail:
	releaseTransport();
	return false;
}

void
ReimsHostedDevice::interruptOccurred(OSObject *owner, IOInterruptEventSource *, int)
{
	static_cast<ReimsHostedDevice *>(owner)->complete();
}

void
ReimsHostedDevice::complete()
{
	auto token = read<unsigned>(registers, kIrqToken);
	deviceBarrier();
	auto producer = read<UInt64>(control, kRingSpan + kProducer);
	if (producer >= kMessageBytes + sizeof(unsigned) && producer <= kRingSpan - kRingData) {
		auto reply = control + kRingSpan + kRingData;
		auto kind = read<unsigned>(reply, 0);
		auto bytes = read<unsigned>(reply, 4);
		auto sequence = read<UInt64>(reply, 8);
		auto count = read<unsigned>(reply, kMessageBytes);
		if (kind == kDisplaysReply && sequence == 1 && bytes >= kMessageBytes + sizeof(unsigned) &&
		    bytes <= producer && count > 0 && count <= 4) {
			setProperty("ReimsDisplayCount", count, 32);
			setProperty("ReimsReplySequence", sequence, 64);
			setProperty("ReimsInterruptToken", token, 32);
			IOLog("ReimsHostedDevice: display query completed through AIC, displays=%u\n", count);
		}
		write<UInt64>(control, kRingSpan + kConsumer, producer);
	}
	deviceBarrier();
	write<unsigned>(registers, kIrqToken, token);
}

void
ReimsHostedDevice::releaseTransport()
{
	if (interrupt) {
		interrupt->disable();
		workLoop->removeEventSource(interrupt);
		OSSafeReleaseNULL(interrupt);
	}
	if (started) {
		write<unsigned>(registers, kStatus, 0);
		started = false;
	}
	OSSafeReleaseNULL(workLoop);
	OSSafeReleaseNULL(controlMap);
	OSSafeReleaseNULL(registerMap);
}

void
ReimsHostedDevice::stop(IOService *provider)
{
	releaseTransport();
	IOService::stop(provider);
}

void
ReimsHostedDevice::free()
{
	releaseTransport();
	IOService::free();
}
