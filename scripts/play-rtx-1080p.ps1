[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Runner
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$title = (Resolve-Path -LiteralPath $Exe).Path
if (-not $Runner) {
    $prebuilt = Join-Path $root 'victory.exe'
    $Runner = Join-Path $root 'target/release/victory.exe'
    if (Test-Path -LiteralPath $prebuilt -PathType Leaf) {
        $Runner = $prebuilt
    } elseif (-not (Test-Path -LiteralPath $Runner -PathType Leaf)) {
        Push-Location -LiteralPath $root
        try {
            cargo build --release --locked -p victory --features diagnostics
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        } finally {
            Pop-Location
        }
    }
}
$runnerPath = (Resolve-Path -LiteralPath $Runner).Path
$streamline = Join-Path $root 'nvidia-sdk/Streamline/bin/x64'
if (-not $env:VICTORY_STREAMLINE_DIR -and (Test-Path -LiteralPath "$streamline/sl.interposer.dll")) {
    $env:VICTORY_STREAMLINE_DIR = $streamline
}

$settings = @(
    '--set', 'VICTORY_FIX_EMPTY_QUEUE=1',
    '--set', 'VICTORY_TEXTURE_DIGEST=xxh3',
    '--set', 'VICTORY_OCCLUSION_RESULTS=0',
    '--set', 'VICTORY_WATER_LIGHT=0'
)
& $runnerPath play $title --series-s --dlss quality --no-framegen-ready @settings
exit $LASTEXITCODE
