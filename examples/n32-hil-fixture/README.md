# EmbedPilot N32 HIL Firmware Fixture (`n32-hil-fixture`)

面向 Nations **N32G451VE**（Cortex-M4F）的硬件在环（HIL）测试固件，用于配合 CMSIS-DAP + `probe-rs` 后端验证 EmbedPilot 的烧录、运行观测、RTT/UART 闭环、HardFault 定位、修复复验与 `rtt write` 双向激励。

## 硬件与接口约定

- **时钟**：外部晶振 **8 MHz HSE** 经 PLL 倍频至 **144 MHz**（`HSE_VALUE=8000000`、`SYSCLK_FREQ=144000000`）；SysTick 1 ms 中断累加 `volatile uint32_t g_systick_ms`。
- **LED**：`PA8`（LED1）、`PB4`（LED2）、`PB5`（LED3），每 250 ms 依次切换。
- **UART（USART1）**：`PA9`（TX）、`PA10`（RX），**115200 8N1**，对应串口通常为 **COM7**（具体以设备管理器枚举为准）；接收使用 `USART1_IRQHandler` RXNE 环形缓冲（128B）。
- **SEGGER RTT**：最小控制块符号 `g_rtt_cb`（`MaxNumUpBuffers=1`、`MaxNumDownBuffers=1`，Up/Down 缓冲各 1024B，`NO_BLOCK_SKIP`），主机经 `rtt write` 写 Down 0 也可触发命令。

## 命令（以 `\n` 结尾）

- `PING`：UART 回 `N32_PONG\r\n`；若命令来自 RTT Down 0，额外经 RTT Up 0 回 `N32_RTT_PONG\r\n`。
- `CRASH`（或 `SELFTEST`）：先输出 `N32_CRASH_NOW\r\n`，随后进入 `trigger_div0()` 执行整数除零（固件已开启 `SCB->CCR` 的 `DIV_0_TRP`），同步触发 UsageFault/HardFault，故障 PC 精确定位到 `src/main.c` 中 `g_fault_sink = dividend / divisor;` 所在行。
  - 在临时副本中把 `volatile uint32_t divisor = 0U;` 改为 `volatile uint32_t divisor = 2U;` 后重烧，`CRASH` 不再触发故障，而是计算 `0x12345678 / 2 = 305419896` 并在 UART 与 RTT Up 0 同时输出 `SELFTEST PASS value=305419896\r\n`。
- 周期日志：UART 每 500 ms 输出 `N32_HB ms=<g_systick_ms>`，RTT Up 0 输出 `N32_RTT seq=<n> ms=<g_systick_ms>`。

## 构建

依赖：
- CMake >= 3.20 与 Ninja（PATH 中可用）。
- Keil ARM Compiler 6（默认 `C:/Keil_v5/ARM/ARMCLANG`，可在 `cmake/toolchain-ac6.cmake` 或 `-DARM_TOOLCHAIN_DIR` 覆盖）。
- Nations `N32G45x` 标准外设库（不复制进 git）：通过环境变量 `N32_SDK_DIR`（或 `SDK_DIR`）或 `-DSDK_DIR=<路径>` 指定，默认查找 `D:/Downloads/Nations.N32G45x_Library.2.6.0/Nations.N32G45x_Library.2.6.0`。

```powershell
# 方式一：脚本构建（指定 SDK 根目录）
.\build.ps1 -SdkDir "D:\path\to\Nations.N32G45x_Library.2.6.0"

# 方式二：CMake presets
cmake --preset default -DSDK_DIR="D:/path/to/N32G45x_Library"
cmake --build build
```

产物（位于被 `.gitignore` 忽略的 `build/` 下）：
- `build/n32g45x_led_demo.axf`（含 DWARF 调试信息，供 `symbol` / `diagnose` 使用）
- `build/n32g45x_led_demo.bin`（`0x08000000` 起始 Flash 烧录镜像）

## 配合 `run_hil.py` 在 CMSIS-DAP 上跑四类闭环

由协调者在 CMSIS-DAP 与 N32 板连接正常时执行（示例）：

```powershell
python scripts/m6-acceptance/run_hil.py `
  --backend probe-rs --probe cmsisdap:0001A0000002 --target N32G451VE `
  --project-dir examples/n32-hil-fixture --source-subdir src --source-file main.c `
  --artifact-name n32g45x_led_demo `
  --uart COM7 --tick-symbol g_systick_ms --wave-symbol "" `
  --rtt-hb-regex "N32_RTT" --uart-hb-regex "N32_HB ms=" `
  --selftest-command CRASH `
  --fault-expect-line-regex "dividend / divisor" `
  --fix-old "volatile uint32_t divisor = 0U;" `
  --fix-new "volatile uint32_t divisor = 2U;" `
  --pass-regex "SELFTEST PASS value=305419896" `
  --skip-rtos-check `
  --restore-bin examples/n32-hil-fixture/build/n32g45x_led_demo.bin
```
