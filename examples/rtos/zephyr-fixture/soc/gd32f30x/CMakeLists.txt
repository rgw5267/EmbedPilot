# SPDX-License-Identifier: Apache-2.0

zephyr_include_directories(.)
zephyr_sources(soc.c)

set(SOC_LINKER_SCRIPT ${ZEPHYR_BASE}/include/zephyr/arch/arm/cortex_m/scripts/linker.ld CACHE INTERNAL "")

# Reuse hal_gigadevice's gd32f403 CMSIS headers, standard peripheral driver sources
# (compiled once by modules/hal_gigadevice/CMakeLists.txt because HAS_GD32_HAL=y and
# USE_GD32_USART/GPIO/RCU are enabled in Kconfig). SystemCoreClock is updated to 120 MHz
# by soc_early_init_hook() before devices/systimer are initialized.
set(gd32f403_hal_root ${ZEPHYR_HAL_GIGADEVICE_MODULE_DIR}/gd32f403)
set(gd32f403_std_dir ${gd32f403_hal_root}/standard_peripheral)
set(gd32f403_sys_dir ${gd32f403_hal_root}/cmsis/gd/gd32f403)

# Global include paths for drivers (pinctrl_soc.h, usart_gd32.c, clock_control_gd32.c).
# Upstream adds soc/gd/gd32/common via soc/gd/gd32/common/CMakeLists.txt, which our
# standalone out-of-tree SoC path bypasses.
zephyr_include_directories(${ZEPHYR_BASE}/soc/gd/gd32/common)
zephyr_include_directories(${gd32f403_std_dir}/include)
zephyr_include_directories(${gd32f403_sys_dir}/include)
zephyr_include_directories(${ZEPHYR_HAL_GIGADEVICE_MODULE_DIR}/common_include)
