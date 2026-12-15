[CmdletBinding()]
param([string]$FixtureRoot = [System.IO.Path]::GetTempPath())

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$fixtureParent = (Resolve-Path -LiteralPath $FixtureRoot).ProviderPath
$fixture = Join-Path $fixtureParent ("hlouis-bench-parity-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $fixture | Out-Null
$fixture = (Resolve-Path -LiteralPath $fixture).ProviderPath
if ([IO.Path]::GetDirectoryName($fixture) -ne $fixtureParent.TrimEnd('\', '/')) {
    throw "Synthetic fixture escaped its designated parent."
}
$compare = Join-Path $PSScriptRoot "compare-benches.ps1"
$helpers = Join-Path $PSScriptRoot "bench-baseline-parity.ps1"
if (Test-Path -LiteralPath $helpers) { . $helpers }
$hasReferenceManifest = (Get-Command $compare).Parameters.ContainsKey("ReferenceManifestPath")
$hasSuppression = (Get-Command $compare).Parameters.ContainsKey("SuppressIdenticalCodeRegression")

function Set-U16([byte[]]$Bytes, [int]$Offset, [uint16]$Value) {
    [Buffer]::BlockCopy([BitConverter]::GetBytes($Value), 0, $Bytes, $Offset, 2)
}
function Set-U32([byte[]]$Bytes, [int]$Offset, [uint32]$Value) {
    [Buffer]::BlockCopy([BitConverter]::GetBytes($Value), 0, $Bytes, $Offset, 4)
}

function New-PeFixture([string]$Path, [byte]$Code = 0x90, [byte]$Data = 0x55, [byte]$Stamp = 1, [byte]$Import = 0x76) {
    # The fixture is a non-runnable byte array; it is only inspected as PE data.
    $b = [byte[]]::new(0x600)
    $b[0] = 0x4d
    $b[1] = 0x5a
    Set-U32 $b 0x3c 0x80
    Set-U32 $b 0x80 0x00004550
    Set-U16 $b 0x84 0x8664
    Set-U16 $b 0x86 2
    Set-U32 $b 0x88 $Stamp
    Set-U16 $b 0x94 0xf0
    Set-U16 $b 0x98 0x20b
    Set-U32 $b 0x104 16
    Set-U32 $b 0x110 0x2080
    Set-U32 $b 0x114 40
    Set-U32 $b 0x138 0x2000
    Set-U32 $b 0x13c 28
    [Buffer]::BlockCopy([Text.Encoding]::ASCII.GetBytes(".text"), 0, $b, 0x188, 5)
    Set-U32 $b 0x190 0x200
    Set-U32 $b 0x194 0x1000
    Set-U32 $b 0x198 0x200
    Set-U32 $b 0x19c 0x200
    Set-U32 $b 0x1ac 0x60000020
    [Buffer]::BlockCopy([Text.Encoding]::ASCII.GetBytes(".rdata"), 0, $b, 0x1b0, 6)
    Set-U32 $b 0x1b8 0x200
    Set-U32 $b 0x1bc 0x2000
    Set-U32 $b 0x1c0 0x200
    Set-U32 $b 0x1c4 0x400
    Set-U32 $b 0x1d4 0x40000040
    $b[0x200] = $Code
    $b[0x480] = $Data
    $b[0x4a0] = $Import
    Set-U32 $b 0x404 $Stamp
    Set-U32 $b 0x40c 2
    Set-U32 $b 0x410 32
    Set-U32 $b 0x414 0x2040
    Set-U32 $b 0x418 0x440
    [Buffer]::BlockCopy([Text.Encoding]::ASCII.GetBytes("RSDS"), 0, $b, 0x440, 4)
    $b[0x444] = $Stamp
    Set-U32 $b 0x454 1
    [Buffer]::BlockCopy([Text.Encoding]::ASCII.GetBytes("lab.pdb"), 0, $b, 0x458, 7)
    [IO.File]::WriteAllBytes($Path, $b)
}

$mainExe = Join-Path $fixture "main.exe"
$sameExe = Join-Path $fixture "same.exe"
$codeExe = Join-Path $fixture "different-machine-code.exe"
$dataExe = Join-Path $fixture "different-runtime-data.exe"
New-PeFixture $mainExe
New-PeFixture $sameExe -Stamp 2
New-PeFixture $codeExe -Code 0xc3 -Stamp 2
New-PeFixture $dataExe -Data 0x56 -Stamp 2
$importExe = Join-Path $fixture "different-import-table.exe"
New-PeFixture $importExe -Import 0x77 -Stamp 2
$dllDir = Join-Path $fixture "adjacent-dll"
New-Item -ItemType Directory -Path $dllDir | Out-Null
$dllExe = Join-Path $dllDir "same.exe"
Copy-Item -LiteralPath $sameExe -Destination $dllExe
[IO.File]::WriteAllBytes((Join-Path $dllDir "fixture.dll"), [byte[]]@(1, 2, 3))
$unknownExe = Join-Path $fixture "unparseable.exe"
[IO.File]::WriteAllBytes($unknownExe, [byte[]]@(0x4d, 0x5a))

function Assert-Compare([string]$Name, [string]$PrExe, [switch]$Suppress, [double]$Ceiling = 100.0, [bool]$ShouldFail, [string]$RequiredStatus, [string]$ForbiddenStatus = "", [switch]$NoBaseline) {
    $case = Join-Path $fixture $Name
    $criterion = Join-Path $case "criterion"
    $out = Join-Path $case "out"
    foreach ($side in @(@("main", 10.0), @("pr", 12.0))) {
        if ($NoBaseline -and $side[0] -eq "main") { continue }
        $d = Join-Path $criterion "sample/$($side[0])"
        New-Item -ItemType Directory -Force -Path $d | Out-Null
        @{median = @{point_estimate = [double]$side[1]}; mean = @{point_estimate = [double]$side[1]}} |
            ConvertTo-Json -Depth 3 | Set-Content -LiteralPath (Join-Path $d "estimates.json")
        @{full_id = "sample"} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $d "benchmark.json")
    }
    $mainManifest = Join-Path $case "main-manifest.json"
    $prManifest = Join-Path $case "pr-manifest.json"
    @{benchmarks = @{sample = @{crate = "fixture"; target = "fixture"; exe = $mainExe}}} | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $mainManifest
    @{benchmarks = @{sample = @{crate = "fixture"; target = "fixture"; exe = $PrExe}}} | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $prManifest
    $limits = Join-Path $case "ceilings.json"
    @{benchmarks = @{sample = @{ci_max_ns = $Ceiling; ci_median_ns = 10.0}}} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $limits
    $argsMap = @{CriterionDir = $criterion; OutDir = $out; CeilingsPath = $limits; FailOnCeiling = $true; NoStepSummary = $true; ManifestPath = $prManifest; FailedOutPath = (Join-Path $case "failed.json")}
    if ($hasReferenceManifest) { $argsMap.ReferenceManifestPath = $mainManifest }
    if ($hasSuppression -and $Suppress) { $argsMap.SuppressIdenticalCodeRegression = $true }
    $failure = ""
    try { & $compare @argsMap } catch { $failure = $_.Exception.Message }
    $row = @(Get-Content -Raw -LiteralPath (Join-Path $out "results.json") | ConvertFrom-Json)[0]
    $statuses = @($row.Status -split '\+')
    if ([bool]$failure -ne $ShouldFail -or $statuses -notcontains $RequiredStatus -or ($ForbiddenStatus -and $statuses -contains $ForbiddenStatus)) {
        throw "$Name expected failure=$ShouldFail and $RequiredStatus without '$ForbiddenStatus'; got '$($row.Status)' or '$failure'"
    }
    if ($row.CurrentMedianNs -ne 12 -or
        (!$NoBaseline -and ($row.BaselineNs -ne 10 -or $row.DeltaPct -ne 20)) -or
        ($NoBaseline -and ($null -ne $row.BaselineNs -or $null -ne $row.DeltaPct))) {
        throw "$Name did not retain raw measurements"
    }
    if ($ShouldFail -and @(Get-Content -Raw -LiteralPath $argsMap.FailedOutPath | ConvertFrom-Json).Count -ne 1) {
        throw "$Name failed entry is unavailable for remeasurement"
    }
}

$failures = @()
function Check([string]$Name, [scriptblock]$Test) {
    try { & $Test; Write-Host "PASS $Name" } catch {
        $script:failures += "$Name : $_"
        Write-Host "FAIL $Name : $_"
    }
}

Check "identical_first_pass_still_remeasures" { Assert-Compare "first" $sameExe -ShouldFail $true -RequiredStatus REGRESSION }
Check "identical_runtime_after_recheck_only_reports" { Assert-Compare "same" $sameExe -Suppress -ShouldFail $false -RequiredStatus IDENTICAL_CODE -ForbiddenStatus REGRESSION }
Check "different_text_still_fails_relative_gate" { Assert-Compare "different-text" $codeExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE }
Check "different_runtime_data_still_fails_relative_gate" { Assert-Compare "different-data" $dataExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE }
Check "different_imports_still_fail_relative_gate" { Assert-Compare "different-imports" $importExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE }
Check "different_adjacent_dll_set_still_fails_relative_gate" { Assert-Compare "different-dll" $dllExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE }
Check "unparseable_executable_still_fails_relative_gate" { Assert-Compare "unparseable" $unknownExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE }
Check "missing_baseline_never_gets_identity" { Assert-Compare "new-bench" $sameExe -NoBaseline -Suppress -ShouldFail $false -RequiredStatus NO_BASELINE -ForbiddenStatus IDENTICAL_CODE }
Check "identical_runtime_still_fails_ceiling" { Assert-Compare "same-ceiling" $sameExe -Suppress -Ceiling 10.0 -ShouldFail $true -RequiredStatus OVER_CEILING -ForbiddenStatus REGRESSION }

$commit = 'a' * 40
$lock = 'b' * 40
$context = 'C' * 64
function Get-FixtureCacheDecision($Metadata) {
    if (Get-Command Get-BenchCacheRejectionReason -ErrorAction SilentlyContinue) {
        return Get-BenchCacheRejectionReason -Metadata $Metadata -ExpectedCommit $commit -ExpectedLockBlob $lock -ExpectedContextHash $context -ExecutablePath $mainExe
    }
    # The original run-bench-shard only checks existence of the cached exe,
    # so a fixture present on disk is accepted regardless of these inputs.
    if (-not (Test-Path -LiteralPath $mainExe -PathType Leaf)) { return "missing exe" }
    return ""
}
$valid = @{schema = 1; commit = $commit; lockBlob = $lock; contextHash = $context; exeSha256 = (Get-FileHash -LiteralPath $mainExe -Algorithm SHA256).Hash}
Check "equivalent_cache_is_reusable" { if (Get-FixtureCacheDecision $valid) { throw "matching cache rejected" } }
Check "different_commit_requires_rebuild" { $x = $valid.Clone(); $x.commit = 'd' * 40; if (!(Get-FixtureCacheDecision $x)) { throw "wrong baseline commit was accepted" } }
Check "different_toolchain_or_group_requires_rebuild" { $x = $valid.Clone(); $x.contextHash = 'E' * 64; if (!(Get-FixtureCacheDecision $x)) { throw "different toolchain/cflags/package recipe was accepted" } }
Check "different_lock_requires_rebuild" { $x = $valid.Clone(); $x.lockBlob = 'a' * 40; if (!(Get-FixtureCacheDecision $x)) { throw "different lockfile was accepted" } }
Check "legacy_manifest_requires_rebuild" { if (!(Get-FixtureCacheDecision @{})) { throw "unverifiable cache was accepted" } }
Check "different_exe_hash_requires_rebuild" { $x = $valid.Clone(); $x.exeSha256 = 'F' * 64; if (!(Get-FixtureCacheDecision $x)) { throw "altered cached executable was accepted" } }
Check "baseline_build_preserves_full_package_order" {
    $packages = [System.Collections.Generic.HashSet[string]]::new()
    [void]$packages.Add("grid-model")
    [void]$packages.Add("line-class")
    [void]$packages.Add("ass-core")
    $args = @(Select-BenchBaselinePackageArgs @("-p", "line-class", "-p", "new-crate", "-p", "grid-model", "-p", "ass-core") $packages)
    if (($args -join " ") -cne "-p line-class -p grid-model -p ass-core") { throw "full existing group order was not preserved" }
}
Check "artifact_path_cannot_escape_cache_bin" {
    if (Get-BenchCacheExecutable $fixture "bin/../../main.exe") { throw "cache path traversal was accepted" }
}
Check "actual_recipe_changes_with_toolchain_or_package_order" {
    # Render exact recipe hashes with mocked version commands; never run Cargo here.
    function rustc { $global:LASTEXITCODE = 0; return $script:testCompilerVersion }
    function cargo { $global:LASTEXITCODE = 0; return "cargo fixture-version" }
    Write-Output "[profile.release]" | Set-Content -LiteralPath (Join-Path $fixture "Cargo.toml")
    $script:testCompilerVersion = "rustc fixture-version-A"
    $a = Get-BenchContextHash @("-p", "grid-model", "-p", "line-class") $fixture
    $b = Get-BenchContextHash @("-p", "line-class", "-p", "grid-model") $fixture
    $script:testCompilerVersion = "rustc fixture-version-B"
    $c = Get-BenchContextHash @("-p", "grid-model", "-p", "line-class") $fixture
    $script:testCompilerVersion = "rustc fixture-version-A"
    Write-Output "[features]", 'default = ["new-feature"]' | Add-Content -LiteralPath (Join-Path $fixture "Cargo.toml")
    $d = Get-BenchContextHash @("-p", "grid-model", "-p", "line-class") $fixture
    if ($a -eq $b -or $a -eq $c -or $a -eq $d) {
        throw "changed compiler, ordered package recipe or workspace features hit old cache"
    }
}
Check "complete_git_output_pins_exact_merge_base" {
    # Exercise the actual native process as well as stubs. HEAD vs HEAD is a
    # one-line case that exposed early native pipeline termination in CI.
    Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
    try {
        $expected = git rev-parse --verify HEAD
        if ($LASTEXITCODE -ne 0 -or (Resolve-ExactBenchMergeBase "HEAD") -cne $expected) {
            throw "did not pin the single exact commit"
        }
    } finally { Pop-Location }
}
Check "merge_base_output_fails_closed" {
    function git {
        $global:LASTEXITCODE = $script:fixtureGitStatus
        return $script:fixtureGitOutput
    }
    foreach ($case in @(
        @{status = 1; output = @($commit); name = "failed with output"},
        @{status = 0; output = @(); name = "empty"},
        @{status = 0; output = @("invalid"); name = "malformed"},
        @{status = 0; output = @($commit, $lock); name = "multiple"}
    )) {
        $script:fixtureGitStatus = $case.status
        $script:fixtureGitOutput = $case.output
        $rejected = $false
        try { [void](Resolve-ExactBenchMergeBase "fixture") }
        catch {
            if ($_.Exception.Message -notmatch "Cannot pin a unique benchmark merge base") { throw }
            $rejected = $true
        }
        if (!$rejected) { throw "accepted $($case.name) Git output" }
    }
}
Write-Host "Synthetic fixtures: $fixture"
if ($failures.Count) { throw "$($failures.Count) benchmark parity tests failed." }
