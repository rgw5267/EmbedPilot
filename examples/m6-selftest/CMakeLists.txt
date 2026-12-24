cmake_minimum_required(VERSION 3.20)
if(POLICY CMP0123)
    cmake_policy(SET CMP0123 NEW)
endif()

project(m6_selftest LANGUAGES C ASM)

set(_sdk_default "")
if(DEFINED ENV{GD32_SDK_DIR} AND NOT "$ENV{GD32_SDK_DIR}" STREQUAL "")
    set(_sdk_default "$ENV{GD32_SDK_DIR}")
else()
    set(_sdk_candidates
        "D:/Downloads/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library"
        "D:/Downloads/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library_V3.0.4/GD32F30x_Firmware_Library"
    )
    foreach(_cand IN LISTS _sdk_candidates)
        if(EXISTS "${_cand}/Firmware/CMSIS/GD/GD32F30x/Include/gd32f30x.h")
            set(_sdk_default "${_cand}")
            break()
        endif()
    endforeach()
endif()

set(SDK_DIR "${_sdk_default}" CACHE PATH "GD32F30x Firmware Library root directory")

if(NOT EXISTS "${SDK_DIR}/Firmware/CMSIS/GD/GD32F30x/Include/gd32f30x.h")
    message(FATAL_ERROR "Invalid SDK_DIR='${SDK_DIR}': cannot find Firmware/CMSIS/GD/GD32F30x/Include/gd32f30x.h. Set -DSDK_DIR=... or GD32_SDK_DIR.")
endif()

set(SDK_PERIPH_SRC "${SDK_DIR}/Firmware/GD32F30x_standard_peripheral/Source")

add_executable(m6_fixture
    main.c
    rtt_min.c
    system_gd32f30x.c
    startup.s
    "${SDK_PERIPH_SRC}/gd32f30x_rcu.c"
    "${SDK_PERIPH_SRC}/gd32f30x_gpio.c"
    "${SDK_PERIPH_SRC}/gd32f30x_usart.c"
)

set_target_properties(m6_fixture PROPERTIES
    OUTPUT_NAME "m6_fixture"
    SUFFIX ".axf"
)

target_include_directories(m6_fixture PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}"
    "${SDK_DIR}/Firmware/CMSIS"
    "${SDK_DIR}/Firmware/CMSIS/GD/GD32F30x/Include"
    "${SDK_DIR}/Firmware/CMSIS/Include"
    "${SDK_DIR}/Firmware/GD32F30x_standard_peripheral/Include"
)

target_compile_definitions(m6_fixture PRIVATE
    GD32F30X_HD
    HXTAL_VALUE=24000000
)

target_compile_options(m6_fixture PRIVATE
    -mthumb
    -g
    -O0
    -ffunction-sections
    -fdata-sections
    -Wno-unused-command-line-argument
)

target_link_options(m6_fixture PRIVATE
    "--scatter=${CMAKE_CURRENT_SOURCE_DIR}/scatter.sct"
    "--entry=Reset_Handler"
    "--library_type=microlib"
    "--diag_suppress=6306"
    "--map"
    "--list=${CMAKE_CURRENT_BINARY_DIR}/m6_fixture.map"
    "--keep=g_ms"
    "--keep=g_wave"
    "--keep=g_selftest_count"
    "--keep=g_rtt_cb"
    "--keep=average_per_unit"
)

add_custom_command(TARGET m6_fixture POST_BUILD
    COMMAND "${ARM_TOOLCHAIN_DIR}/bin/fromelf.exe" --bin "$<TARGET_FILE:m6_fixture>" --output "$<TARGET_FILE_DIR:m6_fixture>/m6_fixture.bin"
    COMMENT "Generating m6_fixture.bin with fromelf --bin"
    VERBATIM
)
