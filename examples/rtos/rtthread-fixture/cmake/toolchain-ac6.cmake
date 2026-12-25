cmake_policy(SET CMP0123 NEW)

set(CMAKE_SYSTEM_NAME       Generic)
set(CMAKE_SYSTEM_PROCESSOR  cortex-m4)
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)

set(ARM_TOOLCHAIN_DIR "C:/Keil_v5/ARM/ARMCLANG" CACHE PATH "ARM Compiler 6 (armclang) 安装根目录")

set(CMAKE_C_COMPILER    "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")
set(CMAKE_ASM_COMPILER  "${ARM_TOOLCHAIN_DIR}/bin/armclang.exe")
set(CMAKE_LINKER        "${ARM_TOOLCHAIN_DIR}/bin/armlink.exe")
set(CMAKE_AR            "${ARM_TOOLCHAIN_DIR}/bin/armar.exe")

set(CMAKE_C_COMPILER_TARGET   arm-arm-none-eabi)
set(CMAKE_ASM_COMPILER_TARGET arm-arm-none-eabi)

set(ARCH_FLAGS "--target=arm-arm-none-eabi -mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard")
set(CMAKE_C_FLAGS_INIT   "${ARCH_FLAGS} -std=gnu11 -g -gdwarf-4 -O0 -ffunction-sections -fdata-sections -D__MICROLIB -Wno-unused-command-line-argument")
set(CMAKE_ASM_FLAGS_INIT "${ARCH_FLAGS} -masm=auto -g -x assembler-with-cpp -Wno-unused-command-line-argument")
