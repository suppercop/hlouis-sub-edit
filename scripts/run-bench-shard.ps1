[CmdletBinding()]
param(
    [switch]$IsMain,
    [string]$BaseSha = "",
    [string]$BaseRef = "main",
    [string]$BaseCacheDir = "",
    [string]$PkgArgs = "--workspace",
    [int]$ShardId = 1,
    [string]$CeilingsPath = "ci/bench-ceilings.json",
    [double]$MaxRegressionPct = 10.0,
    [string]$OutDir = "dist/bench-results",
    [string]$StageMainCacheDir = "",
    [int]$RecheckRounds = 5
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if ($RecheckRounds -lt 1) { $RecheckRounds = 1 }

$repoRoot = (Get-Location).Path
$pkgArgList = @($PkgArgs -split '\s+' | Where-Object { $_ -ne '' })
if ($pkgArgList.Count -eq 0) {
    throw "No package arguments supplied to run-bench-shard.ps1"
}

$criterionDir = Join-Path $repoRoot "target/criterion"
if (Test-Path $criterionDir) {
    Remove-Item -Recurse -Force $criterionDir
}
New-Item -ItemType Directory -Force -Path $criterionDir | Out-Null
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function Get-OptionalProperty {
    param($Obj, [string]$Name)
    if ($null -eq $Obj) { return $null }
    $prop = $Obj.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Get-CrateNameFromPackageId {
    param([string]$PackageId, [string]$ManifestPath)
    if (-not [string]::IsNullOrWhiteSpace($ManifestPath) -and (Test-Path $ManifestPath)) {
        $raw = Get-Content -Raw $ManifestPath
        if ($raw -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    if ($PackageId -match '#([^@#]+)@') { return $Matches[1] }
    if ($PackageId -match '^([^\s]+)\s+') { return $Matches[1] }
    return $PackageId
}

function Get-BenchTargetsFromToml {
    param([string]$RawToml)
    $crateName = ""
    if ($RawToml -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
        $crateName = $Matches[1]
    }
    if ([string]::IsNullOrWhiteSpace($crateName)) {
        return @()
    }
    $targets = @()
    $blocks = [regex]::Split($RawToml, '(?m)^\s*\[\[bench\]\]\s*$')
    for ($i = 1; $i -lt $blocks.Count; $i++) {
        $section = ($blocks[$i] -split '(?m)^\s*\[', 2)[0]
        if ($section -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
            $targets += "${crateName}::$($Matches[1])"
        }
    }
    return @($targets)
}

function Get-BaseBenchCatalog {
    param([string]$CommitRef)
    $crates = New-Object System.Collections.Generic.HashSet[string]
    $targets = New-Object System.Collections.Generic.HashSet[string]
    $files = @(git ls-tree -r --name-only $CommitRef -- "crates" 2>$null)
    if ($LASTEXITCODE -ne 0) {
        return [PSCustomObject]@{ crates = $crates; targets = $targets; ok = $false }
    }

    $autoBenchFilesByDir = @{}
    foreach ($f in $files) {
        if ($f -match '^crates/([^/]+)/benches/([^/]+)\.rs$') {
            $dirName = $Matches[1]
            $stem = $Matches[2]
            if (-not $autoBenchFilesByDir.ContainsKey($dirName)) {
                $autoBenchFilesByDir[$dirName] = @()
            }
            $autoBenchFilesByDir[$dirName] += $stem
        }
    }

    foreach ($f in $files) {
        if ($f -notmatch '^crates/([^/]+)/Cargo\.toml$') { continue }
        $dirName = $Matches[1]
        $rawLines = @(git show "${CommitRef}:${f}" 2>$null)
        if ($LASTEXITCODE -ne 0 -or $rawLines.Count -eq 0) { continue }
        $rawToml = $rawLines -join "`n"
        if ($rawToml -notmatch '(?m)^\s*name\s*=\s*"([^"]+)"') { continue }
        $crateName = $Matches[1]

        $foundTarget = $false
        foreach ($tKey in @(Get-BenchTargetsFromToml -RawToml $rawToml)) {
            [void]$targets.Add($tKey)
            $foundTarget = $true
        }
        $autoDisabled = ($rawToml -match '(?m)^\s*autobenches\s*=\s*false\b')
        if (-not $autoDisabled -and $autoBenchFilesByDir.ContainsKey($dirName)) {
            foreach ($stem in @($autoBenchFilesByDir[$dirName])) {
                [void]$targets.Add("${crateName}::${stem}")
                $foundTarget = $true
            }
        }
        if ($foundTarget) {
            [void]$crates.Add($crateName)
        }
    }
    return [PSCustomObject]@{ crates = $crates; targets = $targets; ok = $true }
}

function Build-BenchManifest {
    param(
        [string[]]$CargoPkgArgs,
        [string]$WorkDir,
        [string]$TargetDirOverride = ""
    )
    $prevTarget = $env:CARGO_TARGET_DIR
    Push-Location $WorkDir
    try {
        if (-not [string]::IsNullOrWhiteSpace($TargetDirOverride)) {
            $env:CARGO_TARGET_DIR = $TargetDirOverride
        }
        $lines = & cargo bench @CargoPkgArgs --bench '*' --no-run --message-format=json
        if ($LASTEXITCODE -ne 0) {
            throw "cargo bench --no-run failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
        if ($null -eq $prevTarget) {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $prevTarget
        }
    }

    $executables = @()
    $benchmarks = [ordered]@{}
    foreach ($line in $lines) {
        if ([string]::IsNullOrWhiteSpace($line) -or -not $line.StartsWith("{")) { continue }
        $msg = $null
        try { $msg = $line | ConvertFrom-Json } catch { continue }
        if ($msg.reason -ne "compiler-artifact") { continue }
        if ($null -eq $msg.executable -or [string]::IsNullOrWhiteSpace($msg.executable)) { continue }
        $kinds = @($msg.target.kind)
        if (-not ($kinds -contains "bench")) { continue }

        $crateName = Get-CrateNameFromPackageId -PackageId ([string]$msg.package_id) -ManifestPath ([string]$msg.manifest_path)
        $targetName = [string]$msg.target.name
        $exePath = [string]$msg.executable
        $executables += [PSCustomObject]@{
            crate  = $crateName
            target = $targetName
            exe    = $exePath
        }

        $listOut = & $exePath --bench --list 2>$null
        if ($LASTEXITCODE -eq 0) {
            foreach ($entry in $listOut) {
                if ($entry -match '^(.+):\s+benchmark\s*$') {
                    $benchId = $Matches[1].Trim()
                    $benchmarks[$benchId] = [PSCustomObject]@{
                        crate  = $crateName
                        target = $targetName
                        exe    = $exePath
                    }
                }
            }
        }
    }

    return [PSCustomObject]@{
        executables = @($executables)
        benchmarks  = $benchmarks
    }
}

function Invoke-BenchExe {
    param(
        [string]$ExePath,
        [string]$Baseline,
        [string]$CriterionHome,
        [string]$ExactId = ""
    )
    $prevHome = $env:CRITERION_HOME
    $env:CRITERION_HOME = $CriterionHome
    try {
        if ([string]::IsNullOrWhiteSpace($ExactId)) {
            & $ExePath --bench --save-baseline $Baseline
        } else {
            & $ExePath --bench --save-baseline $Baseline --exact $ExactId
        }
        if ($LASTEXITCODE -ne 0) {
            throw "Bench executable '$ExePath' (baseline=$Baseline, exact='$ExactId') failed with exit code $LASTEXITCODE"
        }
    } finally {
        if ($null -eq $prevHome) {
            Remove-Item Env:CRITERION_HOME -ErrorAction SilentlyContinue
        } else {
            $env:CRITERION_HOME = $prevHome
        }
    }
}

function Copy-CriterionWithoutReports {
    param([string]$SrcDir, [string]$DstDir)
    if (-not (Test-Path $SrcDir)) { return }
    $srcRoot = (Resolve-Path $SrcDir).Path
    foreach ($f in Get-ChildItem -Path $SrcDir -Recurse -File) {
        $rel = $f.FullName.Substring($srcRoot.Length).TrimStart('\', '/')
        if ($rel -match '(^|[\\/])report([\\/]|$)') { continue }
        $dst = Join-Path $DstDir $rel
        $dstParent = Split-Path -Parent $dst
        if ($dstParent -and -not (Test-Path $dstParent)) {
            New-Item -ItemType Directory -Force -Path $dstParent | Out-Null
        }
        Copy-Item -Force $f.FullName $dst
    }
}

function Get-BenchDir {
    param([string]$CriterionHome, [string]$RelName)
    $parts = @($RelName -split '[/\\]' | Where-Object { $_ -ne '' })
    $cur = $CriterionHome
    foreach ($p in $parts) {
        $cur = Join-Path $cur $p
    }
    return $cur
}

function Get-CriterionMedianNs {
    param([string]$BenchDir, [string]$Baseline)
    $estPath = Join-Path (Join-Path $BenchDir $Baseline) "estimates.json"
    if (-not (Test-Path $estPath)) { return $null }
    $data = Get-Content -Raw $estPath | ConvertFrom-Json
    return [double]$data.median.point_estimate
}

function Copy-BaselineDir {
    param([string]$BenchDir, [string]$FromBaseline, [string]$ToBaseline)
    $src = Join-Path $BenchDir $FromBaseline
    $dst = Join-Path $BenchDir $ToBaseline
    if (-not (Test-Path $src)) { return $false }
    if (Test-Path $dst) { Remove-Item -Recurse -Force $dst }
    New-Item -ItemType Directory -Force -Path $dst | Out-Null
    Copy-Item -Recurse -Force (Join-Path $src "*") $dst
    return $true
}

function Remove-RecheckBaselines {
    param([string]$BenchDir)
    if (-not (Test-Path $BenchDir)) { return }
    foreach ($d in Get-ChildItem -Path $BenchDir -Directory -Filter "recheck-*") {
        Remove-Item -Recurse -Force $d.FullName -ErrorAction SilentlyContinue
    }
}

function Invoke-SymmetricRecheck {
    param(
        [object[]]$FailedEntries,
        [hashtable]$BaseManifestMap,
        [string]$CriterionHome,
        [int]$Rounds,
        [switch]$MainOnly
    )
    # Symmetric alternating interleaved median-of-N-pairs re-measurement:
    # Taking min-of-3 independently for base and PR is fooled by a single lucky fast base run
    # (e.g., base [7.35, 8.55, 8.77] ms vs PR [8.20, 8.13, 8.29] ms falsely reported +10.6%
    # even though PR beat base in rounds 2 & 3). Running N (default 5) alternating interleaved
    # rounds (base->pr, pr->base, ...) and selecting the round with the MEDIAN paired ratio
    # (pr_r / base_r) eliminates single-run outlier bias for BOTH base and PR, keeps base and PR
    # time-aligned in the same round, and preserves full +10% regression gate strength.
    foreach ($fb in $FailedEntries) {
        $id = [string]$fb.id
        $relName = if ($null -ne $fb.relName -and -not [string]::IsNullOrWhiteSpace([string]$fb.relName)) { [string]$fb.relName } else { $id }
        $benchDir = Get-BenchDir -CriterionHome $CriterionHome -RelName $relName
        $prExe = [string]$fb.exe
        $baseExe = ""
        if (-not $MainOnly -and $BaseManifestMap.ContainsKey($id)) {
            $baseExe = [string]$BaseManifestMap[$id].exe
        } elseif (-not $MainOnly -and $BaseManifestMap.ContainsKey($relName)) {
            $baseExe = [string]$BaseManifestMap[$relName].exe
        }
        $hasBaseExe = (-not [string]::IsNullOrWhiteSpace($baseExe)) -and (Test-Path $baseExe)
        $hasPrExe = (-not [string]::IsNullOrWhiteSpace($prExe)) -and (Test-Path $prExe)

        if (-not $hasPrExe) {
            if (-not [string]::IsNullOrWhiteSpace($fb.crate) -and -not [string]::IsNullOrWhiteSpace($fb.target)) {
                $targetBaseline = if ($MainOnly) { "main" } else { "pr" }
                & cargo bench -p $fb.crate --bench $fb.target -- --save-baseline $targetBaseline --exact $id
                if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
                continue
            }
            throw "Cannot re-measure breached benchmark '$id': executable path missing."
        }

        Remove-RecheckBaselines -BenchDir $benchDir

        if ($MainOnly) {
            $roundMedians = @()
            if (Copy-BaselineDir -BenchDir $benchDir -FromBaseline "main" -ToBaseline "recheck-main-1") {
                $m1 = Get-CriterionMedianNs -BenchDir $benchDir -Baseline "recheck-main-1"
                if ($null -ne $m1) { $roundMedians += [PSCustomObject]@{ round = 1; ns = $m1; baseline = "recheck-main-1" } }
            }
            for ($r = 2; $r -le $Rounds; $r++) {
                $bName = "recheck-main-$r"
                Write-Host "Recheck main '$id' round $r/$Rounds via $prExe"
                Invoke-BenchExe -ExePath $prExe -Baseline $bName -CriterionHome $CriterionHome -ExactId $id
                $mr = Get-CriterionMedianNs -BenchDir $benchDir -Baseline $bName
                if ($null -ne $mr) { $roundMedians += [PSCustomObject]@{ round = $r; ns = $mr; baseline = $bName } }
            }
            if ($roundMedians.Count -gt 0) {
                $sorted = @($roundMedians | Sort-Object ns)
                $midIdx = [int][Math]::Floor($sorted.Count / 2)
                $chosen = $sorted[$midIdx]
                $valsStr = ($roundMedians | ForEach-Object { "r$($_.round)=$([Math]::Round($_.ns, 1))ns" }) -join ", "
                Write-Host "Main median-of-$($roundMedians.Count) for '$id': selected r$($chosen.round) ($([Math]::Round($chosen.ns, 1))ns) from [$valsStr]"
                [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $chosen.baseline -ToBaseline "main")
            }
            Remove-RecheckBaselines -BenchDir $benchDir
            continue
        }

        # PR vs base symmetric interleaved recheck (Round 1 = existing same-runner main & pr baselines).
        $pairedRounds = @()
        $prOnlyRounds = @()

        $bm1 = $null
        if ($hasBaseExe -and (Copy-BaselineDir -BenchDir $benchDir -FromBaseline "main" -ToBaseline "recheck-base-1")) {
            $bm1 = Get-CriterionMedianNs -BenchDir $benchDir -Baseline "recheck-base-1"
        }
        $pm1 = $null
        if (Copy-BaselineDir -BenchDir $benchDir -FromBaseline "pr" -ToBaseline "recheck-pr-1") {
            $pm1 = Get-CriterionMedianNs -BenchDir $benchDir -Baseline "recheck-pr-1"
        }
        if ($hasBaseExe -and $null -ne $bm1 -and $bm1 -gt 0.0 -and $null -ne $pm1) {
            $pairedRounds += [PSCustomObject]@{
                round        = 1
                baseNs       = $bm1
                prNs         = $pm1
                ratio        = ($pm1 / $bm1)
                baseBaseline = "recheck-base-1"
                prBaseline   = "recheck-pr-1"
            }
        } elseif ($null -ne $pm1) {
            $prOnlyRounds += [PSCustomObject]@{ round = 1; ns = $pm1; baseline = "recheck-pr-1" }
        }

        for ($r = 2; $r -le $Rounds; $r++) {
            $bBase = "recheck-base-$r"
            $bPr = "recheck-pr-$r"
            if (($r % 2) -eq 0) {
                # Even round: PR first, then base (cancels warm-up/cache order bias).
                Write-Host "Recheck interleaved '$id' round $r/$Rounds (PR -> base)"
                Invoke-BenchExe -ExePath $prExe -Baseline $bPr -CriterionHome $CriterionHome -ExactId $id
                if ($hasBaseExe) {
                    Invoke-BenchExe -ExePath $baseExe -Baseline $bBase -CriterionHome $CriterionHome -ExactId $id
                }
            } else {
                # Odd round: base first, then PR.
                Write-Host "Recheck interleaved '$id' round $r/$Rounds (base -> PR)"
                if ($hasBaseExe) {
                    Invoke-BenchExe -ExePath $baseExe -Baseline $bBase -CriterionHome $CriterionHome -ExactId $id
                }
                Invoke-BenchExe -ExePath $prExe -Baseline $bPr -CriterionHome $CriterionHome -ExactId $id
            }

            $bm = if ($hasBaseExe) { Get-CriterionMedianNs -BenchDir $benchDir -Baseline $bBase } else { $null }
            $pm = Get-CriterionMedianNs -BenchDir $benchDir -Baseline $bPr
            if ($hasBaseExe -and $null -ne $bm -and $bm -gt 0.0 -and $null -ne $pm) {
                $pairedRounds += [PSCustomObject]@{
                    round        = $r
                    baseNs       = $bm
                    prNs         = $pm
                    ratio        = ($pm / $bm)
                    baseBaseline = $bBase
                    prBaseline   = $bPr
                }
            } elseif ($null -ne $pm) {
                $prOnlyRounds += [PSCustomObject]@{ round = $r; ns = $pm; baseline = $bPr }
            }
        }

        if ($pairedRounds.Count -gt 0) {
            $sortedPairs = @($pairedRounds | Sort-Object ratio)
            $midIdx = [int][Math]::Floor($sortedPairs.Count / 2)
            $chosen = $sortedPairs[$midIdx]
            $pairSummary = ($pairedRounds | ForEach-Object {
                $pct = ($_.ratio - 1.0) * 100.0
                "r$($_.round)=$([Math]::Round($_.prNs, 1))/$([Math]::Round($_.baseNs, 1))ns ($([Math]::Round($pct, 2))%)"
            }) -join ", "
            $chosenPct = ($chosen.ratio - 1.0) * 100.0
            Write-Host "Paired median-of-$($pairedRounds.Count) for '$id': selected r$($chosen.round) ($([Math]::Round($chosenPct, 2))%) from [$pairSummary]"
            [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $chosen.baseBaseline -ToBaseline "main")
            [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $chosen.prBaseline -ToBaseline "pr")
        } elseif ($prOnlyRounds.Count -gt 0) {
            $sortedPr = @($prOnlyRounds | Sort-Object ns)
            $midIdx = [int][Math]::Floor($sortedPr.Count / 2)
            $chosenPr = $sortedPr[$midIdx]
            $pVals = ($prOnlyRounds | ForEach-Object { "r$($_.round)=$([Math]::Round($_.ns, 1))ns" }) -join ", "
            Write-Host "PR-only median-of-$($prOnlyRounds.Count) for '$id': selected r$($chosenPr.round) ($([Math]::Round($chosenPr.ns, 1))ns) from [$pVals]"
            [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $chosenPr.baseline -ToBaseline "pr")
        }

        Remove-RecheckBaselines -BenchDir $benchDir
    }
}

Write-Host "Shard $ShardId benchmarking scope: $($pkgArgList -join ' ')"

# 1. Build current (main or PR) bench binaries and record manifest.
$curManifest = Build-BenchManifest -CargoPkgArgs $pkgArgList -WorkDir $repoRoot
$curManifestPath = Join-Path $OutDir "pr-manifest.json"
$curManifest | ConvertTo-Json -Depth 5 | Set-Content -Path $curManifestPath -Encoding UTF8

$baseManifestMap = @{}
$baseBinStash = $null
$prBinStash = $null

try {
    $crateTimesSec = @{}
    if ($IsMain) {
        foreach ($item in $curManifest.executables) {
            Write-Host "Running main bench: $($item.crate) :: $($item.target)"
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            Invoke-BenchExe -ExePath $item.exe -Baseline "main" -CriterionHome $criterionDir
            $sw.Stop()
            if (-not $crateTimesSec.ContainsKey($item.crate)) {
                $crateTimesSec[$item.crate] = 0.0
            }
            $crateTimesSec[$item.crate] = [double]$crateTimesSec[$item.crate] + $sw.Elapsed.TotalSeconds
        }

        $orderedCrateTimes = [ordered]@{}
        foreach ($k in ($crateTimesSec.Keys | Sort-Object)) {
            $orderedCrateTimes[$k] = [Math]::Round([double]$crateTimesSec[$k], 3)
        }
        $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path (Join-Path $OutDir "crate-times.json") -Encoding UTF8

        $failedPath = Join-Path $OutDir "failed.json"
        for ($attempt = 1; $attempt -le 2; $attempt++) {
            try {
                & (Join-Path $repoRoot "scripts/compare-benches.ps1") `
                    -CriterionDir $criterionDir `
                    -CurrentBaseline "main" `
                    -ReferenceBaseline "main" `
                    -CeilingsPath $CeilingsPath `
                    -FailOnCeiling `
                    -RecordMedianJson (Join-Path $OutDir "medians.json") `
                    -OutDir $OutDir `
                    -ManifestPath $curManifestPath `
                    -FailedOutPath $failedPath
                break
            } catch {
                if ($attempt -eq 1 -and (Test-Path $failedPath)) {
                    $failed = @(Get-Content -Raw $failedPath | ConvertFrom-Json)
                    if ($failed.Count -gt 0) {
                        Write-Host "::warning::Shard $ShardId ceiling breach on $($failed.Count) bench(es); running median-of-$RecheckRounds re-measurement on ONLY breached benches..."
                        Invoke-SymmetricRecheck -FailedEntries $failed -BaseManifestMap @{} -CriterionHome $criterionDir -Rounds $RecheckRounds -MainOnly
                        continue
                    }
                }
                # Main measured against itself: a remaining ceiling breach means this runner is slower than the
                # calibration runners (same as the slow-runner rule on PRs). Warn, keep going, and still stage the
                # main bench cache - failing here left every PR without a cache (two fat-LTO builds per shard).
                Write-Host "::warning::Shard $ShardId main run over CI ceiling(s) on this runner (slow runner, not failing): $_"
                break
            }
        }

        if (-not [string]::IsNullOrWhiteSpace($StageMainCacheDir)) {
            $stageBin = Join-Path $StageMainCacheDir "bin"
            $stageCrit = Join-Path $StageMainCacheDir "criterion"
            New-Item -ItemType Directory -Force -Path $stageBin | Out-Null
            New-Item -ItemType Directory -Force -Path $stageCrit | Out-Null

            $stagedBenchmarks = [ordered]@{}
            $exeRelByAbs = @{}
            foreach ($item in $curManifest.executables) {
                $ext = [System.IO.Path]::GetExtension($item.exe)
                $safeName = "$($item.crate)__$($item.target)$ext"
                $dstExe = Join-Path $stageBin $safeName
                Copy-Item -Force $item.exe $dstExe
                $exeRelByAbs[$item.exe] = "bin/$safeName"
            }
            foreach ($prop in $curManifest.benchmarks.Keys) {
                $entry = $curManifest.benchmarks[$prop]
                $stagedBenchmarks[$prop] = [PSCustomObject]@{
                    crate  = $entry.crate
                    target = $entry.target
                    exe    = $exeRelByAbs[$entry.exe]
                }
            }
            Copy-CriterionWithoutReports -SrcDir $criterionDir -DstDir $stageCrit
            [PSCustomObject]@{
                shard      = $ShardId
                benchmarks = $stagedBenchmarks
            } | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $StageMainCacheDir "manifest.json") -Encoding UTF8
            $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path (Join-Path $StageMainCacheDir "crate-times.json") -Encoding UTF8
        }
    } else {
        # PR mode: ALWAYS measure main and PR on THIS SAME RUNNER from Pass 1.
        # On cache HIT we skip the fat-LTO base build for cached targets and run the cached main
        # executables directly on this runner. Any target missing from a partial cache that DID
        # exist at BaseSha is built from a detached BaseSha worktree instead of being misclassified
        # as NO_BASELINE.
        $resolvedBase = $BaseSha
        if ([string]::IsNullOrWhiteSpace($resolvedBase)) { $resolvedBase = "origin/$BaseRef" }
        $null = git cat-file -e "$resolvedBase^{commit}" 2>$null
        if ($LASTEXITCODE -ne 0) { $resolvedBase = "origin/$BaseRef" }

        $cacheManifestPath = if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir)) { Join-Path $BaseCacheDir "manifest.json" } else { "" }
        $cachedExeByKey = @{}

        if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir) -and (Test-Path $cacheManifestPath)) {
            $cachedRaw = Get-Content -Raw $cacheManifestPath
            $cachedManifest = if (-not [string]::IsNullOrWhiteSpace($cachedRaw)) { $cachedRaw | ConvertFrom-Json } else { $null }
            $cachedBenchmarks = Get-OptionalProperty $cachedManifest "benchmarks"
            if ($null -ne $cachedBenchmarks) {
                foreach ($prop in $cachedBenchmarks.PSObject.Properties) {
                    $cName = [string](Get-OptionalProperty $prop.Value "crate")
                    $tName = [string](Get-OptionalProperty $prop.Value "target")
                    $relExe = [string](Get-OptionalProperty $prop.Value "exe")
                    if ([string]::IsNullOrWhiteSpace($relExe)) { continue }
                    $absExe = Join-Path $BaseCacheDir $relExe
                    if (Test-Path $absExe) {
                        $baseManifestMap[$prop.Name] = [PSCustomObject]@{
                            crate  = $cName
                            target = $tName
                            exe    = $absExe
                        }
                        $key = "${cName}::${tName}"
                        if (-not $cachedExeByKey.ContainsKey($key)) {
                            $cachedExeByKey[$key] = [PSCustomObject]@{
                                crate  = $cName
                                target = $tName
                                exe    = $absExe
                            }
                        }
                    }
                }
            }
        }

        $ranKeys = New-Object System.Collections.Generic.HashSet[string]
        $missingKeys = New-Object System.Collections.Generic.HashSet[string]
        $missingItems = @()

        if ($cachedExeByKey.Count -gt 0) {
            Write-Host "Shard ${ShardId}: checking main bench cache at '$BaseCacheDir' ($($cachedExeByKey.Count) cached target(s))."
            foreach ($item in $curManifest.executables) {
                $key = "$($item.crate)::$($item.target)"
                if ($cachedExeByKey.ContainsKey($key)) {
                    if ($ranKeys.Add($key)) {
                        $cachedItem = $cachedExeByKey[$key]
                        Write-Host "Running cached main bench on this runner: $($cachedItem.crate) :: $($cachedItem.target)"
                        Invoke-BenchExe -ExePath $cachedItem.exe -Baseline "main" -CriterionHome $criterionDir
                    }
                } elseif ($missingKeys.Add($key)) {
                    $missingItems += $item
                }
            }
        } else {
            foreach ($item in $curManifest.executables) {
                $key = "$($item.crate)::$($item.target)"
                if ($missingKeys.Add($key)) {
                    $missingItems += $item
                }
            }
        }

        $needBuildItems = @()
        $needBuildKeySet = New-Object System.Collections.Generic.HashSet[string]
        $needBuildCrateSet = New-Object System.Collections.Generic.HashSet[string]

        if ($missingItems.Count -gt 0) {
            $baseCatalog = Get-BaseBenchCatalog -CommitRef $resolvedBase
            foreach ($item in $missingItems) {
                $key = "$($item.crate)::$($item.target)"
                if ((-not $baseCatalog.ok) -or $baseCatalog.targets.Contains($key)) {
                    $needBuildItems += $item
                    [void]$needBuildKeySet.Add($key)
                    [void]$needBuildCrateSet.Add([string]$item.crate)
                } else {
                    Write-Host "No baseline executable for '$key' (new crate/target not present at $resolvedBase -> NO_BASELINE)."
                }
            }
        }

        if ($needBuildItems.Count -gt 0) {
            if ($ranKeys.Count -gt 0) {
                $missingList = @($needBuildKeySet) -join ", "
                Write-Host "Shard ${ShardId}: PARTIAL main bench cache hit ($($ranKeys.Count) cached); building $($needBuildItems.Count) missing baseline target(s) from ${resolvedBase}: $missingList"
            } else {
                Write-Host "Shard ${ShardId}: MISS main bench cache; falling back to same-runner base worktree build & run (reusing shared Cargo target for registry deps)."
            }
            $parentDir = Split-Path -Parent $repoRoot
            $baseWorktree = Join-Path $parentDir "base-bench-wt-s$ShardId"
            $baseBinStash = Join-Path $parentDir "base-bench-bins-s$ShardId"
            $prBinStash = Join-Path $parentDir "pr-bench-bins-s$ShardId"
            $sharedTargetDir = Join-Path $repoRoot "target"

            # Stash PR bench executables before building base in the shared Cargo target directory
            # so Cargo reuses all compiled crates.io dependencies without risking overwriting PR binaries.
            if (Test-Path $prBinStash) { Remove-Item -Recurse -Force $prBinStash }
            New-Item -ItemType Directory -Force -Path $prBinStash | Out-Null
            $prStashByAbs = @{}
            $stashedCurExes = @()
            foreach ($item in $curManifest.executables) {
                $ext = [System.IO.Path]::GetExtension($item.exe)
                $stashed = Join-Path $prBinStash "$($item.crate)__$($item.target)$ext"
                Copy-Item -Force $item.exe $stashed
                $prStashByAbs[$item.exe] = $stashed
                $stashedCurExes += [PSCustomObject]@{
                    crate  = $item.crate
                    target = $item.target
                    exe    = $stashed
                }
            }
            $stashedCurBenchmarks = [ordered]@{}
            foreach ($k in $curManifest.benchmarks.Keys) {
                $e = $curManifest.benchmarks[$k]
                $stashedCurBenchmarks[$k] = [PSCustomObject]@{
                    crate  = $e.crate
                    target = $e.target
                    exe    = $prStashByAbs[$e.exe]
                }
            }
            $curManifest = [PSCustomObject]@{
                executables = @($stashedCurExes)
                benchmarks  = $stashedCurBenchmarks
            }
            $curManifest | ConvertTo-Json -Depth 5 | Set-Content -Path $curManifestPath -Encoding UTF8

            if (Test-Path $baseWorktree) {
                git worktree remove --force $baseWorktree 2>$null
                if (Test-Path $baseWorktree) { Remove-Item -Recurse -Force $baseWorktree }
            }
            if (Test-Path $baseBinStash) { Remove-Item -Recurse -Force $baseBinStash }

            $nativeJunction = $null
            try {
                git worktree add --detach $baseWorktree $resolvedBase
                if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

                $srcNative = Join-Path $repoRoot ".native"
                if (Test-Path $srcNative) {
                    $nativeJunction = Join-Path $baseWorktree ".native"
                    if (-not (Test-Path $nativeJunction)) {
                        New-Item -ItemType Junction -Path $nativeJunction -Target $srcNative | Out-Null
                    }
                }

                # Filter missing crate list against crates that exist with [[bench]] in the base commit.
                $baseBenchPkgs = New-Object System.Collections.Generic.HashSet[string]
                foreach ($toml in Get-ChildItem -Path (Join-Path $baseWorktree "crates") -Filter "Cargo.toml" -Depth 1) {
                    $rawToml = Get-Content -Raw $toml.FullName
                    $hasBenchDir = Test-Path (Join-Path $toml.Directory.FullName "benches")
                    if (($rawToml -notmatch '\[\[bench\]\]') -and (-not $hasBenchDir)) { continue }
                    if ($rawToml -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
                        [void]$baseBenchPkgs.Add($Matches[1])
                    }
                }
                $basePkgArgs = @()
                foreach ($pkg in @($needBuildCrateSet | Sort-Object)) {
                    if ($baseBenchPkgs.Contains($pkg)) {
                        $basePkgArgs += "-p"
                        $basePkgArgs += $pkg
                    } else {
                        Write-Host "Skipping new crate '$pkg' in base worktree (not present with [[bench]] at $resolvedBase)."
                    }
                }

                if ($basePkgArgs.Count -gt 0) {
                    Write-Host "Shard $ShardId base scope: $($basePkgArgs -join ' ')"
                    $baseManifest = Build-BenchManifest -CargoPkgArgs $basePkgArgs -WorkDir $baseWorktree -TargetDirOverride $sharedTargetDir
                    New-Item -ItemType Directory -Force -Path $baseBinStash | Out-Null
                    $stashByAbs = @{}
                    foreach ($item in $baseManifest.executables) {
                        $bKey = "$($item.crate)::$($item.target)"
                        if (-not $needBuildKeySet.Contains($bKey)) {
                            continue
                        }
                        Write-Host "Running base bench: $($item.crate) :: $($item.target)"
                        Invoke-BenchExe -ExePath $item.exe -Baseline "main" -CriterionHome $criterionDir
                        $ext = [System.IO.Path]::GetExtension($item.exe)
                        $stashed = Join-Path $baseBinStash "$($item.crate)__$($item.target)$ext"
                        Copy-Item -Force $item.exe $stashed
                        $stashByAbs[$item.exe] = $stashed
                    }
                    foreach ($k in $baseManifest.benchmarks.Keys) {
                        $e = $baseManifest.benchmarks[$k]
                        if ($stashByAbs.ContainsKey($e.exe)) {
                            $baseManifestMap[$k] = [PSCustomObject]@{
                                crate  = $e.crate
                                target = $e.target
                                exe    = $stashByAbs[$e.exe]
                            }
                        }
                    }
                } else {
                    Write-Host "No overlapping benchmarked crates in base commit; skipping base run."
                }
            } finally {
                if ($nativeJunction -and (Test-Path $nativeJunction)) {
                    (Get-Item -Force $nativeJunction).Delete()
                }
                git worktree remove --force $baseWorktree 2>$null
            }
        } elseif ($ranKeys.Count -gt 0) {
            Write-Host "Shard ${ShardId}: FULL main bench cache hit ($($ranKeys.Count) cached target(s); 0 base builds needed)."
        }

        # Run PR benches on THIS same runner.
        foreach ($item in $curManifest.executables) {
            Write-Host "Running PR bench: $($item.crate) :: $($item.target)"
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            Invoke-BenchExe -ExePath $item.exe -Baseline "pr" -CriterionHome $criterionDir
            $sw.Stop()
            if (-not $crateTimesSec.ContainsKey($item.crate)) {
                $crateTimesSec[$item.crate] = 0.0
            }
            $crateTimesSec[$item.crate] = [double]$crateTimesSec[$item.crate] + $sw.Elapsed.TotalSeconds
        }

        $orderedCrateTimes = [ordered]@{}
        foreach ($k in ($crateTimesSec.Keys | Sort-Object)) {
            $orderedCrateTimes[$k] = [Math]::Round([double]$crateTimesSec[$k], 3)
        }
        $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path (Join-Path $OutDir "crate-times.json") -Encoding UTF8

        # Both main and PR ran on THIS runner in Attempt 1. If any bench breaches +10% or a CI ceiling
        # (outside slow-runner), run symmetric alternating interleaved median-of-N-pairs on ONLY breached benches.
        $failedPath = Join-Path $OutDir "failed.json"
        for ($attempt = 1; $attempt -le 2; $attempt++) {
            try {
                & (Join-Path $repoRoot "scripts/compare-benches.ps1") `
                    -CriterionDir $criterionDir `
                    -CurrentBaseline "pr" `
                    -ReferenceBaseline "main" `
                    -MaxRegressionPct $MaxRegressionPct `
                    -CeilingsPath $CeilingsPath `
                    -FailOnCeiling `
                    -RecordMedianJson (Join-Path $OutDir "medians.json") `
                    -OutDir $OutDir `
                    -ManifestPath $curManifestPath `
                    -FailedOutPath $failedPath
                break
            } catch {
                if ($attempt -eq 1 -and (Test-Path $failedPath)) {
                    $failedRaw = Get-Content -Raw $failedPath
                    $failed = if (-not [string]::IsNullOrWhiteSpace($failedRaw)) { @($failedRaw | ConvertFrom-Json) } else { @() }
                    if ($failed.Count -gt 0) {
                        Write-Host "::warning::Shard $ShardId breach on $($failed.Count) bench(es) on same runner; running symmetric interleaved median-of-$RecheckRounds-pairs re-measurement..."
                        Invoke-SymmetricRecheck -FailedEntries $failed -BaseManifestMap $baseManifestMap -CriterionHome $criterionDir -Rounds $RecheckRounds
                        continue
                    }
                }
                throw
            }
        }
    }
} finally {
    if ($baseBinStash -and (Test-Path $baseBinStash)) {
        Remove-Item -Recurse -Force $baseBinStash -ErrorAction SilentlyContinue
    }
    if ($prBinStash -and (Test-Path $prBinStash)) {
        Remove-Item -Recurse -Force $prBinStash -ErrorAction SilentlyContinue
    }
}
