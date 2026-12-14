# W22 headless UI sweep: 3 themes x 2 languages x 3 sizes x 4 scales (+ Aqua Splash Eye Comfort 100 %).
#
#   tools\w22-sweep\run-sweep.ps1 -Out <dir> [-Strict] [-Png] [-Filter <substring>]
#
# -Out     writes FINDINGS.md (grouped table) and findings.tsv (one row per combination) to <dir>.
# -Png     also renders PNG evidence (wgpu, passes run one at a time): the first combination of each distinct finding and a
#          reference set (English, 1280x800 lp, 100 %) per theme.
# -Strict  fails on every finding, not only on (check, screen) pairs that main already passes.
# -Filter  runs only combinations whose name contains the text, e.g. "Aqua-VI-min".
# Uses the worktree's own target dir. Never touches settings or files outside <dir>.
param(
    [Parameter(Mandatory = $true)][string]$Out,
    [switch]$Strict,
    [switch]$Png,
    [string]$Filter = ""
)
$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..\..")
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $root "target" }
New-Item -ItemType Directory -Force $Out | Out-Null
$env:HLOUIS_W22_SWEEP_OUT = (Resolve-Path $Out).Path
if ($Strict) { $env:HLOUIS_W22_SWEEP_STRICT = "1" } else { Remove-Item Env:HLOUIS_W22_SWEEP_STRICT -ErrorAction SilentlyContinue }
if ($Png) { $env:HLOUIS_W22_SWEEP_PNG = "1" } else { Remove-Item Env:HLOUIS_W22_SWEEP_PNG -ErrorAction SilentlyContinue }
if ($Filter) { $env:HLOUIS_W22_SWEEP_FILTER = $Filter } else { Remove-Item Env:HLOUIS_W22_SWEEP_FILTER -ErrorAction SilentlyContinue }
Push-Location $root
try {
    cargo test -p ui-shell --test w22_sweep -- --nocapture
    $code = $LASTEXITCODE
} finally {
    Pop-Location
}
Write-Host "W22 sweep exit $code; report: $Out\FINDINGS.md"
exit $code
