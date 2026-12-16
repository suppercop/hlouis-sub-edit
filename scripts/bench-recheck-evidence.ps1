# Public CI evidence: only the exact EXEs actually used in matched remeasurement.
# No downloads, discovery scans, fixtures, symbols, DLLs, or raw build inputs.

function Get-RecheckPublicLabel([string]$Value, [switch]$Benchmark) {
    $pattern = if ($Benchmark) { '\A[A-Za-z0-9_.+][A-Za-z0-9_./: +?=\[\]-]{0,179}\z' } else { '\A[A-Za-z0-9_][A-Za-z0-9_.+-]{0,119}\z' }
    if ($Value -notmatch $pattern -or $Value -match '\A[A-Za-z]:|(?:\A|/)\.\.(?:/|\z)') {
        throw "Evidence includes a non-public label."
    }
    return $Value
}

function Get-RecheckPublicBuild($Entry) {
    if (!$Entry) { throw "No measured build manifest entry." }
    $build = Get-BenchProperty $Entry "build"
    $recipe = [string](Get-BenchProperty $build "recipeSha")
    $fresh = Get-BenchProperty $build "cargoFresh"
    $cacheRole = [string](Get-BenchProperty $build "targetCache")
    if ($recipe -notmatch '\A[0-9a-fA-F]{64}\z' -or $fresh -isnot [bool] -or
        $cacheRole -cnotin @("runner-workspace", "isolated-base")) { throw "Measured build provenance is incomplete." }
    $features = @(Get-BenchProperty $build "features" | ForEach-Object { Get-RecheckPublicLabel ([string]$_) } | Sort-Object)
    $profile = Get-BenchProperty $build "profile"
    if ($null -eq $profile) { throw "Measured Cargo profile is absent." }
    return [ordered]@{
        crate = Get-RecheckPublicLabel ([string](Get-BenchProperty $Entry "crate"))
        target = Get-RecheckPublicLabel ([string](Get-BenchProperty $Entry "target"))
        targetCache = $cacheRole
        cargoFresh = $fresh
        recipeSha = $recipe
        profileSha = Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes(($profile | ConvertTo-Json -Depth 5 -Compress)))
        features = $features
    }
}

function Get-RecheckMeasuredExe([string]$Path, [string]$Target, $Entry, [string]$ExpectedRole) {
    $comparison = if ($IsWindows) { [StringComparison]::OrdinalIgnoreCase } else { [StringComparison]::Ordinal }
    $declared = [string](Get-BenchProperty $Entry "exe")
    if (!$declared -or !$Path -or ![IO.Path]::IsPathFullyQualified($Path) -or ![IO.Path]::IsPathFullyQualified($declared) -or
        ![IO.Path]::GetFullPath($declared).Equals([IO.Path]::GetFullPath($Path), $comparison)) {
        throw "Measured executable differs from its Cargo manifest."
    }
    Assert-BenchArtifactInFreshTarget -ExePath $Path -TargetDir $Target
    $exe = Get-Item -LiteralPath $Path -Force
    if ($exe.Extension -ine ".exe" -or $exe.Length -lt 512 -or $exe.Length -gt 128MB) {
        throw "Measured file is not an eligible benchmark EXE."
    }
    # Check the Windows executable envelope only. The forensic artifact is
    # especially useful when the stricter equivalence parser refused to compare.
    $f = [IO.File]::OpenRead($exe.FullName)
    try {
        $reader = [IO.BinaryReader]::new($f)
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Missing DOS header." }
        $f.Position = 0x3c
        $pe = $reader.ReadInt32()
        if ($pe -lt 64 -or $pe + 24 -gt $f.Length) { throw "Invalid PE boundary." }
        $f.Position = $pe
        if ($reader.ReadUInt32() -ne 0x00004550 -or $reader.ReadUInt16() -ne 0x8664) { throw "Not a Windows x64 benchmark EXE." }
        $f.Position = $pe + 22
        if ($reader.ReadUInt16() -band 0x2000) { throw "A DLL is not an eligible benchmark EXE." }
    } finally { $f.Dispose() }
    $build = Get-RecheckPublicBuild $Entry
    if ($build.targetCache -cne $ExpectedRole) { throw "Incorrect measured target role." }
    return [PSCustomObject]@{
        path = $exe.FullName
        length = $exe.Length
        sha = (Get-FileHash -LiteralPath $exe.FullName -Algorithm SHA256).Hash
        build = $build
    }
}

function Get-RecheckStageDirectory([string]$Parent, [string]$Child, [switch]$Create) {
    # Each literal child is validated separately; never traverse a junction.
    if ($Child -notmatch '\A[A-Za-z0-9][A-Za-z0-9-]{0,80}\z') { throw "Unexpected evidence directory name." }
    $path = Join-Path $Parent $Child
    if ($Create -and !(Test-Path -LiteralPath $path)) { New-Item -ItemType Directory -Path $path | Out-Null }
    $dir = Get-Item -LiteralPath $path -Force
    if (!$dir.PSIsContainer -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        $dir.Parent.FullName -ne $Parent -or $dir.Name -ne $Child) { throw "Unsafe evidence directory." }
    return $dir.FullName
}

function Save-BenchRecheckEvidence {
    param([string]$RepoRoot, [int]$ShardId, [object[]]$Pairs, [string]$PrTarget, [string]$BaseTarget,
          [string]$PrCommit, [string]$BaseCommit, [string]$PrLock, [string]$BaseLock, [string]$Toolchain)

    if (!$Pairs.Count) { return }
    if ($ShardId -lt 1 -or $ShardId -gt 100) { throw "Invalid evidence shard." }
    foreach ($sha in @($PrCommit, $BaseCommit, $PrLock, $BaseLock)) {
        if ($sha -notmatch '\A[0-9a-f]{40}\z') { throw "Invalid public build provenance." }
    }
    $safeToolchain = Get-RecheckPublicLabel $Toolchain
    $root = Get-Item -LiteralPath $RepoRoot -Force
    if (!$root.PSIsContainer -or ($root.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Invalid runner workspace." }
    $validated = @{}
    $binaries = @{}
    $pairMap = [ordered]@{}
    $totalBytes = 0L
    foreach ($row in $Pairs) {
        $bench = Get-RecheckPublicLabel $row.id -Benchmark
        $prKey = "pr|$($row.prExe)"
        $baseKey = "base|$($row.baseExe)"
        # Always compare actual remeasure paths to the corresponding manifest,
        # even when a previously validated target is shared by several benches.
        foreach ($match in @(@($row.prExe, $row.prEntry), @($row.baseExe, $row.baseEntry))) {
            if ([string]$match[0] -cne [string](Get-BenchProperty $match[1] "exe")) {
                throw "Benchmark evidence path does not match its measured manifest."
            }
        }
        if (!$validated.ContainsKey($prKey)) { $validated[$prKey] = Get-RecheckMeasuredExe $row.prExe $PrTarget $row.prEntry "runner-workspace" }
        if (!$validated.ContainsKey($baseKey)) { $validated[$baseKey] = Get-RecheckMeasuredExe $row.baseExe $BaseTarget $row.baseEntry "isolated-base" }
        $a = $validated[$prKey]
        $b = $validated[$baseKey]
        if ($a.build.crate -cne $b.build.crate -or $a.build.target -cne $b.build.target) {
            throw "PR/base Cargo targets are not the same benchmark target."
        }
        foreach ($binary in @($a, $b)) {
            if (!$binaries.ContainsKey($binary.sha)) {
                $binaries[$binary.sha] = $binary
                $totalBytes += $binary.length
            }
        }
        if ($totalBytes -gt 256MB) { throw "Diagnostic artifact exceeds its byte limit." }
        $pairId = "$($a.sha)-$($b.sha)"
        if (!$pairMap.Contains($pairId)) {
            $pairMap[$pairId] = [ordered]@{
                pr = [ordered]@{ file = "bin/$($a.sha).exe"; sha256 = $a.sha; build = $a.build }
                base = [ordered]@{ file = "bin/$($b.sha).exe"; sha256 = $b.sha; build = $b.build }
                benchmarks = [System.Collections.Generic.List[string]]::new()
            }
        }
        if (!$pairMap[$pairId].benchmarks.Contains($bench)) { $pairMap[$pairId].benchmarks.Add($bench) }
    }

    $dist = Get-RecheckStageDirectory $root.FullName "dist" -Create
    $stage = Get-RecheckStageDirectory $dist "bench-recheck" -Create
    $destination = Join-Path $stage "shard-$ShardId"
    if (Test-Path -LiteralPath $destination) { throw "Refusing to replace existing benchmark evidence." }
    # Write outside the upload path. A failed copy/hash never publishes a partial artifact.
    $pending = Get-RecheckStageDirectory $stage ("pending-" + [guid]::NewGuid().ToString("N")) -Create
    $bin = Get-RecheckStageDirectory $pending "bin" -Create
    foreach ($hash in @($binaries.Keys | Sort-Object)) {
        $source = $binaries[$hash]
        $file = Join-Path $bin "$hash.exe"
        [IO.File]::Copy($source.path, $file, $false)
        if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -cne $hash -or
            (Get-FileHash -LiteralPath $source.path -Algorithm SHA256).Hash -cne $hash) {
            throw "An exact benchmark byte check failed."
        }
    }
    $manifest = [ordered]@{
        schema = 1; shard = $ShardId; toolchain = $safeToolchain
        pr = [ordered]@{ commit = $PrCommit; cargoLockBlob = $PrLock }
        base = [ordered]@{ commit = $BaseCommit; cargoLockBlob = $BaseLock }
        pairs = @($pairMap.Values)
    }
    $metadata = Join-Path $pending "manifest.json"
    $manifest | ConvertTo-Json -Depth 9 | Set-Content -LiteralPath $metadata -Encoding utf8NoBOM
    $staged = @(Get-ChildItem -LiteralPath $pending -Recurse -Force)
    $wanted = @($bin, $metadata) + @($binaries.Keys | ForEach-Object { Join-Path $bin "$_.exe" })
    $unexpected = @($staged | Where-Object {
        $_.FullName -notin $wanted -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        ($_.PSIsContainer -and $_.FullName -ne $bin)
    })
    if ($staged.Count -ne $wanted.Count -or $unexpected.Count) { throw "Evidence contains files outside the allowlist." }
    if (![IO.Path]::GetDirectoryName($pending).Equals($stage) -or ![IO.Path]::GetDirectoryName($destination).Equals($stage) -or
        (Test-Path -LiteralPath $destination)) { throw "Invalid final evidence destination." }
    [IO.Directory]::Move($pending, $destination)
    return $manifest
}
