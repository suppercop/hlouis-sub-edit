# Shared, fail-closed evidence checks for cached Criterion executables.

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

function Get-BenchCacheRejectionReason {
    param($Metadata, [string]$ExpectedCommit, [string]$ExpectedLockBlob, [string]$ExpectedContextHash, [string]$ExecutablePath)

    if ([string](Get-BenchProperty $Metadata "schema") -ne "1") { return "missing or unsupported executable provenance" }
    if ([string](Get-BenchProperty $Metadata "commit") -ne $ExpectedCommit) { return "baseline commit differs" }
    if ([string](Get-BenchProperty $Metadata "lockBlob") -ne $ExpectedLockBlob) { return "baseline Cargo.lock differs" }
    if ([string](Get-BenchProperty $Metadata "contextHash") -ne $ExpectedContextHash) { return "toolchain, build options, runner image, or ordered package selection differs" }
    $expectedExe = [string](Get-BenchProperty $Metadata "exeSha256")
    if ($expectedExe -notmatch '\A[0-9a-fA-F]{64}\z') { return "cache executable SHA-256 absent" }
    try {
        if ((Get-FileHash -LiteralPath $ExecutablePath -Algorithm SHA256 -ErrorAction Stop).Hash -ne $expectedExe) {
            return "cache executable SHA-256 differs"
        }
    } catch { return "cache executable cannot be read" }
    return ""
}

function Get-BenchCacheExecutable([string]$CacheDir, [string]$RelativePath) {
    # Never run something outside the artifact's flat bin directory.
    if ($RelativePath -notmatch '\Abin/[a-zA-Z0-9_-]+__[a-zA-Z0-9_.-]+\.exe\z') { return "" }
    try {
        $root = Get-Item -LiteralPath $CacheDir -Force -ErrorAction Stop
        $bin = Get-Item -LiteralPath (Join-Path $root.FullName "bin") -Force -ErrorAction Stop
        $exe = Get-Item -LiteralPath (Join-Path $root.FullName $RelativePath) -Force -ErrorAction Stop
        if (!$root.PSIsContainer -or !$bin.PSIsContainer -or $exe.PSIsContainer -or
            ($root.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            ($bin.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            ($exe.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $exe.Directory.FullName -ne $bin.FullName) {
            return ""
        }
        return $exe.FullName
    } catch { return "" }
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

function Get-BenchContextHash([string[]]$PackageArgs, [string]$WorkDir) {
    $rust = @(rustc -vV)
    if ($LASTEXITCODE -ne 0) { throw "Could not resolve rustc version for benchmark provenance." }
    $cargoVersion = @(cargo -Vv)
    if ($LASTEXITCODE -ne 0) { throw "Could not resolve Cargo version for benchmark provenance." }
    $envInputs = [ordered]@{}
    foreach ($item in @(Get-ChildItem Env: | Where-Object {
        $_.Name -match '\A(?:RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|RUSTC|RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|RUSTUP_TOOLCHAIN|CARGO_BUILD_.*|CARGO_PROFILE_.*|CARGO_TARGET_.*_(?:RUSTFLAGS|LINKER)|CC|CXX|CFLAGS|CXXFLAGS|AR|LIB|LIBPATH|INCLUDE|VSLANG|VCToolsVersion|WindowsSDKVersion|RUNNER_OS|RUNNER_ARCH|ImageOS|ImageVersion)\z'
    } | Sort-Object Name)) {
        $envInputs[$item.Name.ToUpperInvariant()] = $item.Value
    }

    # Cargo discovers config from its working directory, not --manifest-path.
    # Hash exact configuration bytes without publishing machine-local paths.
    $configs = @()
    $d = Get-Item -LiteralPath $WorkDir
    while ($null -ne $d) {
        $level = @()
        foreach ($name in @("config", "config.toml")) {
            $file = Join-Path $d.FullName ".cargo/$name"
            if (Test-Path -LiteralPath $file -PathType Leaf) { $level += "$($name):$((Get-FileHash -LiteralPath $file).Hash)" }
        }
        if ($level.Count -gt 0) { $configs += ($level -join ",") }
        $d = $d.Parent
    }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME ".cargo" }
    foreach ($name in @("config", "config.toml")) {
        $file = Join-Path $cargoHome $name
        if (Test-Path -LiteralPath $file -PathType Leaf) { $configs += "cargo-home/$($name):$((Get-FileHash -LiteralPath $file).Hash)" }
    }

    # Cargo.lock does not encode feature sets. Include the workspace's feature
    # declarations too, so a changed local feature graph cannot hit an old cache.
    $manifests = [ordered]@{}
    $files = @("Cargo.toml", ".github/actions/setup-rust-native/action.yml", "scripts/fetch-native.ps1")
    $crates = Join-Path $WorkDir "crates"
    if (Test-Path -LiteralPath $crates -PathType Container) {
        $files += @(Get-ChildItem -LiteralPath $crates -Directory | ForEach-Object { "crates/$($_.Name)/Cargo.toml" } | Sort-Object)
    }
    foreach ($rel in $files) {
        $file = Join-Path $WorkDir $rel
        if (Test-Path -LiteralPath $file -PathType Leaf) {
            $text = [IO.File]::ReadAllText($file).Replace([string][char]13 + [char]10, [string][char]10)
            $manifests[$rel] = Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes($text))
        }
    }

    $recipe = [ordered]@{
        recipeVersion = 1
        rustc         = $rust
        cargo         = $cargoVersion
        profile       = (Get-BenchProfileHash (Join-Path $WorkDir "Cargo.toml"))
        packages      = $PackageArgs
        command       = @("bench", "--locked", "--bench", "*", "--no-run", "--message-format=json")
        env           = $envInputs
        configs       = $configs
        manifests     = $manifests
    }
    return Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes(($recipe | ConvertTo-Json -Compress -Depth 8)))
}

function Get-BenchPeIdentity([string]$Path) {
    try { $bytes = [IO.File]::ReadAllBytes($Path) } catch { return $null }
    try {
        if ($bytes.Length -lt 512 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5a4d) { return $null }
        $pe = [BitConverter]::ToInt32($bytes, 0x3c)
        if ($pe -lt 64 -or $pe -gt $bytes.Length - 24 -or [BitConverter]::ToUInt32($bytes, $pe) -ne 0x00004550 -or
            [BitConverter]::ToUInt16($bytes, $pe + 4) -ne 0x8664) { return $null }
        $count = [BitConverter]::ToUInt16($bytes, $pe + 6)
        $opt = $pe + 24
        $optSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
        $table = $opt + $optSize
        if ($optSize -lt 168 -or $count -lt 1 -or $count -gt 96 -or $table + 40 * $count -gt $bytes.Length -or
            [BitConverter]::ToUInt16($bytes, $opt) -ne 0x20b) { return $null }
        $sections = @()
        $text = $null
        for ($i = 0; $i -lt $count; $i++) {
            $at = $table + 40 * $i
            $name = [Text.Encoding]::ASCII.GetString($bytes, $at, 8).TrimEnd([char]0)
            $rva = [long][BitConverter]::ToUInt32($bytes, $at + 12)
            $size = [long][BitConverter]::ToUInt32($bytes, $at + 16)
            $pos = [long][BitConverter]::ToUInt32($bytes, $at + 20)
            $flags = [BitConverter]::ToUInt32($bytes, $at + 36)
            if ($pos + $size -gt $bytes.Length -or ($size -gt 0 -and $pos -lt $table + 40 * $count)) { return $null }
            $info = [PSCustomObject]@{ name = $name; rva = $rva; pos = $pos; size = $size; flags = $flags }
            if ($name -ceq ".text") {
                if ($null -ne $text -or $size -eq 0 -or ($flags -band 0x20000020) -ne 0x20000020) { return $null }
                $text = $info
            }
            $sections += $info
        }
        if ($null -eq $text) { return $null }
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
                if ($rdata.Count -ne 1 -or $debugSize % 28 -ne 0 -or $debugSize -gt 4096) { return $null }
                $data = $rdata[0]
                # Do not interpret a mapping of executable bytes as mutable debug metadata.
                if ($data.pos -lt $text.pos + $text.size -and $data.pos + $data.size -gt $text.pos) { return $null }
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
                            [BitConverter]::ToUInt32($bytes, [int]$pos) -ne 0x53445352) { return $null }
                        $pdbPathSize = [int]$size - 24
                        $endOfPath = [Array]::IndexOf($bytes, [byte]0, [int]$pos + 24, $pdbPathSize)
                        if ($pdbPathSize -eq 0 -or $endOfPath -lt 0) { return $null }
                        # Only the declared RSDS GUID/age and NUL-terminated PDB path.
                        [Array]::Clear($bytes, [int]$pos + 4, 20)
                        [Array]::Clear($bytes, [int]$pos + 24, $endOfPath - ([int]$pos + 24))
                    }
                }
            }
        }
        # The runner uses the same cwd, system DLLs, PATH and native runtime.
        # The EXE directories can differ, so verify their adjacent DLL sets.
        $directory = [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($Path))
        $local = @(Get-ChildItem -LiteralPath $directory -Filter "*.dll" -File -Force | Sort-Object Name | ForEach-Object {
            if ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unverifiable adjacent runtime DLL." }
            "$($_.Name.ToLowerInvariant()):$((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash)"
        })
        $localHash = Get-BenchSha256 ([Text.Encoding]::UTF8.GetBytes(($local -join ";")))
        return [PSCustomObject]@{ text = $textHash; runtime = (Get-BenchSha256 $bytes); localDlls = $localHash }
    } catch { return $null }
}

function Test-BenchExecutableIdentity($Current, $Reference, [hashtable]$Fingerprints) {
    $curCrate = [string](Get-BenchProperty $Current "crate")
    $curTarget = [string](Get-BenchProperty $Current "target")
    if (!$curCrate -or !$curTarget -or $curCrate -cne [string](Get-BenchProperty $Reference "crate") -or
        $curTarget -cne [string](Get-BenchProperty $Reference "target")) { return $false }
    $left = [string](Get-BenchProperty $Current "exe")
    $right = [string](Get-BenchProperty $Reference "exe")
    if (!$left -or !$right) { return $false }
    foreach ($p in @($left, $right)) {
        if (!$Fingerprints.ContainsKey($p)) { $Fingerprints[$p] = Get-BenchPeIdentity $p }
    }
    $a = $Fingerprints[$left]
    $b = $Fingerprints[$right]
    return ($null -ne $a -and $null -ne $b -and $a.text -ceq $b.text -and $a.runtime -ceq $b.runtime -and $a.localDlls -ceq $b.localDlls)
}
