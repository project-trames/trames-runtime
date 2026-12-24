# ARM64 Guest CPU feature discovery on HVF, 2026-12-24

Each active vCPU decodes its virtual ID registers before joining the existing
startup barrier. The first ELF and later execs see the intersection, as does
/proc/cpuinfo. Hosted KVM reuses the same decoder. The bit positions follow
[Linux arm64 HWCAP](https://github.com/torvalds/linux/blob/master/arch/arm64/include/uapi/asm/hwcap.h).

On Mac HVF, offline boots with 1 and 8 vCPUs both gave AT_HWCAP
0x2eb3f7fb and AT_HWCAP2 0x2000100306181 via LD_SHOW_AUXV. Each processor
listed the same 32 features and they matched both masks. Geekbench now
reports NEON, AES, SHA1, SHA2, NEON-FP16, NEON-DotProd and I8MM. The old
Guest reported only NEON. Hosted HVF also reported SME-I8I32, SME-F32F32
and SME2. Guest still saves FPSIMD state only and does not advertise SME.

Three decoder tests passed on macOS and Linux arm64, including asymmetric
feature levels. Linux arm64 trames-kvm passed cargo check. No KVM benchmark
or hardware test on Linux was performed in this comparison.

## Geekbench 6.7.1 Preview for Linux AArch64

Apple M6, Debian 13, 8 vCPUs and 8 GiB configured. The CLI and HVF monitor
from Runtime 946791d8 were byte-identical across the two Guest runs. Only
the Guest image changed in the test bundle. Each run used a copy of the
same Dev installation. Normal background services remained active.

| Score | [Old Guest](https://browser.geekbench.com/v6/cpu/19635036) | [New Guest](https://browser.geekbench.com/v6/cpu/19635123) | [Hosted](https://browser.geekbench.com/v6/cpu/19635051) | New vs old | New vs Hosted |
|---|---:|---:|---:|---:|---:|
| Single | 2,827 | 3,508 | 3,179 | +24.1% | +10.3% |
| Multi | 8,988 | 11,704 | 11,000 | +30.2% | +6.4% |
| Single / Photo Library | 2,094 | 3,230 | 3,204 | +54.3% | +0.8% |
| Single / Object Detection | 911 | 2,977 | 3,072 | +226.8% | -3.1% |
| Single / Background Blur | 1,979 | 3,168 | 3,489 | +60.1% | -9.2% |
| Multi / Photo Library | 8,018 | 13,326 | 11,338 | +66.2% | +17.5% |
| Multi / Object Detection | 2,905 | 8,244 | 7,486 | +183.8% | +10.1% |
| Multi / Background Blur | 6,976 | 10,430 | 11,899 | +49.5% | -12.3% |

Single samples, no physical CPU pinning. This checks whether the application
can discover more instructions and measures the observed score change.
It cannot isolate SME, scheduling, background load or individual instructions.
