param(
    [string]$DestRoot = "",
    [ValidateSet("all", "rtx5", "threadx", "rtthread", "zephyr")]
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
# - RT-Thread v5.2.2: commit ddf52e2cdd977f14fc04035c88672ac204aec713, Apache-2.0
# - Zephyr v4.1.0: annotated tag d46356ab689e70ade5c08da19381b8e6655968cc -> peeled commit 7823374e872145b5bd018bfe447839eb36042611, Apache-2.0
#   Modules (fetched via `git fetch --depth 1 origin <sha>` because Gitee archive endpoints require login):
#     - cmsis:          d1b8b20b6278615b00e136374540eb1c00dcabe7
#     - hal_gigadevice: 2994b7dde8b0b0fa9b9c0ccb13474b6a486cddc3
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
    },
    @{
        Name = "rtthread"; Dir = "rtthread-5.2.2"
        Url = "https://gitee.com/rtthread/rt-thread.git"; Tag = "v5.2.2"
        Sha = "ddf52e2cdd977f14fc04035c88672ac204aec713"; Marker = "include\rtthread.h"
    },
    @{
        Name = "zephyr"; Dir = "zephyr-4.1.0"
        Url = "https://gitee.com/zephyr-rtos/zephyr.git"; Tag = "v4.1.0"
        Sha = "7823374e872145b5bd018bfe447839eb36042611"; Marker = "zephyr-env.cmd"
        IsZephyr = $true
    }
)

foreach ($sp in $specs) {
    if ($Only -ne "all" -and $Only -ne $sp.Name) { continue }
    $target = Join-Path $DestRoot $sp.Dir
    if (Test-Path (Join-Path $target $sp.Marker)) {
        Write-Host "Using cached $($sp.Name) at $target"
    } else {
        if ($sp.PSObject.Properties['IsZephyr'] -and $sp.IsZephyr) {
            # Fetch exact peeled commit from Gitee (avoids full history clone of Zephyr).
            Write-Host "Fetching Zephyr exact commit $($sp.Sha) from $($sp.Url) -> $target"
            New-Item -ItemType Directory -Force -Path $target | Out-Null
            & git -C $target init
            & git -C $target remote add origin $sp.Url 2>$null
            & git -C $target fetch --depth 1 origin $sp.Sha
            if ($LASTEXITCODE -ne 0) {
                throw "git fetch Zephyr $($sp.Sha) failed ($LASTEXITCODE)"
            }
            & git -C $target checkout FETCH_HEAD
            if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $target $sp.Marker))) {
                throw "Zephyr checkout failed"
            }
        } else {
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
    }

    if ($sp.PSObject.Properties['IsZephyr'] -and $sp.IsZephyr) {
        $zepMods = @(
            @{ Dir = "modules\hal\cmsis"; Url = "https://gitee.com/zephyr-rtos/cmsis.git"; Sha = "d1b8b20b6278615b00e136374540eb1c00dcabe7"; Marker = "CMSIS\Core\Include\core_cm4.h" },
            @{ Dir = "modules\hal\gigadevice"; Url = "https://gitee.com/zephyr-rtos/hal_gigadevice.git"; Sha = "2994b7dde8b0b0fa9b9c0ccb13474b6a486cddc3"; Marker = "zephyr\module.yml" }
        )
        foreach ($zm in $zepMods) {
            $mTarget = Join-Path $DestRoot $zm.Dir
            if (Test-Path (Join-Path $mTarget $zm.Marker)) {
                Write-Host "Using cached Zephyr module at $mTarget"
                continue
            }
            Write-Host "Fetching Zephyr module $($zm.Url) commit $($zm.Sha) -> $mTarget"
            New-Item -ItemType Directory -Force -Path $mTarget | Out-Null
            & git -C $mTarget init
            & git -C $mTarget remote add origin $zm.Url 2>$null
            & git -C $mTarget fetch --depth 1 origin $zm.Sha
            if ($LASTEXITCODE -ne 0) {
                throw "git fetch module $($zm.Url) $($zm.Sha) failed ($LASTEXITCODE)"
            }
            & git -C $mTarget checkout FETCH_HEAD
            if ($LASTEXITCODE -ne 0 -or -not (Test-Path (Join-Path $mTarget $zm.Marker))) {
                throw "Module checkout failed: $($zm.Dir)"
            }
        }
    }
}

Write-Host "All requested RTOS kernels fetched/verified under $DestRoot"
