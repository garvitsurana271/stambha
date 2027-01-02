/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef STELA_ELK_BENCH_LOOP_H
#define STELA_ELK_BENCH_LOOP_H
#include <stdbool.h>

struct nir_shader;
struct intel_device_info;

#ifdef __cplusplus
extern "C" {
#endif

/* Runs one iteration of elk_nir_optimize on nir, timing each of its passes
 * and recording the totals as evidence. The loop is elk_nir.c's, extracted
 * at build time (gen_elk_nir_loop.py). */
void stela_elk_profiled_loop(struct nir_shader *nir, bool is_scalar,
                             const struct intel_device_info *devinfo);

#ifdef __cplusplus
}
#endif
#endif
