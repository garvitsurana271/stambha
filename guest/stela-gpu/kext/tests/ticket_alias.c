/*
 * Host tests of ticket_alias.h, which the kext compiles unchanged. With a
 * file argument it prints that record's accepted lines, one
 * "original|copy" each, which xtask compares with stela-loader's encoder
 * (`guest::app::tests::the_kext_reads_the_ticket_aliases_stela_efi_writes`).
 */
#include <stdio.h>
#include <string.h>

#include "../ticket_alias.h"

static int failures;

#define CHECK(condition)                                                       \
	do {                                                                   \
		if (!(condition)) {                                            \
			printf("%s:%d: %s\n", __FILE__, __LINE__, #condition); \
			failures++;                                            \
		}                                                              \
	} while (0)

#define GROUP "D7D7D7D7-1111-4222-8333-444455556666"
#define DIRECTORY GROUP "/cryptex1/current/"

struct seen {
	int count;
	char original[2][STELA_TICKET_ALIAS_PATH_BYTES + 1];
	char copy[2][STELA_TICKET_ALIAS_PATH_BYTES + 1];
};

static void
remember(void *context, const char *original, const char *copy)
{
	struct seen *seen = context;
	if (seen->count < 2) {
		strcpy(seen->original[seen->count], original);
		strcpy(seen->copy[seen->count], copy);
	}
	seen->count++;
}

static void
print(void *context, const char *original, const char *copy)
{
	(void)context;
	printf("%s|%s\n", original, copy);
}

static int
pair(const char *original, const char *copy)
{
	return stela_ticket_alias_pair(original, strlen(original), copy, strlen(copy));
}

int
main(int argc, char **argv)
{
	if (argc == 2) {
		static char record[4096];
		FILE *file = fopen(argv[1], "rb");
		if (!file) {
			return 2;
		}
		size_t length = fread(record, 1, sizeof record, file);
		fclose(file);
		return stela_ticket_alias_parse(record, length, print, NULL) < 0;
	}

	/* The two lines stela-loader writes. */
	static const char record[] = "stela-ticket-alias 1\n"
	    DIRECTORY "apticket.j473dev.im4m " DIRECTORY "apticket.j473ap.im4m\n"
	    DIRECTORY "apticket.j473dev.123456789ABCDEF0.im4m " DIRECTORY "apticket.j473ap.123456789ABCDEF0.im4m\n";
	struct seen seen = { 0 };
	CHECK(stela_ticket_alias_parse(record, sizeof record - 1, remember, &seen) == 2);
	CHECK(seen.count == 2);
	CHECK(!strcmp(seen.copy[0], DIRECTORY "apticket.j473ap.im4m"));
	CHECK(!strcmp(seen.original[1], DIRECTORY "apticket.j473dev.123456789ABCDEF0.im4m"));
	CHECK(!strcmp(seen.copy[1], DIRECTORY "apticket.j473ap.123456789ABCDEF0.im4m"));

	/* Another version, or no header: nothing. */
	CHECK(stela_ticket_alias_parse("stela-ticket-alias 2\n", 21, remember, &seen) == -1);
	CHECK(stela_ticket_alias_parse("", 0, remember, &seen) == -1);

	/* The kext writes only a ticket's production board's name beside it. */
	CHECK(pair(DIRECTORY "apticket.j473dev.1.im4m", DIRECTORY "apticket.j473ap.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m", DIRECTORY "apticket.j473ap.2.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m", DIRECTORY "apticket.j474ap.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473ap.1.im4m", DIRECTORY "apticket.j473dev.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m", DIRECTORY "os.dmg"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m", GROUP "/cryptex1/proposed/apticket.j473ap.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m",
	    "A7D7D7D7-1111-4222-8333-444455556666/cryptex1/current/apticket.j473ap.1.im4m"));
	CHECK(!pair("../../../etc/apticket.j473dev.1.im4m", "../../../etc/apticket.j473ap.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.dev.1.im4m", DIRECTORY "apticket.ap.1.im4m"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.1.im4m/x", DIRECTORY "apticket.j473ap.1.im4m/x"));
	CHECK(!pair(DIRECTORY "apticket.j473dev.12345678901234567.im4m",
	    DIRECTORY "apticket.j473ap.12345678901234567.im4m"));

	/* A bad line is skipped and the next one still read. */
	static const char mixed[] = "stela-ticket-alias 1\n"
	    "no space here\n"
	    DIRECTORY "apticket.j473dev.1.im4m /etc/passwd\n"
	    DIRECTORY "apticket.j473dev.1.im4m " DIRECTORY "apticket.j473ap.1.im4m";
	struct seen some = { 0 };
	CHECK(stela_ticket_alias_parse(mixed, sizeof mixed - 1, remember, &some) == 1);
	CHECK(!strcmp(some.copy[0], DIRECTORY "apticket.j473ap.1.im4m"));

	if (!failures) {
		printf("ok\n");
	}
	return failures != 0;
}
