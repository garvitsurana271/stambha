/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef STELA_AIR_CALL_H
#define STELA_AIR_CALL_H
/* Compiler implementation only: the translator's view of one call of an AIR
 * function library, and the checks those libraries share. */
#include "air_to_nir.h"
#include "llvm-c/Core.h"

struct stela_air_call_context {
   nir_builder *b;
   struct stela_air_error *error;
   void *translator;
   /* Derivatives and discard exist only in fragment functions. */
   bool fragment;
   /* An operand's NIR value, or NULL after reporting why. */
   nir_def *(*operand)(void *translator, LLVMValueRef value);
   /* Admits the function's floating-point environment before an FP result;
    * false after reporting why. */
   bool (*fp_environment)(void *translator);
   /* The scalar of `bits` at a 64-bit byte `offset` from a pointer operand,
    * NULL meaning 0, or NULL after reporting why. */
   nir_def *(*load)(void *translator, LLVMValueRef pointer, nir_def *offset, unsigned bits);
   /* Stores `value` at a 64-bit byte `offset` from a pointer operand, NULL
    * meaning 0; false after reporting why. */
   bool (*store)(void *translator, LLVMValueRef pointer, nir_def *offset, nir_def *value);
};

enum stela_air_call_status {
   STELA_AIR_CALL_OTHER, /* Not one of the library's functions; nothing was emitted. */
   STELA_AIR_CALL_LOWERED,
   STELA_AIR_CALL_FAILED, /* Reported in the context's error. */
};

/* Reports the first error; always false. */
bool stela_air_call_fail(const struct stela_air_call_context *context,
                         enum stela_air_error_kind kind, const char *format, ...);

/* A direct call of a plain declaration with `operands` operands, or false
 * after reporting why. */
bool stela_air_call_plain(const struct stela_air_call_context *context, LLVMValueRef call,
                          LLVMValueRef callee, unsigned operands);

/* Whether `name` (`bytes` long) is `expected`. */
bool stela_air_call_named(const char *name, size_t bytes, const char *expected);

/* A scalar's or vector's element type and lanes (1 for a scalar). */
LLVMTypeRef stela_air_call_element(LLVMTypeRef type, unsigned *lanes);

/* Whether a vector of `lanes` is one NIR value: 2 to 4, 8 or 16 lanes, as
 * NIR's vectors are. LLVM's vectorizers and SROA make 8- and 16-lane ones,
 * such as <8 x i8>, of what Metal holds in arrays and structs. */
static inline bool
stela_air_vector_lanes(unsigned lanes)
{
   return (lanes >= 2 && lanes <= 4) || lanes == 8 || lanes == 16;
}

/* A half or float scalar, or a vector of them (stela_air_vector_lanes). */
bool stela_air_call_floating(LLVMTypeRef type);

/* A bfloat scalar, or a vector of them (stela_air_vector_lanes). */
bool stela_air_call_bfloat(LLVMTypeRef type);

/* bfloats, which NIR holds as their 16 bits, in single precision: each is a
 * float's high half. */
nir_def *stela_air_bfloat_to_float(nir_builder *b, nir_def *bits);

/* Single-precision values rounded to bfloats to nearest even, as their 16
 * bits; a NaN stays a quiet NaN. */
nir_def *stela_air_float_to_bfloat(nir_builder *b, nir_def *value);

/* `value`, a single-precision result of bfloat operands, unless it was
 * flushed to zero (as denorms_disable flushes) where a bfloat rounds up to
 * 2^-126: then 2^-126 of its sign. `scaled` is the same result 2^64 times
 * larger, computed where that keeps it normal. */
nir_def *stela_air_bfloat_unflushed(nir_builder *b, nir_def *value, nir_def *scaled);

/* Integers, or bools as 0 and 1 (-1 when `is_signed`), rounded once to the
 * nearest even bfloat, as their 16 bits. */
nir_def *stela_air_int_to_bfloat(nir_builder *b, nir_def *value, bool is_signed);

/* An 8-, 16-, 32- or 64-bit integer scalar, or a vector of them
 * (stela_air_vector_lanes). */
bool stela_air_call_integer(LLVMTypeRef type);

/* A type's AIR overload: "f32", "v4f16", "v2bf16", "i32". */
void stela_air_call_overload(LLVMTypeRef type, char *name, size_t size);
#endif
