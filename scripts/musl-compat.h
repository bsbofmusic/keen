/*
 * BSD integer aliases for the musl build.
 *
 * sqlite-vec 0.1.9 embeds a SQLite copy whose header does
 *     typedef u_int8_t uint8_t;
 * and friends. glibc provides those u_int*_t names in <sys/types.h> when
 * __USE_MISC is set; musl does not, so the file fails to compile for
 * x86_64-unknown-linux-musl ("unknown type name 'u_int8_t'") and the static
 * release binary cannot be built. This header supplies the three aliases
 * (identical to glibc's definitions for x86_64) and is force-included only for
 * musl builds:
 *
 *     CFLAGS_x86_64_unknown_linux_musl="-include scripts/musl-compat.h"
 *
 * The redundant `typedef uint8_t uint8_t;` this produces is a legal
 * redeclaration of the same typedef (C11 6.7p3). Remove this file once
 * https://github.com/asg017/sqlite-vec/issues/314 is fixed upstream.
 */
#ifndef KEEN_MUSL_COMPAT_H
#define KEEN_MUSL_COMPAT_H

/* cc-rs passes CFLAGS to assembly-with-cpp sources too (ring ships .S files);
   a force-included header must be empty there. */
#ifndef __ASSEMBLER__

#include <stdint.h>

typedef unsigned char u_int8_t;
typedef unsigned short u_int16_t;
typedef unsigned int u_int32_t;
typedef unsigned long u_int64_t;

#endif /* __ASSEMBLER__ */
#endif /* KEEN_MUSL_COMPAT_H */
