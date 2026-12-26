/*
 * The production board's copies of the Cryptex1 tickets (ticket_copy.h).
 *
 * libignition finds the Cryptex1 ticket by the booted hw.target, and
 * restored names it after the board a restore installed as, `<target>dev`
 * for a development restore. stela.efi's `--production-board` starts such a
 * system as `<target>ap` when `apticket.<target>ap…` holds the development
 * board's ticket byte for byte (stela_formats::preboot::cryptex1_ticket),
 * so Software Update and macOS installers accept the machine. SIP refuses a
 * user's write below Preboot's cryptex1, so the kext writes the copy, in the
 * kernel's own context. An update rewrites `cryptex1/current` with the
 * development board's names only: the boot after it starts as that board,
 * and this writes the copy again for the next.
 */
#include "ticket_copy.h"
#include "files.h"
#include "ticket_alias.h"

#include <IOKit/IOLib.h>
#include <libkern/crypto/sha2.h>
#include <sys/errno.h>

/* Where the Preboot volume is mounted; the record's paths are below it. */
static const char kPreboot[] = "/System/Volumes/Preboot/";
/* How often, in milliseconds, and how many times to look for the volume. */
static const unsigned kMountPoll = 50;
static const unsigned kMountTries = 1200;
/* A Cryptex1 ticket is a few kilobytes; anything past this is not one. */
static const int kTicketBytes = 16 * 1024;

struct Keeping {
	vfs_context_t context;
	char *buffer;
	char *ticket;
	bool (*stopping)(void *owner);
	void *owner;
	bool mounted;
	bool failed;
	int written;
};

/* Waits for the volume group's directory of `original` to be there. */
static bool
waitForPreboot(Keeping *keeping, const char *original)
{
	char directory[sizeof kPreboot + STELA_TICKET_ALIAS_PATH_BYTES];
	snprintf(directory, sizeof directory, "%s%s", kPreboot, original);
	char *slash = nullptr;
	for (char *at = directory; *at; at++) {
		if (*at == '/') {
			slash = at;
		}
	}
	if (!slash) {
		return false;
	}
	*slash = 0;
	for (unsigned tries = 0; tries < kMountTries; tries++) {
		if (keeping->stopping(keeping->owner)) {
			return false;
		}
		vnode_t found = NULLVP;
		if (vnode_lookup(directory, 0, &found, keeping->context) == 0) {
			vnode_put(found);
			return true;
		}
		IOSleep(kMountPoll);
	}
	IOLog("StelaGPU: Preboot's Cryptex1 tickets did not appear; their copies wait for a later boot\n");
	return false;
}

static void
keep(void *context, const char *original, const char *copy)
{
	auto keeping = static_cast<Keeping *>(context);
	if (keeping->failed) {
		return;
	}
	if (!keeping->mounted) {
		keeping->mounted = waitForPreboot(keeping, original);
		if (!keeping->mounted) {
			keeping->failed = true;
			return;
		}
	}
	char from[sizeof kPreboot + STELA_TICKET_ALIAS_PATH_BYTES];
	char to[sizeof kPreboot + STELA_TICKET_ALIAS_PATH_BYTES];
	snprintf(from, sizeof from, "%s%s", kPreboot, original);
	snprintf(to, sizeof to, "%s%s", kPreboot, copy);
	int length = 0;
	int error = stelaReadFile(from, keeping->ticket, kTicketBytes, &length, keeping->context);
	if (error == ENOENT) {
		return;
	}
	if (error) {
		IOLog("StelaGPU: reading a Cryptex1 ticket failed: %d\n", error);
		keeping->failed = true;
		return;
	}
	unsigned char digest[SHA256_DIGEST_LENGTH];
	SHA256_CTX hash;
	SHA256_Init(&hash);
	SHA256_Update(&hash, keeping->ticket, (size_t)length);
	SHA256_Final(digest, &hash);
	bool same = false;
	error = stelaMatches(to, digest, (unsigned long)length, keeping->context, keeping->buffer, &same);
	if (same) {
		return;
	}
	error = stelaStage(to, reinterpret_cast<const unsigned char *>(keeping->ticket), (unsigned long)length, digest,
	    0644, keeping->context, keeping->buffer);
	if (error) {
		IOLog("StelaGPU: writing a Cryptex1 ticket's copy failed: %d\n", error);
		keeping->failed = true;
		return;
	}
	IOLog("StelaGPU: wrote a Cryptex1 ticket's copy for the production board\n");
	keeping->written++;
}

int
stelaKeepTicketCopies(OSData *record, vfs_context_t context, char *buffer, bool (*stopping)(void *owner),
    void *owner)
{
	if (!record) {
		return 0;
	}
	Keeping keeping = {
		.context = context,
		.buffer = buffer,
		.ticket = static_cast<char *>(IOMallocData(kTicketBytes)),
		.stopping = stopping,
		.owner = owner,
		.mounted = false,
		.failed = false,
		.written = 0,
	};
	if (!keeping.ticket) {
		IOLog("StelaGPU: the Cryptex1 ticket copies cannot allocate\n");
		return -1;
	}
	int lines = stela_ticket_alias_parse(static_cast<const char *>(record->getBytesNoCopy()), record->getLength(),
	    keep, &keeping);
	IOFreeData(keeping.ticket, kTicketBytes);
	if (lines < 0) {
		IOLog("StelaGPU: the Cryptex1 ticket aliases are in an unknown format\n");
		return -1;
	}
	return keeping.failed ? -1 : keeping.written;
}
