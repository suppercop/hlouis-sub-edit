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
. (Join-Path $PSScriptRoot "bench-baseline-parity.ps1")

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
    $packages = New-Object System.Collections.Generic.HashSet[string]
    $targets = New-Object System.Collections.Generic.HashSet[string]
    $files = @(git ls-tree -r --name-only $CommitRef -- "crates" 2>$null)
    if ($LASTEXITCODE -ne 0) { throw "Could not read benchmark package catalog at $CommitRef" }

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
        [void]$packages.Add($crateName)

        foreach ($tKey in @(Get-BenchTargetsFromToml -RawToml $rawToml)) {
            [void]$targets.Add($tKey)
        }
        $autoDisabled = ($rawToml -match '(?m)^\s*autobenches\s*=\s*false\b')
        if (-not $autoDisabled -and $autoBenchFilesByDir.ContainsKey($dirName)) {
            foreach ($stem in @($autoBenchFilesByDir[$dirName])) {
                [void]$targets.Add("${crateName}::${stem}")
            }
        }
    }
    return [PSCustomObject]@{ packages = $packages; targets = $targets }
}

function Build-BenchManifest {
    param(
        [string[]]$CargoPkgArgs,
        [string]$WorkDir,
        [string]$TargetDirOverride = ""
    )
    $prevTarget = $env:CARGO_TARGET_DIR
    # Cargo loads configuration from CWD. Point it at the exact baseline
    # manifest without taking a sibling worktree's Cargo flags/config.
    Push-Location $repoRoot
    try {
        if (-not [string]::IsNullOrWhiteSpace($TargetDirOverride)) {
            $env:CARGO_TARGET_DIR = $TargetDirOverride
        }
        $manifestPath = Join-Path $WorkDir "Cargo.toml"
        $lines = & cargo bench --manifest-path $manifestPath @CargoPkgArgs --locked --bench '*' --no-run --message-format=json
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
            throw "Cannot re-measure '$id': the exact PR executable is missing. Refusing to rebuild only one crate with a different feature context."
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
# Keep the active CI toolchain pinned for both source worktrees.
$activeToolchain = @(rustup show active-toolchain)
if ($LASTEXITCODE -ne 0 -or $activeToolchain.Count -eq 0) { throw "Could not resolve pinned benchmark toolchain." }
$toolchain = ($activeToolchain[0] -split '\s+')[0]
if ($toolchain -notmatch '\A[A-Za-z0-9_.-]+\z') { throw "Unexpected active benchmark toolchain '$toolchain'." }
$env:RUSTUP_TOOLCHAIN = $toolchain
$currentCommit = git rev-parse --verify HEAD
if ($LASTEXITCODE -ne 0) { throw "Could not identify the benchmark source commit." }
$currentLock = git rev-parse --verify "HEAD:Cargo.lock"
if ($LASTEXITCODE -ne 0) { throw "The benchmark source has no committed Cargo.lock." }
$contextHash = Get-BenchContextHash -PackageArgs $pkgArgList -WorkDir $repoRoot
Write-Host "Benchmark recipe commit=$currentCommit lock=$currentLock toolchain=$toolchain context=$contextHash"

# 1. Build current (main or PR) bench binaries and record manifest.
$curManifest = Build-BenchManifest -CargoPkgArgs $pkgArgList -WorkDir $repoRoot
$curManifestPath = Join-Path $OutDir "pr-manifest.json"
$curManifest | ConvertTo-Json -Depth 5 | Set-Content -Path $curManifestPath -Encoding UTF8

$baseManifestMap = @{}
$baseScratch = $null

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
            $exeShaByAbs = @{}
            foreach ($item in $curManifest.executables) {
                $ext = [System.IO.Path]::GetExtension($item.exe)
                $safeName = "$($item.crate)__$($item.target)$ext"
                $dstExe = Join-Path $stageBin $safeName
                Copy-Item -Force $item.exe $dstExe
                $exeRelByAbs[$item.exe] = "bin/$safeName"
                $exeShaByAbs[$item.exe] = (Get-FileHash -LiteralPath $dstExe -Algorithm SHA256).Hash
            }
            foreach ($prop in $curManifest.benchmarks.Keys) {
                $entry = $curManifest.benchmarks[$prop]
                $stagedBenchmarks[$prop] = [PSCustomObject]@{
                    crate  = $entry.crate
                    target = $entry.target
                    exe    = $exeRelByAbs[$entry.exe]
                    provenance = [PSCustomObject]@{
                        schema      = 1
                        commit      = $currentCommit
                        lockBlob    = $currentLock
                        contextHash = $contextHash
                        exeSha256   = $exeShaByAbs[$entry.exe]
                        toolchain   = $toolchain
                        packages    = $pkgArgList
                    }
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
        # Measure both revisions on this runner. Only trust a cached binary
        # if the exact merge base, lock, build recipe and executable hash match.
        $baseSpec = if ($BaseSha) { $BaseSha } else { "origin/$BaseRef" }
        $resolvedBase = git rev-parse --verify "$baseSpec^{commit}" 2>$null
        if ($LASTEXITCODE -ne 0 -or !$resolvedBase) { throw "Benchmark base '$baseSpec' is unavailable." }
        $baselineLock = git rev-parse --verify "$($resolvedBase):Cargo.lock" 2>$null
        if ($LASTEXITCODE -ne 0 -or !$baselineLock) { throw "The exact benchmark base has no committed Cargo.lock." }
        $baseCatalog = Get-BaseBenchCatalog -CommitRef $resolvedBase
        $eligibleKeys = @{}
        foreach ($item in $curManifest.executables) { $eligibleKeys["$($item.crate)::$($item.target)"] = $true }

        $cacheManifestPath = if ($BaseCacheDir) { Join-Path $BaseCacheDir "manifest.json" } else { "" }
        $cachedExeByKey = @{}
        if ($cacheManifestPath -and (Test-Path -LiteralPath $cacheManifestPath -PathType Leaf)) {
            try { $cachedManifest = Get-Content -Raw -LiteralPath $cacheManifestPath | ConvertFrom-Json }
            catch { $cachedManifest = $null; Write-Host "Reject unreadable benchmark cache manifest; rebuild baseline." }
            $cachedBenchmarks = Get-BenchProperty $cachedManifest "benchmarks"
            $entriesByKey = @{}
            $deniedKeys = @{}
            $validatedExeHashes = @{}
            if ($currentLock -ne $baselineLock) {
                Write-Host "Cache rejected: PR and base Cargo.lock differ; measure each revision from its own locked source."
            } elseif ($null -ne $cachedBenchmarks) {
                foreach ($prop in $cachedBenchmarks.PSObject.Properties) {
                    $cName = [string](Get-BenchProperty $prop.Value "crate")
                    $tName = [string](Get-BenchProperty $prop.Value "target")
                    $key = "$($cName)::$($tName)"
                    if (!$eligibleKeys.ContainsKey($key) -or !$baseCatalog.targets.Contains($key) -or $deniedKeys.ContainsKey($key)) { continue }
                    $meta = Get-BenchProperty $prop.Value "provenance"
                    $relExe = [string](Get-BenchProperty $prop.Value "exe")
                    $path = Get-BenchCacheExecutable $BaseCacheDir $relExe
                    $signature = "$path|$([string](Get-BenchProperty $meta 'schema'))|$([string](Get-BenchProperty $meta 'commit'))|$([string](Get-BenchProperty $meta 'lockBlob'))|$([string](Get-BenchProperty $meta 'contextHash'))|$([string](Get-BenchProperty $meta 'exeSha256'))"
                    if (!$path) {
                        $reason = "missing or unsafe executable path"
                    } elseif (!$validatedExeHashes.ContainsKey($signature)) {
                        $reason = Get-BenchCacheRejectionReason -Metadata $meta -ExpectedCommit $resolvedBase -ExpectedLockBlob $baselineLock -ExpectedContextHash $contextHash -ExecutablePath $path
                        $validatedExeHashes[$signature] = $reason
                    } else { $reason = $validatedExeHashes[$signature] }
                    if ($reason -or ($cachedExeByKey.ContainsKey($key) -and $cachedExeByKey[$key].exe -cne $path)) {
                        if (!$reason) { $reason = "inconsistent paths for the same cached target" }
                        Write-Host "Reject cached main target '$key': $reason; rebuild baseline."
                        $deniedKeys[$key] = $true
                        $cachedExeByKey.Remove($key)
                        $entriesByKey.Remove($key)
                        continue
                    }
                    $cached = [PSCustomObject]@{ crate = $cName; target = $tName; exe = $path }
                    $cachedExeByKey[$key] = $cached
                    if (!$entriesByKey.ContainsKey($key)) { $entriesByKey[$key] = @{} }
                    $entriesByKey[$key][$prop.Name] = $cached
                }
                foreach ($key in $entriesByKey.Keys) {
                    foreach ($name in $entriesByKey[$key].Keys) {
                        $baseManifestMap[$name] = $entriesByKey[$key][$name]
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
        if ($missingItems.Count -gt 0) {
            foreach ($item in $missingItems) {
                $key = "$($item.crate)::$($item.target)"
                if ($baseCatalog.targets.Contains($key)) {
                    $needBuildItems += $item
                    [void]$needBuildKeySet.Add($key)
                } else {
                    Write-Host "No baseline executable for '$key' (new crate/target not present at $resolvedBase -> NO_BASELINE)."
                }
            }
        }

        if ($needBuildItems.Count -gt 0) {
            Write-Host "Shard $ShardId building $($needBuildItems.Count) baseline target(s) on this runner from $resolvedBase."
            $parentDir = Split-Path -Parent $repoRoot
            $unique = [guid]::NewGuid().ToString("N").Substring(0, 12)
            $baseScratch = Join-Path $parentDir "base-bench-s$ShardId-$unique"
            New-Item -ItemType Directory -Path $baseScratch | Out-Null
            $baseScratch = (Resolve-Path -LiteralPath $baseScratch).ProviderPath
            if ([IO.Path]::GetDirectoryName($baseScratch) -ne $parentDir) { throw "Unexpected baseline scratch directory." }
            $baseWorktree = Join-Path $baseScratch "wt"
            $baseTarget = Join-Path $baseScratch "target"
            $nativeJunction = $null
            try {
                git worktree add --detach $baseWorktree $resolvedBase
                if ($LASTEXITCODE -ne 0) { throw "Could not check out exact baseline $resolvedBase." }
                if ((Get-BenchProfileHash (Join-Path $baseWorktree "Cargo.toml")) -ne (Get-BenchProfileHash (Join-Path $repoRoot "Cargo.toml"))) {
                    throw "Main and PR workspace benchmark profile definitions differ; refusing to report a mismatched comparison."
                }
                $srcNative = Join-Path $repoRoot ".native"
                if (Test-Path -LiteralPath $srcNative) {
                    $nativeJunction = Join-Path $baseWorktree ".native"
                    New-Item -ItemType Junction -Path $nativeJunction -Target $srcNative | Out-Null
                }

                # Even a partial cache miss must build with the WHOLE ordered
                # group, including cached targets' packages, for feature parity.
                $basePkgArgs = @(Select-BenchBaselinePackageArgs $pkgArgList $baseCatalog.packages)
                if ($basePkgArgs.Count -eq 0) { throw "No baseline package arguments for required benchmark targets." }
                Write-Host "Shard $ShardId base scope: $($basePkgArgs -join ' ')"
                # Registry source caches remain shared but workspace build
                # artifacts stay separated by source revision.
                $baseManifest = Build-BenchManifest -CargoPkgArgs $basePkgArgs -WorkDir $baseWorktree -TargetDirOverride $baseTarget
                $baseExecutables = @{}
                foreach ($item in $baseManifest.executables) {
                    $key = "$($item.crate)::$($item.target)"
                    if (!$needBuildKeySet.Contains($key)) { continue }
                    Write-Host "Running rebuilt main bench: $($item.crate) :: $($item.target)"
                    Invoke-BenchExe -ExePath $item.exe -Baseline "main" -CriterionHome $criterionDir
                    $baseExecutables[$item.exe] = $true
                }
                foreach ($k in $baseManifest.benchmarks.Keys) {
                    $e = $baseManifest.benchmarks[$k]
                    if ($baseExecutables.ContainsKey($e.exe)) { $baseManifestMap[$k] = $e }
                }
            } finally {
                if ($nativeJunction -and (Test-Path -LiteralPath $nativeJunction)) {
                    $link = Get-Item -LiteralPath $nativeJunction -Force
                    if ($link.LinkType -ne "Junction" -or $link.Target -ne $srcNative) { throw "Refusing to remove an unexpected native path." }
                    [IO.Directory]::Delete($link.FullName, $false)
                }
                if (Test-Path -LiteralPath $baseWorktree) {
                    git worktree remove --force $baseWorktree
                    if ($LASTEXITCODE -ne 0) { throw "Could not remove the baseline worktree." }
                }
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
        $baseManifestPath = Join-Path $OutDir "main-manifest.json"
        [PSCustomObject]@{ benchmarks = $baseManifestMap } | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $baseManifestPath -Encoding UTF8
        $failedPath = Join-Path $OutDir "failed.json"
        for ($attempt = 1; $attempt -le 2; $attempt++) {
            try {
                $comparison = @{
                    CriterionDir = $criterionDir
                    CurrentBaseline = "pr"
                    ReferenceBaseline = "main"
                    MaxRegressionPct = $MaxRegressionPct
                    CeilingsPath = $CeilingsPath
                    FailOnCeiling = $true
                    RecordMedianJson = (Join-Path $OutDir "medians.json")
                    OutDir = $OutDir
                    ManifestPath = $curManifestPath
                    ReferenceManifestPath = $baseManifestPath
                    FailedOutPath = $failedPath
                    SuppressIdenticalCodeRegression = ($attempt -eq 2)
                }
                & (Join-Path $repoRoot "scripts/compare-benches.ps1") @comparison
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
    if ($baseScratch -and (Test-Path -LiteralPath $baseScratch -PathType Container)) {
        $scratch = Get-Item -LiteralPath $baseScratch -Force
        if ($scratch.FullName -ne $baseScratch -or $scratch.Parent.FullName -ne (Split-Path -Parent $repoRoot) -or
            $scratch.Name -notmatch ("\Abase-bench-s" + $ShardId + "-[0-9a-f]{12}\z") -or
            ($scratch.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            (Test-Path -LiteralPath (Join-Path $baseScratch "wt")) -or
            @(Get-ChildItem -LiteralPath $baseScratch -Force -Recurse -Attributes ReparsePoint).Count -gt 0) {
            throw "Refusing to remove unexpected baseline scratch paths."
        }
        Remove-Item -LiteralPath $baseScratch -Recurse -Force
    }
}
