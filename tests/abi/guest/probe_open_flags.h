// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#ifdef __x86_64__
enum { PROBE_DIRECT=0x4000, PROBE_DIRECTORY=0x10000 };
#else
enum { PROBE_DIRECT=0x10000, PROBE_DIRECTORY=0x4000 };
#endif
