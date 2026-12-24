# EmbedPilot M6 Selftest Firmware Fixture (`m6-selftest`)

This CMake + Ninja firmware project is an acceptance fixture for EmbedPilot M6 hardware-in-the-loop (HIL) and end-to-end Agent debugging workflows on a **GD32F303VE** board.

## Overview

- **Toolchain**: Keil ARM Compiler 6 (`armclang` / `armlink` / `fromelf`) via `cmake/toolchain-ac6.cmake` (`CMP0123 NEW`).
- **Hardware interfaces**:
  - **USART0**: PA9 (TX) / PA10 (RX), **115200 8N1**.
  - **SEGGER RTT**: Up channel 0 (logs) and Down channel 0 (commands), minimal control block `g_rtt_cb`.
  - **SysTick**: 1 ms tick incrementing `volatile uint32_t g_ms` and triangle wave `volatile int32_t g_wave` (-500..500).
- **Commands** (line-based, `\n` terminated, leading/trailing spaces and `\r` ignored):
  - `SELFTEST`: increments `g_selftest_count` and computes a per-unit average from fixed test inputs. If execution completes normally, prints `SELFTEST PASS value=<result>` on both UART TX and RTT Up 0. **Note:** this repository snapshot intentionally contains an unresolved defect inside the self-test computation so fault-diagnosis and code-fix loops can be exercised.
  - `STATUS`: returns `STATUS ok ms=<g_ms>` to the requesting transport.
- **Periodic logs**: `HB ms=<g_ms> wave=<g_wave>` every 200 ms on both UART TX and RTT Up 0.
- **Fault trapping**: `SCB->CCR` enables divide-by-zero trapping (`DIV_0_TRP`) so invalid integer division traps synchronously into a fault exception instead of silently returning zero.

## Build

Prerequisites:
- CMake >= 3.20 (tested with 4.2.1) and Ninja in `PATH`.
- Keil AC6 at `C:/Keil_v5/ARM/ARMCLANG` (override `-DARM_TOOLCHAIN_DIR=...` if elsewhere).
- GD32F30x Firmware Library: set environment variable `GD32_SDK_DIR` or pass `-DSDK_DIR=<path>` (otherwise standard local `D:/Downloads/...` paths are auto-detected).

Commands:

```powershell
cmake --preset default
cmake --build --preset default
# or: cmake --build build
```

Outputs:
- `build/m6_fixture.axf` (ELF with DWARF debug info)
- `build/m6_fixture.bin` (raw Flash binary at `0x08000000`, generated via `fromelf --bin`)
- `build/m6_fixture.map`
