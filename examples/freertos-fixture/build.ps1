param(
    [string]$KeilRoot = "C:\Keil_v5\ARM\ARMCLANG\bin",
    [string]$SdkDir = "",
    [string]$FreeRTOSKernelDir = "",
    [string]$OutDir = "crates\ep-target\tests\fixtures"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$src = $PSScriptRoot
$build = Join-Path $src "build"
New-Item -ItemType Directory -Force -Path $build | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $root $OutDir) | Out-Null

if ([string]::IsNullOrWhiteSpace($FreeRTOSKernelDir)) {
    $FreeRTOSKernelDir = $env:FREERTOS_KERNEL_DIR
}
if ([string]::IsNullOrWhiteSpace($FreeRTOSKernelDir)) {
    $defaultKernel = "D:\Downloads\GD32F30x_Demo_Suites_V3.0.4\GD32307C_EVAL_Demo_Suites\Projects\22_ENET\Third_party\FreeRTOS-Kernel-11.2.0"
    if (Test-Path (Join-Path $defaultKernel "tasks.c")) {
        $FreeRTOSKernelDir = $defaultKernel
    } else {
        $hit = Get-ChildItem "D:\Downloads" -Recurse -Filter "tasks.c" -ErrorAction SilentlyContinue |
            Where-Object { $_.Directory.Name -eq "FreeRTOS-Kernel-11.2.0" } |
            Select-Object -First 1
        if ($null -eq $hit) {
            throw "找不到 FreeRTOS 内核源码目录（tasks.c），请通过 -FreeRTOSKernelDir 或环境变量 FREERTOS_KERNEL_DIR 指定"
        }
        $FreeRTOSKernelDir = $hit.Directory.FullName
    }
}
$kernelDir = (Resolve-Path $FreeRTOSKernelDir).Path
if (-not (Test-Path (Join-Path $kernelDir "include\FreeRTOS.h"))) {
    throw "FreeRTOS 内核目录无效（缺少 include\FreeRTOS.h）：$kernelDir"
}
Write-Host "Using FREERTOS_KERNEL_DIR=$kernelDir"

if ([string]::IsNullOrWhiteSpace($SdkDir)) {
    $candidate = "D:\Downloads\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library\Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h"
    if (-not (Test-Path $candidate)) {
        $candidate = "D:\Downloads\GD32F30x_Demo_Suites_V3.0.4\GD32F30x_Firmware_Library\CMSIS\GD\GD32F30x\Include\gd32f30x.h"
        if (Test-Path $candidate) {
            $SdkDir = "D:\Downloads\GD32F30x_Demo_Suites_V3.0.4\GD32F30x_Firmware_Library"
        }
    } else {
        $SdkDir = "D:\Downloads\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library"
    }
}
if ([string]::IsNullOrWhiteSpace($SdkDir)) {
    $hit = Get-ChildItem "D:\Downloads" -Recurse -Filter "gd32f30x.h" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $hit) { throw "找不到 GD32F30x SDK gd32f30x.h，请通过 -SdkDir 指定 SDK 根目录" }
    $sdkRoot = $hit.Directory.Parent.Parent.Parent.Parent.FullName
    if (Test-Path (Join-Path $sdkRoot "Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
        $SdkDir = $sdkRoot
    } else {
        $sdkRoot2 = Split-Path -Parent $hit.Directory.Parent.Parent.FullName
        if (Test-Path (Join-Path $sdkRoot2 "CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
            $SdkDir = $sdkRoot2
        } else {
            throw "SDK 目录结构无法识别：$($hit.FullName)"
        }
    }
}
if (Test-Path (Join-Path $SdkDir "Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
    $cmsisRoot = Join-Path $SdkDir "Firmware\CMSIS"
    $periphRoot = Join-Path $SdkDir "Firmware\GD32F30x_standard_peripheral"
} elseif (Test-Path (Join-Path $SdkDir "CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
    $cmsisRoot = Join-Path $SdkDir "CMSIS"
    $periphRoot = Join-Path $SdkDir "GD32F30x_standard_peripheral"
} else {
    throw "SDK 路径无效（找不到 CMSIS\GD\GD32F30x\Include\gd32f30x.h）：$SdkDir"
}
Write-Host "Using SDK_DIR=$SdkDir"

$armclang = Join-Path $KeilRoot "armclang.exe"
$armlink = Join-Path $KeilRoot "armlink.exe"
$fromelf = Join-Path $KeilRoot "fromelf.exe"

$incDevice = Join-Path $cmsisRoot "GD\GD32F30x\Include"
$incCore = Join-Path $cmsisRoot "Include"
$incPeriph = Join-Path $periphRoot "Include"
$incRtos = Join-Path $kernelDir "include"
$incPort = Join-Path $kernelDir "portable\GCC\ARM_CM4F"

$common = @(
    "-target", "arm-arm-none-eabi",
    "-mcpu=cortex-m4",
    "-mthumb",
    "-mfpu=fpv4-sp-d16",
    "-mfloat-abi=hard",
    "-g",
    "-O0",
    "-ffunction-sections",
    "-fdata-sections",
    "-DGD32F30X_HD",
    "-DHXTAL_VALUE=24000000",
    "-Wno-unused-command-line-argument",
    "-I$src",
    "-I$incRtos",
    "-I$incPort",
    "-I$cmsisRoot",
    "-I$incDevice",
    "-I$incCore",
    "-I$incPeriph"
)

$cSources = @(
    @{ Path = (Join-Path $src "main.c"); Obj = "main.o" },
    @{ Path = (Join-Path $src "rtt_min.c"); Obj = "rtt_min.o" },
    @{ Path = (Join-Path $src "system_gd32f30x.c"); Obj = "system_gd32f30x.o" },
    @{ Path = (Join-Path $periphRoot "Source\gd32f30x_rcu.c"); Obj = "gd32f30x_rcu.o" },
    @{ Path = (Join-Path $periphRoot "Source\gd32f30x_gpio.c"); Obj = "gd32f30x_gpio.o" },
    @{ Path = (Join-Path $periphRoot "Source\gd32f30x_usart.c"); Obj = "gd32f30x_usart.o" },
    @{ Path = (Join-Path $kernelDir "tasks.c"); Obj = "freertos_tasks.o" },
    @{ Path = (Join-Path $kernelDir "queue.c"); Obj = "freertos_queue.o" },
    @{ Path = (Join-Path $kernelDir "list.c"); Obj = "freertos_list.o" },
    @{ Path = (Join-Path $kernelDir "timers.c"); Obj = "freertos_timers.o" },
    @{ Path = (Join-Path $kernelDir "event_groups.c"); Obj = "freertos_event_groups.o" },
    @{ Path = (Join-Path $incPort "port.c"); Obj = "freertos_port.o" },
    @{ Path = (Join-Path $kernelDir "portable\MemMang\heap_4.c"); Obj = "freertos_heap_4.o" }
)

$objects = @()
foreach ($item in $cSources) {
    $objPath = Join-Path $build $item.Obj
    & $armclang @common -c $item.Path -o $objPath
    if ($LASTEXITCODE -ne 0) { throw "armclang $($item.Path) failed ($LASTEXITCODE)" }
    $objects += $objPath
}

$startupObj = Join-Path $build "startup.o"
& $armclang @common -c (Join-Path $src "startup.s") -o $startupObj
if ($LASTEXITCODE -ne 0) { throw "armclang startup.s failed" }
$objects += $startupObj

$axf = Join-Path $root (Join-Path $OutDir "rtos_fixture.axf")
$bin = Join-Path $root (Join-Path $OutDir "rtos_fixture.bin")
$map = Join-Path $build "rtos_fixture.map"

& $armlink --scatter (Join-Path $src "scatter.sct") --entry=Reset_Handler `
    --library_type=microlib `
    --keep=g_rtt_cb `
    --keep=g_sensor_count `
    --keep=g_sensor_wave `
    --keep=g_vectors `
    --keep=g_rx_drop_count `
    --map --list=$map `
    --diag_suppress=6306 `
    @objects -o $axf
if ($LASTEXITCODE -ne 0) { throw "armlink failed ($LASTEXITCODE)" }

& $fromelf --bin $axf --output $bin
if ($LASTEXITCODE -ne 0) { throw "fromelf failed ($LASTEXITCODE)" }

& $fromelf -s $axf | Select-String -Pattern "pxCurrentTCB|pxReadyTasksLists|xDelayedTaskList|pxDelayedTaskList|xSuspendedTaskList|pxOverflowDelayedTaskList|faulty_task_div|FaultTask|WorkerTask|SensorTask" | ForEach-Object { $_.Line }

Write-Host "Built: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built: $bin ($((Get-Item $bin).Length) bytes)"
