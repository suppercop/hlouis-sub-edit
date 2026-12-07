param(
    [string]$BaseRef = "main",
    [string]$BaseSha = "",
    [string]$IncludePackages = "",
    [switch]$All,
    [switch]$NoBaselineSanity,
    [int]$ShardCount = 0,
    [double]$MinShardSeconds = 0.0,
    [string]$TimesPath = "",
    [string[]]$ChangedFiles = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Scan ALL workspace crates to build:
# - dirName -> pkgName, dirRel -> pkgName, pkgName -> dirName
# - benchedPkgs (crates defining [[bench]]) + estimated bench count weight
# - reverse workspace dependency graph (depPkg -> HashSet of dependent pkgs)
$dirToPkg = @{}
$dirRelToPkg = @{}
$benchedPkgs = New-Object System.Collections.Generic.HashSet[string]
$weightByPkg = @{}
$rawDepsByPkg = @{}

foreach ($toml in Get-ChildItem -Path "crates" -Filter "Cargo.toml" -Depth 1) {
    $raw = Get-Content -Raw $toml.FullName
    if ($raw -notmatch '(?m)^\s*name\s*=\s*"([^"]+)"') {
        continue
    }
    $pkgName = $Matches[1]
    $dirName = $toml.Directory.Name
    $dirRel = "crates/$dirName/"
    $dirToPkg[$dirName] = $pkgName
    $dirRelToPkg[$dirRel] = $pkgName

    $depDirs = New-Object System.Collections.Generic.HashSet[string]
    foreach ($m in [regex]::Matches($raw, 'path\s*=\s*["'']\.\./([^/"''\\]+)["'']')) {
        [void]$depDirs.Add($m.Groups[1].Value)
    }
    $rawDepsByPkg[$pkgName] = $depDirs

    if ($raw -match '\[\[bench\]\]') {
        [void]$benchedPkgs.Add($pkgName)
        $weight = 0
        $benchDir = Join-Path $toml.Directory.FullName "benches"
        if (Test-Path $benchDir) {
            foreach ($bf in Get-ChildItem -Path $benchDir -Filter "*.rs" -File) {
                $btxt = Get-Content -Raw $bf.FullName
                $weight += ([regex]::Matches($btxt, '\b(bench_function|bench_with_input)\s*\(')).Count
            }
        }
        if ($weight -lt 1) { $weight = 1 }
        $weightByPkg[$pkgName] = $weight
    }
}

$reverseDeps = @{}
foreach ($kv in $rawDepsByPkg.GetEnumerator()) {
    $pkg = $kv.Key
    foreach ($depDir in $kv.Value) {
        if ($dirToPkg.ContainsKey($depDir)) {
            $depPkg = $dirToPkg[$depDir]
            if (-not $reverseDeps.ContainsKey($depPkg)) {
                $reverseDeps[$depPkg] = New-Object System.Collections.Generic.HashSet[string]
            }
            [void]$reverseDeps[$depPkg].Add($pkg)
        }
    }
}

if (($All -or $IncludePackages.Trim() -eq "--workspace") -and $ShardCount -le 0) {
    Write-Output "--workspace"
    exit 0
}

$selected = New-Object System.Collections.Generic.HashSet[string]
if ($All -or $IncludePackages.Trim() -eq "--workspace") {
    foreach ($pkg in $benchedPkgs) {
        [void]$selected.Add($pkg)
    }
} elseif (-not [string]::IsNullOrWhiteSpace($IncludePackages)) {
    $tokens = @($IncludePackages -split '\s+' | Where-Object { $_ -ne '' })
    for ($i = 0; $i -lt $tokens.Count; $i++) {
        $tok = $tokens[$i]
        if ($tok -eq "-p" -or $tok -eq "--package") {
            if (($i + 1) -lt $tokens.Count) {
                $pkg = $tokens[$i + 1]
                if ($benchedPkgs.Contains($pkg)) {
                    [void]$selected.Add($pkg)
                } else {
                    Write-Warning "Requested package '$pkg' does not define [[bench]]; skipping."
                }
                $i++
            }
        } elseif ($tok -eq "--workspace") {
            foreach ($pkg in $benchedPkgs) {
                [void]$selected.Add($pkg)
            }
        } elseif (-not $tok.StartsWith("-")) {
            if ($benchedPkgs.Contains($tok)) {
                [void]$selected.Add($tok)
            } else {
                Write-Warning "Requested package '$tok' does not define [[bench]]; skipping."
            }
        }
    }
} else {
    $changedFilesList = @()
    if ($ChangedFiles.Count -gt 0) {
        $changedFilesList = @($ChangedFiles)
    } elseif (-not [string]::IsNullOrWhiteSpace($BaseSha)) {
        $changedFilesList = @(git diff --name-only "$BaseSha..HEAD" 2>$null)
        if ($LASTEXITCODE -ne 0) {
            $changedFilesList = @(git diff --name-only "$BaseSha...HEAD" 2>$null)
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to compute git diff against BaseSha '$BaseSha'"
            }
        }
    } else {
        $diffTarget = "origin/$BaseRef...HEAD"
        $null = git rev-parse --verify "origin/$BaseRef" 2>$null
        if ($LASTEXITCODE -eq 0) {
            $changedFilesList = @(git diff --name-only $diffTarget)
        } else {
            $changedFilesList = @(git diff --name-only "HEAD~1..HEAD" 2>$null)
        }
    }

    $selectAllWorkspace = $false
    $directlyChanged = New-Object System.Collections.Generic.HashSet[string]

    foreach ($file in $changedFilesList) {
        if ([string]::IsNullOrWhiteSpace($file)) { continue }
        $norm = $file.Replace('\', '/')
        if ($norm -eq "Cargo.toml" -or $norm -eq "Cargo.lock" -or $norm -eq "rust-toolchain.toml" -or $norm.StartsWith(".cargo/", [System.StringComparison]::OrdinalIgnoreCase) -or $norm.StartsWith("scripts/", [System.StringComparison]::OrdinalIgnoreCase) -or $norm -eq "ci/bench-ceilings.json" -or $norm -like "vcpkg*.json") {
            $selectAllWorkspace = $true
            break
        }
        foreach ($prefix in $dirRelToPkg.Keys) {
            if ($norm.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
                $rel = $norm.Substring($prefix.Length)
                if ($rel -match '^(src/|benches/|dicts/|locales/|assets/|shim/|Cargo\.toml$|build\.rs$)') {
                    [void]$directlyChanged.Add($dirRelToPkg[$prefix])
                }
            }
        }
    }

    if ($selectAllWorkspace) {
        foreach ($pkg in $benchedPkgs) {
            [void]$selected.Add($pkg)
        }
    } else {
        # BFS through reverse workspace dependencies so any crate depending on a changed crate is also selected.
        $affected = New-Object System.Collections.Generic.HashSet[string]
        $queue = New-Object System.Collections.Generic.Queue[string]
        foreach ($pkg in $directlyChanged) {
            if ($affected.Add($pkg)) {
                $queue.Enqueue($pkg)
            }
        }
        while ($queue.Count -gt 0) {
            $cur = $queue.Dequeue()
            if ($reverseDeps.ContainsKey($cur)) {
                foreach ($depOf in $reverseDeps[$cur]) {
                    if ($affected.Add($depOf)) {
                        $queue.Enqueue($depOf)
                    }
                }
            }
        }

        foreach ($pkg in $affected) {
            if ($benchedPkgs.Contains($pkg)) {
                [void]$selected.Add($pkg)
            }
        }

        if ($selected.Count -eq 0 -and -not $NoBaselineSanity) {
            # Keep a single fast baseline sanity check on PRs touching only CI/scripts/unbenched crates,
            # instead of falling back to all workspace crates.
            if ($benchedPkgs.Contains("ass-core")) {
                [void]$selected.Add("ass-core")
            } else {
                foreach ($pkg in $benchedPkgs) {
                    [void]$selected.Add($pkg)
                    break
                }
            }
        }
    }
}

if ($selected.Count -eq 0) {
    if ($ShardCount -le 0) {
        Write-Output ""
    } else {
        Write-Output "[]"
    }
    exit 0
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

# Greedy LPT bin packing into balanced shards.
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
                if ([double]::TryParse([string]$prop.Value, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$sec) -and $sec -gt 0.0) {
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
    $totalSecAll = 0.0
    $totalBenchesAll = 0
    foreach ($kv in $measuredSecByPkg.GetEnumerator()) {
        if ($weightByPkg.ContainsKey($kv.Key)) {
            $totalSecAll += [double]$kv.Value
            $totalBenchesAll += [int]$weightByPkg[$kv.Key]
        }
    }
    if ($totalBenchesAll -gt 0 -and $totalSecAll -gt 0.0) {
        $fallbackSecPerBench = [Math]::Max(1.0, $totalSecAll / $totalBenchesAll)
    }
}

$ordered = @($selected | ForEach-Object {
    $benchCount = if ($weightByPkg.ContainsKey($_)) { [int]$weightByPkg[$_] } else { 1 }
    $estSec = if ($useMeasuredTimes -and $measuredSecByPkg.ContainsKey($_)) {
        [double]$measuredSecByPkg[$_]
    } else {
        [double]$benchCount * $fallbackSecPerBench
    }
    $w = if ($useMeasuredTimes) { $estSec } else { [double]$benchCount }
    [PSCustomObject]@{
        name    = $_
        weight  = $w
        est_sec = $estSec
    }
} | Sort-Object @{ Expression = { -[double]$_.weight } }, @{ Expression = { $_.name } })

$effectiveShards = [Math]::Min($ShardCount, $selected.Count)
if ($MinShardSeconds -gt 0.0) {
    $selectedTotalSec = 0.0
    foreach ($item in $ordered) {
        $selectedTotalSec += [double]$item.est_sec
    }
    $desiredShards = [int][Math]::Ceiling($selectedTotalSec / $MinShardSeconds)
    if ($desiredShards -lt 1) { $desiredShards = 1 }
    $effectiveShards = [Math]::Min($effectiveShards, $desiredShards)
}
if ($effectiveShards -lt 1) { $effectiveShards = 1 }

$bins = @()
for ($i = 0; $i -lt $effectiveShards; $i++) {
    $bins += [PSCustomObject]@{
        shard  = $i + 1
        crates = New-Object System.Collections.Generic.List[string]
        weight = 0.0
    }
}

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
