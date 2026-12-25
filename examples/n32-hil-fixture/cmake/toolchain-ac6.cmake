# =============================================================
#  ARM Compiler 6 (armclang) toolchain —— N32G457QE / Cortex-M4F
#  由 keil2cmake 生成，请勿手改；改芯片请重新生成
# =============================================================
# 不让 CMake 依据 CMAKE_SYSTEM_PROCESSOR 自动追加一份 -mcpu
cmake_policy(SET CMP0123 NEW)

set(CMAKE_SYSTEM_NAME       Generic)
set(CMAKE_SYSTEM_PROCESSOR  cortex-m4)
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)

set(ARM_TOOLCHAIN_DIR "C:/Keil_v5/ARM/ARMCLANG" CACHE PATH "ARM Compiler 6 (armclang) 安装根目录")

set(CMAKE_C_COMPILER    "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")
# 启动文件是 armasm 语法，用 armclang -masm=auto 直接汇编
set(CMAKE_ASM_COMPILER  "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")


# ARMClang.cmake 开头就要求这两个已定义，否则整个模块直接 return
set(CMAKE_LINKER "${ARM_TOOLCHAIN_DIR}/bin/armlink.exe")
set(CMAKE_AR     "${ARM_TOOLCHAIN_DIR}/bin/armar.exe")

set(CMAKE_C_COMPILER_TARGET   arm-arm-none-eabi)
set(CMAKE_ASM_COMPILER_TARGET arm-arm-none-eabi)


set(ARCH_FLAGS "--target=arm-arm-none-eabi -mcpu=cortex-m4 -mfpu=fpv4-sp-d16 -mfloat-abi=hard")

set(CMAKE_C_FLAGS_INIT   "${ARCH_FLAGS} -std=c99")
set(CMAKE_ASM_FLAGS_INIT "${ARCH_FLAGS} -masm=auto")

