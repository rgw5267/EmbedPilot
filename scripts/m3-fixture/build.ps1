param(
    [string]$KeilRoot = "C:\Keil_v5\ARM\ARMCLANG\bin",
    [string]$SdkDir = "",
    [string]$OutDir = "crates\ep-target\tests\fixtures"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$src = $PSScriptRoot
$build = Join-Path $src "build"
New-Item -ItemType Directory -Force -Path $build | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $root $OutDir) | Out-Null

if ([string]::IsNullOrWhiteSpace($SdkDir)) {
    $candidate = "D:\Downloads\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library_V3.0.4\GD32F30x_Firmware_Library"
    if (Test-Path (Join-Path $candidate "Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
        $SdkDir = $candidate
    } else {
        $hit = Get-ChildItem "D:\Downloads\GD32F30x_Firmware_Library_V3.0.4" -Recurse -Filter "gd32f30x.h" -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -eq $hit) { throw "找不到 GD32F30x SDK gd32f30x.h，请通过 -SdkDir 指定 SDK 根目录" }
        $SdkDir = $hit.Directory.Parent.Parent.Parent.Parent.FullName
        if (Test-Path (Join-Path $SdkDir "Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h")) {
            # $SdkDir already includes ...\GD32F30x_Firmware_Library
        } else {
            $SdkDir = Split-Path -Parent $hit.Directory.Parent.Parent.Parent.Parent.FullName
        }
    }
}
if (-not (Test-Path (Join-Path $SdkDir "Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h"))) {
    throw "SDK 路径无效（找不到 Firmware\CMSIS\GD\GD32F30x\Include\gd32f30x.h）：$SdkDir"
}
Write-Host "Using SDK_DIR=$SdkDir"

$armclang = Join-Path $KeilRoot "armclang.exe"
$armlink = Join-Path $KeilRoot "armlink.exe"
$fromelf = Join-Path $KeilRoot "fromelf.exe"

$incCmsis = Join-Path $SdkDir "Firmware\CMSIS"
$incDevice = Join-Path $SdkDir "Firmware\CMSIS\GD\GD32F30x\Include"
$incCore = Join-Path $SdkDir "Firmware\CMSIS\Include"
$incPeriph = Join-Path $SdkDir "Firmware\GD32F30x_standard_peripheral\Include"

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
    "-I$incCmsis",
    "-I$incDevice",
    "-I$incCore",
    "-I$incPeriph"
)

$cSources = @(
    @{ Path = (Join-Path $src "main.c"); Obj = "main.o" },
    @{ Path = (Join-Path $src "rtt_min.c"); Obj = "rtt_min.o" },
    @{ Path = (Join-Path $src "system_gd32f30x.c"); Obj = "system_gd32f30x.o" },
    @{ Path = (Join-Path $SdkDir "Firmware\GD32F30x_standard_peripheral\Source\gd32f30x_rcu.c"); Obj = "gd32f30x_rcu.o" },
    @{ Path = (Join-Path $SdkDir "Firmware\GD32F30x_standard_peripheral\Source\gd32f30x_gpio.c"); Obj = "gd32f30x_gpio.o" },
    @{ Path = (Join-Path $SdkDir "Firmware\GD32F30x_standard_peripheral\Source\gd32f30x_usart.c"); Obj = "gd32f30x_usart.o" }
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

$axf = Join-Path $root (Join-Path $OutDir "m3_fixture.axf")
$bin = Join-Path $root (Join-Path $OutDir "m3_fixture.bin")
$map = Join-Path $build "m3_fixture.map"

# Link with microlib (--library_type=microlib) since firmware avoids stdio/printf and custom startup.s provides stack/ZI init.
& $armlink --scatter (Join-Path $src "scatter.sct") --entry=Reset_Handler `
    --library_type=microlib `
    --keep=g_rtt_cb `
    --keep=g_wave `
    --keep=g_tick_count `
    --keep=g_boot_config `
    --map --list=$map `
    --diag_suppress=6306 `
    @objects -o $axf
if ($LASTEXITCODE -ne 0) { throw "armlink failed ($LASTEXITCODE)" }

& $fromelf --bin $axf --output $bin
if ($LASTEXITCODE -ne 0) { throw "fromelf failed ($LASTEXITCODE)" }

Copy-Item $axf (Join-Path $src "m3_fixture.axf") -Force
Copy-Item $bin (Join-Path $src "m3_fixture.bin") -Force

& $fromelf -z $axf | Select-Object -First 40
Write-Host "Built: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built: $bin ($((Get-Item $bin).Length) bytes)"
