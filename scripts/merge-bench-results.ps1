[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ShardsRoot,
    [string]$OutDir = "dist/bench-results",
    [string]$MergedMainCacheDir = "",
    [string]$MergedCrateTimesOutPath = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function Get-OptionalProperty {
    param($Obj, [string]$Name)
    if ($null -eq $Obj) { return $null }
    $prop = $Obj.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Read-JsonOrNull {
    param([string]$Path)
    if (-not (Test-Path $Path)) { return $null }
    $raw = Get-Content -Raw $Path
    if ([string]::IsNullOrWhiteSpace($raw)) { return $null }
    return ($raw | ConvertFrom-Json)
}

function Get-MedianDouble {
    param([double[]]$Values)
    $sorted = @($Values | Sort-Object)
    $n = $sorted.Count
    if ($n -eq 0) { return 0.0 }
    if (($n % 2) -eq 1) {
        return [double]$sorted[($n - 1) / 2]
    }
    return ([double]$sorted[($n / 2) - 1] + [double]$sorted[$n / 2]) / 2.0
}

$allRows = @()
$mediansMap = @{}
$crateTimesLists = @{}
# Wrap the whole `if` in @(): an `if` statement unrolls a one-element array into a scalar, and under
# StrictMode a single DirectoryInfo has no .Count (a PR that benches only one shard failed here).
$shardDirs = @(if (Test-Path $ShardsRoot) {
        Get-ChildItem -Path $ShardsRoot -Directory | Sort-Object Name
    })

foreach ($sd in $shardDirs) {
    $resPath = Join-Path $sd.FullName "bench-results/results.json"
    $parsed = Read-JsonOrNull -Path $resPath
    if ($null -ne $parsed) {
        foreach ($r in @($parsed)) {
            if ($null -ne $r) { $allRows += $r }
        }
    }
    $medPath = Join-Path $sd.FullName "bench-results/medians.json"
    $mObj = Read-JsonOrNull -Path $medPath
    if ($null -ne $mObj) {
        foreach ($prop in $mObj.PSObject.Properties) {
            if ($null -ne $prop.Value) {
                $mediansMap[$prop.Name] = [double]$prop.Value
            }
        }
    }
    $timesPath = Join-Path $sd.FullName "bench-results/crate-times.json"
    if (-not (Test-Path $timesPath)) {
        $timesPath = Join-Path $sd.FullName "main-cache/crate-times.json"
    }
    if (-not (Test-Path $timesPath)) {
        $timesPath = Join-Path $sd.FullName "crate-times.json"
    }
    $tObj = Read-JsonOrNull -Path $timesPath
    if ($null -ne $tObj) {
        foreach ($prop in $tObj.PSObject.Properties) {
            if ($null -eq $prop.Value) { continue }
            if (-not $crateTimesLists.ContainsKey($prop.Name)) {
                $crateTimesLists[$prop.Name] = New-Object System.Collections.Generic.List[double]
            }
            [void]$crateTimesLists[$prop.Name].Add([double]$prop.Value)
        }
    }
}

$allRows = @($allRows | Sort-Object Benchmark)
$orderedMedians = [ordered]@{}
foreach ($k in ($mediansMap.Keys | Sort-Object)) {
    $orderedMedians[$k] = $mediansMap[$k]
}
$orderedCrateTimes = [ordered]@{}
foreach ($k in ($crateTimesLists.Keys | Sort-Object)) {
    $medSec = Get-MedianDouble -Values @($crateTimesLists[$k])
    $orderedCrateTimes[$k] = [Math]::Round($medSec, 3)
}

$mdLines = @(
    "### Criterion Benchmark Results (Merged across $($shardDirs.Count) shard(s), $($allRows.Count) benchmark(s))"
    ""
    "| Benchmark | Baseline | Current | Mean | Delta | CI Ceiling | Status |"
    "|---|---|---|---|---|---|---|"
)
foreach ($r in $allRows) {
    $mdLines += "| ``$($r.Benchmark)`` | $($r.BaselineMedian) | $($r.CurrentMedian) | $($r.CurrentMean) | $($r.Delta) | $($r.CiCeiling) | $($r.Status) |"
}
$md = $mdLines -join "`n"

Set-Content -Path (Join-Path $OutDir "summary.md") -Value $md -Encoding UTF8
ConvertTo-Json -InputObject @($allRows) -Depth 4 | Set-Content -Path (Join-Path $OutDir "results.json") -Encoding UTF8
$orderedMedians | ConvertTo-Json -Depth 4 | Set-Content -Path (Join-Path $OutDir "medians.json") -Encoding UTF8
if ($orderedCrateTimes.Count -gt 0) {
    $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path (Join-Path $OutDir "crate-times.json") -Encoding UTF8
    if (-not [string]::IsNullOrWhiteSpace($MergedCrateTimesOutPath)) {
        $timesParent = Split-Path -Parent $MergedCrateTimesOutPath
        if ($timesParent -and -not (Test-Path $timesParent)) {
            New-Item -ItemType Directory -Force -Path $timesParent | Out-Null
        }
        $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path $MergedCrateTimesOutPath -Encoding UTF8
    }
}

if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_STEP_SUMMARY)) {
    Add-Content -Path $env:GITHUB_STEP_SUMMARY -Value "`n$md`n" -Encoding UTF8
}

if (-not [string]::IsNullOrWhiteSpace($MergedMainCacheDir)) {
    $dstBin = Join-Path $MergedMainCacheDir "bin"
    $dstCrit = Join-Path $MergedMainCacheDir "criterion"
    New-Item -ItemType Directory -Force -Path $dstBin | Out-Null
    New-Item -ItemType Directory -Force -Path $dstCrit | Out-Null

    $mergedBenchmarks = [ordered]@{}
    foreach ($sd in $shardDirs) {
        $mcDir = Join-Path $sd.FullName "main-cache"
        if (-not (Test-Path $mcDir)) { continue }

        $mcBin = Join-Path $mcDir "bin"
        if (Test-Path $mcBin) {
            foreach ($f in Get-ChildItem -Path $mcBin -File) {
                Copy-Item -Force $f.FullName (Join-Path $dstBin $f.Name)
            }
        }
        $mcCrit = Join-Path $mcDir "criterion"
        if (Test-Path $mcCrit) {
            $mcCritRoot = (Resolve-Path $mcCrit).Path
            foreach ($f in Get-ChildItem -Path $mcCrit -Recurse -File) {
                $rel = $f.FullName.Substring($mcCritRoot.Length).TrimStart('\', '/')
                $dst = Join-Path $dstCrit $rel
                $dp = Split-Path -Parent $dst
                if ($dp -and -not (Test-Path $dp)) {
                    New-Item -ItemType Directory -Force -Path $dp | Out-Null
                }
                Copy-Item -Force $f.FullName $dst
            }
        }
        $mcMan = Join-Path $mcDir "manifest.json"
        $manObj = Read-JsonOrNull -Path $mcMan
        $manBenchmarks = Get-OptionalProperty $manObj "benchmarks"
        if ($null -ne $manBenchmarks) {
            foreach ($prop in $manBenchmarks.PSObject.Properties) {
                $mergedBenchmarks[$prop.Name] = $prop.Value
            }
        }
    }

    [PSCustomObject]@{
        benchmarks = $mergedBenchmarks
    } | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $MergedMainCacheDir "manifest.json") -Encoding UTF8
    if ($orderedCrateTimes.Count -gt 0) {
        $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path (Join-Path $MergedMainCacheDir "crate-times.json") -Encoding UTF8
    }
}
