param(
    [string]$ZephyrDir = "",
    [string]$BuildDir = (Join-Path $PSScriptRoot "build"),
    [string]$ModulesDir = "",
    [string]$VenvDir = "",
    [string]$PythonExe = $(if ($env:PYTHON_EXE) { $env:PYTHON_EXE } else { "python" }),
    [string]$ToolchainDir = $env:GNUARMEMB_TOOLCHAIN_PATH,
    [string]$FixtureOutDir = ""
)

$ErrorActionPreference = "Stop"

$kernelRoot = if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    Join-Path $env:LOCALAPPDATA "EmbedPilot\rtos-kernels"
} else {
    Join-Path $HOME "AppData\Local\EmbedPilot\rtos-kernels"
}
if ([string]::IsNullOrWhiteSpace($ZephyrDir)) {
    $ZephyrDir = Join-Path $kernelRoot "zephyr-4.1.0"
}
if (-not (Test-Path (Join-Path $ZephyrDir "zephyr-env.cmd"))) {
    throw "Zephyr v4.1.0 not found at $ZephyrDir; run scripts/fetch-rtos-kernels.ps1 -Only zephyr"
}
$ZephyrDir = (Resolve-Path $ZephyrDir).Path
$ZephyrFwd = $ZephyrDir -replace '\\','/'

if ([string]::IsNullOrWhiteSpace($ModulesDir)) {
    $ModulesDir = Join-Path $kernelRoot "modules"
}
$cmsisMod = Join-Path $ModulesDir "hal\cmsis"
$gdMod = Join-Path $ModulesDir "hal\gigadevice"
if (-not (Test-Path (Join-Path $cmsisMod "zephyr\module.yml")) -or -not (Test-Path (Join-Path $gdMod "zephyr\module.yml"))) {
    # Fallback to modules-test cache if already populated there
    $mtCmsis = Join-Path $kernelRoot "modules-test\cmsis"
    $mtGd = Join-Path $kernelRoot "modules-test\hal_gigadevice"
    if ((Test-Path (Join-Path $mtCmsis "zephyr\module.yml")) -and (Test-Path (Join-Path $mtGd "zephyr\module.yml"))) {
        $cmsisMod = $mtCmsis
        $gdMod = $mtGd
    } else {
        $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $repoRoot "scripts\fetch-rtos-kernels.ps1") -Only zephyr -DestRoot $kernelRoot
        if (-not (Test-Path (Join-Path $cmsisMod "zephyr\module.yml"))) {
            throw "Zephyr modules cmsis/hal_gigadevice missing under $ModulesDir"
        }
    }
}
$cmsisFwd = (Resolve-Path $cmsisMod).Path -replace '\\','/'
$gdFwd = (Resolve-Path $gdMod).Path -replace '\\','/'

if ([string]::IsNullOrWhiteSpace($VenvDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $VenvDir = Join-Path $env:LOCALAPPDATA "EmbedPilot\zephyr-venv"
    } else {
        $VenvDir = Join-Path $BuildDir ".venv"
    }
}
$venvPy = Join-Path $VenvDir "Scripts\python.exe"
if (-not (Test-Path $venvPy)) {
    & $PythonExe -m venv $VenvDir
    if ($LASTEXITCODE -ne 0) { throw "Failed to create Python venv at $VenvDir using '$PythonExe' (pass -PythonExe or set PYTHON_EXE)" }
    & $venvPy -m pip install -r (Join-Path $ZephyrDir "scripts\requirements-base.txt") jsonschema -i https://pypi.tuna.tsinghua.edu.cn/simple
    if ($LASTEXITCODE -ne 0) { throw "Failed to install Zephyr Python dependencies" }
}
# Ensure Zephyr's bundled python-devicetree package is importable (NOT PyPI's unrelated devicetree pkg)
$sitePkgs = & $venvPy -c "import site; print(site.getsitepackages()[-1])"
$distInfo = Get-ChildItem $sitePkgs -Directory -Filter "devicetree-*.dist-info" -ErrorAction SilentlyContinue
if ($distInfo) {
    Remove-Item -Recurse -Force $distInfo.FullName
    Get-ChildItem $sitePkgs -Directory -Filter "devicetree" -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
}
Set-Content -Path (Join-Path $sitePkgs "zephyr_dts_python.pth") -Value "$ZephyrDir\scripts\dts\python-devicetree\src" -Encoding ascii

if ([string]::IsNullOrWhiteSpace($ToolchainDir) -or -not (Test-Path (Join-Path $ToolchainDir "bin\arm-none-eabi-gcc.exe"))) {
    throw "arm-none-eabi-gcc not found in '$ToolchainDir'; pass -ToolchainDir or set GNUARMEMB_TOOLCHAIN_PATH"
}
$tcFwd = $ToolchainDir -replace '\\','/'
$tcBin = Join-Path $ToolchainDir "bin"

$repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
if ([string]::IsNullOrWhiteSpace($FixtureOutDir)) {
    $FixtureOutDir = Join-Path $repoRoot "crates\ep-target\tests\fixtures"
}

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null
New-Item -ItemType Directory -Force -Path $FixtureOutDir | Out-Null

$env:PYTHONPATH = "$ZephyrDir\scripts\dts\python-devicetree\src"
$env:ZEPHYR_BASE = $ZephyrDir
$env:ZEPHYR_TOOLCHAIN_VARIANT = "gnuarmemb"
$env:GNUARMEMB_TOOLCHAIN_PATH = $tcFwd
$env:PATH = "$tcBin;$env:PATH"

# Force -g -O0 in C flags so DWARF DW_TAG_structure_type and line tables remain complete
$extraCflags = "-g -O0"
$modulesList = "$cmsisFwd;$gdFwd"
$cmakeArgs = @(
    "-S", $PSScriptRoot,
    "-B", $BuildDir,
    "-G", "Ninja",
    "-DBOARD=gd32f303ve_fixture",
    "-DBOARD_ROOT=$($PSScriptRoot -replace '\\','/')",
    "-DSOC_ROOT=$($PSScriptRoot -replace '\\','/')",
    "-DZEPHYR_BASE=$ZephyrFwd",
    "-DPYTHON_EXECUTABLE=$($venvPy -replace '\\','/')",
    "-DPython3_EXECUTABLE=$($venvPy -replace '\\','/')",
    "-DUSER_CACHE_DIR=$(($BuildDir -replace '\\','/') + '/.cache')",
    "-DZEPHYR_MODULES=$modulesList",
    "-DZEPHYR_TOOLCHAIN_VARIANT=gnuarmemb",
    "-DGNUARMEMB_TOOLCHAIN_PATH=$tcFwd",
    "-DCMAKE_BUILD_TYPE=Debug",
    "-DNO_BUILD_TYPE_WARNING=y",
    "-DEXTRA_CFLAGS=$extraCflags"
)
& cmake @cmakeArgs
if ($LASTEXITCODE -ne 0) { throw "cmake configure failed ($LASTEXITCODE)" }

& cmake --build $BuildDir
if ($LASTEXITCODE -ne 0) { throw "cmake --build failed ($LASTEXITCODE)" }

$elfSrc = Join-Path $BuildDir "zephyr\zephyr.elf"
if (-not (Test-Path $elfSrc)) {
    throw "Expected ELF not found at $elfSrc"
}

# Copy ELF as .axf (load_elf_file supports .elf/.axf/.out) and keep .elf in build dir
Copy-Item $elfSrc (Join-Path $BuildDir "zephyr_fixture.axf") -Force
$axf = Join-Path $FixtureOutDir "zephyr_fixture.axf"
Copy-Item $elfSrc $axf -Force

$objcopy = Join-Path $ToolchainDir "bin\arm-none-eabi-objcopy.exe"
$binBuild = Join-Path $BuildDir "zephyr_fixture.bin"
& $objcopy -O binary $elfSrc $binBuild
if ($LASTEXITCODE -ne 0) { throw "objcopy -O binary failed ($LASTEXITCODE)" }
$binDst = Join-Path $FixtureOutDir "zephyr_fixture.bin"
Copy-Item $binBuild $binDst -Force

# Verify initial MSP and Reset_Handler vector slot
$binBytes = [System.IO.File]::ReadAllBytes($binDst)
if ($binBytes.Length -lt 16) { throw "Binary too small for vector table" }
$msp = [BitConverter]::ToUInt32($binBytes, 0)
$reset = [BitConverter]::ToUInt32($binBytes, 4)
if ($msp -lt 0x20000000 -or $msp -gt 0x20018000 -or ($msp % 8) -ne 0) {
    throw ("Initial MSP 0x{0:X8} out of expected SRAM range" -f $msp)
}
if (($reset -lt 0x08000001) -or ($reset -gt 0x08080001) -or (($reset -band 1) -eq 0)) {
    throw ("Reset vector 0x{0:X8} is not a Flash Thumb address" -f $reset)
}

$zSha = (& git -C $ZephyrDir rev-parse HEAD).Trim()
$tagSha = (& git -C $ZephyrDir rev-parse v4.1.0).Trim()
$cmsisSha = (& git -C $cmsisMod rev-parse HEAD 2>$null); if (-not $cmsisSha) { $cmsisSha = "d1b8b20b6278615b00e136374540eb1c00dcabe7" }
$gdSha = (& git -C $gdMod rev-parse HEAD 2>$null); if (-not $gdSha) { $gdSha = "2994b7dde8b0b0fa9b9c0ccb13474b6a486cddc3" }
$gccVer = (& (Join-Path $ToolchainDir "bin\arm-none-eabi-gcc.exe") --version | Select-Object -First 1)

$meta = @"
Fixture: zephyr_fixture (Zephyr v4.1.0 on out-of-tree GD32F303VE board/SoC)
Zephyr tag: v4.1.0 (annotated tag object $tagSha -> peeled commit $zSha)
Zephyr license: Apache-2.0
Modules (not vendored in repo):
  - cmsis: https://gitee.com/zephyr-rtos/cmsis.git commit $cmsisSha (Apache-2.0)
  - hal_gigadevice: https://gitee.com/zephyr-rtos/hal_gigadevice.git commit $gdSha (BSD-3-Clause / GigaDevice)
Toolchain: xPack GNU Arm Embedded Toolchain ($gccVer) via ZEPHYR_TOOLCHAIN_VARIANT=gnuarmemb, cmake -G Ninja
Clock/Board scheme: out-of-tree SoC gd32f30x (IRC8M/2=4MHz -> PLL x16 = 64MHz, APB1=32MHz, APB2=64MHz (PLLMF=14, avoids GD32F30x bit27 vs GD32F403 bit29 PLLMF_4 mismatch)); USART0 PA9/PA10 115200 8N1 (COM6); SRAM 64KiB (0x20000000..0x20010000) per owner linker.
Build command: powershell -ExecutionPolicy Bypass -File examples/rtos/zephyr-fixture/build.ps1
Verified binary header: initial MSP=0x$($msp.ToString('X8')), Reset=0x$($reset.ToString('X8'))
"@
$meta | Out-File -Encoding utf8 (Join-Path $FixtureOutDir "ZEPHYR_FIXTURE_SOURCE.txt")

Write-Host "Built and staged Zephyr fixture:"
Write-Host "  AXF/ELF: $axf ($((Get-Item $axf).Length) bytes)"
Write-Host "  BIN:     $binDst ($((Get-Item $binDst).Length) bytes), MSP=0x$($msp.ToString('X8')), Reset=0x$($reset.ToString('X8'))"

