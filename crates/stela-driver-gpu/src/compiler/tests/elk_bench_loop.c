/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Times each NIR pass of one elk_nir_optimize iteration on a huge shader.
 * The pass loop is extracted from elk_nir.c at build time, so this measures
 * ELK's own list rather than a copy that could drift from it. */
#include "compiler/nir/nir.h"
#include "intel/compiler/elk/elk_nir.h"
#include "intel/dev/intel_device_info.h"
#include "elk_bench_loop.h"
#include "probe_report.h"
#include "util/os_time.h"

#include <stdlib.h>
#include <string.h>

#define MAX_TIMED_PASSES 128

struct pass_timing {
   const char *name;
   int64_t nanoseconds;
   unsigned calls;
};

static struct pass_timing timings[MAX_TIMED_PASSES];
static unsigned timing_count;

static void
record_pass(const char *name, int64_t nanoseconds)
{
   for (unsigned i = 0; i < timing_count; i++) {
      if (strcmp(timings[i].name, name) == 0) {
         timings[i].nanoseconds += nanoseconds;
         timings[i].calls++;
         return;
      }
   }
   if (timing_count < MAX_TIMED_PASSES)
      timings[timing_count++] =
         (struct pass_timing){name, nanoseconds, 1};
}

static int
by_time(const void *first, const void *second)
{
   const struct pass_timing *a = first;
   const struct pass_timing *b = second;
   if (a->nanoseconds != b->nanoseconds)
      return a->nanoseconds < b->nanoseconds ? 1 : -1;
   return strcmp(a->name, b->name);
}

static void
report(int64_t total)
{
   qsort(timings, timing_count, sizeof(timings[0]), by_time);
   printf("ELK NIR bench: one iteration in %lld ms, by pass:\n",
          (long long) (total / 1000000));
   for (unsigned i = 0; i < timing_count; i++) {
      printf("  %-32s %9.3f ms %4u calls\n", timings[i].name,
             timings[i].nanoseconds / 1e6, timings[i].calls);
      record_begin("evidence");
      record_str("topic", "elk_nir_pass");
      record_object("facts");
      record_str("pass", timings[i].name);
      record_uint("us", timings[i].nanoseconds / 1000);
      record_uint("calls", timings[i].calls);
      record_close();
      record_end();
   }
   fflush(stdout);
}

void
stela_elk_profiled_loop(nir_shader *nir, bool is_scalar,
                        const struct intel_device_info *devinfo)
{
   timing_count = 0;
/* ELK's OPT macro plus a timer: the same NIR_PASS call and progress update. */
#define TIMED_OPT(pass, ...) ({                                  \
   const int64_t pass_started_ = os_time_get_nano();              \
   bool pass_progress_ = false;                                   \
   NIR_PASS(pass_progress_, nir, pass, ##__VA_ARGS__);            \
   record_pass(#pass, os_time_get_nano() - pass_started_);        \
   if (pass_progress_)                                           \
      progress = true;                                           \
   pass_progress_;                                               \
})
#define OPT(pass, ...) TIMED_OPT(pass, ##__VA_ARGS__)
#include "elk_nir_loop.h"
#undef OPT
#undef TIMED_OPT
   /* elk_nir_loop.h declares started; the rest of elk_nir_optimize's body
    * is only its slow-shader log, which this report replaces. */
   report(os_time_get_nano() - started);
}
