/*
 * The `stela-ticket-alias` record stela.efi puts on the gate's DeviceTree
 * node for `--production-board` (stela_loader::stela_gpu::ticket_alias),
 * parsed in C without a library so the kext and the host's tests
 * (tests/ticket_alias.c) run the same code.
 *
 * Version 1: the line "stela-ticket-alias 1", then one line per ticket,
 * "<original> <copy>", each a path below the Preboot volume's root. A line
 * is taken only when both name a Cryptex1 ticket of one volume group,
 * `<group>/cryptex1/current/apticket.<target>dev[.<ECID>].im4m` and the same
 * name with `<target>ap`: the kext writes nothing else, whatever the record
 * says. A malformed line is skipped.
 */
#pragma once

#define STELA_TICKET_ALIAS_PROPERTY "stela-ticket-alias"
/* The longest path a line may name, without its terminator. */
#define STELA_TICKET_ALIAS_PATH_BYTES 160

/* One accepted line: its original's and its copy's paths, NUL-terminated. */
typedef void (*stela_ticket_alias_entry)(void *context, const char *original, const char *copy);

static inline int
stela_ticket_alias_hex(char byte)
{
	return (byte >= '0' && byte <= '9') || (byte >= 'A' && byte <= 'F') || (byte >= 'a' && byte <= 'f');
}

/*
 * Whether `path`, `length` bytes, is `<group>/cryptex1/current/apticket.
 * <target><board>[.<ECID>].im4m` for `board` ("dev" or "ap"), answering the
 * byte offset where <board> starts in `*board_at`.
 */
static inline int
stela_ticket_alias_ticket(const char *path, unsigned long length, const char *board, unsigned long *board_at)
{
	static const char directory[] = "/cryptex1/current/apticket.";
	static const char suffix[] = ".im4m";
	const unsigned long group = 36;
	unsigned long at = 0;
	for (; at < group; at++) {
		if (at >= length || !(stela_ticket_alias_hex(path[at]) || path[at] == '-')) {
			return 0;
		}
	}
	for (unsigned long i = 0; directory[i]; i++, at++) {
		if (at >= length || path[at] != directory[i]) {
			return 0;
		}
	}
	unsigned long target = at;
	while (at < length && ((path[at] >= 'a' && path[at] <= 'z') || (path[at] >= '0' && path[at] <= '9'))) {
		at++;
	}
	unsigned long board_length = 0;
	while (board[board_length]) {
		board_length++;
	}
	/* The target and board run together: the board is the run's tail. */
	if (at - target <= board_length) {
		return 0;
	}
	unsigned long tail = at - board_length;
	for (unsigned long i = 0; i < board_length; i++) {
		if (path[tail + i] != board[i]) {
			return 0;
		}
	}
	*board_at = tail;
	/* An ECID follows unless the suffix does: `.im4m` is no ECID. */
	int suffix_next = length - at == sizeof suffix - 1;
	for (unsigned long i = 0; suffix_next && suffix[i]; i++) {
		suffix_next = path[at + i] == suffix[i];
	}
	if (!suffix_next && at < length && path[at] == '.') {
		unsigned long ecid = ++at;
		while (at < length && stela_ticket_alias_hex(path[at])) {
			at++;
		}
		if (at == ecid || at - ecid > 16) {
			return 0;
		}
	}
	for (unsigned long i = 0; suffix[i]; i++, at++) {
		if (at >= length || path[at] != suffix[i]) {
			return 0;
		}
	}
	return at == length;
}

/*
 * Whether `copy` is `original`'s production board's name: the same path with
 * its board "dev" replaced by "ap", both of the shape above.
 */
static inline int
stela_ticket_alias_pair(const char *original, unsigned long original_length, const char *copy,
    unsigned long copy_length)
{
	unsigned long dev_at = 0;
	unsigned long ap_at = 0;
	if (!stela_ticket_alias_ticket(original, original_length, "dev", &dev_at) ||
	    !stela_ticket_alias_ticket(copy, copy_length, "ap", &ap_at) || dev_at != ap_at ||
	    original_length != copy_length + 1) {
		return 0;
	}
	for (unsigned long i = 0; i < dev_at; i++) {
		if (original[i] != copy[i]) {
			return 0;
		}
	}
	for (unsigned long i = dev_at + 3; i < original_length; i++) {
		if (original[i] != copy[i - 1]) {
			return 0;
		}
	}
	return 1;
}

/*
 * Calls `entry` for each accepted line of `record`, `length` bytes, answering
 * how many, or -1 when the record is not version 1.
 */
static inline int
stela_ticket_alias_parse(const char *record, unsigned long length, stela_ticket_alias_entry entry, void *context)
{
	static const char header[] = "stela-ticket-alias 1\n";
	unsigned long at = 0;
	for (; header[at]; at++) {
		if (at >= length || record[at] != header[at]) {
			return -1;
		}
	}
	int count = 0;
	while (at < length) {
		unsigned long start = at;
		while (at < length && record[at] != '\n') {
			at++;
		}
		unsigned long end = at;
		if (at < length) {
			at++;
		}
		unsigned long space = start;
		while (space < end && record[space] != ' ') {
			space++;
		}
		if (space == end) {
			continue;
		}
		unsigned long original_length = space - start;
		unsigned long copy_length = end - space - 1;
		if (original_length > STELA_TICKET_ALIAS_PATH_BYTES || copy_length > STELA_TICKET_ALIAS_PATH_BYTES ||
		    !stela_ticket_alias_pair(record + start, original_length, record + space + 1, copy_length)) {
			continue;
		}
		char original[STELA_TICKET_ALIAS_PATH_BYTES + 1];
		char copy[STELA_TICKET_ALIAS_PATH_BYTES + 1];
		for (unsigned long i = 0; i < original_length; i++) {
			original[i] = record[start + i];
		}
		original[original_length] = 0;
		for (unsigned long i = 0; i < copy_length; i++) {
			copy[i] = record[space + 1 + i];
		}
		copy[copy_length] = 0;
		entry(context, original, copy);
		count++;
	}
	return count;
}
