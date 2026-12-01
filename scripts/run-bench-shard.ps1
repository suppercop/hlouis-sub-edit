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
    [string]$StageMainCacheDir = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function Get-OptionalProperty {
    param($Obj, [string]$Name)
    if ($null -eq $Obj) { return $null }
    $prop = $Obj.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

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
        $lines = @(& cargo bench @CargoPkgArgs --bench '*' --no-run --message-format=json)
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
        if ((Get-OptionalProperty $msg "reason") -ne "compiler-artifact") { continue }
        $exeVal = Get-OptionalProperty $msg "executable"
        if ($null -eq $exeVal -or [string]::IsNullOrWhiteSpace([string]$exeVal)) { continue }
        $targetObj = Get-OptionalProperty $msg "target"
        $kinds = @(Get-OptionalProperty $targetObj "kind")
        if (-not ($kinds -contains "bench")) { continue }

        $crateName = Get-CrateNameFromPackageId -PackageId ([string](Get-OptionalProperty $msg "package_id")) -ManifestPath ([string](Get-OptionalProperty $msg "manifest_path"))
        $targetName = [string](Get-OptionalProperty $targetObj "name")
        $exePath = [string]$exeVal
        $executables += [PSCustomObject]@{
            crate  = $crateName
            target = $targetName
            exe    = $exePath
        }

        $listOut = @(& $exePath --bench --list 2>$null)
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

function Invoke-CargoBenchExact {
    param(
        [string]$Crate,
        [string]$Target,
        [string]$Baseline,
        [string]$CriterionHome,
        [string]$ExactId
    )
    $prevHome = $env:CRITERION_HOME
    $env:CRITERION_HOME = $CriterionHome
    try {
        & cargo bench -p $Crate --bench $Target -- --save-baseline $Baseline --exact $ExactId
        if ($LASTEXITCODE -ne 0) {
            throw "cargo bench -p $Crate --bench $Target (baseline=$Baseline, exact='$ExactId') failed with exit code $LASTEXITCODE"
        }
    } finally {
        if ($null -eq $prevHome) {
            Remove-Item Env:CRITERION_HOME -ErrorAction SilentlyContinue
        } else {
            $env:CRITERION_HOME = $prevHome
        }
    }
}

function Invoke-ShardBenches {
    param(
        [object[]]$Executables,
        [string]$Baseline,
        [string]$Label,
        [string]$CriterionHome,
        [string]$CrateTimesOutPath
    )
    $crateTimesSec = @{}
    foreach ($item in $Executables) {
        Write-Host "Running $Label bench: $($item.crate) :: $($item.target)"
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Invoke-BenchExe -ExePath $item.exe -Baseline $Baseline -CriterionHome $CriterionHome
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
    $orderedCrateTimes | ConvertTo-Json -Depth 3 | Set-Content -Path $CrateTimesOutPath -Encoding UTF8
    return $orderedCrateTimes
}

function Copy-CriterionWithoutReports {
    param([string]$SrcDir, [string]$DstDir)
    if (-not (Test-Path $SrcDir)) { return }
    $srcRoot = (Resolve-Path $SrcDir).Path
    foreach ($f in @(Get-ChildItem -Path $SrcDir -Recurse -File)) {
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

Write-Host "Shard $ShardId benchmarking scope: $($pkgArgList -join ' ')"

# 1. Build current (main or PR) bench binaries and record manifest.
$curManifest = Build-BenchManifest -CargoPkgArgs $pkgArgList -WorkDir $repoRoot
$curManifestPath = Join-Path $OutDir "pr-manifest.json"
$curManifest | ConvertTo-Json -Depth 5 | Set-Content -Path $curManifestPath -Encoding UTF8

$baseManifestMap = @{}
$baseBinStash = $null

try {
    if ($IsMain) {
        $orderedCrateTimes = Invoke-ShardBenches `
            -Executables $curManifest.executables `
            -Baseline "main" `
            -Label "main" `
            -CriterionHome $criterionDir `
            -CrateTimesOutPath (Join-Path $OutDir "crate-times.json")

        $failedPath = Join-Path $OutDir "failed.json"
        for ($attempt = 1; $attempt -le 2; $attempt++) {
            if (Test-Path $failedPath) { Remove-Item -Force $failedPath }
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
                    $failed = @((Get-Content -Raw $failedPath | ConvertFrom-Json) | Where-Object { $null -ne $_ })
                    if ($failed.Count -gt 0) {
                        Write-Host "::warning::Shard $ShardId ceiling breach on $($failed.Count) bench(es); retrying ONLY breached benches..."
                        foreach ($fb in $failed) {
                            $exe = [string](Get-OptionalProperty $fb "exe")
                            $id = [string](Get-OptionalProperty $fb "id")
                            $crate = [string](Get-OptionalProperty $fb "crate")
                            $target = [string](Get-OptionalProperty $fb "target")
                            if (-not [string]::IsNullOrWhiteSpace($exe) -and (Test-Path $exe)) {
                                Write-Host "Retrying main bench '$id' via $exe"
                                Invoke-BenchExe -ExePath $exe -Baseline "main" -CriterionHome $criterionDir -ExactId $id
                            } elseif (-not [string]::IsNullOrWhiteSpace($crate) -and -not [string]::IsNullOrWhiteSpace($target)) {
                                Invoke-CargoBenchExact -Crate $crate -Target $target -Baseline "main" -CriterionHome $criterionDir -ExactId $id
                            } else {
                                throw
                            }
                        }
                        continue
                    }
                }
                throw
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
        $resolvedBaseCacheDir = if (-not [string]::IsNullOrWhiteSpace($BaseCacheDir) -and (Test-Path $BaseCacheDir)) {
            (Resolve-Path $BaseCacheDir).Path
        } else {
            ""
        }
        $cacheManifestPath = if ($resolvedBaseCacheDir) { Join-Path $resolvedBaseCacheDir "manifest.json" } else { "" }
        $cacheCriterionDir = if ($resolvedBaseCacheDir) { Join-Path $resolvedBaseCacheDir "criterion" } else { "" }

        if ($resolvedBaseCacheDir -and (Test-Path $cacheManifestPath) -and (Test-Path $cacheCriterionDir)) {
            Write-Host "Shard ${ShardId}: HIT main bench cache at '$resolvedBaseCacheDir' (skipping base worktree build & run)."
            Copy-CriterionWithoutReports -SrcDir $cacheCriterionDir -DstDir $criterionDir
            $cachedManifest = Get-Content -Raw $cacheManifestPath | ConvertFrom-Json
            $cachedBenches = Get-OptionalProperty $cachedManifest "benchmarks"
            if ($null -ne $cachedBenches) {
                foreach ($prop in $cachedBenches.PSObject.Properties) {
                    $relExe = [string](Get-OptionalProperty $prop.Value "exe")
                    $absExe = Join-Path $resolvedBaseCacheDir $relExe
                    $baseManifestMap[$prop.Name] = [PSCustomObject]@{
                        crate  = [string](Get-OptionalProperty $prop.Value "crate")
                        target = [string](Get-OptionalProperty $prop.Value "target")
                        exe    = $absExe
                    }
                }
            }
        } else {
            Write-Host "Shard ${ShardId}: MISS main bench cache; falling back to same-runner base worktree build & run."
            $parentDir = Split-Path -Parent $repoRoot
            $baseWorktree = Join-Path $parentDir "base-bench-wt-s$ShardId"
            $baseTargetDir = Join-Path $parentDir "base-bench-target-s$ShardId"
            $baseBinStash = Join-Path $parentDir "base-bench-bins-s$ShardId"

            $resolvedBase = $BaseSha
            if ([string]::IsNullOrWhiteSpace($resolvedBase)) { $resolvedBase = "origin/$BaseRef" }
            $null = git cat-file -e "$resolvedBase^{commit}" 2>$null
            if ($LASTEXITCODE -ne 0) { $resolvedBase = "origin/$BaseRef" }

            if (Test-Path $baseWorktree) {
                git worktree remove --force $baseWorktree 2>$null
                if (Test-Path $baseWorktree) { Remove-Item -Recurse -Force $baseWorktree }
            }
            if (Test-Path $baseTargetDir) { Remove-Item -Recurse -Force $baseTargetDir }
            if (Test-Path $baseBinStash) { Remove-Item -Recurse -Force $baseBinStash }

            $nativeJunction = $null
            try {
                git worktree add --detach $baseWorktree $resolvedBase
                if ($LASTEXITCODE -ne 0) {
                    throw "git worktree add --detach '$baseWorktree' '$resolvedBase' failed with exit code $LASTEXITCODE"
                }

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
                    $baseCratesDir = Join-Path $baseWorktree "crates"
                    if (Test-Path $baseCratesDir) {
                        foreach ($toml in @(Get-ChildItem -Path $baseCratesDir -Filter "Cargo.toml" -Depth 1)) {
                            $rawToml = Get-Content -Raw $toml.FullName
                            if ($rawToml -notmatch '\[\[bench\]\]') { continue }
                            if ($rawToml -match '(?m)^\s*name\s*=\s*"([^"]+)"') {
                                [void]$baseBenchPkgs.Add($Matches[1])
                            }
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
                    $baseManifest = Build-BenchManifest -CargoPkgArgs $basePkgArgs -WorkDir $baseWorktree -TargetDirOverride $baseTargetDir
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
                if (Test-Path $baseTargetDir) {
                    Remove-Item -Recurse -Force $baseTargetDir -ErrorAction SilentlyContinue
                }
            }
        }

        # Run PR benches.
        [void](Invoke-ShardBenches `
            -Executables $curManifest.executables `
            -Baseline "pr" `
            -Label "PR" `
            -CriterionHome $criterionDir `
            -CrateTimesOutPath (Join-Path $OutDir "crate-times.json"))

        # Compare and retry ONLY breached benches on both base & PR exes on this exact runner.
        $failedPath = Join-Path $OutDir "failed.json"
        for ($attempt = 1; $attempt -le 2; $attempt++) {
            if (Test-Path $failedPath) { Remove-Item -Force $failedPath }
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
                    $failed = @((Get-Content -Raw $failedPath | ConvertFrom-Json) | Where-Object { $null -ne $_ })
                    if ($failed.Count -gt 0) {
                        Write-Host "::warning::Shard $ShardId breach on $($failed.Count) bench(es); re-measuring ONLY those benches on both base and PR binaries on this runner..."
                        foreach ($fb in $failed) {
                            $id = [string](Get-OptionalProperty $fb "id")
                            $relName = [string](Get-OptionalProperty $fb "relName")
                            $baseEntry = $null
                            if ($baseManifestMap.ContainsKey($id)) {
                                $baseEntry = $baseManifestMap[$id]
                            } elseif (-not [string]::IsNullOrWhiteSpace($relName) -and $baseManifestMap.ContainsKey($relName)) {
                                $baseEntry = $baseManifestMap[$relName]
                            }
                            # Re-measure base on the exact same runner if base exe exists.
                            if ($null -ne $baseEntry) {
                                $baseExe = [string]$baseEntry.exe
                                if (-not [string]::IsNullOrWhiteSpace($baseExe) -and (Test-Path $baseExe)) {
                                    Write-Host "Retrying base bench '$id' via $baseExe"
                                    Invoke-BenchExe -ExePath $baseExe -Baseline "main" -CriterionHome $criterionDir -ExactId $id
                                }
                            }
                            # Re-measure PR right after base on the exact same runner.
                            $prExe = [string](Get-OptionalProperty $fb "exe")
                            $crate = [string](Get-OptionalProperty $fb "crate")
                            $target = [string](Get-OptionalProperty $fb "target")
                            if (-not [string]::IsNullOrWhiteSpace($prExe) -and (Test-Path $prExe)) {
                                Write-Host "Retrying PR bench '$id' via $prExe"
                                Invoke-BenchExe -ExePath $prExe -Baseline "pr" -CriterionHome $criterionDir -ExactId $id
                            } elseif (-not [string]::IsNullOrWhiteSpace($crate) -and -not [string]::IsNullOrWhiteSpace($target)) {
                                Invoke-CargoBenchExact -Crate $crate -Target $target -Baseline "pr" -CriterionHome $criterionDir -ExactId $id
                            } else {
                                throw
                            }
                        }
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
}
