/* SPDX-License-Identifier: GPL-2.0-or-later */
#include "air_call.h"
#include "compiler/nir/nir_builtin_builder.h"
#include <stdarg.h>
#include <stdio.h>
#include <string.h>

bool
stela_air_call_fail(const struct stela_air_call_context *c, enum stela_air_error_kind kind,
                    const char *format, ...)
{
   if (c->error->kind == STELA_AIR_OK) {
      c->error->kind = kind;
      va_list args;
      va_start(args, format);
      vsnprintf(c->error->detail, sizeof(c->error->detail), format, args);
      va_end(args);
   }
   return false;
}

bool
stela_air_call_plain(const struct stela_air_call_context *c, LLVMValueRef call, LLVMValueRef callee,
                     unsigned operands)
{
   if (!LLVMIsAFunction(callee) || !LLVMIsDeclaration(callee) ||
       LLVMGetFunctionCallConv(callee) != LLVMCCallConv ||
       LLVMGetInstructionCallConv(call) != LLVMCCallConv ||
       LLVMGetNumArgOperands(call) != operands || LLVMCountParams(callee) != operands ||
       LLVMIsFunctionVarArg(LLVMGlobalGetValueType(callee)) ||
       LLVMGetCalledFunctionType(call) != LLVMGlobalGetValueType(callee) ||
       LLVMGetNumOperandBundles(call))
      return stela_air_call_fail(c, STELA_AIR_TYPE, "unsupported AIR function call signature");
   unsigned strict = LLVMGetEnumAttributeKindForName("strictfp", strlen("strictfp"));
   if (strict && (LLVMGetEnumAttributeAtIndex(callee, LLVMAttributeFunctionIndex, strict) ||
                  LLVMGetCallSiteEnumAttribute(call, LLVMAttributeFunctionIndex, strict)))
      return stela_air_call_fail(c, STELA_AIR_TYPE, "strict floating-point calls are unsupported");
   return true;
}

bool
stela_air_call_named(const char *name, size_t bytes, const char *expected)
{
   return strlen(expected) == bytes && !memcmp(name, expected, bytes);
}

LLVMTypeRef
stela_air_call_element(LLVMTypeRef type, unsigned *lanes)
{
   *lanes = 1;
   if (LLVMGetTypeKind(type) == LLVMVectorTypeKind) {
      *lanes = LLVMGetVectorSize(type);
      type = LLVMGetElementType(type);
   }
   return type;
}

/* A scalar's type or a NIR-sized vector's element type; otherwise NULL. */
static LLVMTypeRef
shaped(LLVMTypeRef type)
{
   unsigned lanes;
   LLVMTypeRef element = stela_air_call_element(type, &lanes);
   bool vector = LLVMGetTypeKind(type) == LLVMVectorTypeKind;
   return !vector || stela_air_vector_lanes(lanes) ? element : NULL;
}

bool
stela_air_call_floating(LLVMTypeRef type)
{
   LLVMTypeRef element = shaped(type);
   return element && (LLVMGetTypeKind(element) == LLVMFloatTypeKind ||
                      LLVMGetTypeKind(element) == LLVMHalfTypeKind);
}

bool
stela_air_call_bfloat(LLVMTypeRef type)
{
   LLVMTypeRef element = shaped(type);
   return element && LLVMGetTypeKind(element) == LLVMBFloatTypeKind;
}

nir_def *
stela_air_bfloat_to_float(nir_builder *b, nir_def *bits)
{
   return nir_ishl_imm(b, nir_u2u32(b, bits), 16);
}

nir_def *
stela_air_float_to_bfloat(nir_builder *b, nir_def *value)
{
   nir_def *odd = nir_iand_imm(b, nir_ushr_imm(b, value, 16), 1);
   nir_def *rounded = nir_iadd(b, value, nir_iadd_imm(b, odd, 0x7fff));
   nir_def *bits = nir_bcsel(b, nir_fisnan(b, value), nir_ior_imm(b, value, 0x400000), rounded);
   return nir_u2u16(b, nir_ushr_imm(b, bits, 16));
}

/* Single precision flushes a result under 2^-126, but a bfloat's subnormal
 * step is 2^-133, so from 255/256 * 2^-126 (a tie, to the even 2^-126) up a
 * result rounds to the normal 2^-126, which only a subnormal result's flush
 * would lose. At 2^64 times the scale it is 255/256 * 2^-62 or more, which
 * an exact product reaches exactly when the result does, as does a correctly
 * rounded quotient: two bfloats' quotient is either that value or 2^-16 of
 * itself away from it, past a float's rounding. */
nir_def *
stela_air_bfloat_unflushed(nir_builder *b, nir_def *value, nir_def *scaled)
{
   uint32_t control = b->fp_math_ctrl;
   b->fp_math_ctrl = nir_fp_no_fast_math;
   nir_def *up = nir_iand(b, nir_feq_imm(b, value, 0.0), nir_fge_imm(b, nir_fabs(b, scaled), 0x1.fep-63));
   nir_def *least = nir_ior_imm(b, nir_iand_imm(b, scaled, 0x80000000), 0x00800000);
   b->fp_math_ctrl = control;
   return nir_bcsel(b, up, least, value);
}

/* A float's 24-bit significand holds an integer of up to 16 bits exactly,
 * which one rounding then takes to a bfloat. A wider one is first rounded to
 * odd at 24 bits: kept to its top 24, the last of them set when any bit
 * below is, from which rounding to a bfloat's 8 bits is the integer's own
 * rounding, as 24 is at least 8 + 2. */
nir_def *
stela_air_int_to_bfloat(nir_builder *b, nir_def *value, bool is_signed)
{
   if (value->bit_size == 1) {
      nir_def *integer = nir_b2i32(b, value);
      return stela_air_float_to_bfloat(b, nir_i2f32(b, is_signed ? nir_ineg(b, integer) : integer));
   }
   if (value->bit_size <= 16)
      return stela_air_float_to_bfloat(b, is_signed ? nir_i2f32(b, value) : nir_u2f32(b, value));
   /* The magnitude, unsigned: the most negative integer's is itself. */
   nir_def *magnitude = is_signed ? nir_iabs(b, value) : value;
   nir_def *shift = nir_imax_imm(b, nir_iadd_imm(b, nir_ufind_msb(b, magnitude), -23), 0);
   nir_def *kept = nir_ushr(b, magnitude, shift);
   nir_def *inexact = nir_ine(b, nir_ishl(b, kept, shift), magnitude);
   nir_def *odd = nir_ior(b, nir_u2u32(b, kept), nir_b2i32(b, inexact));
   /* 2^shift, which scales the kept bits back exactly. */
   nir_def *scale = nir_ishl_imm(b, nir_iadd_imm(b, shift, 127), 23);
   nir_def *single = nir_fmul(b, nir_u2f32(b, odd), scale);
   if (is_signed)
      single = nir_bcsel(b, nir_ilt_imm(b, value, 0), nir_fneg(b, single), single);
   return stela_air_float_to_bfloat(b, single);
}

bool
stela_air_call_integer(LLVMTypeRef type)
{
   LLVMTypeRef element = shaped(type);
   if (!element || LLVMGetTypeKind(element) != LLVMIntegerTypeKind)
      return false;
   unsigned bits = LLVMGetIntTypeWidth(element);
   return bits == 8 || bits == 16 || bits == 32 || bits == 64;
}

void
stela_air_call_overload(LLVMTypeRef type, char *name, size_t size)
{
   unsigned lanes;
   LLVMTypeRef scalar = stela_air_call_element(type, &lanes);
   char base[8];
   if (LLVMGetTypeKind(scalar) == LLVMIntegerTypeKind)
      snprintf(base, sizeof(base), "i%u", LLVMGetIntTypeWidth(scalar));
   else
      snprintf(base, sizeof(base), LLVMGetTypeKind(scalar) == LLVMHalfTypeKind     ? "f16" :
                                   LLVMGetTypeKind(scalar) == LLVMBFloatTypeKind ? "bf16" :
                                                                                   "f32");
   if (lanes > 1)
      snprintf(name, size, "v%u%s", lanes, base);
   else
      snprintf(name, size, "%s", base);
}
