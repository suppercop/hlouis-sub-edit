param(
    [Parameter(Mandatory)] [string] $Video,
    [string] $Editor = (Join-Path $PSScriptRoot '..\target\debug\hlouis-sub-edit.exe')
)

$ErrorActionPreference = 'Stop'
$videoPath = (Resolve-Path -LiteralPath $Video).Path
$editorPath = (Resolve-Path -LiteralPath $Editor).Path
$root = Join-Path (Split-Path $PSScriptRoot) "target\multi-instance-$([Guid]::NewGuid().ToString('N'))"
$environment = @{
    APPDATA = Join-Path $root 'roaming'
    LOCALAPPDATA = Join-Path $root 'local'
    TEMP = Join-Path $root 'temp'
    TMP = Join-Path $root 'temp'
}
$originalEnvironment = @{}
foreach ($name in $environment.Keys) {
    $originalEnvironment[$name] = [Environment]::GetEnvironmentVariable($name)
    [Environment]::SetEnvironmentVariable($name, $environment[$name])
}

function Wait-ForResult([string] $Label, [scriptblock] $Condition) {
    $deadline = (Get-Date).AddSeconds(90)
    do {
        $result = & $Condition
        if ($result) { return $result }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    throw "Timed out waiting for $Label. Logs are in $root"
}

$cache = Join-Path $env:LOCALAPPDATA 'hlouis-sub-edit\bsindex'
function Get-VerificationStages {
    Get-ChildItem -LiteralPath $cache -Directory -Filter '*.tmp' -ErrorAction SilentlyContinue |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'helper.pid') }
}

$editors = @()
try {
    $settingsDir = Join-Path $env:APPDATA 'hlouis-sub-edit'
    New-Item -ItemType Directory -Force $settingsDir, $env:TEMP | Out-Null
    Set-Content -LiteralPath (Join-Path $settingsDir 'editor-settings.json') -Value '{}' -Encoding ASCII
    $subtitle = Join-Path $root 'shared.ass'
    @'
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Shared subtitle smoke test
'@ | Set-Content -LiteralPath $subtitle -Encoding ASCII

    for ($i = 0; $i -lt 2; $i++) {
        $editors += Start-Process $editorPath -ArgumentList @(('"' + $videoPath + '"'), ('"' + $subtitle + '"')) `
            -RedirectStandardOutput (Join-Path $root "$i.out") -RedirectStandardError (Join-Path $root "$i.err") `
            -WindowStyle Hidden -PassThru
    }

    $markers = Wait-ForResult 'two live document markers' {
        $dir = Join-Path $env:TEMP 'hlouis-sub-edit\autosave'
        $foundMarkers = @(Get-ChildItem -LiteralPath $dir -File -Filter '*.session.lock' -ErrorAction SilentlyContinue)
        if ($foundMarkers.Count -eq 2) { $foundMarkers }
    }
    foreach ($marker in $markers) {
        $body = Get-Content -LiteralPath $marker.FullName -Raw
        if ($body -notmatch 'start_time=\d+' -or $body -notmatch 'pid=(\d+)' -or [int]$Matches[1] -notin $editors.Id) {
            throw "Invalid session marker $($marker.Name)"
        }
    }

    $stages = @(Wait-ForResult 'the active verifier' {
        $active = @(Get-VerificationStages)
        if (!$active -and (Get-ChildItem -LiteralPath $cache -File -Filter '*.bsindex' -ErrorAction SilentlyContinue)) {
            throw 'Verification completed before the kill check. Use a longer video such as the full Look Back file.'
        }
        $active
    })
    if ($stages.Count -ne 1 -or $stages[0].Name -notmatch '\.(\d+)-\d+(?:-\d+)?\.tmp$') {
        throw 'Expected one staging owner for the shared video'
    }
    $writer = $editors | Where-Object Id -EQ ([int]$Matches[1])
    $survivor = $editors | Where-Object Id -NE $writer.Id
    foreach ($editorProcess in @($writer, $survivor)) {
        $stage = Wait-ForResult "verification owned by editor $($editorProcess.Id)" {
            Get-VerificationStages | Where-Object Name -Like "*.$($editorProcess.Id)-*.tmp"
        }
        $identity = (Get-Content -LiteralPath (Join-Path $stage.FullName 'helper.pid') -Raw).Trim() -split '\s+'
        $helper = Get-Process -Id ([int]$identity[0])
        if ($identity.Count -gt 1 -and $helper.StartTime.ToFileTimeUtc() -ne [long]$identity[1]) {
            throw "Verifier $($helper.Id) does not match its staging process identity"
        }
        $editorProcess.Kill()
        $editorProcess.WaitForExit()
        if (!$helper.WaitForExit(10000)) {
            throw "Verifier $($helper.Id) survived editor $($editorProcess.Id)"
        }
        "Verifier $($helper.Id) exited with editor $($editorProcess.Id)"
    }
    "Both editors recorded distinct document locks. Smoke-test logs are in $root"
} finally {
    foreach ($editorProcess in $editors) {
        if (!$editorProcess.HasExited) { $editorProcess.Kill(); $editorProcess.WaitForExit() }
    }
    foreach ($name in $originalEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $originalEnvironment[$name])
    }
}
