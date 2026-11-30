param(
    [string]$BaseRef = "main",
    [switch]$All,
    [int]$ShardCount = 0
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Build map of crates/<dir> -> @{ Name; Weight } (only for crates defining [[bench]]).
$crateMap = @{}
$weightByPkg = @{}
foreach ($toml in Get-ChildItem -Path "crates" -Filter "Cargo.toml" -Depth 1) {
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
            foreach ($bf in Get-ChildItem -Path $benchDir -Filter "*.rs" -File) {
                $btxt = Get-Content -Raw $bf.FullName
                $weight += ([regex]::Matches($btxt, '\b(bench_function|bench_with_input)\s*\(')).Count
            }
        }
        if ($weight -lt 1) { $weight = 1 }
        $weightByPkg[$pkgName] = $weight
    }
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
        $changedFiles = @(git diff --name-only $diffTarget)
    } else {
        $changedFiles = @(git diff --name-only "HEAD~1..HEAD" 2>$null)
    }

    foreach ($file in $changedFiles) {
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
$effectiveShards = [Math]::Min($ShardCount, $selected.Count)
if ($effectiveShards -lt 1) { $effectiveShards = 1 }

$bins = @()
for ($i = 0; $i -lt $effectiveShards; $i++) {
    $bins += [PSCustomObject]@{
        shard  = $i + 1
        crates = New-Object System.Collections.Generic.List[string]
        weight = 0
    }
}

$ordered = $selected | ForEach-Object {
    [PSCustomObject]@{
        name   = $_
        weight = if ($weightByPkg.ContainsKey($_)) { [int]$weightByPkg[$_] } else { 1 }
    }
} | Sort-Object @{ Expression = { -$_.weight } }, @{ Expression = { $_.name } }

foreach ($item in $ordered) {
    $best = $bins[0]
    foreach ($b in $bins) {
        if ($b.weight -lt $best.weight -or ($b.weight -eq $best.weight -and $b.crates.Count -lt $best.crates.Count)) {
            $best = $b
        }
    }
    [void]$best.crates.Add($item.name)
    $best.weight += $item.weight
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
        weight   = $b.weight
    }
}

ConvertTo-Json -InputObject @($matrix) -Depth 4 -Compress
