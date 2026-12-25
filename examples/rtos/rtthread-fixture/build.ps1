param(
    [string]$RtThreadDir = "",
    [string]$SdkDir = $env:N32_SDK_DIR,
    [string]$BuildDir = (Join-Path $PSScriptRoot "build"),
    [string]$KeilRoot = "C:\Keil_v5\ARM\ARMCLANG",
    [string]$FixtureOutDir = ""
)

$ErrorActionPreference = "Stop"

$kernelRoot = if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    Join-Path $env:LOCALAPPDATA "EmbedPilot\rtos-kernels"
} else {
    Join-Path $HOME "AppData\Local\EmbedPilot\rtos-kernels"
}
if ([string]::IsNullOrWhiteSpace($RtThreadDir)) {
    $RtThreadDir = Join-Path $kernelRoot "rtthread-5.2.2"
}
if (-not (Test-Path (Join-Path $RtThreadDir "include\rtthread.h"))) {
    $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
    $fetch = Join-Path $repoRoot "scripts\fetch-rtos-kernels.ps1"
    & powershell -NoProfile -ExecutionPolicy Bypass -File $fetch -Only rtthread -DestRoot $kernelRoot
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $RtThreadDir "include\rtthread.h"))) {
        throw "RT-Thread v5.2.2 source not found at $RtThreadDir; run scripts\fetch-rtos-kernels.ps1 -Only rtthread"
    }
}
$RtThreadDir = (Resolve-Path $RtThreadDir).Path

if ([string]::IsNullOrWhiteSpace($SdkDir) -or -not (Test-Path (Join-Path $SdkDir "firmware\CMSIS\device\n32g45x.h"))) {
    $defaultSdk = "D:\Downloads\Nations.N32G45x_Library.2.6.0\Nations.N32G45x_Library.2.6.0"
    if (Test-Path (Join-Path $defaultSdk "firmware\CMSIS\device\n32g45x.h")) {
        $SdkDir = $defaultSdk
    } else {
        throw "N32G45x SDK not found; pass -SdkDir or set N32_SDK_DIR"
    }
}
$SdkDir = (Resolve-Path $SdkDir).Path

if ([string]::IsNullOrWhiteSpace($FixtureOutDir)) {
    $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
    $FixtureOutDir = Join-Path $repoRoot "crates\ep-target\tests\fixtures"
}

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null
New-Item -ItemType Directory -Force -Path $FixtureOutDir | Out-Null

$cmakeArgs = @(
    "-S", $PSScriptRoot,
    "-B", $BuildDir,
    "-G", "Ninja",
    "-DCMAKE_TOOLCHAIN_FILE=$PSScriptRoot\cmake\toolchain-ac6.cmake",
    "-DCMAKE_BUILD_TYPE=Debug",
    "-DARM_TOOLCHAIN_DIR=$(($KeilRoot -replace '\\','/'))",
    "-DRTTHREAD_DIR=$(($RtThreadDir -replace '\\','/'))",
    "-DSDK_DIR=$(($SdkDir -replace '\\','/'))"
)
& cmake @cmakeArgs
if ($LASTEXITCODE -ne 0) { throw "cmake configure failed ($LASTEXITCODE)" }

& cmake --build $BuildDir --parallel
if ($LASTEXITCODE -ne 0) { throw "cmake build failed ($LASTEXITCODE)" }

$axf = Join-Path $BuildDir "rtthread_fixture.axf"
$bin = Join-Path $BuildDir "rtthread_fixture.bin"
if (-not (Test-Path $axf) -or -not (Test-Path $bin)) {
    throw "Expected build outputs missing ($axf / $bin)"
}

Copy-Item $axf (Join-Path $FixtureOutDir "rtthread_fixture.axf") -Force
Copy-Item $bin (Join-Path $FixtureOutDir "rtthread_fixture.bin") -Force

$sha = (& git -C $RtThreadDir rev-parse HEAD).Trim()
$fixtureMeta = @"
Fixture: rtthread_fixture (RT-Thread + N32G451VE)
Kernel: RT-Thread v5.2.2
Commit SHA: $sha
License: Apache-2.0 (RT-Thread); N32G45x standard peripheral library (BSD-3-Clause / Nationstech SDK)
Upstream mirror: https://gitee.com/rtthread/rt-thread.git (tag v5.2.2)
Toolchain: Keil ARM Compiler 6 (armclang + armlink + microlib), -mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard -g -gdwarf-4 -O0
Build command: powershell -ExecutionPolicy Bypass -File examples/rtos/rtthread-fixture/build.ps1
Configuration: rtconfig.h RT_NAME_MAX=32, RT_THREAD_PRIORITY_MAX=32, RT_TICK_PER_SECOND=1000, RT_ALIGN_SIZE=8, RT_USING_HEAP/SMALL_MEM/SEMAPHORE/MUTEX.
Stack watermark: src/thread.c _thread_init fills stack with '#' (0x23) unconditionally.
Tasks: SensorTask (prio 10, stack 1024B), WorkerTask (prio 8, stack 2048B), FaultTask (prio 12, stack 1024B). Lower priority number = higher priority.
"@
$fixtureMeta | Out-File -Encoding utf8 (Join-Path $FixtureOutDir "RTTHREAD_FIXTURE_SOURCE.txt")

Write-Host "Built and staged RT-Thread fixture:"
Write-Host "  AXF: $(Join-Path $FixtureOutDir 'rtthread_fixture.axf') ($((Get-Item $axf).Length) bytes)"
Write-Host "  BIN: $(Join-Path $FixtureOutDir 'rtthread_fixture.bin') ($((Get-Item $bin).Length) bytes)"
