param(
    [string]$KernelDir = "",
    [string]$KernelRoot = "",
    [string]$SdkDir = $env:N32_SDK_DIR,
    [string]$BuildDir = (Join-Path $PSScriptRoot "build"),
    [string]$KeilRoot = "C:\Keil_v5\ARM\ARMCLANG\bin"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($KernelRoot)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $KernelRoot = Join-Path $env:LOCALAPPDATA "EmbedPilot\rtos-kernels"
    } else {
        $KernelRoot = Join-Path $HOME "AppData\Local\EmbedPilot\rtos-kernels"
    }
}
if ([string]::IsNullOrWhiteSpace($KernelDir)) {
    $KernelDir = Join-Path $KernelRoot "threadx-6.4.2_rel"
}
if (-not (Test-Path (Join-Path $KernelDir "common\inc\tx_api.h"))) {
    $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
    $fetch = Join-Path $repoRoot "scripts\fetch-rtos-kernels.ps1"
    & powershell -NoProfile -ExecutionPolicy Bypass -File $fetch -Only threadx -DestRoot $KernelRoot
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $KernelDir "common\inc\tx_api.h"))) {
        throw "ThreadX kernel source not found at $KernelDir; run scripts\fetch-rtos-kernels.ps1 or pass -KernelDir"
    }
}
$KernelDir = (Resolve-Path $KernelDir).Path

if ([string]::IsNullOrWhiteSpace($SdkDir) -or -not (Test-Path (Join-Path $SdkDir "firmware\CMSIS\device\n32g45x.h"))) {
    $defaultSdk = "D:\Downloads\Nations.N32G45x_Library.2.6.0\Nations.N32G45x_Library.2.6.0"
    if (Test-Path (Join-Path $defaultSdk "firmware\CMSIS\device\n32g45x.h")) {
        $SdkDir = $defaultSdk
    } else {
        throw "N32G45x SDK not found; pass -SdkDir or set N32_SDK_DIR"
    }
}
$SdkDir = (Resolve-Path $SdkDir).Path

$armclang = Join-Path $KeilRoot "armclang.exe"
$armlink = Join-Path $KeilRoot "armlink.exe"
$fromelf = Join-Path $KeilRoot "fromelf.exe"

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

$incSdkCore = Join-Path $SdkDir "firmware\CMSIS\core"
$incSdkDev = Join-Path $SdkDir "firmware\CMSIS\device"
$incSdkPeriph = Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\inc"
$incTxCommon = Join-Path $KernelDir "common\inc"
$incTxPort = Join-Path $KernelDir "ports\cortex_m4\ac6\inc"

$common = @(
    "--target=arm-arm-none-eabi",
    "-mcpu=cortex-m4",
    "-mthumb",
    "-mfpu=fpv4-sp-d16",
    "-mfloat-abi=hard",
    "-std=gnu11",
    "-g",
    "-gdwarf-4",
    "-O0",
    "-ffunction-sections",
    "-fdata-sections",
    "-D__MICROLIB",
    "-DN32G45X",
    "-DUSE_STDPERIPH_DRIVER",
    "-DHSE_VALUE=8000000",
    "-DSYSCLK_FREQ=144000000",
    "-DTX_TIMER_TICKS_PER_SECOND=1000",
    "-DTX_MAX_PRIORITIES=32",
    "-Wno-unused-command-line-argument",
    "-I$PSScriptRoot",
    "-I$incTxCommon",
    "-I$incTxPort",
    "-I$incSdkDev",
    "-I$incSdkCore",
    "-I$incSdkPeriph"
)

$sources = @(
    @{ Path = (Join-Path $PSScriptRoot "main.c"); Obj = "main.o" },
    @{ Path = (Join-Path $PSScriptRoot "rtt_min.c"); Obj = "rtt_min.o" },
    @{ Path = (Join-Path $SdkDir "firmware\CMSIS\device\system_n32g45x.c"); Obj = "system_n32g45x.o" },
    @{ Path = (Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\src\n32g45x_rcc.c"); Obj = "n32g45x_rcc.o" },
    @{ Path = (Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\src\n32g45x_gpio.c"); Obj = "n32g45x_gpio.o" },
    @{ Path = (Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\src\n32g45x_usart.c"); Obj = "n32g45x_usart.o" }
)

Get-ChildItem (Join-Path $KernelDir "common\src") -Filter "*.c" | Sort-Object Name | ForEach-Object {
    $sources += @{ Path = $_.FullName; Obj = ($_.BaseName + ".o") }
}

$objects = @()
foreach ($s in $sources) {
    $obj = Join-Path $BuildDir $s.Obj
    $gflag = "-g0"
    if ($s.Obj -eq "main.o") { $gflag = "-gdwarf-4" }
    $flags = $common | Where-Object { $_ -ne "-g" -and $_ -ne "-gdwarf-4" }
    $flags += $gflag
    $objItem = Get-Item $obj -ErrorAction SilentlyContinue
    if ($null -ne $objItem -and $objItem.LastWriteTimeUtc -gt (Get-Item $s.Path).LastWriteTimeUtc -and $objItem.LastWriteTimeUtc -gt (Get-Item $PSCommandPath).LastWriteTimeUtc) {
        $objects += $obj
        continue
    }
    & $armclang @flags -c $s.Path -o $obj
    if ($LASTEXITCODE -ne 0) { throw "armclang failed on $($s.Path) ($LASTEXITCODE)" }
    $objects += $obj
}

$asmFlags = @(
    "--target=arm-arm-none-eabi",
    "-mcpu=cortex-m4",
    "-mthumb",
    "-mfpu=fpv4-sp-d16",
    "-mfloat-abi=hard",
    "-masm=auto",
    "-x", "assembler-with-cpp",
    "-DTX_TIMER_TICKS_PER_SECOND=1000",
    "-Wno-unused-command-line-argument"
)

# Compile ThreadX Cortex-M4 AC6 port assembly (exclude tx_misra.S which requires TX_MISRA_ENABLE)
$portAsm = @(
    "tx_thread_context_restore.S",
    "tx_thread_context_save.S",
    "tx_thread_interrupt_control.S",
    "tx_thread_interrupt_disable.S",
    "tx_thread_interrupt_restore.S",
    "tx_thread_schedule.S",
    "tx_thread_stack_build.S",
    "tx_thread_system_return.S",
    "tx_timer_interrupt.S"
)
foreach ($f in $portAsm) {
    $obj = Join-Path $BuildDir ($f -replace '\.S$', '.o')
    & $armclang @asmFlags -c (Join-Path $KernelDir "ports\cortex_m4\ac6\src\$f") -o $obj
    if ($LASTEXITCODE -ne 0) { throw "armclang failed on port $f ($LASTEXITCODE)" }
    $objects += $obj
}

$lowObj = Join-Path $BuildDir "tx_low_level_n32.o"
& $armclang @asmFlags -c (Join-Path $PSScriptRoot "tx_initialize_low_level_n32.S") -o $lowObj
if ($LASTEXITCODE -ne 0) { throw "armclang failed on tx_initialize_low_level_n32.S" }
$objects += $lowObj

$startupObj = Join-Path $BuildDir "startup.o"
& $armclang @asmFlags -c (Join-Path $PSScriptRoot "startup.s") -o $startupObj
if ($LASTEXITCODE -ne 0) { throw "armclang failed on startup.s" }
$objects += $startupObj

$axf = Join-Path $BuildDir "threadx_fixture.axf"
$bin = Join-Path $BuildDir "threadx_fixture.bin"
$sct = Join-Path $PSScriptRoot "link\n32g45x_rtos.sct"

& $armlink --scatter $sct --entry=Reset_Handler `
    --library_type=microlib `
    --keep=g_rtt_cb --keep=g_sensor_count --keep=g_rx_drop_count --keep=g_vectors `
    --keep=_tx_thread_created_ptr `
    --diag_suppress=6306,6329 `
    @objects -o $axf
if ($LASTEXITCODE -ne 0) { throw "armlink failed ($LASTEXITCODE)" }

& $fromelf --bin $axf --output $bin
if ($LASTEXITCODE -ne 0) { throw "fromelf failed ($LASTEXITCODE)" }

Write-Host "Built ThreadX fixture: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built ThreadX bin:     $bin ($((Get-Item $bin).Length) bytes)"
