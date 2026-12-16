// SPDX-License-Identifier: GPL-2.0-only
/* Native DRM panel backlight bridge for Linux's BACKLIGHT_RAW class devices
 * (e.g. amdgpu_bl0 for OLED/eDP DPCD AUX, intel_backlight, nv_backlight). */
#include <linux/backlight.h>
#include <linux/device.h>
#include <linux/errno.h>
#include <linux/fb.h>
#include <linux/mutex.h>
#include <linux/sprintf.h>
#include <linux/string.h>

int stela_linux_backlight_info(u32 *current_out, u32 *max_out);
int stela_linux_backlight_set(u32 level);
int stela_linux_backlight_power(int on);
int stela_linux_backlight_props(char *name, size_t name_size, char *owner, size_t owner_size,
				u32 *level_out, u32 *max_out);

/*
 * The first BACKLIGHT_RAW device's name, the driver and device that own it
 * (the first ancestor bound to a driver, such as i915 on 0000:00:02.0) and
 * the level its properties hold, which its driver keeps: no get_brightness
 * call, so no GPU register is read.
 */
int stela_linux_backlight_props(char *name, size_t name_size, char *owner, size_t owner_size,
				u32 *level_out, u32 *max_out)
{
	struct backlight_device *bd;
	struct device *parent;
	int level;

	if (!name || !owner || !level_out || !max_out || !name_size || !owner_size)
		return -EINVAL;

	bd = backlight_device_get_by_type(BACKLIGHT_RAW);
	if (!bd)
		return -ENODEV;

	mutex_lock(&bd->ops_lock);
	level = bd->props.brightness;
	*max_out = (u32)bd->props.max_brightness;
	mutex_unlock(&bd->ops_lock);
	*level_out = level < 0 ? 0 : (u32)level;

	strscpy(name, dev_name(&bd->dev), name_size);
	for (parent = bd->dev.parent; parent && !parent->driver; parent = parent->parent)
		;
	if (parent)
		snprintf(owner, owner_size, "%s %s", parent->driver->name, dev_name(parent));
	else
		strscpy(owner, "no driver", owner_size);
	return 0;
}

int stela_linux_backlight_info(u32 *current_out, u32 *max_out)
{
	struct backlight_device *bd;
	int level;

	if (!current_out || !max_out)
		return -EINVAL;

	bd = backlight_device_get_by_type(BACKLIGHT_RAW);
	if (!bd)
		return -ENODEV;

	mutex_lock(&bd->ops_lock);
	*max_out = (u32)bd->props.max_brightness;
	if (bd->ops && bd->ops->get_brightness) {
		level = bd->ops->get_brightness(bd);
		if (level < 0)
			level = bd->props.brightness;
	} else {
		level = bd->props.brightness;
	}
	mutex_unlock(&bd->ops_lock);

	*current_out = level < 0 ? 0 : (u32)level;
	return 0;
}

int stela_linux_backlight_set(u32 level)
{
	struct backlight_device *bd = backlight_device_get_by_type(BACKLIGHT_RAW);

	if (!bd)
		return -ENODEV;
	if (level > (u32)bd->props.max_brightness)
		level = (u32)bd->props.max_brightness;
	return backlight_device_set_brightness(bd, level);
}

int stela_linux_backlight_power(int on)
{
	struct backlight_device *bd = backlight_device_get_by_type(BACKLIGHT_RAW);
	int power = on ? FB_BLANK_UNBLANK : FB_BLANK_POWERDOWN;
	int error = 0;

	if (!bd)
		return -ENODEV;
	/* As Linux's bl_power_store: the check, the property change and the
	 * driver update are one locked step, and a refused update restores the
	 * previous power so the properties never claim a state the hardware
	 * did not take. */
	mutex_lock(&bd->ops_lock);
	if (!bd->ops) {
		error = -ENXIO;
	} else if (bd->props.power != power) {
		int old_power = bd->props.power;
		bd->props.power = power;
		error = backlight_update_status(bd);
		if (error)
			bd->props.power = old_power;
		else if (on && bd->props.power != FB_BLANK_UNBLANK)
			/* The driver accepted the call but left the panel off (a
			 * disabled panel writes its off state back): a caller must not
			 * treat this as powered on. */
			error = -EIO;
	}
	mutex_unlock(&bd->ops_lock);
	return error;
}
