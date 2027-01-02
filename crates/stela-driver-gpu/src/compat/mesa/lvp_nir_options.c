/* SPDX-License-Identifier: GPL-2.0-or-later */
/* The NIR options lavapipe builds a device's shaders of a stage with, for
 * the AIR compiler, which reaches lavapipe by no route Vulkan offers. The
 * options are copied from llvmpipe's pipe screen into the physical device
 * (lvp_device.c), one per shader stage. */
#include "lvp_private.h"

const struct nir_shader_compiler_options *stela_lvp_nir_options(VkPhysicalDevice physical,
								unsigned stage)
{
	VK_FROM_HANDLE(lvp_physical_device, pdevice, physical);
	if (stage >= LVP_SHADER_STAGES)
		return NULL;
	return pdevice->drv_options[stage];
}
