param(
    [string]$BaseRef = "main",
    [switch]$All,
    [int]$ShardCount = 0,
    [string]$TimesPath = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Build map of crates/<dir> -> @{ Name; Weight } (only for crates defining [[bench]]).
$crateMap = @{}
$weightByPkg = @{}
foreach ($toml in @(Get-ChildItem -Path "crates" -Filter "Cargo.toml" -Depth 1)) {
    $raw = Get-Content -Raw $toml.FullName
    if ($raw -notmatch '\[\[bench\]\]') {
        continue
    }
    if ($raw -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
        $pkgName = $Matches[1]
        $dirRel = "crates/$($toml.Directory.Name)/"
        $crateMap[$dirRel] = $pkgName

        # Estimate crate bench weight from bench_function / bench_with_input calls in benches/*.rs.
        $weight = 0
        $benchDir = Join-Path $toml.Directory.FullName "benches"
        if (Test-Path $benchDir) {
            foreach ($bf in @(Get-ChildItem -Path $benchDir -Filter "*.rs" -File)) {
                $btxt = Get-Content -Raw $bf.FullName
                $weight += ([regex]::Matches($btxt, '\b(bench_function|bench_with_input)\s*\(')).Count
            }
        }
        if ($weight -lt 1) { $weight = 1 }
        $weightByPkg[$pkgName] = $weight
    }
}

if ($crateMap.Count -eq 0) {
    throw "No workspace crates with [[bench]] found under 'crates/'"
}

if ($All -and $ShardCount -le 0) {
    Write-Output "--workspace"
    exit 0
}

$selected = New-Object System.Collections.Generic.HashSet[string]
if ($All) {
    foreach ($pkg in $crateMap.Values) {
        [void]$selected.Add($pkg)
    }
} else {
    # Always benchmark ass-core to keep a baseline sanity signal on every PR.
    if ($crateMap.Values -contains "ass-core") {
        [void]$selected.Add("ass-core")
    }

    $changedFiles = @()
    $diffTarget = "origin/$BaseRef...HEAD"
    $null = git rev-parse --verify "origin/$BaseRef" 2>$null
    if ($LASTEXITCODE -eq 0) {
        $diffOut = @(git diff --name-only $diffTarget 2>$null)
        if ($LASTEXITCODE -eq 0) {
            $changedFiles = $diffOut
        } else {
            $changedFiles = @(git diff --name-only "HEAD~1..HEAD" 2>$null)
        }
    } else {
        $changedFiles = @(git diff --name-only "HEAD~1..HEAD" 2>$null)
    }

    foreach ($file in $changedFiles) {
        if ([string]::IsNullOrWhiteSpace($file)) { continue }
        $norm = $file.Replace('\', '/')
        foreach ($prefix in $crateMap.Keys) {
            if ($norm.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
                $rel = $norm.Substring($prefix.Length)
                if ($rel -match '^(src/|benches/|Cargo\.toml$|build\.rs$)') {
                    [void]$selected.Add($crateMap[$prefix])
                }
            }
        }
    }

    if ($selected.Count -eq 0) {
        if ($ShardCount -le 0) {
            Write-Output "--workspace"
            exit 0
        }
        foreach ($pkg in $crateMap.Values) {
            [void]$selected.Add($pkg)
        }
    }
}

if ($ShardCount -le 0) {
    $argsOut = @()
    foreach ($pkg in ($selected | Sort-Object)) {
        $argsOut += "-p"
        $argsOut += $pkg
    }
    Write-Output ($argsOut -join " ")
    exit 0
}

# Greedy LPT bin packing into min(ShardCount, selected.Count) balanced shards.
# Prefer measured per-crate runtimes (seconds) when available, falling back to bench count.
$resolvedTimesPath = $TimesPath
if ([string]::IsNullOrWhiteSpace($resolvedTimesPath)) {
    foreach ($candidate in @(
        ".bench-crate-times/crate-times.json",
        ".bench-main-cache/crate-times.json",
        "ci/bench-crate-times.json"
    )) {
        if (Test-Path $candidate) {
            $resolvedTimesPath = $candidate
            break
        }
    }
}

$measuredSecByPkg = @{}
if (-not [string]::IsNullOrWhiteSpace($resolvedTimesPath) -and (Test-Path $resolvedTimesPath)) {
    try {
        $parsedTimes = Get-Content -Raw $resolvedTimesPath | ConvertFrom-Json
        if ($null -ne $parsedTimes) {
            foreach ($prop in $parsedTimes.PSObject.Properties) {
                $sec = 0.0
                if ($null -ne $prop.Value -and [double]::TryParse([string]$prop.Value, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$sec) -and $sec -gt 0.0) {
                    $measuredSecByPkg[$prop.Name] = $sec
                }
            }
        }
    } catch {
        Write-Warning "Ignoring unreadable bench times file '$resolvedTimesPath': $_"
        $measuredSecByPkg = @{}
    }
}

$useMeasuredTimes = $measuredSecByPkg.Count -gt 0
$fallbackSecPerBench = 10.0
if ($useMeasuredTimes) {
    $totalSec = 0.0
    $totalBenches = 0
    foreach ($kv in $measuredSecByPkg.GetEnumerator()) {
        if ($weightByPkg.ContainsKey($kv.Key)) {
            $totalSec += [double]$kv.Value
            $totalBenches += [int]$weightByPkg[$kv.Key]
        }
    }
    if ($totalBenches -gt 0 -and $totalSec -gt 0.0) {
        $fallbackSecPerBench = [Math]::Max(1.0, $totalSec / $totalBenches)
    }
}

$effectiveShards = [Math]::Min($ShardCount, $selected.Count)
if ($effectiveShards -lt 1) { $effectiveShards = 1 }

$bins = @()
for ($i = 0; $i -lt $effectiveShards; $i++) {
    $bins += [PSCustomObject]@{
        shard  = $i + 1
        crates = New-Object System.Collections.Generic.List[string]
        weight = 0.0
    }
}

$ordered = @($selected | ForEach-Object {
    $benchCount = if ($weightByPkg.ContainsKey($_)) { [int]$weightByPkg[$_] } else { 1 }
    $w = if ($useMeasuredTimes) {
        if ($measuredSecByPkg.ContainsKey($_)) {
            [double]$measuredSecByPkg[$_]
        } else {
            [double]$benchCount * $fallbackSecPerBench
        }
    } else {
        [double]$benchCount
    }
    [PSCustomObject]@{
        name   = $_
        weight = $w
    }
} | Sort-Object @{ Expression = { -[double]$_.weight } }, @{ Expression = { $_.name } })

foreach ($item in $ordered) {
    $best = $bins[0]
    foreach ($b in $bins) {
        if ([double]$b.weight -lt [double]$best.weight -or ([double]$b.weight -eq [double]$best.weight -and $b.crates.Count -lt $best.crates.Count)) {
            $best = $b
        }
    }
    [void]$best.crates.Add($item.name)
    $best.weight = [double]$best.weight + [double]$item.weight
}

$matrix = @()
foreach ($b in $bins) {
    if ($b.crates.Count -eq 0) { continue }
    $sortedCrates = @($b.crates | Sort-Object)
    $pkgParts = @()
    foreach ($p in $sortedCrates) {
        $pkgParts += "-p"
        $pkgParts += $p
    }
    $matrix += [PSCustomObject]@{
        shard    = $b.shard
        crates   = $sortedCrates
        pkg_args = ($pkgParts -join " ")
        weight   = [Math]::Round([double]$b.weight, 2)
    }
}

ConvertTo-Json -InputObject @($matrix) -Depth 4 -Compress
