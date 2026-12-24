# =============================================================
#  ARM Compiler 6 (armclang) toolchain — GD32F303VE / Cortex-M4F
# =============================================================
# Prevent CMake from appending a second -mcpu from CMAKE_SYSTEM_PROCESSOR.
cmake_policy(SET CMP0123 NEW)

set(CMAKE_SYSTEM_NAME       Generic)
set(CMAKE_SYSTEM_PROCESSOR  cortex-m4)
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)

set(ARM_TOOLCHAIN_DIR "C:/Keil_v5/ARM/ARMCLANG" CACHE PATH "ARM Compiler 6 (armclang) installation root")

set(CMAKE_C_COMPILER    "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")
# startup.s uses armasm-style directives; assemble with armclang -masm=auto.
set(CMAKE_ASM_COMPILER  "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")

# ARMClang.cmake requires CMAKE_LINKER and CMAKE_AR to be defined up front.
set(CMAKE_LINKER "${ARM_TOOLCHAIN_DIR}/bin/armlink.exe")
set(CMAKE_AR     "${ARM_TOOLCHAIN_DIR}/bin/armar.exe")

set(CMAKE_C_COMPILER_TARGET   arm-arm-none-eabi)
set(CMAKE_ASM_COMPILER_TARGET arm-arm-none-eabi)

set(ARCH_FLAGS "--target=arm-arm-none-eabi -mcpu=cortex-m4 -mfpu=fpv4-sp-d16 -mfloat-abi=hard")

set(CMAKE_C_FLAGS_INIT   "${ARCH_FLAGS} -std=c99")
set(CMAKE_ASM_FLAGS_INIT "${ARCH_FLAGS} -masm=auto")
