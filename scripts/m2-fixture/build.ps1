param(
    [string]$KeilRoot = "C:\Keil_v5\ARM\ARMCLANG\bin",
    [string]$OutDir = "crates\ep-target\tests\fixtures"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$src = $PSScriptRoot
$build = Join-Path $src "build"
New-Item -ItemType Directory -Force -Path $build | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $root $OutDir) | Out-Null

$armclang = Join-Path $KeilRoot "armclang.exe"
$armlink = Join-Path $KeilRoot "armlink.exe"
$fromelf = Join-Path $KeilRoot "fromelf.exe"

$common = @(
    "-target", "arm-arm-none-eabi",
    "-mcpu=cortex-m4",
    "-mthumb",
    "-mfpu=fpv4-sp-d16",
    "-mfloat-abi=hard",
    "-g",
    "-O0"
)

& $armclang @common -c (Join-Path $src "main.c") -o (Join-Path $build "main.o")
if ($LASTEXITCODE -ne 0) { throw "armclang main.c failed" }

& $armclang @common -c (Join-Path $src "startup.s") -o (Join-Path $build "startup.o")
if ($LASTEXITCODE -ne 0) { throw "armclang startup.s failed" }

$axf = Join-Path $root (Join-Path $OutDir "m2_dwarf_fixture.axf")
$bin = Join-Path $root (Join-Path $OutDir "m2_dwarf_fixture.bin")

& $armlink --scatter (Join-Path $src "scatter.sct") --entry=Reset_Handler `
    --diag_suppress=6306 `
    (Join-Path $build "main.o") (Join-Path $build "startup.o") `
    -o $axf
if ($LASTEXITCODE -ne 0) { throw "armlink failed" }

& $fromelf --bin $axf --output $bin
if ($LASTEXITCODE -ne 0) { throw "fromelf failed" }

& $fromelf -z $axf | Select-Object -First 80
Write-Host "Built: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "Built: $bin ($((Get-Item $bin).Length) bytes)"
