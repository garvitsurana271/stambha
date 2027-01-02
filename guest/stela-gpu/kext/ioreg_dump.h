/*
 * Periodic IORegistry report for a boot whose IOKit daemon cannot check in.
 *
 * The dump goes to the guest console with IOLog. stela.efi records every
 * console line into EFI/stela/boot.log on the stick, so the report is
 * readable on the host without mounting the guest's encrypted Data volume.
 */
#pragma once

#include <IOKit/IOService.h>

void stelaStartIORegDump();

/*
 * Matches IOResources so the dump starts early in IOKit, independently of
 * whether the GPU accelerator personality ever matches on this boot.
 */
class StelaIOReg : public IOService {
	OSDeclareDefaultStructors(StelaIOReg);

public:
	bool start(IOService *provider) override;
};
