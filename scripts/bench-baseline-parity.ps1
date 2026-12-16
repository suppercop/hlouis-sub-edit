# Shared, fail-closed checks for freshly matched Criterion executables.

function Resolve-ExactBenchMergeBase([string]$BaseRef) {
    # Do not stop a native pipeline with Select-Object -First. It can return
    # the line while leaving LASTEXITCODE unset. Drain Git and require one SHA.
    $baseCandidates = @(git merge-base --all $BaseRef HEAD 2>$null)
    $gitExit = $LASTEXITCODE
    if ($gitExit -ne 0 -or $baseCandidates.Count -ne 1 -or $baseCandidates[0] -cnotmatch '\A[0-9a-f]{40}\z') {
        throw "Cannot pin a unique benchmark merge base for '$BaseRef' (git exit=$gitExit, $($baseCandidates.Count) result(s))."
    }
    return $baseCandidates[0]
}

function Get-BenchProperty($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    if ($Object -is [System.Collections.IDictionary]) { return $Object[$Name] }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -ne $prop) { return $prop.Value }
    return $null
}

function Get-BenchSha256([byte[]]$Bytes) {
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Bytes))
}

function Get-BenchProfileHash([string]$ManifestPath) {
    # Bench/release profile inheritance comes from the workspace manifest.
    $nl = [string][char]10
    $manifest = [IO.File]::ReadAllText($ManifestPath).Replace([string][char]13 + $nl, $nl)
    $blocks = @([regex]::Split($manifest, '(?m)(?=^[ \t]*\[)') | Where-Object { $_ -match '^\s*\[profile\.' })
    return Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes(($blocks -join $nl)))
}

function Select-BenchBaselinePackageArgs([string[]]$PackageArgs, $BasePackages) {
    if ($PackageArgs.Count -eq 1 -and $PackageArgs[0] -eq "--workspace") { return $PackageArgs }
    $ordered = @()
    for ($i = 0; $i -lt $PackageArgs.Count; $i += 2) {
        if ($PackageArgs[$i] -ne "-p" -or $i + 1 -ge $PackageArgs.Count -or $PackageArgs[$i + 1] -notmatch '\A[A-Za-z0-9_-]+\z') {
            throw "Unexpected CI benchmark package arguments: $($PackageArgs -join ' ')"
        }
        $package = $PackageArgs[$i + 1]
        if ($BasePackages.Contains($package)) { $ordered += @("-p", $package) }
        else { Write-Host "No baseline package '$package' (new in the PR)." }
    }
    return $ordered
}

function Assert-BenchArtifactInFreshTarget([string]$ExePath, [string]$TargetDir) {
    $target = Get-Item -LiteralPath $TargetDir -Force
    if (!$target.PSIsContainer -or ($target.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Invalid fresh benchmark target directory '$TargetDir'."
    }
    $targetPrefix = $target.FullName.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $comparison = if ($IsWindows) { [StringComparison]::OrdinalIgnoreCase } else { [StringComparison]::Ordinal }
    $exe = Get-Item -LiteralPath $ExePath -Force
    if ($exe.PSIsContainer -or ($exe.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        !$exe.FullName.StartsWith($targetPrefix, $comparison)) {
        throw "Baseline artifact '$ExePath' was not produced in this shard's fresh target."
    }
    for ($dir = $exe.Directory; !$dir.FullName.Equals($target.FullName, $comparison); $dir = $dir.Parent) {
        if ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Baseline artifact uses an unexpected reparse point: $($dir.FullName)"
        }
    }
}

function Get-BenchRichBuildProbe([string]$Path) {
    try { $raw = [IO.File]::ReadAllBytes($Path) } catch { return (New-BenchRichStatus "invalid" "image-unreadable") }
    if ($raw.Length -lt 64 -or [BitConverter]::ToUInt16($raw, 0) -ne 0x5a4d) {
        return (New-BenchRichStatus "unavailable" "unsupported-dos-envelope")
    }
    $pe = [BitConverter]::ToInt32($raw, 0x3c)
    if ($pe -lt 0x40 -or $pe -gt $raw.Length - 24 -or [BitConverter]::ToUInt32($raw, $pe) -ne 0x00004550 -or
        [BitConverter]::ToUInt16($raw, $pe + 4) -ne 0x8664) {
        return (New-BenchRichStatus "unavailable" "unsupported-pe-envelope")
    }
    try { return Get-BenchRichMetadata $raw $pe }
    catch { return (New-BenchRichStatus "invalid" "rich-parser-error") }
}

function Get-BenchBuildAsymmetry($Pr, $Base, $PrRich, $BaseRich) {
    foreach ($entry in @($Pr, $Base)) {
        $build = Get-BenchProperty $entry "build"
        $provenance = Get-BenchProperty $build "provenance"
        $fresh = Get-BenchProperty $build "cargoFresh"
        if ($fresh -isnot [bool] -or [string](Get-BenchProperty $build "recipeSha") -notmatch '\A[0-9a-fA-F]{64}\z' -or
            [string](Get-BenchProperty $provenance "rustcSha") -notmatch '\A[0-9a-fA-F]{64}\z' -or
            [string](Get-BenchProperty $provenance "recipeEnvironmentSha") -notmatch '\A[0-9a-fA-F]{64}\z') {
            return "missing-compiler-provenance"
        }
        if ($fresh) { return "reused-compiler-artifact" }
    }
    if ($Pr.build.targetCache -cne "isolated-pr" -or $Base.build.targetCache -cne "isolated-base") {
        return "unexpected-target-role"
    }
    if ($Pr.build.provenance.rustcSha -cne $Base.build.provenance.rustcSha -or
        $Pr.build.provenance.recipeEnvironmentSha -cne $Base.build.provenance.recipeEnvironmentSha -or
        [string](Get-BenchProperty $Pr.build.provenance "linkerSha") -cne [string](Get-BenchProperty $Base.build.provenance "linkerSha")) {
        return "compiler-invocation-mismatch"
    }
    if ($PrRich.status -ceq "invalid" -or $BaseRich.status -ceq "invalid") {
        return "invalid-rich"
    }
    if ($PrRich.status -ceq "valid" -and $BaseRich.status -ceq "valid") {
        # Preflight compares tool identities, not linker record order or use counts.
        # The separate runtime-equivalence check still compares the original order.
        $prTools = [System.Collections.Generic.HashSet[uint32]]::new()
        $baseTools = [System.Collections.Generic.HashSet[uint32]]::new()
        foreach ($record in $PrRich.records) {
            [void]$prTools.Add(([uint32]$record.prodId -shl 16) -bor [uint32]$record.build)
        }
        foreach ($record in $BaseRich.records) {
            [void]$baseTools.Add(([uint32]$record.prodId -shl 16) -bor [uint32]$record.build)
        }
        if (!$prTools.SetEquals($baseTools)) { return "toolchain-mismatch" }
    }
    # Absent metadata or an unsupported general PE fingerprint is not positive
    # evidence of different tool identities. Keep the ordinary strict gate.
    return ""
}

function Assert-BenchBuildPreflight($PrManifest, $BaseItems, [string]$PrTarget, [string]$BaseTarget) {
    $failures = @()
    foreach ($reference in $BaseItems) {
        $key = "$($reference.crate)::$($reference.target)"
        $candidates = @($PrManifest.executables | Where-Object { $_.crate -ceq $reference.crate -and $_.target -ceq $reference.target })
        if ($candidates.Count -ne 1) {
            $failures += "$key ambiguous-pr-target"
            continue
        }
        $current = $candidates[0]
        try {
            Assert-BenchArtifactInFreshTarget -ExePath $current.exe -TargetDir $PrTarget
            Assert-BenchArtifactInFreshTarget -ExePath $reference.exe -TargetDir $BaseTarget
        } catch { $failures += "$key outside-isolated-target"; continue }

        $prRich = Get-BenchRichBuildProbe $current.exe
        $baseRich = Get-BenchRichBuildProbe $reference.exe
        $reason = Get-BenchBuildAsymmetry $current $reference $prRich $baseRich
        $status = if ($reason) { "build-asymmetry" } else { "measure-with-unchanged-gates" }
        $evidence = [ordered]@{
            target = $key; verdict = $status; reason = $reason
            prBuild = $current.build; baseBuild = $reference.build
            prRich = $prRich; baseRich = $baseRich
        }
        Write-Host ("BENCH_BUILD_PREFLIGHT " + ($evidence | ConvertTo-Json -Depth 8 -Compress))
        if ($reason) { $failures += "$key $reason" }
    }
    if ($failures.Count) { throw ("build-asymmetry: " + ($failures -join "; ")) }
}

function Invoke-FreshBenchBaseline {
    param([string[]]$PackageArgs, [string]$Worktree, [string]$TargetDir, $RequiredKeys, [string]$CriterionHome,
          $PrManifest, [string]$PrTarget)

    $manifest = Build-BenchManifest -CargoPkgArgs $PackageArgs -WorkDir $Worktree -TargetDirOverride $TargetDir -SourceRole "isolated-base" -DeferListing
    $readyKeys = [System.Collections.Generic.HashSet[string]]::new()
    $freshExecutables = [System.Collections.Generic.HashSet[string]]::new()
    $toMeasure = @()
    foreach ($item in $manifest.executables) {
        $key = "$($item.crate)::$($item.target)"
        if (!$RequiredKeys.Contains($key)) { continue }
        Assert-BenchArtifactInFreshTarget -ExePath $item.exe -TargetDir $TargetDir
        if (!$readyKeys.Add($key)) { throw "Duplicate fresh baseline target '$key'." }
        [void]$freshExecutables.Add([string]$item.exe)
        $toMeasure += $item
    }
    if (!$readyKeys.SetEquals($RequiredKeys)) { throw "The fresh main build did not produce all required benchmark targets." }
    Assert-BenchBuildPreflight -PrManifest $PrManifest -BaseItems $toMeasure -PrTarget $PrTarget -BaseTarget $TargetDir
    Initialize-BenchListings $manifest

    foreach ($item in $toMeasure) {
        Write-Host "Running freshly rebuilt main bench: $($item.crate) :: $($item.target)"
        # A native bench logs to stdout. Keep the job log, but reserve this
        # function's success output for the hashtable remeasurement consumes.
        Invoke-BenchExe -ExePath $item.exe -Baseline "main" -CriterionHome $CriterionHome | Out-Host
    }
    $measured = @{}
    foreach ($name in $manifest.benchmarks.Keys) {
        $entry = $manifest.benchmarks[$name]
        if ($freshExecutables.Contains([string]$entry.exe)) { $measured[$name] = $entry }
    }
    return $measured
}

function Get-BenchByteRangeDigest([byte[]]$Bytes, [int]$Offset, [int]$Size) {
    $region = [byte[]]::new($Size)
    [Buffer]::BlockCopy($Bytes, $Offset, $region, 0, $Size)
    return Get-BenchSha256 $region
}

function Get-BenchRegionDigests([byte[]]$Bytes, [int]$Opt, [int]$Table, $Sections) {
    $digests = [ordered]@{ headers = (Get-BenchByteRangeDigest $Bytes 0 ($Table + 40 * $Sections.Count)) }
    for ($i = 0; $i -lt $Sections.Count; $i++) {
        $sec = $Sections[$i]
        $digests["section/$i/$($sec.name)"] = Get-BenchByteRangeDigest $Bytes $sec.pos $sec.size
    }
    # Raw directory spans, not a claim to have parsed the loader's import graph.
    # Name/thunk bytes outside a directory span are still in normalized section hashes.
    $dirCount = [BitConverter]::ToUInt32($Bytes, $Opt + 108)
    foreach ($entry in @(@(1, "import-directory"), @(12, "IAT-directory"), @(13, "delay-import-directory"))) {
        $index = $entry[0]
        $name = $entry[1]
        $offset = $Opt + 112 + 8 * $index
        if ($dirCount -le $index) { $digests[$name] = "absent"; continue }
        if ($offset + 8 -gt $Table) { $digests[$name] = "unavailable:optional-header"; continue }
        $rva = [long][BitConverter]::ToUInt32($Bytes, $offset)
        $size = [long][BitConverter]::ToUInt32($Bytes, $offset + 4)
        if ($rva -eq 0 -and $size -eq 0) { $digests[$name] = "absent"; continue }
        $mapped = @($Sections | Where-Object { $size -gt 0 -and $rva -ge $_.rva -and $rva + $size -le $_.rva + $_.size })
        if ($mapped.Count -ne 1) { $digests[$name] = "unavailable:section-mapping"; continue }
        $digests[$name] = Get-BenchByteRangeDigest $Bytes ($mapped[0].pos + $rva - $mapped[0].rva) $size
    }
    return $digests
}

function New-BenchRichStatus([string]$Status, [string]$Reason) {
    return [PSCustomObject]@{
        status = $Status; reason = $Reason; start = $null; marker = $null; end = $null; records = @(); countlessRuntime = $null
    }
}

function Get-BenchRichMetadata([byte[]]$Bytes, [int]$PeOffset) {
    # Search for a unique literal Rich trailer only in the DOS stub. A second
    # match, an unaligned or truncated trailer, or a broken DanS block is not
    # evidence that bytes can be ignored.
    $marker = -1
    for ($from = 0x40; $from + 4 -le $PeOffset; ) {
        $hit = [Array]::IndexOf($Bytes, [byte]0x52, $from, $PeOffset - $from)
        if ($hit -lt 0 -or $hit + 4 -gt $PeOffset) { break }
        if ([BitConverter]::ToUInt32($Bytes, $hit) -eq 0x68636952) {
            if ($marker -ge 0) { return (New-BenchRichStatus "invalid" "ambiguous-rich-marker") }
            $marker = $hit
        }
        $from = $hit + 1
    }
    if ($marker -lt 0) { return (New-BenchRichStatus "absent" "") }
    if ($marker % 4 -ne 0 -or $marker + 8 -gt $PeOffset) {
        return (New-BenchRichStatus "invalid" "invalid-rich-boundary")
    }

    $key = [BitConverter]::ToUInt32($Bytes, $marker + 4)
    $start = -1
    for ($o = 0x40; $o + 4 -le $marker; $o += 4) {
        if (([BitConverter]::ToUInt32($Bytes, $o) -bxor $key) -eq 0x536e6144) {
            if ($start -ge 0) { return (New-BenchRichStatus "invalid" "ambiguous-dans") }
            $start = $o
        }
    }
    if ($start -lt 0 -or $start + 16 -gt $marker) {
        return (New-BenchRichStatus "invalid" "invalid-dans")
    }
    for ($o = $start + 4; $o -lt $start + 16; $o += 4) {
        if (([BitConverter]::ToUInt32($Bytes, $o) -bxor $key) -ne 0) {
            return (New-BenchRichStatus "invalid" "invalid-padding")
        }
    }
    $recordBytes = $marker - ($start + 16)
    if ($recordBytes -lt 8 -or $recordBytes % 8 -ne 0) {
        return (New-BenchRichStatus "invalid" "invalid-rich-record-pairs")
    }
    $records = [System.Collections.Generic.List[object]]::new()
    for ($o = $start + 16; $o -lt $marker; $o += 8) {
        $tool = [BitConverter]::ToUInt32($Bytes, $o) -bxor $key
        $records.Add([PSCustomObject]@{
            prodId = [uint16]($tool -shr 16); build = [uint16]($tool -band 0xffff)
            count  = [BitConverter]::ToUInt32($Bytes, $o + 4) -bxor $key
        })
    }
    return [PSCustomObject]@{
        status = "valid"; reason = ""; start = $start; marker = $marker; end = $marker + 8
        records = $records.ToArray(); countlessRuntime = $null
    }
}

function Get-BenchRichCountlessDigest([byte[]]$Bytes, $Rich) {
    # Use the same bounded span and keep decoded tool IDs in their original
    # order. Canonicalize the XOR encoding to key zero and zero only the
    # counters in the decoded block. The literal Rich trailer and every byte
    # outside this validated block remain unmodified by this rule.
    [Buffer]::BlockCopy([BitConverter]::GetBytes([uint32]0x536e6144), 0, $Bytes, $Rich.start, 4)
    [Array]::Clear($Bytes, $Rich.start + 4, 12)
    $o = $Rich.start + 16
    foreach ($record in $Rich.records) {
        $tool = ([uint32]$record.prodId -shl 16) -bor [uint32]$record.build
        [Buffer]::BlockCopy([BitConverter]::GetBytes([uint32]$tool), 0, $Bytes, $o, 4)
        [Array]::Clear($Bytes, $o + 4, 4)
        $o += 8
    }
    [Array]::Clear($Bytes, $Rich.marker + 4, 4)
    return Get-BenchSha256 $Bytes
}

function New-BenchPeUnavailable([string]$Reason) {
    return [PSCustomObject]@{ reason = $Reason; text = $null; runtime = $null; localDlls = $null; regions = $null; rich = $null }
}

function Get-BenchPeIdentity([string]$Path, [switch]$Detailed) {
    try { $bytes = [IO.File]::ReadAllBytes($Path) } catch { return (New-BenchPeUnavailable "image-unreadable") }
    $stage = "pe-normalization"
    try {
        if ($bytes.Length -lt 512 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5a4d) { return (New-BenchPeUnavailable "invalid-dos-header") }
        $pe = [BitConverter]::ToInt32($bytes, 0x3c)
        if ($pe -lt 64 -or $pe -gt $bytes.Length - 24 -or [BitConverter]::ToUInt32($bytes, $pe) -ne 0x00004550 -or
            [BitConverter]::ToUInt16($bytes, $pe + 4) -ne 0x8664) { return (New-BenchPeUnavailable "unsupported-pe-machine-or-signature") }
        $count = [BitConverter]::ToUInt16($bytes, $pe + 6)
        $opt = $pe + 24
        $optSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
        $table = $opt + $optSize
        if ($optSize -lt 168 -or $count -lt 1 -or $count -gt 96 -or $table + 40 * $count -gt $bytes.Length -or
            [BitConverter]::ToUInt16($bytes, $opt) -ne 0x20b) { return (New-BenchPeUnavailable "invalid-pe32plus-section-table") }
        $sections = @()
        $text = $null
        for ($i = 0; $i -lt $count; $i++) {
            $at = $table + 40 * $i
            $name = [Text.Encoding]::ASCII.GetString($bytes, $at, 8).TrimEnd([char]0)
            $rva = [long][BitConverter]::ToUInt32($bytes, $at + 12)
            $size = [long][BitConverter]::ToUInt32($bytes, $at + 16)
            $pos = [long][BitConverter]::ToUInt32($bytes, $at + 20)
            $flags = [BitConverter]::ToUInt32($bytes, $at + 36)
            if ($pos + $size -gt $bytes.Length -or ($size -gt 0 -and $pos -lt $table + 40 * $count)) { return (New-BenchPeUnavailable "invalid-section-range") }
            $info = [PSCustomObject]@{ name = $name; rva = $rva; pos = $pos; size = $size; flags = $flags }
            if ($name -ceq ".text") {
                if ($null -ne $text -or $size -eq 0 -or ($flags -band 0x20000020) -ne 0x20000020) { return (New-BenchPeUnavailable "invalid-text-section") }
                $text = $info
            }
            $sections += $info
        }
        if ($null -eq $text) { return (New-BenchPeUnavailable "missing-text-section") }
        $textBytes = [byte[]]::new($text.size)
        [Buffer]::BlockCopy($bytes, $text.pos, $textBytes, 0, $text.size)
        $textHash = Get-BenchSha256 $textBytes

        # Preserve every byte except known linker/debug identity fields. Runtime
        # data, imports, relocations, layout and unknown metadata stay in this hash.
        [Array]::Clear($bytes, $pe + 8, 4)
        [Array]::Clear($bytes, $opt + 64, 4)  # PE checksum, not an execution input.
        if ([BitConverter]::ToUInt32($bytes, $opt + 108) -gt 6) {
            $debugRva = [long][BitConverter]::ToUInt32($bytes, $opt + 160)
            $debugSize = [long][BitConverter]::ToUInt32($bytes, $opt + 164)
            if ($debugSize -gt 0) {
                $rdata = @($sections | Where-Object {
                    $_.name -ceq ".rdata" -and ($_.flags -band 0x20000000) -eq 0 -and
                    ($_.flags -band [uint32]2147483648) -eq 0 -and
                    $debugRva -ge $_.rva -and $debugRva + $debugSize -le $_.rva + $_.size
                })
                if ($rdata.Count -ne 1 -or $debugSize % 28 -ne 0 -or $debugSize -gt 4096) { return (New-BenchPeUnavailable "unsupported-debug-directory") }
                $data = $rdata[0]
                # Do not interpret a mapping of executable bytes as mutable debug metadata.
                if ($data.pos -lt $text.pos + $text.size -and $data.pos + $data.size -gt $text.pos) { return (New-BenchPeUnavailable "debug-overlaps-text") }
                $debugPos = [int]($data.pos + $debugRva - $data.rva)
                $debugEnd = [int]($debugPos + $debugSize)
                for ($row = $debugPos; $row -lt $debugEnd; $row += 28) {
                    $kind = [BitConverter]::ToUInt32($bytes, $row + 12)
                    if ($kind -in @(2, 12, 13)) { [Array]::Clear($bytes, $row + 4, 4) }
                    if ($kind -eq 2) {
                        $size = [long][BitConverter]::ToUInt32($bytes, $row + 16)
                        $rva = [long][BitConverter]::ToUInt32($bytes, $row + 20)
                        $pos = [long][BitConverter]::ToUInt32($bytes, $row + 24)
                        if ($size -lt 24 -or $pos -lt $data.pos -or $pos + $size -gt $data.pos + $data.size -or
                            $rva -ne $data.rva + $pos - $data.pos -or
                            ($pos -lt $debugEnd -and $pos + $size -gt $debugPos) -or
                            [BitConverter]::ToUInt32($bytes, [int]$pos) -ne 0x53445352) { return (New-BenchPeUnavailable "unsupported-codeview-record") }
                        $pdbPathSize = [int]$size - 24
                        $endOfPath = [Array]::IndexOf($bytes, [byte]0, [int]$pos + 24, $pdbPathSize)
                        if ($pdbPathSize -eq 0 -or $endOfPath -lt 0) { return (New-BenchPeUnavailable "invalid-codeview-path") }
                        # Only the declared RSDS GUID/age and NUL-terminated PDB path.
                        [Array]::Clear($bytes, [int]$pos + 4, 20)
                        [Array]::Clear($bytes, [int]$pos + 24, $endOfPath - ([int]$pos + 24))
                    }
                }
            }
        }
        # The runner uses the same cwd, system DLLs, PATH and native runtime.
        # The EXE directories can differ, so verify their adjacent DLL sets.
        $stage = "adjacent-dll-scan"
        $directory = [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($Path))
        $local = @(Get-ChildItem -LiteralPath $directory -Filter "*.dll" -File -Force | Sort-Object Name | ForEach-Object {
            if ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unverifiable adjacent runtime DLL." }
            "$($_.Name.ToLowerInvariant()):$((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash)"
        })
        $localHash = Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes(($local -join ";")))
        $stage = "runtime-hash"
        $identity = [PSCustomObject]@{ reason = ""; text = $textHash; runtime = (Get-BenchSha256 $bytes); localDlls = $localHash; regions = $null; rich = $null }
        if ($Detailed) {
            # These hashes explain differences only. The gate still depends on
            # the entire normalized image and DLL set, never on selected regions.
            try { $identity.regions = Get-BenchRegionDigests $bytes $opt $table $sections }
            catch { $identity.regions = [ordered]@{ unavailable = "region-diagnostics-failed" } }
        }
        try {
            # Keep the previous whole-image and region digests for diagnostics.
            # The optional second digest has a single narrowly bounded change.
            $identity.rich = Get-BenchRichMetadata $bytes $pe
            if ($identity.rich.status -ceq "valid") {
                $identity.rich.countlessRuntime = Get-BenchRichCountlessDigest $bytes $identity.rich
            }
        } catch { $identity.rich = New-BenchRichStatus "invalid" "rich-comparison-unavailable" }
        return $identity
    } catch { return (New-BenchPeUnavailable "$stage-unavailable") }
}

function New-BenchEvidence([string]$Verdict, [string]$Reason, $Pr, $Base, [string[]]$Differences = @()) {
    return [PSCustomObject]@{ verdict = $Verdict; reason = $Reason; pr = $Pr; base = $Base; differences = @($Differences) }
}

function Get-BenchExecutableComparison($Current, $Reference, [hashtable]$Fingerprints, [switch]$Detailed) {
    if ($null -eq $Current) { return (New-BenchEvidence "NOT_COMPARABLE" "missing-pr-manifest-entry" $null $null) }
    if ($null -eq $Reference) { return (New-BenchEvidence "NOT_COMPARABLE" "missing-base-manifest-entry" $null $null) }
    $curCrate = [string](Get-BenchProperty $Current "crate")
    $curTarget = [string](Get-BenchProperty $Current "target")
    if (!$curCrate -or !$curTarget -or $curCrate -cne [string](Get-BenchProperty $Reference "crate") -or
        $curTarget -cne [string](Get-BenchProperty $Reference "target")) {
        return (New-BenchEvidence "NOT_COMPARABLE" "manifest-target-mismatch" $null $null)
    }
    $left = [string](Get-BenchProperty $Current "exe")
    $right = [string](Get-BenchProperty $Reference "exe")
    if (!$left -or !$right) { return (New-BenchEvidence "NOT_COMPARABLE" "missing-manifest-executable-path" $null $null) }

    $mode = if ($Detailed) { "detailed|" } else { "norm|" }
    foreach ($p in @($left, $right)) {
        $key = "$mode$p"
        if (!$Fingerprints.ContainsKey($key)) { $Fingerprints[$key] = Get-BenchPeIdentity $p -Detailed:$Detailed }
    }
    $a = $Fingerprints["$mode$left"]
    $b = $Fingerprints["$mode$right"]
    if ($a.reason -or $b.reason) {
        $reasons = @()
        if ($a.reason) { $reasons += "pr:$($a.reason)" }
        if ($b.reason) { $reasons += "base:$($b.reason)" }
        return (New-BenchEvidence "NOT_COMPARABLE" ($reasons -join ",") $a $b)
    }
    if ($a.text -ceq $b.text -and $a.runtime -ceq $b.runtime -and $a.localDlls -ceq $b.localDlls) {
        return (New-BenchEvidence "IDENTICAL" "" $a $b)
    }

    $whyDifferent = "runtime-fingerprint-mismatch"
    if ($a.rich.status -ceq "valid" -and $b.rich.status -ceq "valid") {
        $sameTools = $a.rich.records.Count -eq $b.rich.records.Count
        $countsDiffer = $false
        for ($i = 0; $sameTools -and $i -lt $a.rich.records.Count; $i++) {
            $pRec = $a.rich.records[$i]
            $bRec = $b.rich.records[$i]
            $sameTools = $pRec.prodId -eq $bRec.prodId -and $pRec.build -eq $bRec.build
            $countsDiffer = $countsDiffer -or $pRec.count -ne $bRec.count
        }
        if (!$sameTools) {
            $whyDifferent = "toolchain-mismatch"
        } elseif ($a.rich.start -ne $b.rich.start -or $a.rich.end -ne $b.rich.end) {
            $whyDifferent = "rich-span-mismatch"
        } elseif ($a.rich.countlessRuntime -and $a.rich.countlessRuntime -ceq $b.rich.countlessRuntime) {
            if ($countsDiffer -and $a.text -ceq $b.text -and $a.localDlls -ceq $b.localDlls) {
                return (New-BenchEvidence "IDENTICAL" "rich-count-only" $a $b)
            }
            if (!$countsDiffer -and $a.runtime -cne $b.runtime) {
                $whyDifferent = "rich-encoding-mismatch-without-count-change"
            }
        }
    } elseif ($a.rich.status -cne "absent" -or $b.rich.status -cne "absent") {
        $whyDifferent = "rich-not-comparable"
    }

    $changes = [System.Collections.Generic.HashSet[string]]::new()
    if ($a.text -cne $b.text) { [void]$changes.Add(".text") }
    if ($a.localDlls -cne $b.localDlls) { [void]$changes.Add("DLL") }
    if ($a.runtime -cne $b.runtime) {
        $regionChanged = $false
        if ($Detailed -and $null -ne $a.regions -and $null -ne $b.regions) {
            foreach ($k in @(@($a.regions.Keys) + @($b.regions.Keys) | Sort-Object -Unique)) {
                if ($a.regions[$k] -cne $b.regions[$k]) {
                    $label = if ($k -match '\Asection/\d+/(.*)\z') { $Matches[1] } else { $k }
                    [void]$changes.Add($label)
                    $regionChanged = $true
                }
            }
        }
        if (!$regionChanged) { [void]$changes.Add("other-normalized-image") }
    }
    return (New-BenchEvidence "DIFFERENT" $whyDifferent $a $b @($changes | Sort-Object))
}

function Test-BenchExecutableIdentity($Current, $Reference, [hashtable]$Fingerprints) {
    return (Get-BenchExecutableComparison $Current $Reference $Fingerprints).verdict -eq "IDENTICAL"
}
