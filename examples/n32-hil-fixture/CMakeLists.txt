cmake_minimum_required(VERSION 3.20)

# ARMClang 的 cpu/arch 由 toolchain 文件显式给出，禁止 CMake 依据
# CMAKE_SYSTEM_PROCESSOR 再追加一份（否则命令行会出现重复的 --target / -mcpu）
cmake_policy(SET CMP0123 NEW)

project(n32g45x_led_demo LANGUAGES C ASM)

# =============================================================
# 1. 芯片参数（由 keil2cmake 生成，可命令行 -D 覆盖）
# =============================================================
set(CHIP_NAME  "N32G451VE"    CACHE STRING "目标芯片型号")
set(CHIP_MACRO "N32G45X"   CACHE STRING "器件密度/系列宏")
set(FLASH_START "0x08000000" CACHE STRING "Flash 起始地址")
set(FLASH_SIZE  "0x00080000"  CACHE STRING "Flash 容量")
set(RAM_START   "0x20000000"   CACHE STRING "RAM 起始地址")
set(RAM_SIZE    "0x00018000"    CACHE STRING "RAM 容量（96KB）")

set(OPT_LEVEL "-O0" CACHE STRING "优化等级：-O0 / -O1 / -O2 / -O3")
option(MICROLIB "使用 ARM microlib（armlink --library_type=microlib）" OFF)

# =============================================================
# 2. 厂商 SDK（不拷贝源码，直接引用外部库目录）
# =============================================================
set(_sdk_default "")
if(DEFINED ENV{N32_SDK_DIR} AND NOT "$ENV{N32_SDK_DIR}" STREQUAL "")
  set(_sdk_default "$ENV{N32_SDK_DIR}")
elseif(DEFINED ENV{SDK_DIR} AND NOT "$ENV{SDK_DIR}" STREQUAL "")
  set(_sdk_default "$ENV{SDK_DIR}")
elseif(EXISTS "D:/Downloads/Nations.N32G45x_Library.2.6.0/Nations.N32G45x_Library.2.6.0/firmware/CMSIS/device/n32g45x.h")
  set(_sdk_default "D:/Downloads/Nations.N32G45x_Library.2.6.0/Nations.N32G45x_Library.2.6.0")
endif()
set(SDK_DIR "${_sdk_default}" CACHE PATH "Nationstech N32G45x 标准外设库 根目录（或设 N32_SDK_DIR / SDK_DIR 环境变量）")
if(NOT EXISTS "${SDK_DIR}/firmware/CMSIS/device/n32g45x.h")
  message(FATAL_ERROR
    "在 '${SDK_DIR}' 下找不到所需 SDK 文件：firmware/CMSIS/device/n32g45x.h\n"
    "请用 -DSDK_DIR=<SDK 根目录> 指定。")
endif()

set(SDK_CMSIS         "${SDK_DIR}/firmware/CMSIS/core")
set(SDK_DEVICE_INC    "${SDK_DIR}/firmware/CMSIS/device")
set(SDK_PERIPH        "${SDK_DIR}/firmware/n32g45x_std_periph_driver")
set(SDK_PERIPH_INC    "${SDK_DIR}/firmware/n32g45x_std_periph_driver/inc")
set(SDK_PERIPH_SRC    "${SDK_DIR}/firmware/n32g45x_std_periph_driver/src")

# =============================================================
# 3. 启动文件与链接脚本（三套工具链的主要差异点）
#      AC5/AC6：armasm 语法 .s + scatter .sct
#      GCC    ：GNU 语法 .S + ld 脚本
# =============================================================
if(CMAKE_C_COMPILER_ID STREQUAL "GNU")
  set(STARTUP_FILE "${CMAKE_CURRENT_SOURCE_DIR}/startup/gcc/startup_n32g45x_gcc.s")
  set(LINK_SCRIPT  "${CMAKE_CURRENT_SOURCE_DIR}/link/n32g45x_led_demo.ld")
else()
  set(STARTUP_FILE "${SDK_DIR}/firmware/CMSIS/device/startup/startup_n32g45x.s")
  set(LINK_SCRIPT  "${CMAKE_CURRENT_SOURCE_DIR}/link/n32g45x_led_demo.sct")
endif()
if(NOT EXISTS "${STARTUP_FILE}")
  message(FATAL_ERROR "启动文件不存在：${STARTUP_FILE}")
endif()

# =============================================================
# 4. 源文件
# =============================================================
file(GLOB SDK_PERIPH_SOURCES CONFIGURE_DEPENDS "${SDK_PERIPH_SRC}/*.c")
# 剔除器件专用变体（与通用实现同名接口、原型不同，不能同时编译）
set(SDK_PERIPH_EXCLUDE
  "n32g457_*.c"
)
foreach(_pat ${SDK_PERIPH_EXCLUDE})
  file(GLOB _excl "${SDK_PERIPH_SRC}/${_pat}")
  list(REMOVE_ITEM SDK_PERIPH_SOURCES ${_excl})
endforeach()

add_executable(${PROJECT_NAME}
  src/rtt_min.c
  src/main.c
  src/n32g45x_it.c
  "${SDK_DIR}/firmware/CMSIS/device/system_n32g45x.c"
  ${STARTUP_FILE}
  ${SDK_PERIPH_SOURCES}
)

# =============================================================
# 5. 头文件与宏
# =============================================================
target_include_directories(${PROJECT_NAME} PRIVATE
  include
  "${SDK_CMSIS}"
  "${SDK_DEVICE_INC}"
  "${SDK_PERIPH_INC}"

)

target_compile_definitions(${PROJECT_NAME} PRIVATE
  ${CHIP_MACRO}
  USE_STDPERIPH_DRIVER
  HSE_VALUE=8000000
  SYSCLK_FREQ=144000000
)

if(MICROLIB AND NOT CMAKE_C_COMPILER_ID STREQUAL "GNU")
  target_compile_definitions(${PROJECT_NAME} PRIVATE __MICROLIB)
  if(CMAKE_C_COMPILER_ID STREQUAL "ARMCC")
    # 启动文件里有 IF :DEF:__MICROLIB 分支：不定义就 IMPORT __use_two_region_memory，
    # 与 microlib 冲突（L6218E）。armasm 不吃 -D，必须用 --pd 预定义。
    set_source_files_properties(${STARTUP_FILE} PROPERTIES
      COMPILE_OPTIONS "--pd=__MICROLIB SETA 1")
  endif()
endif()

# =============================================================
# 6. 编译器选项（优化/分区只作用于 C，避免污染汇编）
# =============================================================
if(CMAKE_C_COMPILER_ID STREQUAL "ARMCC")
  target_compile_options(${PROJECT_NAME} PRIVATE
    $<$<COMPILE_LANGUAGE:C>:${OPT_LEVEL};--split_sections>)
  target_link_options(${PROJECT_NAME} PRIVATE "--scatter=${LINK_SCRIPT}")
  if(MICROLIB)
    target_link_options(${PROJECT_NAME} PRIVATE --library_type=microlib)
  endif()
  set_target_properties(${PROJECT_NAME} PROPERTIES SUFFIX ".axf")

elseif(CMAKE_C_COMPILER_ID STREQUAL "ARMClang")
  target_compile_options(${PROJECT_NAME} PRIVATE
    $<$<COMPILE_LANGUAGE:C>:${OPT_LEVEL};-g;-gdwarf-4;-ffunction-sections;-fdata-sections>
    # 板级宏（HXTAL_VALUE / HSE_VALUE / SYSCLK_FREQ 这类）只被 system、rcu 少数文件
    # 用到，其余 C 文件和汇编文件必然「定义了没用到」，armclang 会逐条报噪声
    -Wno-unused-command-line-argument)
  target_link_options(${PROJECT_NAME} PRIVATE "--scatter=${LINK_SCRIPT}")
  if(MICROLIB)
    target_link_options(${PROJECT_NAME} PRIVATE --library_type=microlib)
  endif()
  set_target_properties(${PROJECT_NAME} PROPERTIES SUFFIX ".axf")

else()  # GNU
  target_compile_options(${PROJECT_NAME} PRIVATE
    $<$<COMPILE_LANGUAGE:C>:${OPT_LEVEL};-Wall;-ffunction-sections;-fdata-sections>)
  target_link_options(${PROJECT_NAME} PRIVATE
    "-T${LINK_SCRIPT}"
    -nostartfiles
    -Wl,--gc-sections
    "-Wl,-Map=${CMAKE_BINARY_DIR}/${PROJECT_NAME}.map"
    --specs=nano.specs
    --specs=nosys.specs
  )
endif()

# =============================================================
# 7. 产物：hex / bin
# =============================================================
if(CMAKE_C_COMPILER_ID STREQUAL "ARMCC" OR CMAKE_C_COMPILER_ID STREQUAL "ARMClang")
  find_program(FROMELF_EXE NAMES fromelf fromelf.exe HINTS "${ARM_TOOLCHAIN_DIR}/bin")
  if(FROMELF_EXE)
    add_custom_command(TARGET ${PROJECT_NAME} POST_BUILD
      COMMAND "${FROMELF_EXE}" --i32combined
              --output "$<TARGET_FILE_DIR:${PROJECT_NAME}>/${PROJECT_NAME}.hex"
              "$<TARGET_FILE:${PROJECT_NAME}>"
      COMMAND "${FROMELF_EXE}" --bin
              --output "$<TARGET_FILE_DIR:${PROJECT_NAME}>/${PROJECT_NAME}.bin"
              "$<TARGET_FILE:${PROJECT_NAME}>"
      COMMENT "fromelf: 生成 .hex / .bin")
  else()
    message(WARNING "未找到 fromelf，跳过 hex/bin 生成")
  endif()
else()
  find_program(OBJCOPY_EXE NAMES arm-none-eabi-objcopy objcopy)
  if(OBJCOPY_EXE)
    add_custom_command(TARGET ${PROJECT_NAME} POST_BUILD
      COMMAND "${OBJCOPY_EXE}" -O ihex   "$<TARGET_FILE:${PROJECT_NAME}>" "$<TARGET_FILE_DIR:${PROJECT_NAME}>/${PROJECT_NAME}.hex"
      COMMAND "${OBJCOPY_EXE}" -O binary "$<TARGET_FILE:${PROJECT_NAME}>" "$<TARGET_FILE_DIR:${PROJECT_NAME}>/${PROJECT_NAME}.bin"
      COMMENT "objcopy: 生成 .hex / .bin")
  endif()
endif()

# =============================================================
# 8. 便利目标：cmake --build <build> --target size
# =============================================================
if(CMAKE_SIZE AND EXISTS "${CMAKE_SIZE}")
  add_custom_target(size
    COMMAND "${CMAKE_SIZE}" -A "$<TARGET_FILE:${PROJECT_NAME}>"
    DEPENDS ${PROJECT_NAME}
    COMMENT "section sizes of ${PROJECT_NAME}")
elseif(FROMELF_EXE)
  add_custom_target(size
    COMMAND "${FROMELF_EXE}" --text -z "$<TARGET_FILE:${PROJECT_NAME}>"
    DEPENDS ${PROJECT_NAME}
    COMMENT "section sizes of ${PROJECT_NAME}")
endif()

