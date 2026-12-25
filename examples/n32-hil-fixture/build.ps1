param(
    [string]$SdkDir = $env:N32_SDK_DIR,
    [string]$BuildDir = (Join-Path $PSScriptRoot "build")
)
$ErrorActionPreference = "Stop"

if (-not $SdkDir) {
    $SdkDir = $env:SDK_DIR
}
if (-not $SdkDir -or -not (Test-Path (Join-Path $SdkDir "firmware\CMSIS\device\n32g45x.h"))) {
    throw "请通过 -SdkDir 或环境变量 N32_SDK_DIR（或 SDK_DIR）指定 Nations N32G45x 标准外设库根目录"
}

cmake --preset default -S $PSScriptRoot "-DSDK_DIR=$SdkDir"
if ($LASTEXITCODE -ne 0) { throw "cmake configure failed ($LASTEXITCODE)" }
cmake --build $BuildDir
if ($LASTEXITCODE -ne 0) { throw "cmake build failed ($LASTEXITCODE)" }

$axf = Join-Path $BuildDir "n32g45x_led_demo.axf"
$bin = Join-Path $BuildDir "n32g45x_led_demo.bin"
Write-Host "Built: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built: $bin ($((Get-Item $bin).Length) bytes)"
