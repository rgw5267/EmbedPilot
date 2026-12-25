# RTOS Task Awareness Fixtures

Self-built hardware-in-the-loop (HIL) and offline DWARF fixtures for `rtos tasks`,
`diagnose` fault-task correlation, and `core dump` across **five RTOS kernel families**.
Kernel source trees are **never vendored into this git repository**; they are fetched to
`%LOCALAPPDATA%\EmbedPilot\rtos-kernels\` (outside the repo) by `scripts/fetch-rtos-kernels.ps1`.

## Supported RTOS, versions and licenses

| Kernel / `rtos_kind` | Tag / Version | Pinned commit SHA | License | Source mirror |
|---|---|---|---|---|
| FreeRTOS (`freertos`) | V10.4.3 (vendor pack) | see `examples/freertos-fixture` | MIT | CMSIS-Pack / vendor SDK (`examples/freertos-fixture`) |
| CMSIS-RTOS RTX5 (`rtx5`) | `v5.9.0` | `ad98f97df50191d765ec8456b66784bd30bcab7e` (tag object `734007a5e8b25404432057bcb0fcceeacb19353a`) | Apache-2.0 | `https://gitee.com/doitysf/CMSIS-RTX.git` |
| Eclipse ThreadX (`threadx`) | `v6.4.2_rel` | `06dabb0ad0403f59889ce85eeb3d48dbd9d3759b` | MIT | `https://gitee.com/threadx-rtos/threadx.git` |
| RT-Thread (`rtthread`) | `v5.2.2` | `ddf52e2cdd977f14fc04035c88672ac204aec713` | Apache-2.0 | `https://gitee.com/rtthread/rt-thread.git` |
| Zephyr (`zephyr`) | `v4.1.0` | peeled commit `7823374e872145b5bd018bfe447839eb36042611` (annotated tag object `d46356ab689e70ade5c08da19381b8e6655968cc`) | Apache-2.0 (kernel); modules BSD/Apache below | `https://gitee.com/zephyr-rtos/zephyr.git` |

Zephyr modules (also outside the repo, under `<cache>\modules\hal\...`):
- `cmsis`: `https://gitee.com/zephyr-rtos/cmsis.git` commit `d1b8b20b6278615b00e136374540eb1c00dcabe7` (Apache-2.0)
- `hal_gigadevice`: `https://gitee.com/zephyr-rtos/hal_gigadevice.git` commit `2994b7dde8b0b0fa9b9c0ccb13474b6a486cddc3` (BSD-3-Clause / GigaDevice; also provides its own `dts_root`).

## Fixtures and target boards

| Fixture dir | Target MCU | Probe / Backend | UART | Kernel priorities (note direction) | Stack watermark |
|---|---|---|---|---|---|
| `examples/freertos-fixture/` | GD32F303VE (Cortex-M4F) | J-Link / probe-rs | USART0 PA9/PA10 (COM6) 115200 | FreeRTOS: larger number = higher priority | `0xA5` fill (`a5_fill_scan`) |
| `rtx5-fixture/` | N32G451VE (Cortex-M4F, 96 KiB SRAM `0x20000000..0x20018000`) | CMSIS-DAP (probe-rs `N32G451VE`) | USART1 PA9/PA10 115200 | RTX5: smaller number = higher priority | `0xCC` + `0xE25A2EA5` magic (`cc_fill_scan`, needs `OS_STACK_WATERMARK`) |
| `threadx-fixture/` | N32G451VE | CMSIS-DAP (probe-rs `N32G451VE`) | USART1 PA9/PA10 115200 | ThreadX: smaller number = higher priority | Honest `null` (`unavailable_threadx_no_default_fill`); `stack_used_current_estimate_bytes` is current SP only |
| `rtthread-fixture/` | N32G451VE (96 KiB SRAM, HSI/2=4MHz ×32 = 128 MHz SYSCLK，不依赖外部 HSE 晶振) | CMSIS-DAP `cmsisdap:0001A0000002` (probe-rs `N32G451VE`) | USART1 PA9/PA10 115200 (CMSIS-DAP VCOM, COM7) + RTT `g_rtt_cb` | `SensorTask`=10, `WorkerTask`=8, `FaultTask`=12; **smaller number = higher priority** (`priority` field is raw `uint8`) | Fixed `'#'` (`0x23`) fill from `_thread_init` (`0x23_fill_scan`) |
| `zephyr-fixture/` | GD32F303VE (SRAM 64 KiB `0x20000000..0x20010000` per owner linker, Flash 512 KiB, LED PD15, HXTAL 24 MHz) | J-Link `jlink:000069745445` (`jlink-gdb-server`) | USART0 PA9/PA10 (CH340, COM6) 115200 | `WorkerTask`=6, `SensorTask`=8, `FaultTask`=10 (smaller = higher; `state_raw` keeps `_THREAD_*` bitmask) | `0xAA` fill (`aa_fill_scan`, needs `CONFIG_INIT_STACKS=y` & `CONFIG_THREAD_STACK_INFO=y`) |

All fixtures export `g_sensor_count` and implement `PING` / `LOWSTACK` / `CRASH` commands. `CRASH` wakes
`FaultTask` (blocked on a semaphore with timeout) to execute `faulty_task_div` containing a single
`dividend / divisor` line with `SCB->CCR.DIV_0_TRP` set.

### Zephyr out-of-tree SoC / board & clock design (`zephyr-fixture/`)

- Upstream Zephyr `soc/gd/gd32/` lacks `gd32f30x`, and `hal_gigadevice` (this pinned revision) only ships
  `gd32f403` / `gd32f3x0` standard peripheral sources. Upstream `gd32f403`'s `system_gd32f403.c` default
  clock table relies on HXTAL assumptions — avoided here.
- Therefore we keep all board/SoC adaptations **out-of-tree** in `examples/rtos/zephyr-fixture/` (upstream
  Zephyr source is never modified):
  - `soc/gd32f30x/`: custom SoC (`SOC_GD32F30X`) that reuses `gd32f403` CMSIS peripheral headers and lets
    `hal_gigadevice` (`HAS_GD32_HAL=y`) compile `usart`/`rcu`/`gpio` standard peripheral sources and
    `system_gd32f403.c` (providing `SystemCoreClock` storage) once — avoiding duplicate symbols.
    `soc_early_init_hook`（先于外设/时钟设备初始化）从 **IRC8M/2 = 4 MHz × 30 = 120 MHz** 拉起 PLL 并将
    `SystemCoreClock` 更新为 120 MHz（AHB=120 MHz, APB1=60 MHz, APB2=120 MHz）。Because `RCU_PLLSRC_IRC8M_DIV2=0`,
    `gd32f403_rcu.c`'s `rcu_clock_freq_get()` computes exact 120/60 MHz buses — **exact 115200 baud** on USART0.
  - `boards/gd/gd32f303ve_fixture/`: custom HWMv2 board including `gd/gd32f403/gd32f403zet6.dtsi` and overriding
    SRAM to 64 KiB (`0x20000000..0x20010000`, matching owner `gd32f303ve_led120.sct` and existing FreeRTOS fixture MSP `0x20010000`), USART0 on PA9/PA10 with `slew-rate = "max-speed-50mhz"`, and `current-speed = <115200>`.
  - Toolchain: xPack GNU Arm Embedded Toolchain passed via `-ToolchainDir` or environment variable `GNUARMEMB_TOOLCHAIN_PATH` (`gnuarmemb` variant, `cmake -G Ninja`).
  - Python environment: venv outside repo (`%LOCALAPPDATA%\EmbedPilot\zephyr-venv`) with Zephyr `requirements-base.txt` + `jsonschema`; Zephyr's bundled `scripts/dts/python-devicetree/src` is added via `.pth` (PyPI's `devicetree` package is unrelated).

## Fetching kernels

```powershell
.\scripts\fetch-rtos-kernels.ps1                     # fetch all kernels (Gitee)
.\scripts\fetch-rtos-kernels.ps1 -Only rtthread      # RT-Thread v5.2.2 only
.\scripts\fetch-rtos-kernels.ps1 -Only zephyr        # Zephyr v4.1.0 + cmsis + hal_gigadevice
```

## Building fixtures

```powershell
# RTX5 & ThreadX (Keil AC6 armclang/armlink)
.\examples\rtos\rtx5-fixture\build.ps1
.\examples\rtos\threadx-fixture\build.ps1

# RT-Thread (CMake + Ninja + Keil AC6 armclang; context_gcc.S)
.\examples\rtos\rtthread-fixture\build.ps1 -RtThreadDir "$env:LOCALAPPDATA\EmbedPilot\rtos-kernels\rtthread-5.2.2"

# Zephyr (CMake + Ninja + xPack GCC 15.2.1, gnuarmemb)
.\examples\rtos\zephyr-fixture\build.ps1 -ZephyrDir "$env:LOCALAPPDATA\EmbedPilot\rtos-kernels\zephyr-4.1.0"
```

Build directories (`examples/rtos/*/build/`) are gitignored. Prebuilt test fixtures (`.axf` / `.bin`) are copied
into `crates/ep-target/tests/fixtures/` together with their provenance files: `RTTHREAD_FIXTURE_SOURCE.txt`
(RT-Thread v5.2.2), `ZEPHYR_FIXTURE_SOURCE.txt` (Zephyr v4.1.0), and the pre-existing `FIXTURE_SOURCE.txt`
(RTX5 / ThreadX / SVD fixtures).

## HIL results

Live HIL measurements on N32G451VE (CMSIS-DAP + COM7) and GD32F303VE (J-Link + COM6) are recorded in
B2 task reports; both boards are restored to their original owner LED demo firmware at the end of each HIL run.
