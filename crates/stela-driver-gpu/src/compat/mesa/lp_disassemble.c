/* SPDX-License-Identifier: GPL-2.0-or-later */
/* llvmpipe's debug dump is skipped (it needs the host's C++ streams); the
 * one call the JIT setup makes still needs its symbol. */
void lp_disassemble(void *func, const void *code)
{
	(void)func;
	(void)code;
}
