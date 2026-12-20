<#
.SYNOPSIS
Builds aistudio-local-agent and copies the executable into dist/.

.DESCRIPTION
Cross-platform PowerShell build helper for this repository. It expects Rust
(cargo) and, on Linux, the system packages listed in README.md to be installed.
#>
[CmdletBinding()]
param(
    [ValidateSet('Release', 'Debug')]
    [string]$Configuration = 'Release',

    [switch]$All,
    [switch]$CheckFormat,
    [switch]$Clippy,
    [switch]$Tests,
    [switch]$Clean,
    [switch]$Run,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Help) {
    @(
        'Usage: .\build.ps1 [options]',
        '',
        'Options:',
        '  -Configuration Release|Debug  Build profile (default: Release).',
        '  -All                          Run formatting check, Clippy, and Rust tests, then build.',
        '  -CheckFormat                  Run: cargo fmt --all -- --check',
        '  -Clippy                       Run: cargo clippy --all-targets -- -D warnings',
        '  -Tests                        Run: cargo test --all-targets',
        '  -Clean                        Run: cargo clean before building.',
        '  -Run                          Start the copied executable after a successful build.',
        '  -Help                         Show this help.',
        '',
        'Artifacts:',
        '  Release -> dist\aistudio-local-agent.exe   (dist/aistudio-local-agent on Unix)',
        '  Debug   -> dist\debug\aistudio-local-agent.exe',
        '',
        'The script does not install Rust or system packages. See README.md.'
    ) | ForEach-Object { Write-Host $_ }
    exit 0
}

$projectRoot = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($projectRoot)) {
    $projectRoot = (Get-Location).Path
}

Push-Location $projectRoot
try {
    if (-not (Test-Path -LiteralPath (Join-Path $projectRoot 'Cargo.toml'))) {
        throw "Cargo.toml was not found in '$projectRoot'."
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo was not found on PATH. Install Rust from https://rustup.rs and reopen the terminal.'
    }

    function Invoke-Cargo {
        param([string[]]$CargoArguments)

        Write-Host ('==> cargo ' + ($CargoArguments -join ' ')) -ForegroundColor Cyan
        & cargo @CargoArguments
        if ($LASTEXITCODE -ne 0) {
            throw ('cargo ' + $CargoArguments[0] + ' failed with exit code ' + $LASTEXITCODE + '.')
        }
    }

    if ($All) {
        $CheckFormat = $true
        $Clippy = $true
        $Tests = $true
    }

    if ($Clean) {
        Invoke-Cargo -CargoArguments @('clean')
    }
    if ($CheckFormat) {
        Invoke-Cargo -CargoArguments @('fmt', '--all', '--', '--check')
    }
    if ($Clippy) {
        Invoke-Cargo -CargoArguments @('clippy', '--all-targets', '--', '-D', 'warnings')
    }
    if ($Tests) {
        Invoke-Cargo -CargoArguments @('test', '--all-targets')
    }

    $buildArguments = @('build')
    if ($Configuration -eq 'Release') {
        $buildArguments += '--release'
    }
    Invoke-Cargo -CargoArguments $buildArguments

    $isWindowsHost = ($env:OS -eq 'Windows_NT')
    $binaryName = if ($isWindowsHost) { 'aistudio-local-agent.exe' } else { 'aistudio-local-agent' }
    $profileFolder = if ($Configuration -eq 'Release') { 'release' } else { 'debug' }

    $targetOverride = $env:CARGO_TARGET_DIR
    if ([string]::IsNullOrWhiteSpace($targetOverride)) {
        $targetRoot = Join-Path $projectRoot 'target'
    } elseif ([System.IO.Path]::IsPathRooted($targetOverride)) {
        $targetRoot = $targetOverride
    } else {
        $targetRoot = Join-Path $projectRoot $targetOverride
    }

    $builtBinary = Join-Path (Join-Path $targetRoot $profileFolder) $binaryName
    if (-not (Test-Path -LiteralPath $builtBinary -PathType Leaf)) {
        throw "The build finished, but the executable was not found at '$builtBinary'."
    }

    $distRoot = Join-Path $projectRoot 'dist'
    $distDirectory = if ($Configuration -eq 'Release') { $distRoot } else { Join-Path $distRoot 'debug' }
    New-Item -ItemType Directory -Path $distDirectory -Force | Out-Null

    $artifact = Join-Path $distDirectory $binaryName
    Copy-Item -LiteralPath $builtBinary -Destination $artifact -Force

    $sizeMb = [Math]::Round((Get-Item -LiteralPath $artifact).Length / 1MB, 2)
    Write-Host ''
    Write-Host ('Built: ' + $artifact) -ForegroundColor Green
    Write-Host ('Profile: ' + $Configuration + ' (' + $sizeMb + ' MB)')

    if ($Run) {
        Start-Process -FilePath $artifact -WorkingDirectory $projectRoot | Out-Null
        Write-Host 'The application was started.'
    }
}
finally {
    Pop-Location
}
