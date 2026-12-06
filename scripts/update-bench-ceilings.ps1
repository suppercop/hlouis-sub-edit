[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$InputsDir,
    [string]$ExistingPath = "ci/bench-ceilings.json",
    [string]$OutPath = "dist/calibration/bench-ceilings.json",
    [string]$SummaryOutPath = "dist/calibration/ceilings-diff.md",
    [string]$MergedRunsDir = "",
    [long]$CalibrationRunId = 0,
    [string[]]$AllowRaise = @()
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if (-not (Test-Path $InputsDir)) {
    throw "Calibration inputs directory not found at '$InputsDir'"
}

function Format-DurationNs {
    param([double]$Ns)
    if ($Ns -ge 1000000.0) {
        return ("{0:F3} ms" -f ($Ns / 1000000.0))
    }
    elseif ($Ns -ge 1000.0) {
        return ("{0:F2} us" -f ($Ns / 1000.0))
    }
    return ("{0:F1} ns" -f $Ns)
}

function Get-MedianDouble {
    param([double[]]$Values)
    $sorted = @($Values | Sort-Object)
    $n = $sorted.Count
    if ($n -eq 0) { throw "Cannot compute median of empty array" }
    if (($n % 2) -eq 1) {
        return [double]$sorted[($n - 1) / 2]
    }
    return ([double]$sorted[($n / 2) - 1] + [double]$sorted[$n / 2]) / 2.0
}

function ConvertTo-JsonEscapedString {
    param([string]$Value)
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    foreach ($ch in $Value.ToCharArray()) {
        switch ($ch) {
            '"'  { [void]$sb.Append('\"') }
            '\'  { [void]$sb.Append('\\') }
            "`b" { [void]$sb.Append('\b') }
            "`f" { [void]$sb.Append('\f') }
            "`n" { [void]$sb.Append('\n') }
            "`r" { [void]$sb.Append('\r') }
            "`t" { [void]$sb.Append('\t') }
            default {
                $code = [int]$ch
                if ($code -lt 32) {
                    [void]$sb.AppendFormat('\u{0:x4}', $code)
                } else {
                    [void]$sb.Append($ch)
                }
            }
        }
    }
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Format-JsonNumber {
    param([double]$Value, [int]$MaxDecimals = 2)
    $rounded = [Math]::Round($Value, $MaxDecimals, [System.MidpointRounding]::AwayFromZero)
    if ($MaxDecimals -le 0) {
        return ([long]$rounded).ToString([System.Globalization.CultureInfo]::InvariantCulture)
    }
    $fmt = "0." + ("#" * $MaxDecimals)
    $s = $rounded.ToString($fmt, [System.Globalization.CultureInfo]::InvariantCulture)
    if ($s -eq "-0") { $s = "0" }
    return $s
}

# Parse allow-list (supports string array and/or comma/semicolon/newline-separated items).
$allowRaiseSet = New-Object System.Collections.Generic.HashSet[string]([System.StringComparer]::Ordinal)
foreach ($rawItem in $AllowRaise) {
    if ([string]::IsNullOrWhiteSpace($rawItem)) { continue }
    foreach ($part in ($rawItem -split '[,;\r\n]+')) {
        $trimmed = $part.Trim()
        if (-not [string]::IsNullOrWhiteSpace($trimmed)) {
            [void]$allowRaiseSet.Add($trimmed)
        }
    }
}

# Discover all medians-run-<run>(-shard-<shard>)?.json files recursively and group by run number.
$medianFiles = @(Get-ChildItem -Path $InputsDir -Recurse -File -Filter "medians-run-*.json" | Sort-Object FullName)
if ($medianFiles.Count -eq 0) {
    throw "No medians-run-*.json files found under '$InputsDir'"
}

$runsMap = @{}
foreach ($mf in $medianFiles) {
    if ($mf.Name -match '^medians-run-([0-9]+)(?:-shard-([0-9]+))?\.json$') {
        $runKey = [int]$Matches[1]
        if (-not $runsMap.ContainsKey($runKey)) {
            $runsMap[$runKey] = @{}
        }
        $parsed = Get-Content -Raw $mf.FullName | ConvertFrom-Json
        if ($null -ne $parsed) {
            foreach ($prop in $parsed.PSObject.Properties) {
                $val = [double]$prop.Value
                if ($runsMap[$runKey].ContainsKey($prop.Name)) {
                    throw "Duplicate benchmark '$($prop.Name)' in calibration run $runKey (file '$($mf.FullName)')"
                }
                $runsMap[$runKey][$prop.Name] = $val
            }
        }
    }
}

$sortedRunIds = @($runsMap.Keys | Sort-Object)
$runCount = $sortedRunIds.Count
if ($runCount -eq 0) {
    throw "No valid medians-run-<N>.json files parsed under '$InputsDir'"
}

# Optionally emit merged per-run median JSON files for inspection / backward compatibility.
if (-not [string]::IsNullOrWhiteSpace($MergedRunsDir)) {
    New-Item -ItemType Directory -Force -Path $MergedRunsDir | Out-Null
    foreach ($rid in $sortedRunIds) {
        $orderedRun = [ordered]@{}
        $rKeys = [System.Collections.Generic.List[string]]::new()
        foreach ($bk in $runsMap[$rid].Keys) { [void]$rKeys.Add([string]$bk) }
        $rKeys.Sort([System.StringComparer]::Ordinal)
        foreach ($bk in $rKeys) {
            $orderedRun[$bk] = $runsMap[$rid][$bk]
        }
        $orderedRun | ConvertTo-Json -Depth 4 | Set-Content -Path (Join-Path $MergedRunsDir "medians-run-$rid.json") -Encoding UTF8
    }
}

# Collect all measured benchmark values across runs.
$valuesByBench = @{}
foreach ($rid in $sortedRunIds) {
    foreach ($kv in $runsMap[$rid].GetEnumerator()) {
        if (-not $valuesByBench.ContainsKey($kv.Key)) {
            $valuesByBench[$kv.Key] = New-Object System.Collections.Generic.List[double]
        }
        [void]$valuesByBench[$kv.Key].Add([double]$kv.Value)
    }
}

# Load existing bench-ceilings.json if present.
$existingMeta = $null
$existingBenches = @{}
if (-not [string]::IsNullOrWhiteSpace($ExistingPath) -and (Test-Path $ExistingPath)) {
    $existingObj = Get-Content -Raw $ExistingPath | ConvertFrom-Json
    if ($null -ne $existingObj._meta) {
        $existingMeta = $existingObj._meta
    }
    if ($null -ne $existingObj.benchmarks) {
        foreach ($prop in $existingObj.benchmarks.PSObject.Properties) {
            $existingBenches[$prop.Name] = $prop.Value
        }
    }
}

$resolvedRunId = $CalibrationRunId
if ($resolvedRunId -le 0 -and -not [string]::IsNullOrWhiteSpace($env:GITHUB_RUN_ID)) {
    $parsedEnvId = [long]0
    if ([long]::TryParse($env:GITHUB_RUN_ID, [ref]$parsedEnvId) -and $parsedEnvId -gt 0) {
        $resolvedRunId = $parsedEnvId
    }
}
if ($resolvedRunId -le 0 -and $null -ne $existingMeta -and $null -ne $existingMeta.calibration_run_id) {
    $resolvedRunId = [long]$existingMeta.calibration_run_id
}

$ownerRule = if ($null -ne $existingMeta -and -not [string]::IsNullOrWhiteSpace([string]$existingMeta.owner_rule)) {
    [string]$existingMeta.owner_rule
} else {
    "Initial owner-PC ceilings from AGENTS.md; ratchet down to new measured + 15% after quiet wins; applied by compare-benches.ps1 -Strict"
}

$calibrationRule = "CI ceiling on windows-latest = median_of_${runCount}_runs * 1.3 (or * 1.5 when the median < 1000 ns); median (owner 2026-12-01) because slow runners are handled by the slow-runner rule in compare-benches.ps1 (main itself over a ceiling on the same runner -> warning, not failure), so the ceiling can sit close to typical speed and keep pressure to optimise"

# Build merged benchmark dictionary (existing + measured) with strict ratchet rule.
$allBenchNamesSet = New-Object System.Collections.Generic.HashSet[string]([System.StringComparer]::Ordinal)
foreach ($k in $existingBenches.Keys) { [void]$allBenchNamesSet.Add($k) }
foreach ($k in $valuesByBench.Keys) { [void]$allBenchNamesSet.Add($k) }

$allBenchNames = [System.Collections.Generic.List[string]]::new()
foreach ($k in $allBenchNamesSet) { [void]$allBenchNames.Add([string]$k) }
$allBenchNames.Sort([System.StringComparer]::Ordinal)

$finalBenches = [ordered]@{}
$changes = @()
$unchangedCount = 0
$preservedCount = 0

foreach ($name in $allBenchNames) {
    $hasExisting = $existingBenches.ContainsKey($name)
    $hasMeasured = $valuesByBench.ContainsKey($name)

    if (-not $hasMeasured) {
        # Untouched benchmark (e.g. incremental or targeted calibration): preserve verbatim.
        $ex = $existingBenches[$name]
        $finalBenches[$name] = [PSCustomObject]@{
            ci_median_ns = [double]$ex.ci_median_ns
            ci_max_ns    = if ($null -ne $ex.ci_max_ns) { [long]$ex.ci_max_ns } else { $null }
            owner_max_ns = if ($null -ne $ex.owner_max_ns) { [long]$ex.owner_max_ns } else { $null }
        }
        $preservedCount++
        continue
    }

    $vals = @($valuesByBench[$name] | Sort-Object)
    $minVal = [double]$vals[0]
    $maxVal = [double]$vals[$vals.Count - 1]
    $medVal = Get-MedianDouble -Values $vals
    # Owner 2026-12-01: ceiling from the MEDIAN of runs (slow runners are covered by the slow-runner rule in
    # compare-benches.ps1), x1.3, or x1.5 for sub-microsecond benches.
    $mult = if ($medVal -lt 1000.0) { 1.5 } else { 1.3 }
    $computedMax = [long][Math]::Ceiling($medVal * $mult)

    $ownerMax = if ($hasExisting -and $null -ne $existingBenches[$name].owner_max_ns) {
        [long]$existingBenches[$name].owner_max_ns
    } else {
        $null
    }

    if ($hasExisting -and $null -ne $existingBenches[$name].ci_max_ns) {
        $oldMax = [long]$existingBenches[$name].ci_max_ns
        if ($computedMax -lt $oldMax) {
            $newMax = $computedMax
            $deltaPct = (($newMax - $oldMax) / [double]$oldMax) * 100.0
            $changes += [PSCustomObject]@{
                Benchmark   = $name
                Action      = "LOWERED"
                OldMaxNs    = $oldMax
                NewMaxNs    = $newMax
                ComputedNs  = $computedMax
                DeltaPct    = $deltaPct
                MedianNs    = $medVal
                MinNs       = $minVal
                MaxNs       = $maxVal
                Runs        = $vals.Count
            }
        } elseif ($computedMax -gt $oldMax) {
            if ($allowRaiseSet.Contains($name)) {
                $newMax = $computedMax
                $deltaPct = (($newMax - $oldMax) / [double]$oldMax) * 100.0
                $changes += [PSCustomObject]@{
                    Benchmark   = $name
                    Action      = "RAISED (approved)"
                    OldMaxNs    = $oldMax
                    NewMaxNs    = $newMax
                    ComputedNs  = $computedMax
                    DeltaPct    = $deltaPct
                    MedianNs    = $medVal
                    MinNs       = $minVal
                    MaxNs       = $maxVal
                    Runs        = $vals.Count
                }
            } else {
                $minFloor = [long][Math]::Ceiling($medVal * 1.3)
                if ($oldMax -lt $minFloor) {
                    $newMax = $minFloor
                    $deltaPct = (($newMax - $oldMax) / [double]$oldMax) * 100.0
                    $changes += [PSCustomObject]@{
                        Benchmark   = $name
                        Action      = "FLOORED (>= 1.3x median)"
                        OldMaxNs    = $oldMax
                        NewMaxNs    = $newMax
                        ComputedNs  = $computedMax
                        DeltaPct    = $deltaPct
                        MedianNs    = $medVal
                        MinNs       = $minVal
                        MaxNs       = $maxVal
                        Runs        = $vals.Count
                    }
                } else {
                    $newMax = $oldMax
                    $deltaPct = (($computedMax - $oldMax) / [double]$oldMax) * 100.0
                    $changes += [PSCustomObject]@{
                        Benchmark   = $name
                        Action      = "HELD"
                        OldMaxNs    = $oldMax
                        NewMaxNs    = $oldMax
                        ComputedNs  = $computedMax
                        DeltaPct    = $deltaPct
                        MedianNs    = $medVal
                        MinNs       = $minVal
                        MaxNs       = $maxVal
                        Runs        = $vals.Count
                    }
                }
            }
        } else {
            $newMax = $oldMax
            $unchangedCount++
        }
    } else {
        $newMax = $computedMax
        $changes += [PSCustomObject]@{
            Benchmark   = $name
            Action      = "ADDED"
            OldMaxNs    = $null
            NewMaxNs    = $newMax
            ComputedNs  = $computedMax
            DeltaPct    = $null
            MedianNs    = $medVal
            MinNs       = $minVal
            MaxNs       = $maxVal
            Runs        = $vals.Count
        }
    }

    $finalBenches[$name] = [PSCustomObject]@{
        ci_median_ns = [Math]::Round($medVal, 2, [System.MidpointRounding]::AwayFromZero)
        ci_max_ns    = $newMax
        owner_max_ns = $ownerMax
    }
}

# Serialize byte-stable JSON matching ci/bench-ceilings.json exact layout (2-space indent, CRLF, no BOM).
$nl = "`r`n"
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("{" + $nl)
[void]$sb.Append('  "_meta": {' + $nl)
[void]$sb.Append('    "calibration_rule": ' + (ConvertTo-JsonEscapedString $calibrationRule) + ',' + $nl)
[void]$sb.Append('    "owner_rule": ' + (ConvertTo-JsonEscapedString $ownerRule) + ',' + $nl)
[void]$sb.Append('    "calibrated_on_ci": true,' + $nl)
[void]$sb.Append('    "calibration_run_id": ' + $resolvedRunId.ToString([System.Globalization.CultureInfo]::InvariantCulture) + ',' + $nl)
[void]$sb.Append('    "calibration_runs": ' + $runCount.ToString([System.Globalization.CultureInfo]::InvariantCulture) + $nl)
[void]$sb.Append('  },' + $nl)
[void]$sb.Append('  "benchmarks": {' + $nl)

$totalKeys = $finalBenches.Count
$idx = 0
foreach ($kv in $finalBenches.GetEnumerator()) {
    $idx++
    $comma = if ($idx -lt $totalKeys) { "," } else { "" }
    $entry = $kv.Value
    $medStr = Format-JsonNumber -Value ([double]$entry.ci_median_ns) -MaxDecimals 2
    $maxStr = if ($null -ne $entry.ci_max_ns) { ([long]$entry.ci_max_ns).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "null" }
    $ownStr = if ($null -ne $entry.owner_max_ns) { ([long]$entry.owner_max_ns).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "null" }

    [void]$sb.Append('    ' + (ConvertTo-JsonEscapedString $kv.Key) + ': {' + $nl)
    [void]$sb.Append('      "ci_median_ns": ' + $medStr + ',' + $nl)
    [void]$sb.Append('      "ci_max_ns": ' + $maxStr + ',' + $nl)
    [void]$sb.Append('      "owner_max_ns": ' + $ownStr + $nl)
    [void]$sb.Append('    }' + $comma + $nl)
}

[void]$sb.Append('  }' + $nl)
[void]$sb.Append('}' + $nl)

$outParent = Split-Path -Parent $OutPath
if ($outParent) { New-Item -ItemType Directory -Force -Path $outParent | Out-Null }
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($OutPath, $sb.ToString(), $utf8NoBom)

# Build markdown diff summary.
$addedCount = @($changes | Where-Object { $_.Action -eq "ADDED" }).Count
$loweredCount = @($changes | Where-Object { $_.Action -eq "LOWERED" }).Count
$raisedCount = @($changes | Where-Object { $_.Action -eq "RAISED (approved)" }).Count
$heldCount = @($changes | Where-Object { $_.Action -eq "HELD" }).Count

$mdLines = @(
    "### Calibration Ceiling Diff ($runCount run(s), run_id=$resolvedRunId)"
    ""
    "- Measured: **$($valuesByBench.Count)** | Added: **$addedCount** | Lowered: **$loweredCount** | Raised (approved): **$raisedCount** | Held (over old ceiling, not allow-listed): **$heldCount** | Unchanged: **$unchangedCount** | Preserved (unmeasured): **$preservedCount**"
    ""
)

if ($changes.Count -gt 0) {
    $mdLines += "| Benchmark | Action | Old Ceiling | New Ceiling | Computed | Delta | Median (min..max) | Runs |"
    $mdLines += "|---|---|---|---|---|---|---|---|"
    foreach ($c in $changes) {
        $oldStr = if ($null -ne $c.OldMaxNs) { Format-DurationNs ([double]$c.OldMaxNs) } else { "-" }
        $newStr = Format-DurationNs ([double]$c.NewMaxNs)
        $compStr = Format-DurationNs ([double]$c.ComputedNs)
        $deltaStr = if ($null -ne $c.DeltaPct) { ("{0:+0.0;-0.0;0.0}%" -f $c.DeltaPct) } else { "new" }
        $spreadStr = "$(Format-DurationNs $c.MedianNs) ($(Format-DurationNs $c.MinNs)..$(Format-DurationNs $c.MaxNs))"
        $mdLines += "| ``$($c.Benchmark)`` | $($c.Action) | $oldStr | $newStr | $compStr | $deltaStr | $spreadStr | $($c.Runs) |"
    }
} else {
    $mdLines += "_No ceiling changes._"
}

$md = $mdLines -join "`n"
$sumParent = Split-Path -Parent $SummaryOutPath
if ($sumParent) { New-Item -ItemType Directory -Force -Path $sumParent | Out-Null }
[System.IO.File]::WriteAllText($SummaryOutPath, ($md + "`n"), $utf8NoBom)

Write-Host $md
if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_STEP_SUMMARY)) {
    Add-Content -Path $env:GITHUB_STEP_SUMMARY -Value "`n$md`n" -Encoding UTF8
}
