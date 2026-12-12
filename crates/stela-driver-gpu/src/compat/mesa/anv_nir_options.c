/* SPDX-License-Identifier: GPL-2.0-or-later */
/* The NIR options ANV builds a device's shaders of a stage with, for the AIR
 * compiler, which reaches ANV by no route Vulkan offers. BRW keeps one set
 * per stage; a stage past its table has none. */
#include "anv_private.h"

const struct nir_shader_compiler_options *stela_anv_nir_options(VkPhysicalDevice physical,
								unsigned stage)
{
	ANV_FROM_HANDLE(anv_physical_device, pdevice, physical);
	if (stage >= MESA_ALL_SHADER_STAGES)
		return NULL;
#if __has_include(<compiler/elk/elk_compiler.h>)
	/* hasvk (Gen8 and older, ELK): nir_options[] holds pointers. */
	return pdevice->compiler->nir_options[stage];
#else
	/* ANV (Gen9+, BRW): nir_options[] holds values. */
	return &pdevice->compiler->nir_options[stage];
#endif
}
