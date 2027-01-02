/*
 * The production board's copies of the Cryptex1 tickets, for stela.efi's
 * `--production-board` (ticket_alias.h): a copy that is missing or unlike its
 * original is written again from the original's bytes.
 */
#pragma once

#include <libkern/c++/OSData.h>
#include <sys/vnode.h>

/*
 * Keeps each copy `record` (the gate node's stela-ticket-alias property)
 * names, once the Preboot volume is mounted, through `buffer` of kStelaChunk
 * bytes; `stopping(owner)` ends the wait for the volume. Answers how many
 * copies were written, or -1 at the first that could not be kept, after which
 * no other is: the personalized one is last, and stela.efi goes by it. The
 * log names no path, since a personalized ticket's holds the Mac's ECID.
 */
int stelaKeepTicketCopies(OSData *record, vfs_context_t context, char *buffer, bool (*stopping)(void *owner),
    void *owner);
