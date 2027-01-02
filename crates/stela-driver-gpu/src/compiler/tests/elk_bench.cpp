/* SPDX-License-Identifier: GPL-2.0-or-later */
/* What ELK's NIR optimization costs per iteration on a shader past the
 * 32k-instruction bound (Mesa patch 0154): past it one call of
 * elk_nir_optimize runs one iteration, so successive calls time iteration
 * 1, 2, ... and the sum of the first two is what running them in one call
 * costs.
 *
 * The synthetic shader keeps its size: additions of reciprocals of computed
 * values have neither an algebraic identity nor an associative form that a
 * pass could fold them into, and a value loaded from memory roots them in
 * something the compiler cannot know. It is a compiler benchmark, never GPU
 * work.
 */
#include "compiler/glsl_types.h"
#include "compiler/nir/nir_builder.h"
#include "elk_bench_loop.h"
#include "intel/compiler/elk/elk_compiler.h"
#include "intel/compiler/elk/elk_nir.h"
#include "intel/dev/intel_device_info.h"
#include "probe_report.h"
#include "targets/intel.h"
#include "util/os_time.h"
#include "util/ralloc.h"

#include <gtest/gtest.h>

namespace {

constexpr unsigned CHAINS = 8;
constexpr unsigned ADDITIONS = 40000;
constexpr unsigned MEASURED_ITERATIONS = 3;
/* elk_nir_optimize's 32k-instruction bound, from Mesa patch 0154. */
constexpr unsigned HUGE = 32768;

unsigned
instructions_of(nir_shader *shader)
{
   unsigned count = 0;
   nir_foreach_function_impl(impl, shader) {
      nir_foreach_block(block, impl) {
         nir_foreach_instr(instr, block) {
            (void) instr;
            count++;
         }
      }
   }
   return count;
}

nir_shader *
huge_shader(const nir_shader_compiler_options *options)
{
   nir_builder b = nir_builder_init_simple_shader(
      MESA_SHADER_FRAGMENT, options, "elk_nir_bench");
   nir_variable *out = nir_variable_create(b.shader, nir_var_shader_out,
                                          glsl_float_type(), "color");
   out->data.location = 0;
   out->data.driver_location = 0;
   /* A value the compiler cannot know: without one every chain is constant
    * and the first iteration folds the whole shader away. */
   b.shader->info.num_ssbos = 1;
   nir_def *input = nir_load_ssbo(&b, 1, 32, nir_imm_int(&b, 0),
                                 nir_imm_int(&b, 0));
   nir_def *chain[CHAINS];
   for (unsigned i = 0; i < CHAINS; i++)
      chain[i] = nir_fadd(&b, input, nir_imm_float(&b, 0.5f + i));
   for (unsigned i = 0; i < ADDITIONS; i++) {
      const unsigned chain_index = i % CHAINS;
      chain[chain_index] =
         nir_fadd(&b, chain[chain_index],
                  nir_frcp(&b, chain[(chain_index + 1) % CHAINS]));
   }
   nir_def *value = chain[0];
   for (unsigned i = 1; i < CHAINS; i++)
      value = nir_fadd(&b, value, chain[i]);
   nir_store_var(&b, out, value, 0x1);
   return b.shader;
}

class ElkBench : public ::testing::Test {
 protected:
   static void SetUpTestSuite() { glsl_type_singleton_init_or_ref(); }
   static void TearDownTestSuite() { glsl_type_singleton_decref(); }
};

TEST_F(ElkBench, a_huge_shader_pays_for_each_iteration)
{
   struct intel_device_info device = {};
   const char *platform = nullptr;
   STELA_INTEL_FOREACH_TARGET(platform, device) {
      if (device.platform == INTEL_PLATFORM_HSW)
         break;
   }
   ASSERT_NE(platform, nullptr) << "Mesa's device table names no Haswell GPU";

   void *mem = ralloc_context(nullptr);
   struct elk_compiler *compiler = elk_compiler_create(mem, &device);
   ASSERT_NE(compiler, nullptr);
   nir_shader *shader =
      huge_shader(compiler->nir_options[MESA_SHADER_FRAGMENT]);
   nir_shader_gather_info(shader, nir_shader_get_entrypoint(shader));
   const unsigned built = instructions_of(shader);
   ASSERT_GT(built, HUGE) << "the shader must pass the 32k instruction bound";
   nir_shader *profiled = nir_shader_clone(nullptr, shader);

   int64_t elapsed[MEASURED_ITERATIONS] = {};
   unsigned measured = 0;
   for (unsigned iteration = 0; iteration < MEASURED_ITERATIONS; iteration++) {
      const unsigned before = instructions_of(shader);
      if (before <= HUGE) {
         /* The bound no longer applies: a call would run two iterations,
          * and the per-iteration split this measures would be wrong. */
         break;
      }
      const int64_t started = os_time_get_nano();
      elk_nir_optimize(shader, true, &device);
      elapsed[iteration] = os_time_get_nano() - started;
      measured++;
      printf("ELK NIR bench %s: iteration %u %lld ms (%u instructions before)\n",
             platform, iteration + 1,
             (long long) (elapsed[iteration] / 1000000), before);
      fflush(stdout);
   }
   ASSERT_GE(measured, 2u) << "the shader shrank below the bound too soon";
   nir_validate_shader(shader, "ELK NIR bench");
   printf("ELK NIR bench %s: one iteration %lld ms, two %lld ms\n",
          platform, (long long) (elapsed[0] / 1000000),
          (long long) ((elapsed[0] + elapsed[1]) / 1000000));

   const int64_t profiled_started = os_time_get_nano();
   stela_elk_profiled_loop(profiled, true, &device);
   const int64_t profiled_elapsed = os_time_get_nano() - profiled_started;
   printf("ELK NIR bench %s: profiled iteration %lld ms\n", platform,
          (long long) (profiled_elapsed / 1000000));
   record_begin("evidence");
   record_str("topic", "elk_nir_optimize_iterations");
   record_object("facts");
   record_str("platform", platform);
   record_uint("instructions", built);
   record_uint("iterations", measured);
   record_uint("first_us", elapsed[0] / 1000);
   record_uint("second_us", elapsed[1] / 1000);
   if (measured > 2)
      record_uint("third_us", elapsed[2] / 1000);
   record_uint("profiled_us", profiled_elapsed / 1000);
   record_close();
   record_end();
   ralloc_free(profiled);
   ralloc_free(shader);
   ralloc_free(mem);
}

} // namespace
