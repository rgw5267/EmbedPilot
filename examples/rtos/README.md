# RTX5 and ThreadX N32G451VE Fixtures

Self-built hardware-in-the-loop (HIL) and offline DWARF fixtures for `rtos tasks`,
`diagnose` fault-task correlation, and `core dump` on N32G451VE (Cortex-M4F, 512 KiB Flash,
96 KiB SRAM `0x20000000..0x20018000`), built with Keil ARM Compiler 6 (`armclang`).

## Kernel versions, commits, and licenses

Kernel sources are **never vendored into this git repository**. They are fetched to
`%LOCALAPPDATA%\EmbedPilot\rtos-kernels\` (outside the repo) by `scripts/fetch-rtos-kernels.ps1`:

| Kernel | Tag | Commit SHA | License | Gitee mirror URL |
|---|---|---|---|---|
| CMSIS-RTOS RTX5 | `v5.9.0` | `ad98f97df50191d765ec8456b66784bd30bcab7e` (annotated tag object `734007a5e8b25404432057bcb0fcceeacb19353a`) | Apache-2.0 | `https://gitee.com/doitysf/CMSIS-RTX.git` |
| Eclipse ThreadX | `v6.4.2_rel` | `06dabb0ad0403f59889ce85eeb3d48dbd9d3759b` | MIT (`LICENSE.txt` verified) | `https://gitee.com/threadx-rtos/threadx.git` |

Gitee is used directly because GitHub direct SSL handshakes fail on this machine.

## Building

Prerequisites:
- Keil ARM Compiler 6 (`C:\Keil_v5\ARM\ARMCLANG\bin`)
- Nationstech N32G45x standard peripheral library 2.6.0 (`D:\Downloads\Nations.N32G45x_Library.2.6.0\Nations.N32G45x_Library.2.6.0` or `-SdkDir` / `N32_SDK_DIR`)
- CMSIS 6.2.0 Core / RTOS2 headers (`D:\Documents\ProgramData\ArmPacks\ARM\CMSIS\6.2.0\CMSIS` for RTX5 `cmsis_os2.h` / `os_systick.c`)

```powershell
.\scripts\fetch-rtos-kernels.ps1
.\examples\rtos\rtx5-fixture\build.ps1 -KernelDir "$env:LOCALAPPDATA\EmbedPilot\rtos-kernels\rtx5-5.9.0"
.\examples\rtos\threadx-fixture\build.ps1 -KernelDir "$env:LOCALAPPDATA\EmbedPilot\rtos-kernels\threadx-6.4.2_rel"
```

Artifacts are emitted to each fixture's gitignored `build/` directory as
`rtx5_fixture.axf` / `.bin` and `threadx_fixture.axf` / `.bin`.

## Behavior and UART/RTT protocol

- USART1 PA9 (TX, AF_PP) / PA10 (RX, IPU), 115200 8N1, RXNE interrupt ring buffer (`g_rx_drop_count`).
- RTT Up ch0 / Down ch0, 1024 B each, control block symbol `g_rtt_cb`.
- Heartbeat every 200 ms to both UART and RTT Up0: `RTX5_HB tick=<ms> sensor=<count>` or `TX_HB tick=<ms> sensor=<count>`.
- Commands (accepted over UART RX or RTT Down0):
  - `PING` -> `RTX5_PONG_UART` / `TX_PONG_UART` on UART and `RTX5_PONG_RTT` / `TX_PONG_RTT` on RTT.
  - `LOWSTACK` -> `WorkerTask` executes a `noinline` stack burst (`768 B` volatile array) and replies `RTX5_LOWSTACK_DONE` / `TX_LOWSTACK_DONE`.
  - `CRASH` -> wakes `FaultTask` (flag on RTX5 with 500 ms timeout wait, semaphore on ThreadX with 100 ms timeout wait so it stays blocked rather than suspended forever) which executes `faulty_task_div(1234, 0)` on the `dividend / divisor` line with `DIV_0_TRP` enabled, producing a `DIVBYZERO` HardFault on `FaultTask`'s PSP.

## ThreadX stack watermark note

ThreadX supports `TX_DISABLE_STACK_FILLING` and random `TX_STACK_FILL` under stack checking;
EmbedPilot's ThreadX provider therefore reports `stack_free_bytes: null` honestly and provides
`stack_used_current_estimate_bytes` (current SP offset only, not a historical high-watermark).
RTX5 is built here with `OS_STACK_WATERMARK=1` (`0xCCCCCCCC` fill plus `0xE25A2EA5` base magic word).
