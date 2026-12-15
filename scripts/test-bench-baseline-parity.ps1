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
Check "baseline_build_preserves_full_package_order" {
    $packages = [System.Collections.Generic.HashSet[string]]::new()
    [void]$packages.Add("grid-model")
    [void]$packages.Add("line-class")
    [void]$packages.Add("ass-core")
    $args = @(Select-BenchBaselinePackageArgs @("-p", "line-class", "-p", "new-crate", "-p", "grid-model", "-p", "ass-core") $packages)
    if (($args -join " ") -cne "-p line-class -p grid-model -p ass-core") { throw "full existing group order was not preserved" }
}
function Assert-FreshFixture([bool]$ReturnArchive) {
    $case = Join-Path $fixture "fresh-baseline-$ReturnArchive"
    $baseWt = Join-Path $case "exact-base"
    $baseTarget = Join-Path $case "isolated-target"
    $archiveBin = Join-Path $case ".bench-main-cache/bin"
    New-Item -ItemType Directory -Force -Path $baseWt,$baseTarget,$archiveBin | Out-Null
    $archiveExe = Join-Path $archiveBin "fixture__fixture.exe"
    $freshExe = Join-Path $baseTarget "fixture__fixture.exe"
    Copy-Item -LiteralPath $mainExe -Destination $archiveExe
    Copy-Item -LiteralPath $mainExe -Destination $freshExe
    $meta = @{ schema = 1; commit = $commit; lockBlob = $lock; contextHash = $context; exeSha256 = (Get-FileHash -LiteralPath $archiveExe).Hash }
    @{ benchmarks = @{ test = @{ crate = "fixture"; target = "fixture"; exe = "bin/fixture__fixture.exe"; provenance = $meta } } } |
        ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $case ".bench-main-cache/manifest.json")

    $script:fixtureBuilds = 0
    $script:measuredFixturePaths = @()
    $script:fixtureRoundOrder = @()
    $script:fixtureMedians = @{ pr = 120.0 }
    function Build-BenchManifest([string[]]$CargoPkgArgs,[string]$WorkDir,[string]$TargetDirOverride) {
        $script:fixtureBuilds++
        if ($WorkDir -cne $baseWt -or $TargetDirOverride -cne $baseTarget -or
            ($CargoPkgArgs -join ' ') -cne "-p sibling -p fixture") { throw "Base did not use the exact worktree, isolated target or complete group." }
        $candidate = if ($ReturnArchive) { $archiveExe } else { $freshExe }
        $artifact = [PSCustomObject]@{ crate = "fixture"; target = "fixture"; exe = $candidate }
        return [PSCustomObject]@{ executables = @($artifact); benchmarks = @{test = $artifact} }
    }
    function Invoke-BenchExe([string]$ExePath,[string]$Baseline,[string]$CriterionHome,[string]$ExactId) {
        if ($CriterionHome -cne $case) { throw "unexpected criterion home" }
        if ($Baseline -eq "main") {
            $script:measuredFixturePaths += $ExePath
            $script:fixtureMedians["main"] = 100.0
            # Criterion writes native stdout, which must not enter the returned hashtable.
            Write-Output "synthetic Criterion stdout, still visible on the job log"
        } elseif ($Baseline -match '\Arecheck-(base|pr)-([2-5])\z' -and $ExactId -ceq "test") {
            $side = $Matches[1]
            $round = [int]$Matches[2]
            $expectedExe = if ($side -eq "base") { $freshExe } else { $sameExe }
            if ($ExePath -cne $expectedExe) { throw "remeasurement did not reuse the exact executable" }
            $script:fixtureRoundOrder += "$side$round"
            $script:fixtureMedians[$Baseline] = if ($side -eq "base") { 100.0 } else { 97.0 + 2 * $round }
        } else { throw "unexpected recheck command" }
    }
    $keys = [System.Collections.Generic.HashSet[string]]::new()
    [void]$keys.Add("fixture::fixture")
    $rejected = $false
    Push-Location -LiteralPath $case
    try {
        $result = Invoke-FreshBenchBaseline -PackageArgs @("-p","sibling","-p","fixture") -Worktree $baseWt -TargetDir $baseTarget -RequiredKeys $keys -CriterionHome $case
    } catch {
        if ($_.Exception.Message -notmatch "was not produced in this shard's fresh target") { throw }
        $rejected = $true
    } finally { Pop-Location }
    if ($script:fixtureBuilds -ne 1) { throw "A cached manifest substituted for the fresh build." }
    if ($ReturnArchive) {
        if (!$rejected -or $script:measuredFixturePaths.Count -ne 0) { throw "An archive binary reached measurement." }
    } else {
        if ($result -isnot [hashtable]) { throw "Criterion stdout contaminated the baseline hashtable used for remeasurement." }
        if ($rejected -or $script:measuredFixturePaths.Count -ne 1 -or $script:measuredFixturePaths[0] -cne $freshExe -or
            $result.test.exe -cne $freshExe) { throw "The freshly linked baseline was not the only measured result." }

        # Exercise the real runner's alternating remeasure logic. The fake
        # Criterion estimates stay in memory; neither sample PE is executed.
        function Get-BenchDir([string]$CriterionHome,[string]$RelName) { return (Join-Path $CriterionHome $RelName) }
        function Remove-RecheckBaselines([string]$BenchDir) {}
        function Get-CriterionMedianNs([string]$BenchDir,[string]$Baseline) { return $script:fixtureMedians[$Baseline] }
        function Copy-BaselineDir([string]$BenchDir,[string]$FromBaseline,[string]$ToBaseline) {
            if (!$script:fixtureMedians.ContainsKey($FromBaseline)) { return $false }
            $script:fixtureMedians[$ToBaseline] = $script:fixtureMedians[$FromBaseline]
            return $true
        }
        $tok = $null; $parseErrors = $null
        $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot "run-bench-shard.ps1"), [ref]$tok, [ref]$parseErrors)
        if ($parseErrors.Count) { throw "Cannot parse the real runner." }
        $recheck = $ast.Find({param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq "Invoke-SymmetricRecheck"}, $true)
        if (!$recheck) { throw "real recheck function missing" }
        . ([scriptblock]::Create($recheck.Extent.Text))
        $failure = [PSCustomObject]@{id = "test"; relName = "test"; exe = $sameExe}
        Invoke-SymmetricRecheck -FailedEntries @($failure) -BaseManifestMap $result -CriterionHome $case -Rounds 5
        if (($script:fixtureRoundOrder -join " ") -cne "pr2 base2 base3 pr3 pr4 base4 base5 pr5" -or
            $script:fixtureMedians["main"] -ne 100 -or $script:fixtureMedians["pr"] -ne 105) {
            throw "The exact outputs did not reach a full alternating recheck with the expected paired median."
        }
    }
}

Check "matching_cached_exe_never_bypasses_a_fresh_build" { Assert-FreshFixture $false }
Check "artifact_outside_fresh_target_cannot_be_measured" { Assert-FreshFixture $true }
Check "pr_workflow_cannot_restore_an_executable_baseline" {
    $root = Split-Path -Parent $PSScriptRoot
    $workflow = [IO.File]::ReadAllText((Join-Path $root ".github/workflows/ci.yml"))
    $benchJob = [regex]::Match($workflow, '(?ms)^  bench-shard:[\r\n].*?(?=^  bench:)').Value
    $scriptPath = Join-Path $PSScriptRoot "run-bench-shard.ps1"
    if (!$benchJob -or $benchJob -match 'BaseCacheDir|bench-main-v2-windows-x64|restore-main-cache' -or
        (Get-Command $scriptPath).Parameters.ContainsKey("BaseCacheDir") -or
        [IO.File]::ReadAllText($scriptPath) -notmatch '\$baseManifestMap = Invoke-FreshBenchBaseline\b') {
        throw "PR runner still has an executable cache route or does not measure the fresh build."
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
