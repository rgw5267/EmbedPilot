cmake_minimum_required(VERSION 3.20)
cmake_policy(SET CMP0123 NEW)

project(rtthread_fixture LANGUAGES C ASM)

set(RTTHREAD_DIR "" CACHE PATH "RT-Thread v5.2.2 source root")
if(NOT RTTHREAD_DIR AND DEFINED ENV{RTTHREAD_DIR})
  set(RTTHREAD_DIR "$ENV{RTTHREAD_DIR}")
endif()
if(NOT RTTHREAD_DIR)
  if(DEFINED ENV{LOCALAPPDATA})
    set(RTTHREAD_DIR "$ENV{LOCALAPPDATA}/EmbedPilot/rtos-kernels/rtthread-5.2.2")
  endif()
endif()
if(NOT EXISTS "${RTTHREAD_DIR}/include/rtthread.h")
  message(FATAL_ERROR "RT-Thread source not found at '${RTTHREAD_DIR}'; run scripts/fetch-rtos-kernels.ps1 -Only rtthread or pass -DRTTHREAD_DIR=...")
endif()

set(SDK_DIR "" CACHE PATH "Nationstech N32G45x SDK root")
if(NOT SDK_DIR AND DEFINED ENV{N32_SDK_DIR})
  set(SDK_DIR "$ENV{N32_SDK_DIR}")
endif()
if(NOT SDK_DIR AND EXISTS "D:/Downloads/Nations.N32G45x_Library.2.6.0/Nations.N32G45x_Library.2.6.0/firmware/CMSIS/device/n32g45x.h")
  set(SDK_DIR "D:/Downloads/Nations.N32G45x_Library.2.6.0/Nations.N32G45x_Library.2.6.0")
endif()
if(NOT EXISTS "${SDK_DIR}/firmware/CMSIS/device/n32g45x.h")
  message(FATAL_ERROR "N32G45x SDK not found at '${SDK_DIR}'; pass -DSDK_DIR=...")
endif()

set(SDK_CORE "${SDK_DIR}/firmware/CMSIS/core")
set(SDK_DEV  "${SDK_DIR}/firmware/CMSIS/device")
set(SDK_PERIPH "${SDK_DIR}/firmware/n32g45x_std_periph_driver")
set(CPU_PORT_DIR "${RTTHREAD_DIR}/libcpu/arm/cortex-m4")

set(SOURCES
  main.c
  board.c
  rtt_min.c
  startup.s
  "${SDK_DEV}/system_n32g45x.c"
  "${SDK_PERIPH}/src/misc.c"
  "${SDK_PERIPH}/src/n32g45x_gpio.c"
  "${SDK_PERIPH}/src/n32g45x_rcc.c"
  "${SDK_PERIPH}/src/n32g45x_usart.c"
  "${RTTHREAD_DIR}/src/clock.c"
  "${RTTHREAD_DIR}/src/components.c"
  "${RTTHREAD_DIR}/src/cpu_up.c"
  "${RTTHREAD_DIR}/src/defunct.c"
  "${RTTHREAD_DIR}/src/idle.c"
  "${RTTHREAD_DIR}/src/ipc.c"
  "${RTTHREAD_DIR}/src/irq.c"
  "${RTTHREAD_DIR}/src/kservice.c"
  "${RTTHREAD_DIR}/src/mem.c"
  "${RTTHREAD_DIR}/src/object.c"
  "${RTTHREAD_DIR}/src/scheduler_comm.c"
  "${RTTHREAD_DIR}/src/scheduler_up.c"
  "${RTTHREAD_DIR}/src/thread.c"
  "${RTTHREAD_DIR}/src/timer.c"
  "${RTTHREAD_DIR}/src/klibc/kerrno.c"
  "${RTTHREAD_DIR}/src/klibc/kstring.c"
  "${RTTHREAD_DIR}/src/klibc/kstdio.c"
  "${RTTHREAD_DIR}/src/klibc/rt_vsscanf.c"
  "${CPU_PORT_DIR}/cpuport.c"
  "${CPU_PORT_DIR}/context_gcc.S"
)

add_executable(rtthread_fixture ${SOURCES})
target_include_directories(rtthread_fixture PRIVATE
  ${CMAKE_CURRENT_SOURCE_DIR}
  "${RTTHREAD_DIR}/include"
  "${CPU_PORT_DIR}"
  "${SDK_CORE}"
  "${SDK_DEV}"
  "${SDK_PERIPH}/inc"
)
target_compile_definitions(rtthread_fixture PRIVATE
  N32G45X
  USE_STDPERIPH_DRIVER
  HSE_VALUE=8000000
  SYSCLK_SRC=SYSCLK_USE_HSI_PLL
  SYSCLK_FREQ=128000000
  __RT_KERNEL_SOURCE__
)

# Force linker script section .vector_table and armlink scatter
set(SCT_FILE "${CMAKE_CURRENT_SOURCE_DIR}/link/n32g45x_rtthread.sct")
target_link_options(rtthread_fixture PRIVATE
  "--scatter=${SCT_FILE}"
  "--entry=Reset_Handler"
  "--library_type=microlib"
  "--keep=g_rtt_cb"
  "--keep=g_sensor_count"
  "--keep=g_vectors"
  "--keep=rt_thread_init"
  "--diag_suppress=6306,6329"
)
set_target_properties(rtthread_fixture PROPERTIES
  OUTPUT_NAME "rtthread_fixture.axf"
  SUFFIX ""
)

add_custom_command(TARGET rtthread_fixture POST_BUILD
  COMMAND "${ARM_TOOLCHAIN_DIR}/bin/fromelf.exe" --bin "$<TARGET_FILE:rtthread_fixture>" --output "${CMAKE_CURRENT_BINARY_DIR}/rtthread_fixture.bin"
  BYPRODUCTS "${CMAKE_CURRENT_BINARY_DIR}/rtthread_fixture.bin"
  COMMENT "Generating rtthread_fixture.bin"
)
