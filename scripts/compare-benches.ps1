[CmdletBinding()]
param(
    [string]$CriterionDir = "target/criterion",
    [string]$CurrentBaseline = "pr",
    [string]$ReferenceBaseline = "main",
    [double]$MaxRegressionPct = 10.0,
    [string]$CeilingsPath = "",
    [switch]$FailOnCeiling,
    # Strict mode: apply the owner_max_ns (AGENTS.md budgets) instead of CI ceilings.
    # Use on the owner's PC only: scripts/compare-benches.ps1 -Strict
    [switch]$Strict,
    [string]$RecordMedianJson = "",
    [string]$OutDir = "dist/bench-results",
    [string]$ManifestPath = "",
    [string]$ReferenceManifestPath = "",
    # The shard requests this only after the original remeasure opportunity.
    [switch]$SuppressIdenticalCodeRegression,
    [string[]]$RecheckedBenchIds = @(),
    [string]$FailedOutPath = "",
    [switch]$NoStepSummary
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot "bench-baseline-parity.ps1")

if (-not (Test-Path $CriterionDir)) {
    throw "Criterion directory not found at '$CriterionDir'"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Get-OptionalProperty {
    param($Obj, [string]$Name)
    if ($null -eq $Obj) { return $null }
    $prop = $Obj.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Format-DurationNs {
    param([double]$Ns)
    if ($Ns -ge 1000000.0) {
        return [string]::Format($inv, "{0:F3} ms", ($Ns / 1000000.0))
    }
    elseif ($Ns -ge 1000.0) {
        return [string]::Format($inv, "{0:F2} us", ($Ns / 1000.0))
    }
    return [string]::Format($inv, "{0:F1} ns", $Ns)
}

$ceilingsMap = @{}
if (-not [string]::IsNullOrWhiteSpace($CeilingsPath) -and (Test-Path $CeilingsPath)) {
    $cJson = Get-Content -Raw $CeilingsPath | ConvertFrom-Json
    $cBenches = Get-OptionalProperty $cJson "benchmarks"
    if ($null -ne $cBenches) {
        foreach ($prop in $cBenches.PSObject.Properties) {
            $ceilingsMap[$prop.Name] = $prop.Value
        }
    }
}

function Read-BenchmarkManifestMap([string]$Path) {
    $map = @{}
    if ($Path -and (Test-Path -LiteralPath $Path -PathType Leaf)) {
        $manifest = Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json
        $benchmarks = Get-OptionalProperty $manifest "benchmarks"
        if ($null -ne $benchmarks) {
            foreach ($prop in $benchmarks.PSObject.Properties) { $map[$prop.Name] = $prop.Value }
        }
    }
    return $map
}

function Find-BenchmarkInManifest($Map, [string]$FullId, [string]$RelativeName) {
    if ($Map.ContainsKey($FullId)) { return $Map[$FullId] }
    return $Map[$RelativeName]
}

$manifestMap = Read-BenchmarkManifestMap $ManifestPath
$referenceMap = Read-BenchmarkManifestMap $ReferenceManifestPath
$exeFingerprints = @{}
$pendingDiagnostics = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($benchId in $RecheckedBenchIds) {
    if ($benchId) { [void]$pendingDiagnostics.Add($benchId) }
}

function Write-BenchRuntimeEvidence([string]$BenchId, $Evidence, $Current, $Reference) {
    $record = [ordered]@{
        benchmark   = $BenchId
        verdict     = $Evidence.verdict
        reason      = $Evidence.reason
        pr          = $Evidence.pr
        base        = $Evidence.base
        differences = @($Evidence.differences)
        prBuild     = Get-BenchProperty $Current "build"
        baseBuild   = Get-BenchProperty $Reference "build"
    }
    Write-Host ("BENCH_RUNTIME_EQUIVALENCE " + ($record | ConvertTo-Json -Depth 8 -Compress))
}

$benchDirs = @(Get-ChildItem -Path $CriterionDir -Recurse -Filter "estimates.json" |
    Where-Object { $_.Directory.Name -eq $CurrentBaseline } |
    ForEach-Object { $_.Directory.Parent } |
    Sort-Object FullName -Unique)

if (-not $benchDirs -or $benchDirs.Count -eq 0) {
    throw "No Criterion '$CurrentBaseline' estimates.json files found under '$CriterionDir'"
}

$rows = @()
$regressions = @()
$ceilingBreaches = @()
$slowRunnerWarnings = @()
$failedEntries = @()
$mediansExport = [ordered]@{}
$compareMode = ($CurrentBaseline -ne $ReferenceBaseline)
$resolvedCriterionRoot = (Resolve-Path $CriterionDir).Path

foreach ($benchDir in $benchDirs) {
    $relName = $benchDir.FullName.Substring($resolvedCriterionRoot.Length).TrimStart('\', '/').Replace('\', '/')
    $curDir = Join-Path $benchDir.FullName $CurrentBaseline
    $curJsonPath = Join-Path $curDir "estimates.json"
    $curData = Get-Content -Raw $curJsonPath | ConvertFrom-Json
    $curMedianNs = [double]$curData.median.point_estimate
    $curMeanNs = [double]$curData.mean.point_estimate
    $mediansExport[$relName] = $curMedianNs

    $fullId = $relName
    $benchMetaPath = Join-Path $curDir "benchmark.json"
    if (Test-Path $benchMetaPath) {
        $metaObj = Get-Content -Raw $benchMetaPath | ConvertFrom-Json
        $metaFullId = Get-OptionalProperty $metaObj "full_id"
        if ($null -ne $metaFullId -and -not [string]::IsNullOrWhiteSpace([string]$metaFullId)) {
            $fullId = [string]$metaFullId
        }
    }

    $refJsonPath = Join-Path (Join-Path $benchDir.FullName $ReferenceBaseline) "estimates.json"
    $baseMedianNs = $null
    $deltaPct = $null
    $statuses = @()
    $breached = $false
    $detailed = $pendingDiagnostics.Remove($relName)
    if (!$detailed) { $detailed = $pendingDiagnostics.Remove($fullId) }
    $curExe = $null
    $refExe = $null
    $executionEvidence = $null

    if ($compareMode -and (Test-Path $refJsonPath)) {
        $refData = Get-Content -Raw $refJsonPath | ConvertFrom-Json
        $baseMedianNs = [double]$refData.median.point_estimate
        if ($baseMedianNs -gt 0.0) {
            $deltaPct = (($curMedianNs - $baseMedianNs) / $baseMedianNs) * 100.0
            $curExe = Find-BenchmarkInManifest $manifestMap $fullId $relName
            $refExe = Find-BenchmarkInManifest $referenceMap $fullId $relName
            $executionEvidence = Get-BenchExecutableComparison $curExe $refExe $exeFingerprints -Detailed:$detailed
            $identical = $executionEvidence.verdict -eq "IDENTICAL"
            if ($identical) { $statuses += "IDENTICAL_CODE" }
            if ($deltaPct -gt $MaxRegressionPct -and -not ($SuppressIdenticalCodeRegression -and $identical)) {
                $statuses += "REGRESSION"
                $regressions += "$relName (+$([string]::Format($inv, '{0:F2}', $deltaPct))%)"
                $breached = $true
            }
            elseif ($deltaPct -lt -5.0) {
                $statuses += "FASTER"
            }
        }
    }
    elseif ($compareMode) {
        $statuses += "NO_BASELINE"
    }

    if ($detailed) {
        if ($null -eq $executionEvidence) {
            $reason = if ($null -eq $baseMedianNs) { "no-base-estimate" } else { "nonpositive-base-median" }
            $executionEvidence = New-BenchEvidence "NOT_COMPARABLE" $reason $null $null
        }
        Write-BenchRuntimeEvidence $relName $executionEvidence $curExe $refExe
    }

    $ciMaxNs = $null
    $cEntry = $null
    if ($ceilingsMap.ContainsKey($relName)) {
        $cEntry = $ceilingsMap[$relName]
    } elseif ($ceilingsMap.ContainsKey($fullId)) {
        $cEntry = $ceilingsMap[$fullId]
    }
    if ($null -ne $cEntry) {
        # In Strict mode use owner_max_ns (AGENTS.md budgets, owner's PC only).
        # In normal CI mode use ci_max_ns (calibrated from windows-latest runs * 1.3).
        $ownerMaxVal = Get-OptionalProperty $cEntry "owner_max_ns"
        $ciMaxVal = Get-OptionalProperty $cEntry "ci_max_ns"
        $effectiveMax = if ($Strict -and $null -ne $ownerMaxVal) {
            [double]$ownerMaxVal
        } elseif (-not $Strict -and $null -ne $ciMaxVal) {
            [double]$ciMaxVal
        } else {
            $null
        }
        if ($null -ne $effectiveMax) {
            $ciMaxNs = $effectiveMax
            # Owner rules 2026-12-01 / 2026-12-02: CI runners differ 2-3x in speed. The ceiling is calibrated for a
            # typical runner (ci_median_ns). When main, measured on THIS runner, is slower than its calibrated median,
            # the runner is slower than typical: scale the ceiling by that factor (never below the calibrated value).
            # A PR then fails a ceiling only for a real slowdown relative to this runner's speed; on a typical or fast
            # runner the ceiling stays absolute. The +$MaxRegressionPct% same-runner gate above is unchanged.
            $ciMedianVal = Get-OptionalProperty $cEntry "ci_median_ns"
            $runnerFactor = 1.0
            if ((-not $Strict) -and $compareMode -and ($null -ne $baseMedianNs) -and ($null -ne $ciMedianVal) -and ([double]$ciMedianVal -gt 0.0)) {
                $runnerFactor = [Math]::Max(1.0, $baseMedianNs / [double]$ciMedianVal)
            }
            # Owner rule (#59): when main itself is over the ceiling on THIS runner, a PR breach is only a
            # warning; the PR still fails if it is more than +$MaxRegressionPct% slower than main (same gate).
            # Needed because some calibrated ceilings sit below their calibrated median.
            if ((-not $Strict) -and $compareMode -and ($null -ne $baseMedianNs) -and ($baseMedianNs -gt $ciMaxNs)) {
                $runnerFactor = [Math]::Max($runnerFactor, $baseMedianNs * (1.0 + $MaxRegressionPct / 100.0) / $ciMaxNs)
            }
            $scaledMaxNs = $ciMaxNs * $runnerFactor
            if ($curMedianNs -gt $ciMaxNs -and $curMedianNs -le $scaledMaxNs) {
                $statuses += "OVER_CEILING_SLOW_RUNNER"
                $slowRunnerWarnings += "$relName ($CurrentBaseline $(Format-DurationNs $curMedianNs) > $(Format-DurationNs $ciMaxNs), runner x$([string]::Format($inv, '{0:F2}', $runnerFactor)) -> ceiling $(Format-DurationNs $scaledMaxNs))"
            }
            elseif ($curMedianNs -gt $scaledMaxNs) {
                $ciMaxNs = $scaledMaxNs
                $statuses += "OVER_CEILING"
                if ($FailOnCeiling) {
                    $mode = if ($Strict) { "owner" } else { "CI" }
                    $ceilingBreaches += "$relName ($(Format-DurationNs $curMedianNs) > $(Format-DurationNs $ciMaxNs) [$mode ceiling])"
                    $breached = $true
                }
            }
        }
    }

    if ($breached) {
        $mEntry = Find-BenchmarkInManifest $manifestMap $fullId $relName
        $mCrate = Get-OptionalProperty $mEntry "crate"
        $mTarget = Get-OptionalProperty $mEntry "target"
        $mExe = Get-OptionalProperty $mEntry "exe"
        $failedEntries += [PSCustomObject]@{
            id      = $fullId
            relName = $relName
            crate   = if ($null -ne $mCrate) { [string]$mCrate } else { "" }
            target  = if ($null -ne $mTarget) { [string]$mTarget } else { "" }
            exe     = if ($null -ne $mExe) { [string]$mExe } else { "" }
            reasons = @($statuses)
        }
    }

    $statusStr = if ($statuses.Count -eq 0) { "OK" } else { $statuses -join "+" }

    $rows += [PSCustomObject]@{
        Benchmark       = $relName
        BaselineMedian  = if ($null -ne $baseMedianNs) { Format-DurationNs $baseMedianNs } else { "N/A" }
        CurrentMedian   = Format-DurationNs $curMedianNs
        CurrentMean     = Format-DurationNs $curMeanNs
        Delta           = if ($null -ne $deltaPct) { [string]::Format($inv, "{0:+0.00;-0.00;0.00}%", $deltaPct) } else { "N/A" }
        CiCeiling       = if ($null -ne $ciMaxNs) { "$(Format-DurationNs $ciMaxNs)$(if ($Strict) { ' [owner]' } else { ' [CI]' })" } else { "uncalibrated" }
        Status          = $statusStr
        BaselineNs      = $baseMedianNs
        CurrentMedianNs = $curMedianNs
        CurrentMeanNs   = $curMeanNs
        DeltaPct        = $deltaPct
        CiMaxNs         = $ciMaxNs
    }
}

foreach ($missingId in @($pendingDiagnostics | Sort-Object)) {
    Write-BenchRuntimeEvidence $missingId (New-BenchEvidence "NOT_COMPARABLE" "current-estimate-missing-after-recheck" $null $null) $null $null
}

$mdLines = @(
    "### Criterion Benchmark Results ($CurrentBaseline vs $ReferenceBaseline, regression +$MaxRegressionPct%, ceiling enforcement=$FailOnCeiling, strict=$Strict)"
    ""
    "| Benchmark | Baseline ($ReferenceBaseline) | Current ($CurrentBaseline) | Mean | Delta | CI Ceiling | Status |"
    "|---|---|---|---|---|---|---|"
)
foreach ($r in $rows) {
    $mdLines += "| ``$($r.Benchmark)`` | $($r.BaselineMedian) | $($r.CurrentMedian) | $($r.CurrentMean) | $($r.Delta) | $($r.CiCeiling) | $($r.Status) |"
}
$md = $mdLines -join "`n"

Write-Host $md
Set-Content -Path (Join-Path $OutDir "summary.md") -Value $md -Encoding UTF8
ConvertTo-Json -InputObject @($rows) -Depth 4 | Set-Content -Path (Join-Path $OutDir "results.json") -Encoding UTF8

if (-not [string]::IsNullOrWhiteSpace($RecordMedianJson)) {
    $parent = Split-Path -Parent $RecordMedianJson
    if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    $mediansExport | ConvertTo-Json -Depth 4 | Set-Content -Path $RecordMedianJson -Encoding UTF8
}

if (-not [string]::IsNullOrWhiteSpace($FailedOutPath)) {
    $fParent = Split-Path -Parent $FailedOutPath
    if ($fParent) { New-Item -ItemType Directory -Force -Path $fParent | Out-Null }
    ConvertTo-Json -InputObject @($failedEntries) -Depth 4 | Set-Content -Path $FailedOutPath -Encoding UTF8
}

if (-not $NoStepSummary -and -not [string]::IsNullOrWhiteSpace($env:GITHUB_STEP_SUMMARY)) {
    Add-Content -Path $env:GITHUB_STEP_SUMMARY -Value "`n$md`n" -Encoding UTF8
}

if ($slowRunnerWarnings.Count -gt 0) {
    Write-Host "::warning::Slow runner: over the calibrated CI ceiling but within the ceiling scaled by this runner's speed (not failing; +$MaxRegressionPct% gate still applies): $($slowRunnerWarnings -join ', ')"
}

$errors = @()
if ($regressions.Count -gt 0) {
    $errors += "Benchmark regression(s) exceeding +$MaxRegressionPct%: $($regressions -join ', ')"
}
if ($FailOnCeiling -and $ceilingBreaches.Count -gt 0) {
    $errors += "Benchmark ceiling(s) exceeded: $($ceilingBreaches -join ', ')"
}
if ($errors.Count -gt 0) {
    throw ($errors -join " | ")
}
