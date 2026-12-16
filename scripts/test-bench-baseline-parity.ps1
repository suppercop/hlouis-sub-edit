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
    $b[0x500] = $Data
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

function Assert-Compare([string]$Name, [string]$PrExe, [switch]$Suppress, [double]$Ceiling = 100.0, [bool]$ShouldFail, [string]$RequiredStatus, [string]$ForbiddenStatus = "", [switch]$NoBaseline, [string]$Evidence = "", [switch]$MissingReferenceEntry, [switch]$UnexpectedRecheckId, [switch]$GroupedMetric, [string]$BaselineExe = $mainExe) {
    $case = Join-Path $fixture $Name
    $criterion = Join-Path $case "criterion"
    $relName = if ($GroupedMetric) { "media_hot_paths/rgba_upload_prep_1080p" } else { "sample" }
    $id = if ($GroupedMetric) { "media_hot_paths/rgba upload prep 1080p" } else { "sample" }
    $out = Join-Path $case "out"
    foreach ($side in @(@("main", 10.0), @("pr", 12.0))) {
        if ($NoBaseline -and $side[0] -eq "main") { continue }
        $d = Join-Path $criterion "$relName/$($side[0])"
        New-Item -ItemType Directory -Force -Path $d | Out-Null
        @{median = @{point_estimate = [double]$side[1]}; mean = @{point_estimate = [double]$side[1]}} |
            ConvertTo-Json -Depth 3 | Set-Content -LiteralPath (Join-Path $d "estimates.json")
        @{full_id = $id} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $d "benchmark.json")
    }
    $mainManifest = Join-Path $case "main-manifest.json"
    $prManifest = Join-Path $case "pr-manifest.json"
    $buildBase = @{targetCache = "isolated-base"; cargoFresh = $false; recipeSha = 'B' * 64; features = @("fixture")}
    $buildPr = @{targetCache = "runner-workspace"; cargoFresh = $true; recipeSha = 'B' * 64; features = @("fixture")}
    $fixturesForMain = if ($MissingReferenceEntry) { @{} } else { @{$id = @{crate = "fixture"; target = "fixture"; exe = $BaselineExe; build = $buildBase}} }
    @{benchmarks = $fixturesForMain} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $mainManifest
    @{benchmarks = @{$id = @{crate = "fixture"; target = "fixture"; exe = $PrExe; build = $buildPr}}} |
        ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $prManifest
    $limits = Join-Path $case "ceilings.json"
    @{benchmarks = @{sample = @{ci_max_ns = $Ceiling; ci_median_ns = 10.0}}} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $limits
    $argsMap = @{CriterionDir = $criterion; OutDir = $out; CeilingsPath = $limits; FailOnCeiling = $true; NoStepSummary = $true; ManifestPath = $prManifest; FailedOutPath = (Join-Path $case "failed.json")}
    if ($hasReferenceManifest) { $argsMap.ReferenceManifestPath = $mainManifest }
    if ($hasSuppression -and $Suppress) { $argsMap.SuppressIdenticalCodeRegression = $true }
    $failure = ""
    if ($Evidence -and (Get-Command $compare).Parameters.ContainsKey("RecheckedBenchIds")) {
        $argsMap.RecheckedBenchIds = @(if ($UnexpectedRecheckId) { "not-in-second-pass" } else { $relName })
    }
    if ($Evidence) {
        $seen = [System.Collections.Generic.List[string]]::new()
        try {
            & $compare @argsMap 6>&1 | ForEach-Object { $seen.Add([string]$_); Write-Host $_ }
        } catch { $failure = $_.Exception.Message }
        $evidenceLines = @($seen | Where-Object { $_.StartsWith("BENCH_RUNTIME_EQUIVALENCE ") })
        if ($evidenceLines.Count -ne 1) { throw "$Name lacks exactly one runtime diagnostic ($($evidenceLines.Count) found)." }
        $record = $evidenceLines[0].Substring("BENCH_RUNTIME_EQUIVALENCE ".Length) | ConvertFrom-Json
        if ($GroupedMetric -and ($record.benchmark -cne $relName -or !$record.prBuild.cargoFresh -or $record.baseBuild.cargoFresh -or
            $record.prBuild.recipeSha -cne $record.baseBuild.recipeSha -or $record.baseBuild.features[0] -cne "fixture")) {
            throw "$Name did not report the real grouped lookup and both artifact recipes."
        }
        if ($Evidence -eq "IDENTICAL") {
            if ($record.verdict -ne $Evidence -or $record.pr.runtime -notmatch '^[0-9A-F]{64}$' -or
                $record.pr.runtime -cne $record.base.runtime -or $record.differences.Count) { throw "$Name has incorrect matching fingerprints." }
        } elseif ($Evidence -eq "rich-count-only") {
            if ($record.verdict -cne "IDENTICAL" -or $record.reason -cne $Evidence -or $record.pr.runtime -ceq $record.base.runtime -or
                $record.pr.rich.countlessRuntime -notmatch '\A[0-9A-F]{64}\z' -or
                $record.pr.rich.countlessRuntime -cne $record.base.rich.countlessRuntime -or
                $record.pr.rich.records[0].count -ne 26 -or $record.base.rich.records[0].count -ne 25) {
                throw "$Name must report both decoded count lists and equal full runtime after count-only canonicalization."
            }
        } elseif ($Evidence -in @(".text", ".rdata", "import-directory", "DLL")) {
            if ($record.verdict -ne "DIFFERENT" -or $record.differences -cnotcontains $Evidence -or
                $record.pr.runtime -notmatch '^[0-9A-F]{64}$' -or $record.base.runtime -notmatch '^[0-9A-F]{64}$') {
                throw "$Name does not attribute the runtime difference to $Evidence."
            }
        } elseif ($record.verdict -ne "NOT_COMPARABLE" -or $record.reason -cne $Evidence) {
            throw "$Name has incorrect refusal reason '$($record.reason)'."
        }
    } else {
        try { & $compare @argsMap } catch { $failure = $_.Exception.Message }
    }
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

Check "recheck_telemetry_logs_normalized_equal_hashes" { Assert-Compare "report-same" $sameExe -Suppress -ShouldFail $false -RequiredStatus IDENTICAL_CODE -Evidence IDENTICAL }
Check "recheck_telemetry_identifies_text_difference" { Assert-Compare "report-code" $codeExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence .text }
Check "recheck_telemetry_identifies_rdata_difference" { Assert-Compare "report-data" $dataExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence .rdata }
Check "recheck_telemetry_identifies_import_bytes" { Assert-Compare "report-import" $importExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence import-directory }
Check "recheck_telemetry_identifies_adjacent_dll_set" { Assert-Compare "report-dll" $dllExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence DLL }
Check "recheck_telemetry_explains_unsupported_pe" { Assert-Compare "report-invalid" $unknownExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence 'pr:invalid-dos-header' }
Check "recheck_telemetry_explains_missing_manifest" { Assert-Compare "report-manifest" $sameExe -MissingReferenceEntry -Suppress -ShouldFail $true -RequiredStatus REGRESSION -Evidence 'missing-base-manifest-entry' }
Check "recheck_telemetry_explains_missing_baseline" { Assert-Compare "report-no-baseline" $sameExe -NoBaseline -Suppress -ShouldFail $false -RequiredStatus NO_BASELINE -Evidence 'no-base-estimate' }
Check "recheck_telemetry_preserves_grouped_id_and_build_provenance" {
    Assert-Compare "report-grouped" $sameExe -GroupedMetric -Suppress -ShouldFail $false -RequiredStatus IDENTICAL_CODE -Evidence IDENTICAL
}
Check "recheck_telemetry_explains_missing_current_row" { Assert-Compare "report-no-current" $sameExe -UnexpectedRecheckId -Suppress -ShouldFail $false -RequiredStatus IDENTICAL_CODE -Evidence 'current-estimate-missing-after-recheck' }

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
    $prTarget = Join-Path $case "isolated-pr"
    New-Item -ItemType Directory -Path $prTarget | Out-Null
    $prFakeExe = Join-Path $prTarget "fixture__fixture.exe"
    Copy-Item -LiteralPath $sameExe -Destination $prFakeExe
    $prov = @{rustcSha = 'B' * 64; recipeEnvironmentSha = 'C' * 64}
    $prBuild = @{targetCache = "isolated-pr"; cargoFresh = $false; recipeSha = 'D' * 64; provenance = $prov}
    $prFakeManifest = [PSCustomObject]@{executables = @([PSCustomObject]@{crate = "fixture"; target = "fixture"; exe = $prFakeExe; build = $prBuild})}
    function Initialize-BenchListings($Manifest) {}
    function Build-BenchManifest([string[]]$CargoPkgArgs,[string]$WorkDir,[string]$TargetDirOverride,[string]$SourceRole,[switch]$DeferListing) {
        $script:fixtureBuilds++
        if ($WorkDir -cne $baseWt -or $TargetDirOverride -cne $baseTarget -or
            ($CargoPkgArgs -join ' ') -cne "-p sibling -p fixture") { throw "Base did not use the exact worktree, isolated target or complete group." }
        $candidate = if ($ReturnArchive) { $archiveExe } else { $freshExe }
        $baseBuild = @{targetCache = "isolated-base"; cargoFresh = $false; recipeSha = 'D' * 64; provenance = $prov}
        $artifact = [PSCustomObject]@{ crate = "fixture"; target = "fixture"; exe = $candidate; build = $baseBuild }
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
        $call = @{
            PackageArgs = @("-p","sibling","-p","fixture"); Worktree = $baseWt; TargetDir = $baseTarget
            RequiredKeys = $keys; CriterionHome = $case; PrManifest = $prFakeManifest; PrTarget = $prTarget
        }
        $result = Invoke-FreshBenchBaseline @call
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
        $recheckArgs = @{
            FailedEntries = @($failure); BaseManifestMap = $result; CriterionHome = $case; Rounds = 5
        }
        Invoke-SymmetricRecheck @recheckArgs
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
Check "workflow_does_not_publish_benchmark_executables_for_specific_prs" {
    $workflow = [IO.File]::ReadAllText((Join-Path (Split-Path -Parent $PSScriptRoot) ".github/workflows/ci.yml"))
    $prNumber = 'github(?:\.event|\[[''"]event[''"]\])(?:\.pull_request|\[[''"]pull_request[''"]\])(?:\.number|\[[''"]number[''"]\])'
    $literalNumber = '(?<![\w.])(?:\d+|''\d+''|"\d+")(?![\w.])'
    $comparison = '(?:==|!=|<=|>=|<|>)'
    if ($workflow -match "$prNumber\s*$comparison\s*$literalNumber|$literalNumber\s*$comparison\s*$prNumber" -or
        $workflow -match 'ARCHIVE_RECHECK_EVIDENCE|StageRecheckEvidence|bench-recheck|Upload public CI recheck EXE pairs') {
        throw "Unexpected PR-number condition or temporary benchmark EXE publishing."
    }
    $step = [regex]::Match($workflow, '(?ms)^      - name: Upload shard [^\r\n]+\r?\n.*?(?=^      - |^  [\w-]+:|\z)').Value
    if ($step -notmatch '(?m)^        if: always\(\)[ \t]*\r?$' -or
        $step -notmatch '(?m)^        uses: actions/upload-artifact@' -or
        $step -notmatch '(?m)^          name: bench-shard-\$\{\{ matrix\.shard \}\}[ \t]*\r?$' -or
        $step -notmatch '(?m)^          path: dist/shard-\$\{\{ matrix\.shard \}\}/[ \t]*\r?$' -or
        $step -notmatch '(?m)^          retention-days: 1[ \t]*\r?$') {
        throw "Ordinary benchmark result upload was removed or changed."
    }
}

function New-RichFixture([string]$Name, [uint32]$Key, [uint32]$Count, [uint32]$Tool = 0x010490A5, [string]$Fault = "") {
    # Synthetic, non-runnable PE bytes. The real PE header remains at 0x80.
    $path = Join-Path $fixture "$Name.exe"
    $bytes = [IO.File]::ReadAllBytes($mainExe)
    Set-U32 $bytes 0x40 ([uint32]0x536E6144 -bxor $Key)
    foreach ($o in @(0x44, 0x48, 0x4c)) { Set-U32 $bytes $o $Key }
    Set-U32 $bytes 0x50 ($Tool -bxor $Key)
    Set-U32 $bytes 0x54 ($Count -bxor $Key)
    Set-U32 $bytes 0x58 ([uint32]0x01058FCF -bxor $Key)
    Set-U32 $bytes 0x5c ([uint32]12 -bxor $Key)
    Set-U32 $bytes 0x60 0x68636952
    Set-U32 $bytes 0x64 $Key
    switch ($Fault) {
        "key" { Set-U32 $bytes 0x64 ($Key -bxor 1) }
        "dans" { Set-U32 $bytes 0x40 ([uint32]0x536E6145 -bxor $Key) }
        "padding" { Set-U32 $bytes 0x48 ($Key -bxor 1) }
        "duplicate" { Set-U32 $bytes 0x70 0x68636952 }
        "duplicate-dans" { Set-U32 $bytes 0x54 ([uint32]0x536E6144 -bxor $Key) }
        "truncated" { Set-U32 $bytes 0x60 0; Set-U32 $bytes 0x7c 0x68636952 }
        "shifted" {
            $blob = [byte[]]::new(40)
            [Buffer]::BlockCopy($bytes, 0x40, $blob, 0, 40)
            [Array]::Clear($bytes, 0x40, 40)
            [Buffer]::BlockCopy($blob, 0, $bytes, 0x44, 40)
        }
        "misaligned" { Set-U32 $bytes 0x60 0; Set-U32 $bytes 0x62 0x68636952; Set-U32 $bytes 0x66 $Key }
        "broken-pair" { Set-U32 $bytes 0x60 0; Set-U32 $bytes 0x64 0x68636952; Set-U32 $bytes 0x68 $Key }
        "outside" { $bytes[0x70] = 0x7b }
        "import" { $bytes[0x4a0] = 0x77 }
    }
    [IO.File]::WriteAllBytes($path,$bytes)
    return $path
}
function Assert-RichDecision([string]$PrExe,[string]$BaseExe,[string]$Verdict,[string]$Reason,[string]$ExpectedFault = "") {
    $ref = @{crate = "fixture"; target = "fixture"; exe = $BaseExe}
    $cur = @{crate = "fixture"; target = "fixture"; exe = $PrExe}
    $cmp = Get-BenchExecutableComparison $cur $ref @{} -Detailed
    if ($cmp.verdict -cne $Verdict -or $cmp.reason -cne $Reason) {
        throw "expected $Verdict/$Reason, got $($cmp.verdict)/$($cmp.reason)"
    }
    if ($ExpectedFault -and ($cmp.pr.rich.status -cne "invalid" -or $cmp.pr.rich.reason -cne $ExpectedFault)) {
        throw "Rich structural corruption was not reported as $ExpectedFault."
    }
    if ($Reason -eq "toolchain-mismatch" -and ($cmp.pr.rich.records.Count -ne 2 -or $cmp.base.rich.records.Count -ne 2)) {
        throw "missing decoded toolchain records"
    }
}
$richBase = New-RichFixture "rich-base" 0x44332211 25
$richCount = New-RichFixture "rich-count" 0x66554433 26
Check "rich_count_only_identical_after_recheck" {
    Assert-Compare "rich-count-only" $richCount -BaselineExe $richBase -Suppress -ShouldFail $false -RequiredStatus IDENTICAL_CODE -Evidence rich-count-only
}
Check "rich_count_only_keeps_original_first_pass_regression" {
    Assert-Compare "rich-first-pass" $richCount -BaselineExe $richBase -ShouldFail $true -RequiredStatus REGRESSION
}
Check "rich_count_only_does_not_waive_ceiling_after_recheck" {
    Assert-Compare "rich-ceiling" $richCount -BaselineExe $richBase -Suppress -Ceiling 10 -ShouldFail $true -RequiredStatus OVER_CEILING -ForbiddenStatus REGRESSION
}
Check "rich_build_mismatch_remains_different" {
    $rich = New-RichFixture "rich-build" 0x66554433 26 -Tool 0x010490A8
    Assert-RichDecision $rich $richBase DIFFERENT toolchain-mismatch
}
Check "rich_prod_id_mismatch_remains_different" {
    $rich = New-RichFixture "rich-prod" 0x66554433 26 -Tool 0x010590A5
    Assert-RichDecision $rich $richBase DIFFERENT toolchain-mismatch
}
Check "rich_corrupt_key_remains_different" {
    $rich = New-RichFixture "rich-key" 0x66554433 26 -Fault key
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-dans
}
Check "rich_corrupt_dans_remains_different" {
    $rich = New-RichFixture "rich-dans" 0x66554433 26 -Fault dans
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-dans
}
Check "rich_corrupt_padding_remains_different" {
    $rich = New-RichFixture "rich-padding" 0x66554433 26 -Fault padding
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-padding
}
Check "rich_ambiguous_marker_remains_different" {
    $rich = New-RichFixture "rich-duplicate" 0x66554433 26 -Fault duplicate
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable ambiguous-rich-marker
}
Check "rich_unaligned_marker_remains_different" {
    $rich = New-RichFixture "rich-unaligned" 0x66554433 26 -Fault misaligned
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-rich-boundary
}
Check "rich_incomplete_record_pair_remains_different" {
    $rich = New-RichFixture "rich-broken-pair" 0x66554433 26 -Fault broken-pair
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-rich-record-pairs
}
Check "rich_count_with_changed_dos_stub_outside_block_remains_different" {
    $rich = New-RichFixture "rich-stub-outside" 0x66554433 26 -Fault outside
    Assert-RichDecision $rich $richBase DIFFERENT runtime-fingerprint-mismatch
}
Check "rich_count_with_changed_import_data_remains_different" {
    $rich = New-RichFixture "rich-import-outside" 0x66554433 26 -Fault import
    Assert-RichDecision $rich $richBase DIFFERENT runtime-fingerprint-mismatch
}
Check "rich_key_change_without_count_change_remains_different" {
    $rich = New-RichFixture "rich-key-only" 0x66554433 25
    Assert-RichDecision $rich $richBase DIFFERENT rich-encoding-mismatch-without-count-change
}

Check "rich_second_decoded_dans_is_not_accepted" {
    $rich = New-RichFixture "rich-second-dans" 0x66554433 26 -Fault duplicate-dans
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable ambiguous-dans
}
Check "rich_trailer_cannot_straddle_e_lfanew" {
    $rich = New-RichFixture "rich-truncated-trailer" 0x66554433 26 -Fault truncated
    Assert-RichDecision $rich $richBase DIFFERENT rich-not-comparable invalid-rich-boundary
}
Check "rich_valid_block_at_different_offset_remains_different" {
    $rich = New-RichFixture "rich-shifted-span" 0x66554433 26 -Fault shifted
    Assert-RichDecision $rich $richBase DIFFERENT rich-span-mismatch
}
Check "rich_missing_in_one_image_remains_different" {
    Assert-RichDecision $richCount $mainExe DIFFERENT rich-not-comparable
}
function Assert-SymmetricBuildFixture([string]$Case, [string]$PrInput, [string]$BaseInput, [string]$Failure = "", [switch]$StalePr) {
    $root = Join-Path $fixture $Case
    $prTarget = Join-Path $root "t-pr"
    $baseTarget = Join-Path $root "t-ba"
    New-Item -ItemType Directory -Force -Path $prTarget,$baseTarget | Out-Null
    $p = Join-Path $prTarget "bench.exe"; $b = Join-Path $baseTarget "bench.exe"
    Copy-Item -LiteralPath $PrInput -Destination $p
    Copy-Item -LiteralPath $BaseInput -Destination $b
    $shared = @{rustcSha = ('C' * 64); recipeEnvironmentSha = ('A' * 64); compilerArtifactFresh = 0}
    $prBuild = @{targetCache = "isolated-pr"; cargoFresh = [bool]$StalePr; recipeSha = 'B' * 64; provenance = $shared}
    $baseBuild = @{targetCache = "isolated-base"; cargoFresh = $false; recipeSha = 'B' * 64; provenance = $shared}
    $prItem = [PSCustomObject]@{crate = "fixture"; target = "fixture"; exe = $p; build = $prBuild}
    $baseItem = [PSCustomObject]@{crate = "fixture"; target = "fixture"; exe = $b; build = $baseBuild}
    $pr = [PSCustomObject]@{executables = @($prItem); benchmarks = [ordered]@{}}
    $script:preflightProbeCalls = 0
    $script:preflightBenchCalls = 0
    function Build-BenchManifest([string[]]$CargoPkgArgs,[string]$WorkDir,[string]$TargetDirOverride,[string]$SourceRole,[switch]$DeferListing) {
        if ($TargetDirOverride -cne $baseTarget -or $SourceRole -cne "isolated-base" -or !$DeferListing) {
            throw "Preflight must receive a fresh unlisted base build."
        }
        return [PSCustomObject]@{executables = @($baseItem); benchmarks = [ordered]@{}}
    }
    function Initialize-BenchListings($Manifest) {
        $script:preflightProbeCalls++
        $Manifest.benchmarks["sample"] = $baseItem
    }
    function Invoke-BenchExe([string]$ExePath,[string]$Baseline,[string]$CriterionHome) {
        if ($ExePath -cne $b -or $Baseline -cne "main") { throw "Unexpected timed executable." }
        $script:preflightBenchCalls++
    }
    $required = [System.Collections.Generic.HashSet[string]]::new()
    [void]$required.Add("fixture::fixture")
    $listed = $null; $errorText = ""
    try {
        $listed = Invoke-FreshBenchBaseline -PackageArgs @("-p","fixture") -Worktree $root -TargetDir $baseTarget -RequiredKeys $required -CriterionHome $root -PrManifest $pr -PrTarget $prTarget
    } catch { $errorText = $_.Exception.Message }
    if ($Failure) {
        if ($errorText -notmatch ('build-asymmetry:.*'+[regex]::Escape($Failure)) -or $script:preflightProbeCalls -ne 0 -or $script:preflightBenchCalls -ne 0){
            throw "$Case must reject before any executable is called. Got: $errorText"
        }
    } elseif ($errorText -or $script:preflightProbeCalls -ne 1 -or $script:preflightBenchCalls -ne 1 -or $listed["sample"].exe -cne $b) {
        throw "$Case should permit ordinary benchmark execution, not assume equivalence. Got: $errorText"
    }
}


function New-FontsRichPreflightFixture([string]$Name, [object[]]$Records) {
    # Non-runnable PE fixture: shift the synthetic PE header, sections and debug file pointer
    # to make room for every decoded Rich record from the fonts shard.
    $path = Join-Path $fixture "$Name.exe"
    $original = [IO.File]::ReadAllBytes($mainExe)
    $bytes = [byte[]]::new($original.Length + 0x80)
    [Buffer]::BlockCopy($original, 0, $bytes, 0, 0x80)
    [Buffer]::BlockCopy($original, 0x80, $bytes, 0x100, $original.Length - 0x80)
    Set-U32 $bytes 0x3c 0x100
    Set-U32 $bytes 0x21c 0x280 # .text file position
    Set-U32 $bytes 0x244 0x480 # .rdata file position
    Set-U32 $bytes 0x498 0x4c0 # CodeView file position

    $key = [uint32]0x44332211
    Set-U32 $bytes 0x80 ([uint32]0x536e6144 -bxor $key)
    foreach ($o in @(0x84, 0x88, 0x8c)) { Set-U32 $bytes $o $key }
    $o = 0x90
    foreach ($record in $Records) {
        $tool = ([uint32]$record[0] -shl 16) -bor [uint32]$record[1]
        Set-U32 $bytes $o ($tool -bxor $key)
        Set-U32 $bytes ($o + 4) ([uint32]$record[2] -bxor $key)
        $o += 8
    }
    Set-U32 $bytes $o 0x68636952
    Set-U32 $bytes ($o + 4) $key
    [IO.File]::WriteAllBytes($path, $bytes)
    return $path
}

# Exact decoded ProdID/build/count triples from run 49778289680, job 153354750386,
# BENCH_BUILD_PREFLIGHT for fonts::fonts. Only slots 7 and 8 trade places.
$fontsPrRecords = @(
    @(147, 30729, 12),
    @(257, 36815, 2),
    @(259, 36815, 4),
    @(260, 36815, 11),
    @(261, 36815, 24),
    @(257, 33145, 5),
    @(260, 37029, 1),
    @(1, 0, 144),
    @(0, 0, 16),
    @(258, 37029, 1)
)
$fontsBaseRecords = @(
    @(147, 30729, 12),
    @(257, 36815, 2),
    @(259, 36815, 4),
    @(260, 36815, 11),
    @(261, 36815, 24),
    @(257, 33145, 5),
    @(1, 0, 144),
    @(260, 37029, 1),
    @(0, 0, 16),
    @(258, 37029, 1)
)
$fontsPrExe = New-FontsRichPreflightFixture "fonts-reordered-pr" $fontsPrRecords
$fontsBaseExe = New-FontsRichPreflightFixture "fonts-reordered-base" $fontsBaseRecords

Check "symmetry_preflight_allows_fonts_rich_record_reordering" {
    Assert-SymmetricBuildFixture "pf-fonts-reordered" $fontsPrExe $fontsBaseExe
}
Check "symmetry_preflight_rejects_added_rich_tool_identity_before_any_exec" {
    $added = New-FontsRichPreflightFixture "fonts-added-tool" ($fontsBaseRecords + ,@(2, 12345, 1))
    Assert-SymmetricBuildFixture "pf-fonts-added" $added $fontsBaseExe toolchain-mismatch
}
Check "symmetry_preflight_rejects_missing_rich_tool_identity_before_any_exec" {
    $missing = New-FontsRichPreflightFixture "fonts-missing-tool" ($fontsBaseRecords[0..8])
    Assert-SymmetricBuildFixture "pf-fonts-missing" $missing $fontsBaseExe toolchain-mismatch
}
Check "symmetry_preflight_ignores_rich_count_changes_in_fonts_records" {
    $changed = $fontsBaseRecords.Clone()
    $changed[7] = @(260, 37029, 2)
    $differentCount = New-FontsRichPreflightFixture "fonts-changed-count" $changed
    Assert-SymmetricBuildFixture "pf-fonts-count" $differentCount $fontsBaseExe
}
Check "reordered_rich_bytes_do_not_waive_the_runtime_regression_gate" {
    Assert-Compare "rich-reordered-regression" $fontsPrExe -BaselineExe $fontsBaseExe -Suppress -ShouldFail $true -RequiredStatus REGRESSION -ForbiddenStatus IDENTICAL_CODE
}

Check "symmetry_preflight_blocks_build_mismatch_before_any_exec" {
    $rich = New-RichFixture "pf-build" 0x66554433 26 -Tool 0x010490A8
    Assert-SymmetricBuildFixture "pf-build-flow" $rich $richBase toolchain-mismatch
}
Check "symmetry_preflight_allows_count_only_to_be_measured" {
    Assert-SymmetricBuildFixture "pf-count-flow" $richCount $richBase
}
Check "symmetry_preflight_allows_a_pe_without_rich" {
    Assert-SymmetricBuildFixture "pf-absent-flow" $mainExe $sameExe
}
Check "symmetry_preflight_rejects_bad_rich_with_no_exec" {
    $rich = New-RichFixture "pf-malformed" 0x66554433 26 -Fault padding
    Assert-SymmetricBuildFixture "pf-malformed-flow" $rich $richBase invalid-rich
}
Check "symmetry_preflight_leaves_an_unsupported_pe_to_the_strict_gate" {
    Assert-SymmetricBuildFixture "pf-unsupported-flow" $unknownExe $richBase
}
Check "symmetry_preflight_does_not_waive_changes_outside_rich" {
    $rich = New-RichFixture "pf-outside" 0x66554433 26 -Fault outside
    Assert-SymmetricBuildFixture "pf-outside-flow" $rich $richBase
    Assert-RichDecision $rich $richBase DIFFERENT runtime-fingerprint-mismatch
}
Check "symmetry_preflight_refuses_reused_workspace_artifact" {
    Assert-SymmetricBuildFixture "pf-reused-flow" $richCount $richBase reused-compiler-artifact -StalePr
}

Check "symmetry_workflow_caches_registry_only_for_bench" {
    $root = Split-Path -Parent $PSScriptRoot
    $workflow = [IO.File]::ReadAllText((Join-Path $root ".github/workflows/ci.yml"))
    $composite = [IO.File]::ReadAllText((Join-Path $root ".github/actions/setup-rust-native/action.yml"))
    $bench = [regex]::Match($workflow,'(?ms)^  bench-shard:[\r\n].*?(?=^  bench:)').Value
    if ($bench -notmatch 'cache-prefix: bench-registry-s' -or $bench -notmatch 'cache-output: "false"' -or
        $composite -notmatch 'cache-targets: .*inputs\.cache-output' -or $composite -notmatch 'cache-bin: .*inputs\.cache-output') {
        throw "Benchmark workflow retained a compiled-output cache path."
    }
}
Check "symmetric_build_uses_two_empty_targets_and_the_same_cargo_recipe" {
    $case = Join-Path $fixture "symmetric-cargo-invocations"
    $repoRoot = Join-Path $case "repo"; $baseTree = Join-Path $case "base-src"
    $targetPr = Join-Path $case "t-pr"; $targetBase = Join-Path $case "t-ba"
    New-Item -ItemType Directory -Force -Path $repoRoot,$baseTree,$targetPr,$targetBase | Out-Null
    foreach ($dir in @($repoRoot,$baseTree)) {
        Set-Content -LiteralPath (Join-Path $dir "Cargo.toml") -Value @("[profile.release]", "opt-level = 3")
    }
    $root = Split-Path -Parent $PSScriptRoot
    $tok = $null; $parseErrors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot "run-bench-shard.ps1"), [ref]$tok, [ref]$parseErrors)
    if ($parseErrors.Count) { throw "Cannot parse the real build function." }
    $buildFn = $ast.Find({param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq "Build-BenchManifest"}, $true)
    if (!$buildFn) { throw "Build function missing." }
    . ([scriptblock]::Create($buildFn.Extent.Text))
    function Get-OptionalProperty($Obj,[string]$Name) { return Get-BenchProperty $Obj $Name }
    function Get-CrateNameFromPackageId([string]$PackageId,[string]$ManifestPath) { return "fixture" }
    function Initialize-BenchListings($Manifest) { throw "unexpected attempt to execute a mock benchmark" }
    $script:mockCargoLaunches = [System.Collections.Generic.List[object]]::new()
    function rustc {
        $global:LASTEXITCODE = 0
        "rustc 1.100.1 (fixture)"
    }
    function cargo {
        if ($env:CARGO_TARGET_DIR -cne $env:CARGO_BUILD_BUILD_DIR) { throw "Cargo build-dir and target-dir were not isolated together." }
        $script:mockCargoLaunches.Add([PSCustomObject]@{target = $env:CARGO_TARGET_DIR; argv = @($args)})
        $binary = Join-Path $env:CARGO_TARGET_DIR "bench.exe"
        Copy-Item -LiteralPath $mainExe -Destination $binary
        $global:LASTEXITCODE = 0
        [ordered]@{
            reason="compiler-artifact"; package_id="fixture"; manifest_path="fixture"; executable=$binary
            target=@{kind=@("bench");name="fixture"}; profile=@{opt_level="3"}; features=@("fixture"); fresh=$false
        } | ConvertTo-Json -Depth 5 -Compress
    }
    $oldTarget = $env:CARGO_TARGET_DIR; $oldBuildDir = $env:CARGO_BUILD_BUILD_DIR
    $env:CARGO_TARGET_DIR = "unused-preexisting-target"; $env:CARGO_BUILD_BUILD_DIR = "unused-preexisting-build"
    try {
        $first = Build-BenchManifest -CargoPkgArgs @("-p","fixture") -WorkDir $repoRoot -TargetDirOverride $targetPr -SourceRole isolated-pr -DeferListing
        $second = Build-BenchManifest -CargoPkgArgs @("-p","fixture") -WorkDir $baseTree -TargetDirOverride $targetBase -SourceRole isolated-base -DeferListing
        if ($env:CARGO_TARGET_DIR -cne "unused-preexisting-target" -or $env:CARGO_BUILD_BUILD_DIR -cne "unused-preexisting-build") {
            throw "Target environment was not restored."
        }
        $p = $first.executables[0].build; $b = $second.executables[0].build
        if ($script:mockCargoLaunches.Count -ne 2 -or $script:mockCargoLaunches[0].target -cne $targetPr -or
            $script:mockCargoLaunches[1].target -cne $targetBase -or
            ($script:mockCargoLaunches[0].argv[3..9] -join " ") -cne ($script:mockCargoLaunches[1].argv[3..9] -join " ") -or
            $p.targetCache -cne "isolated-pr" -or $b.targetCache -cne "isolated-base" -or $p.recipeSha -cne $b.recipeSha -or
            $p.cargoFresh -or $b.cargoFresh -or $first.benchmarks.Count -or $second.benchmarks.Count) {
            throw "Build sides were not symmetric or listed before preflight."
        }
        $rejected = $false
        try { [void](Build-BenchManifest -CargoPkgArgs @("-p","fixture") -WorkDir $repoRoot -TargetDirOverride $targetPr -SourceRole isolated-pr -DeferListing) }
        catch { if($_.Exception.Message -notmatch "target directory was not empty"){throw}; $rejected = $true }
        if (!$rejected -or $script:mockCargoLaunches.Count -ne 2) { throw "A populated PR target was not rejected before Cargo." }
    } finally {
        $env:CARGO_TARGET_DIR = $oldTarget
        $env:CARGO_BUILD_BUILD_DIR = $oldBuildDir
    }
}

Check "workflow_twelve_shards_preserve_the_main_and_pr_bench_inventories" {
    $root = Split-Path -Parent $PSScriptRoot
    $workflow = [IO.File]::ReadAllText((Join-Path $root ".github/workflows/ci.yml"))
    $plan = [regex]::Match($workflow, '(?ms)^  bench-plan:.*?(?=^  bench-shard:)').Value
    $mainCall = [regex]::Matches($plan, '(?m)^[ \t]*\$matrixJson = \./scripts/select-bench-crates\.ps1 -All -ShardCount (\d+) -TimesPath \$timesPath[ \t]*\r?$')
    $prCall = [regex]::Matches($plan, '(?m)^[ \t]*\$matrixJson = \./scripts/select-bench-crates\.ps1 -BaseSha \$baseSha -BaseRef \$baseRef -ShardCount (\d+) -MinShardSeconds 120 -TimesPath \$timesPath[ \t]*\r?$')
    if ($mainCall.Count -ne 1 -or $prCall.Count -ne 1) { throw "Expected one main and one PR benchmark planning call." }
    $mainShardCount = [int]$mainCall[0].Groups[1].Value
    $prShardCount = [int]$prCall[0].Groups[1].Value

    $targets = @{}
    $times = [ordered]@{}
    $expected = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($file in Get-ChildItem -Path (Join-Path $root "crates") -Filter "Cargo.toml" -Depth 1) {
        $toml = [IO.File]::ReadAllText($file.FullName)
        $benches = [regex]::Matches($toml, '(?ms)^[ \t]*\[\[bench\]\][ \t]*\r?\n(.*?)(?=^[ \t]*\[|\z)')
        if ($benches.Count -eq 0) { continue }
        $crate = [regex]::Match($toml, '(?m)^[ \t]*name[ \t]*=[ \t]*"([^"]+)"').Groups[1].Value
        if (!$crate -or $targets.ContainsKey($crate)) { throw "Missing or repeated benched package in the Cargo manifests." }
        $targets[$crate] = @(
            foreach ($bench in $benches) {
                $name = [regex]::Match($bench.Groups[1].Value, '(?m)^[ \t]*name[ \t]*=[ \t]*"([^"]+)"').Groups[1].Value
                if (!$name -or !$expected.Add("${crate}::$name")) { throw "Missing or repeated benchmark target in $crate." }
                $name
            }
        )
        $times[$crate] = 180
    }
    if ($targets.Count -lt 12) { throw "Too few benched packages to exercise all 12 shards." }
    $timesPath = Join-Path $fixture "shard-planner-times.json"
    $times | ConvertTo-Json | Set-Content -LiteralPath $timesPath -Encoding utf8
    $selector = Join-Path $PSScriptRoot "select-bench-crates.ps1"
    $cases = @(
        @{name="main before"; size=8; options=@{All=$true}}
        @{name="main configured"; size=$mainShardCount; options=@{All=$true}}
        @{name="PR before"; size=8; options=@{ChangedFiles=@("scripts/test-bench-baseline-parity.ps1"); MinShardSeconds=120}}
        @{name="PR configured"; size=$prShardCount; options=@{ChangedFiles=@("scripts/test-bench-baseline-parity.ps1"); MinShardSeconds=120}}
    )
    Push-Location -LiteralPath $root
    try {
        foreach ($case in $cases) {
            $options = $case.options
            $matrix = @((& $selector @options -ShardCount $case.size -TimesPath $timesPath) | ConvertFrom-Json)
            if ($matrix.Count -ne $case.size) { throw "$($case.name): unexpected shard count $($matrix.Count)." }
            $seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
            foreach ($row in $matrix) {
                $argsFromCrates = ($row.crates | ForEach-Object { "-p $_" }) -join " "
                if (!$argsFromCrates -or $row.pkg_args -cne $argsFromCrates) { throw "$($case.name): inconsistent benchmark arguments." }
                foreach ($crate in $row.crates) {
                    if (!$targets.ContainsKey($crate)) { throw "$($case.name): unknown package $crate." }
                    foreach ($target in $targets[$crate]) {
                        if (!$seen.Add("${crate}::$target")) { throw "$($case.name): duplicate target ${crate}::$target." }
                    }
                }
            }
            if (!$seen.SetEquals($expected)) { throw "$($case.name): flattened target inventory differs from the Cargo manifests." }
        }
    } finally {
        Pop-Location
    }
    if ($mainShardCount -ne 12 -or $prShardCount -ne 12) {
        throw "Expected 12 shards in both workflow branches, got main=$mainShardCount and PR=$prShardCount."
    }
}

Check "workspace_test_partitions_match_cargo_metadata_once_each" {
    . (Join-Path $PSScriptRoot "run-workspace-test-partition.ps1")
    $metadata = [PSCustomObject]@{
        workspace_members = @("id-alpha","id-beta","id-gamma")
        packages = @(
            @{ id="id-alpha"; name="alpha" }, @{ id="id-beta"; name="beta" }
            @{ id="id-gamma"; name="gamma" }, @{ id="external"; name="excluded" }
        )
    }
    $workspace = Get-CiWorkspaceById $metadata
    if ($workspace.Count -ne 3 -or $workspace.ContainsKey("external")) { throw "Non-workspace package included." }
    $groups = New-CiPackagePartitions @($workspace.Values) @{alpha=50; beta=30; gamma=20}
    if ($groups[0].weight -ne 50 -or $groups[1].weight -ne 50) { throw "Plan ignored measured package weights." }
    $cases = @(
        @{ groups=@(@{packages=@("alpha","beta")},@{packages=@("beta","gamma")}); error="Duplicate" }
        @{ groups=@(@{packages=@("alpha")},@{packages=@("gamma")}); error="Missing" }
        @{ groups=@(@{packages=@("alpha","beta")},@{packages=@("gamma","excluded")}); error="Unknown" }
    )
    foreach ($case in $cases) {
        $rejected = $false
        try { Assert-CiPackagePartitionCoverage @($workspace.Values) $case.groups }
        catch { if ($_.Exception.Message -notmatch "^$($case.error)") { throw }; $rejected = $true }
        if (!$rejected) { throw "Partition coverage accepted $($case.error) membership." }
    }
}

Check "workspace_test_inventory_covers_runnable_and_ignored_tests_at_the_same_head" {
    . (Join-Path $PSScriptRoot "run-workspace-test-partition.ps1")
    $workspace = Get-CiWorkspaceById ([PSCustomObject]@{
        workspace_members=@("id-alpha","id-beta")
        packages=@(@{id="id-alpha";name="alpha"},@{id="id-beta";name="beta"})
    })
    $alpha = @{
        'package-id'="id-alpha"; 'package-name'="alpha"; status="listed"
        testcases=@{
            checks=@{ignored=$false; 'filter-match'=@{status="matches"}}
            ignored_fixture=@{ignored=$true; 'filter-match'=@{status="matches"}}
        }
    }
    $beta = @{
        'package-id'="id-beta"; 'package-name'="beta"; status="listed"
        testcases=@{ checks=@{ignored=$false; 'filter-match'=@{status="matches"}} }
    }
    $all = Get-CiNextestInventory @{'rust-suites'=@{alpha=$alpha; beta=$beta}} $workspace
    $part = Get-CiNextestInventory @{'rust-suites'=@{alpha=$alpha}} $workspace
    $counts = Assert-CiNextestPartitionInventory $all $part @("alpha")
    if ($counts.expectedRun -ne 1 -or $counts.ignored -ne 1) { throw "Partition counts dropped the ignored test." }
    $rejected = $false
    try { [void](Assert-CiNextestPartitionInventory $all $all @("alpha")) }
    catch { if ($_.Exception.Message -notmatch "^Unexpected Nextest partition inventory") { throw }; $rejected = $true }
    if (!$rejected) { throw "Partition inventory accepted tests from a second worker." }
    [void]$part.Remove("alpha::ignored_fixture")
    $rejected = $false
    try { [void](Assert-CiNextestPartitionInventory $all $part @("alpha")) }
    catch { if ($_.Exception.Message -notmatch "^Missing or changed Nextest partition test") { throw }; $rejected = $true }
    if (!$rejected) { throw "Partition inventory accepted the lost ignored test." }
}

Check "workflow_preserves_the_single_required_test_check_and_supplemental_checks" {
    $workflow = [IO.File]::ReadAllText((Join-Path (Split-Path -Parent $PSScriptRoot) ".github/workflows/ci.yml"))
    $test = [regex]::Match($workflow, '(?ms)^  test:.*?(?=^  test-supplemental:)').Value
    $extras = [regex]::Match($workflow, '(?ms)^  test-supplemental:.*?(?=^  test-aggregate:)').Value
    $aggregate = [regex]::Match($workflow, '(?ms)^  test-aggregate:.*?(?=^  bench-plan:)').Value
    if ($test -notmatch 'partition:\s*\[1,\s*2\]' -or $test -notmatch 'fail-fast:\s*false' -or
        $test -notmatch 'run-workspace-test-partition\.ps1' -or $test -notmatch '(?m)^          cache-prefix: test[ \t]*\r?$' -or
        [regex]::Matches($workflow, '(?m)^    name: test[ \t]*\r?$').Count -ne 1 -or
        $aggregate -notmatch 'needs:\s*\[test,\s*test-supplemental\]' -or $aggregate -notmatch 'always\(\)' -or
        $aggregate -notmatch 'needs\.test\.result' -or $aggregate -notmatch 'needs\.test-supplemental\.result') {
        throw "The two workers must feed one required test check even on failures."
    }
    foreach ($command in @(
        'cargo test --workspace --doc', 'cargo test --manifest-path fuzz/Cargo.toml --test smoke_fuzz',
        'cargo test --release -p ass-core -p media --lib', 'cargo test --release -p hlouis-sub-edit --lib --bin hlouis-sub-edit'
    )) {
        if (!$extras.Contains($command) -or $extras -match 'continue-on-error:\s*true') {
            throw "A supplemental test is missing or no longer blocking: $command"
        }
    }
}

Write-Host "Synthetic fixtures: $fixture"
if ($failures.Count) { throw "$($failures.Count) benchmark parity tests failed." }
