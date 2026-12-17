// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define STR_(n) #n
#define STR(n) STR_(n)
#undef check
#define check(c) do { if (!(c)) { static const char m[]=__FILE__ ":" STR(__LINE__) " " #c "\n"; \
    call(64,2,m,sizeof(m)-1); return (__LINE__%250)+1; } } while (0)
