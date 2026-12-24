/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
/*
 * Userspace ABI of /dev/capa_edf; semantics and errors are in README.md.
 * BEGIN must use the file the thread registered through; END and UNREGISTER any.
 */
#ifndef _CAPA_EDF_H
#define _CAPA_EDF_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define CAPA_EDF_GROUPS		64	/* group numbers 0 .. 63 */
#define CAPA_EDF_GROUP_THREADS	64	/* registered threads per group */
#define CAPA_EDF_TOP_MIN	6	/* top - 5 is used briefly */
#define CAPA_EDF_TOP_MAX	94

/* size = sizeof the struct; a longer one needs zero unknown bytes. */
struct capa_edf_register {
	__u32 size;
	__u32 group;
	__u32 top;	/* the same for the whole group */
};

struct capa_edf_begin {
	__u32 size;
	__u32 reserved;		/* must be 0 */
	__s64 deadline_ns;	/* absolute, CLOCK_MONOTONIC, >= 0 */
	__s64 left_ns;		/* out: deadline_ns - now, negative when past */
};

#define CAPA_EDF_MAGIC		0xE7
#define CAPA_EDF_REGISTER	_IOW(CAPA_EDF_MAGIC, 1, struct capa_edf_register)
#define CAPA_EDF_BEGIN		_IOWR(CAPA_EDF_MAGIC, 2, struct capa_edf_begin)
#define CAPA_EDF_END		_IO(CAPA_EDF_MAGIC, 3)
#define CAPA_EDF_UNREGISTER	_IO(CAPA_EDF_MAGIC, 4)

#endif
