[CmdletBinding()]
param([ValidateSet(0, 1, 2)][int]$Partition = 0)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Get-CiWorkspaceById($Metadata) {
    $members = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($id in $Metadata.workspace_members) {
        if (!$members.Add($id)) { throw "Duplicate workspace member ID: $id" }
    }
    $byId = [System.Collections.Generic.Dictionary[string, string]]::new([StringComparer]::Ordinal)
    $names = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($package in $Metadata.packages) {
        if (!$members.Contains($package.id)) { continue }
        if ($package.name -cnotmatch '\A[A-Za-z0-9_-]+\z' -or !$names.Add($package.name)) {
            throw "Invalid or duplicate workspace package name: $($package.name)"
        }
        $byId.Add($package.id, $package.name)
    }
    if ($byId.Count -eq 0 -or !$members.SetEquals($byId.Keys)) {
        throw "Cargo metadata did not resolve every workspace member."
    }
    return ,$byId
}

function Assert-CiPackagePartitionCoverage([string[]]$PackageNames, [object[]]$Groups) {
    $expected = [System.Collections.Generic.HashSet[string]]::new($PackageNames, [StringComparer]::Ordinal)
    $seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    if ($Groups.Count -ne 2 -or $expected.Count -ne $PackageNames.Count) {
        throw "Expected two worker partitions of distinct workspace packages."
    }
    foreach ($group in $Groups) {
        if ($group.packages.Count -eq 0) { throw "An empty test partition is not allowed." }
        foreach ($name in $group.packages) {
            if (!$expected.Contains($name)) { throw "Unknown test partition package: $name" }
            if (!$seen.Add($name)) { throw "Duplicate test partition package: $name" }
        }
    }
    if (!$expected.SetEquals($seen)) {
        $missing = @($expected | Where-Object { !$seen.Contains($_) })
        throw "Missing test partition packages: $($missing -join ', ')"
    }
}

function New-CiPackagePartitions([string[]]$PackageNames, [System.Collections.IDictionary]$Seconds) {
    # Longest processing time first by historical Nextest test duration, not Cargo build time.
    $weighted = @(foreach ($name in $PackageNames) {
        $weight = if ($Seconds.Contains($name)) { [double]$Seconds[$name] } else { 1.0 }
        if (![double]::IsFinite($weight) -or $weight -lt 0) { throw "Invalid timing weight for $name" }
        [PSCustomObject]@{ name=$name; weight=$weight }
    })
    $groups = @(
        [PSCustomObject]@{ packages=[System.Collections.Generic.List[string]]::new(); weight=0.0 }
        [PSCustomObject]@{ packages=[System.Collections.Generic.List[string]]::new(); weight=0.0 }
    )
    foreach ($item in $weighted | Sort-Object @{Expression={ -$_.weight }}, name) {
        $g = if ($groups[0].weight -le $groups[1].weight) { $groups[0] } else { $groups[1] }
        $g.packages.Add($item.name)
        $g.weight += $item.weight
    }
    Assert-CiPackagePartitionCoverage $PackageNames $groups
    return ,$groups
}

function Get-CiNextestInventory($List, $Workspace) {
    $tests = [System.Collections.Generic.Dictionary[string,object]]::new([StringComparer]::Ordinal)
    if ($List.'rust-suites' -isnot [System.Collections.IDictionary]) { throw "Incomplete Nextest inventory." }
    foreach ($suiteItem in $List.'rust-suites'.GetEnumerator()) {
        $suite = $suiteItem.Value
        $packageId = [string]$suite.'package-id'
        if (!$Workspace.ContainsKey($packageId) -or $Workspace[$packageId] -cne $suite.'package-name') {
            throw "Unknown package in Nextest binary $($suiteItem.Key)"
        }
        if ($suite.status -cin @('skipped', 'skipped-default-filter')) { continue }
        if ($suite.status -cne 'listed') { throw "Unknown Nextest inventory status in $($suiteItem.Key)" }
        foreach ($test in $suite.testcases.GetEnumerator()) {
            $selection = $test.Value.'filter-match'.status
            if ($selection -eq 'mismatch') { continue }
            if ($selection -ne 'matches' -or $test.Value.ignored -isnot [bool]) {
                throw "Malformed Nextest test entry in $($suiteItem.Key)"
            }
            $tests.Add("$($suiteItem.Key)::$($test.Key)", [PSCustomObject]@{
                package=$Workspace[$packageId]; ignored=$test.Value.ignored
            })
        }
    }
    return ,$tests
}

function Assert-CiNextestPartitionInventory($InvAll, $InvPart, [string[]]$Packages) {
    $members = [System.Collections.Generic.HashSet[string]]::new($Packages, [StringComparer]::Ordinal)
    $expected = 0; $ignored = 0
    foreach ($test in $InvAll.GetEnumerator()) {
        if (!$members.Contains($test.Value.package)) { continue }
        ++$expected
        if ($test.Value.ignored) { ++$ignored }
        if (!$InvPart.ContainsKey($test.Key) -or $InvPart[$test.Key].ignored -ne $test.Value.ignored -or
            $InvPart[$test.Key].package -cne $test.Value.package) {
            throw "Missing or changed Nextest partition test: $($test.Key)"
        }
    }
    if ($InvPart.Count -ne $expected -or $expected -le $ignored) {
        throw "Unexpected Nextest partition inventory: expected $expected, listed $($InvPart.Count), ignored $ignored."
    }
    return [PSCustomObject]@{ expectedRun=($expected-$ignored); ignored=$ignored }
}

function Invoke-CiNextestList($Workspace, [string]$Filter = "") {
    # List ignored tests as well for the coverage audit; the actual run keeps its old default.
    $argsList = @('nextest','list','--workspace','--run-ignored','all','--message-format','json')
    if ($Filter) { $argsList += @('-E',$Filter) }
    $lines = & cargo @argsList
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) { throw "Nextest list exited $exitCode." }
    $json = ($lines -join [char]10) | ConvertFrom-Json -AsHashtable
    return ,(Get-CiNextestInventory $json $Workspace)
}

if ($Partition) {
    $lines = & cargo metadata --no-deps --format-version 1
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) { throw "Cargo metadata exited $exitCode." }
    $workspace = Get-CiWorkspaceById (($lines -join [char]10) | ConvertFrom-Json)
    $weights = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'ci-test-crate-times.json') | ConvertFrom-Json -AsHashtable
    $groups = New-CiPackagePartitions @($workspace.Values) $weights
    $group = $groups[$Partition - 1]
    $filter = ($group.packages | ForEach-Object { "package(=$_)" }) -join " | "
    $all = Invoke-CiNextestList $workspace
    $part = Invoke-CiNextestList $workspace $filter
    $counts = Assert-CiNextestPartitionInventory $all $part $group.packages
    $allIgnored = @($all.Values | Where-Object ignored).Count
    [string[]]$inventoryKeys = @($all.Keys)
    [Array]::Sort($inventoryKeys, [StringComparer]::Ordinal)
    $inventoryLines = foreach ($key in $inventoryKeys) {
        "$key/$($all[$key].ignored)"
    }
    $digest = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData(
        [Text.Encoding]::UTF8.GetBytes(($inventoryLines -join [char]10))))
    $summary = [ordered]@{
        partition=$Partition; packages=@($group.packages | Sort-Object); estimatedSeconds=[Math]::Round($group.weight,3)
        workspacePackages=$workspace.Count; workspaceExpectedRun=($all.Count - $allIgnored)
        workspaceIgnored=$allIgnored; workspaceInventorySha256=$digest
        expectedRun=$counts.expectedRun; ignored=$counts.ignored
    }
    Write-Host ('NEXTEST_PARTITION_INVENTORY ' + ($summary | ConvertTo-Json -Compress))
    # Filter tests after evaluating the unchanged full Cargo workspace selection/features.
    & cargo nextest run --workspace --no-fail-fast -E $filter
    exit $LASTEXITCODE
}
