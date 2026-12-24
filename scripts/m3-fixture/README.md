# M3 fixture firmware (`m3_fixture.axf` / `m3_fixture.bin`)

用于 M3 主机侧 RTT、UART 与实时变量采样的离线符号测试与实机 HIL 验证固件。
本仓库只编译产物（不自动烧录），烧录由协调者/测试人员执行。

## 产物与来源

- `main.c` / `rtt_min.c` / `rtt_min.h`：本目录自包含固件源码与最小 SEGGER RTT 兼容控制块实现。
- `startup.s` / `scatter.sct`：ARMClang (armasm 统一语法) 启动文件与分散加载文件，向量表位于 `0x08000000`，初始 MSP = `0x20010000`。
- `system_gd32f30x.c`：**复制自 owner 工程** `C:\Users\rgw52\DoubaoWork\chats\2026-12-22\new-chat\gd32f303ve_led120\src\system_gd32f30x.c`（已验证 24MHz HXTAL 版本），以及同工程 `include/gd32f30x_libopt.h`。

> [!WARNING]
> **晶振/时钟关键**：目标板外部晶振为 **24 MHz HXTAL**，owner 工程的 `system_gd32f30x.c` 使用 `HXTAL/2 (12 MHz) × RCU_PLL_MUL10 = 120 MHz SYSCLK`。
> **切勿**替换成 SDK 原版 `system_gd32f30x.c`（其 120MHz 分支按 8MHz HXTAL 假设设计，若配 `HXTAL_VALUE=24000000` 或默认 ×30 会把 PLL 配到超频或卡死在 HXTAL/PLL 锁定等待循环）。编译时必须带 `-DHXTAL_VALUE=24000000 -DGD32F30X_HD`。

## 构建方法

环境：Keil MDK AC6（默认 `C:\Keil_v5\ARM\ARMCLANG\bin`，含 `armclang.exe`、`armlink.exe`、`fromelf.exe`），以及 GD32F30x V3.0.4 固件库 `SDK_DIR`。

```powershell
pwsh scripts/m3-fixture/build.ps1
# 若 SDK 不在默认下载路径，可显式指定包含 Firmware/ 的 SDK 根目录：
pwsh scripts/m3-fixture/build.ps1 -SdkDir "D:\path\to\GD32F30x_Firmware_Library"
```

编译参数与 `scripts/m2-fixture/build.ps1` 一致：`-target arm-arm-none-eabi -mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard -g -O0`，链接 `--library_type=microlib`（不使用复杂 printf 浮点格式，整数格式化用自写 `u32_to_dec`/`i32_to_dec`）。SPL 源仅编译链接 `gd32f30x_rcu.c`、`gd32f30x_gpio.c`、`gd32f30x_usart.c`。

脚本会同时把 `m3_fixture.axf` 与 `m3_fixture.bin` 复制到 `crates/ep-target/tests/fixtures/`，供离线 ELF/DWARF 符号、类型与结构体字段解析测试使用。

## 硬件接口与符号布局

- **USART0**：PA9 = TX（AF_PP）、PA10 = RX（IPU 上拉），无 remap，默认 115200 8N1，接到 CH340 `COM6`（注意 `COM3` 是 J-Link 自带 VCOM，不是目标串口）。
- **SysTick 1 ms 中断**：更新 `g_tick_count`（毫秒递增）与三角波 `g_wave`（范围 `-500..500`，周期约 2000 ms）。
- **导出全局变量**（供 `sample` 采样）：
  - `g_wave`：`volatile int32_t`
  - `g_tick_count`：`volatile uint32_t`
  - `g_boot_config`：`boot_config_t { uint32_t timeout_ms, retry_count, mode, flags }`
  - `g_rtt_cb`：`rtt_control_block_t`（24 字节头 `acID="SEGGER RTT\0..."`、`MaxNumUpBuffers=1`、`MaxNumDownBuffers=1` + 24 字节 `Up[0]` 描述符 + 24 字节 `Down[0]` 描述符，总 72 字节，4 字节对齐）。
  - `g_rtt_dropped_writes` / `g_rtt_dropped_bytes`：目标端 RTT `NO_BLOCK_SKIP` 丢弃计数（调试对照用）。

## 运行期行为

1. **周期日志**：每 100 ms 向 RTT Up 0 和 USART0 TX 同时输出同一行：`TICK seq=<g_tick_count> wave=<g_wave>\n`（序号和 wave 值一致，方便交叉核对两路数据流）。
2. **下行命令**（同时监听 UART RX 和 RTT Down 0，按 `\n` 分行）：
   - `PING\n`：向 UART TX 回 `PONG_UART\n`，向 RTT Up 0 回 `PONG_RTT\n`，并向命令来源通道输出 `PING_SRC=UART\n` 或 `PING_SRC=RTT\n`。
   - `BURST\n`：向 RTT Up 0 一次性连续写入 200 行 `BURST i=<0..199>\n`（约 3KB，超过 1024B 缓冲空闲量时按 `NO_BLOCK_SKIP` 语义丢弃写不下的整次调用并累加 `g_rtt_dropped_bytes`；用于测试目标侧丢包与主机侧满缓冲告警）。
   - 其他非空行：回显 `ECHO:<内容>\n` 到收到该命令的对应通道。

## SWO 说明

当前 J-Link V9.3 Plus + `JLinkGDBServerCL.exe`（GDB RSP）路径未接物理 SWO/ITM 引脚，后端能力位图 `trace.swo_itm = false`。请求 SWO 能力会得到结构化 `UNSUPPORTED_CAPABILITY`（exit 2），请改用 RTT 或 UART (`serial capture`)。
