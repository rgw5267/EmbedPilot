param(
    [string]$DestRoot = "",
    [ValidateSet("all", "rtx5", "threadx")]
    [string]$Only = "all"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($DestRoot)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $DestRoot = Join-Path $env:LOCALAPPDATA "EmbedPilot\rtos-kernels"
    } else {
        $DestRoot = Join-Path $HOME "AppData\Local\EmbedPilot\rtos-kernels"
    }
}
New-Item -ItemType Directory -Force -Path $DestRoot | Out-Null

# Fixed versions, peeled commit SHAs and licenses (fetched from Gitee mirrors because
# GitHub direct SSL handshake may fail on this machine):
# - RTX5 v5.9.0: tag commit 734007a5e8b25404432057bcb0fcceeacb19353a -> peeled ad98f97df50191d765ec8456b66784bd30bcab7e, Apache-2.0
# - ThreadX v6.4.2_rel: commit 06dabb0ad0403f59889ce85eeb3d48dbd9d3759b, MIT License
$specs = @(
    @{
        Name = "rtx5"; Dir = "rtx5-5.9.0"
        Url = "https://gitee.com/doitysf/CMSIS-RTX.git"; Tag = "v5.9.0"
        Sha = "ad98f97df50191d765ec8456b66784bd30bcab7e"; Marker = "Source\rtx_kernel.c"
    },
    @{
        Name = "threadx"; Dir = "threadx-6.4.2_rel"
        Url = "https://gitee.com/threadx-rtos/threadx.git"; Tag = "v6.4.2_rel"
        Sha = "06dabb0ad0403f59889ce85eeb3d48dbd9d3759b"; Marker = "common\inc\tx_api.h"
    }
)

foreach ($sp in $specs) {
    if ($Only -ne "all" -and $Only -ne $sp.Name) { continue }
    $target = Join-Path $DestRoot $sp.Dir
    if (Test-Path (Join-Path $target $sp.Marker)) {
        Write-Host "Using cached $($sp.Name) at $target"
        continue
    }
    # Tag existence check via git ls-remote before cloning
    $remote = & git ls-remote --tags $sp.Url ("refs/tags/" + $sp.Tag) 2>&1
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace("$remote")) {
        throw "Remote tag $($sp.Tag) not reachable on $($sp.Url): $remote"
    }
    Write-Host "Cloning $($sp.Url) tag $($sp.Tag) -> $target"
    & git clone --depth 1 --branch $sp.Tag $sp.Url $target
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $target $sp.Marker))) {
        throw "git clone failed for $($sp.Name) ($LASTEXITCODE)"
    }
}
