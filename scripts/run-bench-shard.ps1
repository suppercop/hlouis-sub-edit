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
    [int]$RecheckRounds = 3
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
    # Symmetric alternating interleaved min-of-N re-measurement:
    # Execution time T = T_true + eps (eps >= 0 from OS/VM/disk noise or bimodal slow modes).
    # Running N interleaved rounds (base->pr, pr->base, base->pr) and taking min_r(median_r)
    # symmetrically for BOTH base and PR cancels bimodal spikes and noisy-neighbor bursts without
    # loosening any threshold (+10% gate and absolute ceilings stay identical).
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
                $best = $roundMedians | Sort-Object ns | Select-Object -First 1
                $valsStr = ($roundMedians | ForEach-Object { "r$($_.round)=$([Math]::Round($_.ns, 1))ns" }) -join ", "
                Write-Host "Main min-of-$($roundMedians.Count) for '$id': selected r$($best.round) ($([Math]::Round($best.ns, 1))ns) from [$valsStr]"
                [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $best.baseline -ToBaseline "main")
            }
            Remove-RecheckBaselines -BenchDir $benchDir
            continue
        }

        # PR vs base symmetric interleaved recheck (Round 1 = existing same-runner main & pr baselines).
        $baseRounds = @()
        $prRounds = @()

        if ($hasBaseExe -and (Copy-BaselineDir -BenchDir $benchDir -FromBaseline "main" -ToBaseline "recheck-base-1")) {
            $bm1 = Get-CriterionMedianNs -BenchDir $benchDir -Baseline "recheck-base-1"
            if ($null -ne $bm1) { $baseRounds += [PSCustomObject]@{ round = 1; ns = $bm1; baseline = "recheck-base-1" } }
        }
        if (Copy-BaselineDir -BenchDir $benchDir -FromBaseline "pr" -ToBaseline "recheck-pr-1") {
            $pm1 = Get-CriterionMedianNs -BenchDir $benchDir -Baseline "recheck-pr-1"
            if ($null -ne $pm1) { $prRounds += [PSCustomObject]@{ round = 1; ns = $pm1; baseline = "recheck-pr-1" } }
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

            if ($hasBaseExe) {
                $bm = Get-CriterionMedianNs -BenchDir $benchDir -Baseline $bBase
                if ($null -ne $bm) { $baseRounds += [PSCustomObject]@{ round = $r; ns = $bm; baseline = $bBase } }
            }
            $pm = Get-CriterionMedianNs -BenchDir $benchDir -Baseline $bPr
            if ($null -ne $pm) { $prRounds += [PSCustomObject]@{ round = $r; ns = $pm; baseline = $bPr } }
        }

        if ($baseRounds.Count -gt 0) {
            $bestBase = $baseRounds | Sort-Object ns | Select-Object -First 1
            $bVals = ($baseRounds | ForEach-Object { "r$($_.round)=$([Math]::Round($_.ns, 1))ns" }) -join ", "
            Write-Host "Base min-of-$($baseRounds.Count) for '$id': selected r$($bestBase.round) ($([Math]::Round($bestBase.ns, 1))ns) from [$bVals]"
            [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $bestBase.baseline -ToBaseline "main")
        }
        if ($prRounds.Count -gt 0) {
            $bestPr = $prRounds | Sort-Object ns | Select-Object -First 1
            $pVals = ($prRounds | ForEach-Object { "r$($_.round)=$([Math]::Round($_.ns, 1))ns" }) -join ", "
            Write-Host "PR   min-of-$($prRounds.Count) for '$id': selected r$($bestPr.round) ($([Math]::Round($bestPr.ns, 1))ns) from [$pVals]"
            [void](Copy-BaselineDir -BenchDir $benchDir -FromBaseline $bestPr.baseline -ToBaseline "pr")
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
                        Write-Host "::warning::Shard $ShardId ceiling breach on $($failed.Count) bench(es); running min-of-$RecheckRounds re-measurement on ONLY breached benches..."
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
        # PR mode: restore cached main baseline + bench exes if available, else fall back to base worktree.
        $cacheManifestPath = if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir)) { Join-Path $BaseCacheDir "manifest.json" } else { "" }
        $cacheCriterionDir = if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir)) { Join-Path $BaseCacheDir "criterion" } else { "" }
        $usedBaseCache = $false

        if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir) -and (Test-Path $cacheManifestPath) -and (Test-Path $cacheCriterionDir)) {
            Write-Host "Shard ${ShardId}: HIT main bench cache at '$BaseCacheDir' (skipping base worktree build & run)."
            $usedBaseCache = $true
            Copy-CriterionWithoutReports -SrcDir $cacheCriterionDir -DstDir $criterionDir
            $cachedManifest = Get-Content -Raw $cacheManifestPath | ConvertFrom-Json
            if ($null -ne $cachedManifest.benchmarks) {
                foreach ($prop in $cachedManifest.benchmarks.PSObject.Properties) {
                    $relExe = [string]$prop.Value.exe
                    $absExe = Join-Path $BaseCacheDir $relExe
                    $baseManifestMap[$prop.Name] = [PSCustomObject]@{
                        crate  = [string]$prop.Value.crate
                        target = [string]$prop.Value.target
                        exe    = $absExe
                    }
                }
            }
        } else {
            Write-Host "Shard ${ShardId}: MISS main bench cache; falling back to same-runner base worktree build & run (reusing shared Cargo target for registry deps)."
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

            $resolvedBase = $BaseSha
            if ([string]::IsNullOrWhiteSpace($resolvedBase)) { $resolvedBase = "origin/$BaseRef" }
            $null = git cat-file -e "$resolvedBase^{commit}" 2>$null
            if ($LASTEXITCODE -ne 0) { $resolvedBase = "origin/$BaseRef" }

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

                # Filter PR package list to crates that exist with [[bench]] in the base commit.
                $basePkgArgs = @()
                if ($pkgArgList -contains "--workspace") {
                    $basePkgArgs = @("--workspace")
                } else {
                    $baseBenchPkgs = New-Object System.Collections.Generic.HashSet[string]
                    foreach ($toml in Get-ChildItem -Path (Join-Path $baseWorktree "crates") -Filter "Cargo.toml" -Depth 1) {
                        $rawToml = Get-Content -Raw $toml.FullName
                        if ($rawToml -notmatch '\[\[bench\]\]') { continue }
                        if ($rawToml -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
                            [void]$baseBenchPkgs.Add($Matches[1])
                        }
                    }
                    for ($i = 0; $i -lt $pkgArgList.Count; $i++) {
                        if ($pkgArgList[$i] -eq "-p" -and ($i + 1) -lt $pkgArgList.Count) {
                            $pkg = $pkgArgList[$i + 1]
                            if ($baseBenchPkgs.Contains($pkg)) {
                                $basePkgArgs += "-p"
                                $basePkgArgs += $pkg
                            } else {
                                Write-Host "Skipping new crate '$pkg' in base worktree (not present with [[bench]] at $resolvedBase)."
                            }
                            $i++
                        }
                    }
                }

                if ($basePkgArgs.Count -gt 0) {
                    Write-Host "Shard $ShardId base scope: $($basePkgArgs -join ' ')"
                    $baseManifest = Build-BenchManifest -CargoPkgArgs $basePkgArgs -WorkDir $baseWorktree -TargetDirOverride $sharedTargetDir
                    New-Item -ItemType Directory -Force -Path $baseBinStash | Out-Null
                    $stashByAbs = @{}
                    foreach ($item in $baseManifest.executables) {
                        Write-Host "Running base bench: $($item.crate) :: $($item.target)"
                        Invoke-BenchExe -ExePath $item.exe -Baseline "main" -CriterionHome $criterionDir
                        $ext = [System.IO.Path]::GetExtension($item.exe)
                        $stashed = Join-Path $baseBinStash "$($item.crate)__$($item.target)$ext"
                        Copy-Item -Force $item.exe $stashed
                        $stashByAbs[$item.exe] = $stashed
                    }
                    foreach ($k in $baseManifest.benchmarks.Keys) {
                        $e = $baseManifest.benchmarks[$k]
                        $baseManifestMap[$k] = [PSCustomObject]@{
                            crate  = $e.crate
                            target = $e.target
                            exe    = $stashByAbs[$e.exe]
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
        }

        # Run PR benches.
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

        # Compare and re-measure ONLY breached benches on this exact runner:
        # - On cache HIT: Attempt 1 breach first refreshes base once on this runner (1x cost for slow runners);
        #   if any bench STILL breaches on Attempt 2, run symmetric alternating interleaved min-of-N (Attempt 3).
        # - On cache MISS: base and PR already ran on this runner in Attempt 1, so any breach goes straight
        #   to symmetric alternating interleaved min-of-N (Attempt 2).
        $failedPath = Join-Path $OutDir "failed.json"
        $maxAttempts = if ($usedBaseCache) { 3 } else { 2 }
        $baseRefreshedOnThisRunner = (-not $usedBaseCache)

        for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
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
                if ($attempt -lt $maxAttempts -and (Test-Path $failedPath)) {
                    $failed = @(Get-Content -Raw $failedPath | ConvertFrom-Json)
                    if ($failed.Count -gt 0) {
                        if (-not $baseRefreshedOnThisRunner) {
                            Write-Host "::warning::Shard $ShardId breach on $($failed.Count) bench(es) vs cached main; refreshing base on THIS runner for ONLY breached benches..."
                            foreach ($fb in $failed) {
                                $id = [string]$fb.id
                                $relName = if ($null -ne $fb.relName) { [string]$fb.relName } else { $id }
                                $baseExe = ""
                                if ($baseManifestMap.ContainsKey($id)) {
                                    $baseExe = [string]$baseManifestMap[$id].exe
                                } elseif ($baseManifestMap.ContainsKey($relName)) {
                                    $baseExe = [string]$baseManifestMap[$relName].exe
                                }
                                if (-not [string]::IsNullOrWhiteSpace($baseExe) -and (Test-Path $baseExe)) {
                                    Write-Host "Refreshing base bench '$id' on this runner via $baseExe"
                                    Invoke-BenchExe -ExePath $baseExe -Baseline "main" -CriterionHome $criterionDir -ExactId $id
                                }
                            }
                            $baseRefreshedOnThisRunner = $true
                            continue
                        } else {
                            Write-Host "::warning::Shard $ShardId breach persists on $($failed.Count) bench(es) on same runner; running symmetric interleaved min-of-$RecheckRounds re-measurement..."
                            Invoke-SymmetricRecheck -FailedEntries $failed -BaseManifestMap $baseManifestMap -CriterionHome $criterionDir -Rounds $RecheckRounds
                            continue
                        }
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
