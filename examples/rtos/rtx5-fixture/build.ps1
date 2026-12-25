param(
    [string]$KernelDir = "",
    [string]$KernelRoot = "",
    [string]$SdkDir = $env:N32_SDK_DIR,
    [string]$CmsisCoreDir = "",
    [string]$CmsisRtO2Include = "",
    [string]$BuildDir = (Join-Path $PSScriptRoot "build"),
    [string]$KeilRoot = $(if ($env:KEIL_ROOT) { $env:KEIL_ROOT } else { "C:\Keil_v5\ARM\ARMCLANG\bin" })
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
    $KernelDir = Join-Path $KernelRoot "rtx5-5.9.0"
}
if (-not (Test-Path (Join-Path $KernelDir "Source\rtx_kernel.c"))) {
    $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
    $fetch = Join-Path $repoRoot "scripts\fetch-rtos-kernels.ps1"
    & powershell -NoProfile -ExecutionPolicy Bypass -File $fetch -Only rtx5 -DestRoot $KernelRoot
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $KernelDir "Source\rtx_kernel.c"))) {
        throw "RTX5 kernel source not found at $KernelDir; run scripts\fetch-rtos-kernels.ps1 or pass -KernelDir"
    }
}
$KernelDir = (Resolve-Path $KernelDir).Path

if ([string]::IsNullOrWhiteSpace($SdkDir)) { $SdkDir = $env:SDK_DIR }
if ([string]::IsNullOrWhiteSpace($SdkDir) -or -not (Test-Path (Join-Path $SdkDir "firmware\CMSIS\device\n32g45x.h"))) {
    throw "N32G45x SDK not found; pass -SdkDir or set N32_SDK_DIR (or SDK_DIR)"
}
$SdkDir = (Resolve-Path $SdkDir).Path

$cmsisRoot = $env:CMSIS_ROOT
if ([string]::IsNullOrWhiteSpace($CmsisRtO2Include) -and -not [string]::IsNullOrWhiteSpace($cmsisRoot)) {
    $candidateRt = Join-Path $cmsisRoot "RTOS2\Include"
    if (Test-Path $candidateRt) { $CmsisRtO2Include = $candidateRt }
}
if ([string]::IsNullOrWhiteSpace($CmsisCoreDir) -and -not [string]::IsNullOrWhiteSpace($cmsisRoot)) {
    $candidateCore = Join-Path $cmsisRoot "Core\Include"
    if (Test-Path $candidateCore) { $CmsisCoreDir = $candidateCore }
}
if ([string]::IsNullOrWhiteSpace($CmsisRtO2Include) -or -not (Test-Path (Join-Path $CmsisRtO2Include "cmsis_os2.h"))) {
    throw "CMSIS-RTOS2 Include not found; pass -CmsisRtO2Include (or set CMSIS_ROOT to CMSIS 6 root containing RTOS2/Include and RTOS2/Source/os_systick.c)"
}
$cmsisRoot = Split-Path -Parent (Split-Path -Parent $CmsisRtO2Include)

$armclang = Join-Path $KeilRoot "armclang.exe"
$armlink = Join-Path $KeilRoot "armlink.exe"
$fromelf = Join-Path $KeilRoot "fromelf.exe"

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

$incSdkCore = Join-Path $SdkDir "firmware\CMSIS\core"
$incSdkDev = Join-Path $SdkDir "firmware\CMSIS\device"
$incSdkPeriph = Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\inc"

# RTX5 v5.9 works best with CMSIS 6 core headers (like core_cm4.h) plus SDK's device header.
# Use CMSIS 6 Core/Include first (fallback to SDK core if missing), plus SDK core for arm_math compat if needed.
$coreInclude = if (-not [string]::IsNullOrWhiteSpace($CmsisCoreDir) -and (Test-Path (Join-Path $CmsisCoreDir "core_cm4.h"))) { $CmsisCoreDir } else { $incSdkCore }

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
    '-DCMSIS_device_header=\"n32g45x.h\"',
    "-Wno-unused-command-line-argument",
    "-I$PSScriptRoot",
    "-I$KernelDir\Source",
    "-I$KernelDir\Include",
    "-I$CmsisRtO2Include",
    "-I$coreInclude",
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
    @{ Path = (Join-Path $SdkDir "firmware\n32g45x_std_periph_driver\src\n32g45x_usart.c"); Obj = "n32g45x_usart.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_delay.c"); Obj = "rtx_delay.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_evflags.c"); Obj = "rtx_evflags.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_evr.c"); Obj = "rtx_evr.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_kernel.c"); Obj = "rtx_kernel.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_lib.c"); Obj = "rtx_lib.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_memory.c"); Obj = "rtx_memory.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_mempool.c"); Obj = "rtx_mempool.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_msgqueue.c"); Obj = "rtx_msgqueue.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_mutex.c"); Obj = "rtx_mutex.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_semaphore.c"); Obj = "rtx_semaphore.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_system.c"); Obj = "rtx_system.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_thread.c"); Obj = "rtx_thread.o" },
    @{ Path = (Join-Path $KernelDir "Source\rtx_timer.c"); Obj = "rtx_timer.o" }
)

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

# CMSIS OS Tick SysTick implementation (uses SysTick port handler via OS_TICK_HANDLER = SysTick_Handler)
$osTickObj = Join-Path $BuildDir "os_systick.o"
& $armclang @common -c (Join-Path $cmsisRoot "RTOS2\Source\os_systick.c") -o $osTickObj
if ($LASTEXITCODE -ne 0) { throw "armclang os_systick.c failed ($LASTEXITCODE)" }
$objects += $osTickObj

$asmFlags = @(
    "--target=arm-arm-none-eabi",
    "-mcpu=cortex-m4",
    "-mthumb",
    "-mfpu=fpv4-sp-d16",
    "-mfloat-abi=hard",
    "-masm=auto",
    "-I$KernelDir\Source",
    "-I$KernelDir\Include",
    "-I$PSScriptRoot",
    "-I$incSdkDev",
    "-I$incSdkCore",
    '-DCMSIS_device_header=\"n32g45x.h\"',
    "-Wno-unused-command-line-argument"
)

$startupObj = Join-Path $BuildDir "startup.o"
& $armclang @asmFlags -c (Join-Path $PSScriptRoot "startup.s") -o $startupObj
if ($LASTEXITCODE -ne 0) { throw "armclang startup.s failed" }
$objects += $startupObj

$irqObj = Join-Path $BuildDir "irq_armv7m.o"
& $armclang @asmFlags -c (Join-Path $KernelDir "Source\GCC\irq_armv7m.S") -o $irqObj
if ($LASTEXITCODE -ne 0) { throw "armclang irq_armv7m.S failed" }
$objects += $irqObj

$axf = Join-Path $BuildDir "rtx5_fixture.axf"
$bin = Join-Path $BuildDir "rtx5_fixture.bin"
$sct = Join-Path $PSScriptRoot "link\n32g45x_rtos.sct"

& $armlink --scatter $sct --entry=Reset_Handler `
    --library_type=microlib `
    --keep=g_rtt_cb --keep=g_sensor_count --keep=g_rx_drop_count --keep=g_vectors `
    --keep=osRtxInfo `
    --diag_suppress=6306,6329 `
    @objects -o $axf
if ($LASTEXITCODE -ne 0) { throw "armlink failed ($LASTEXITCODE)" }

& $fromelf --bin $axf --output $bin
if ($LASTEXITCODE -ne 0) { throw "fromelf failed ($LASTEXITCODE)" }

Write-Host "Built RTX5 fixture: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built RTX5 bin:     $bin ($((Get-Item $bin).Length) bytes)"
