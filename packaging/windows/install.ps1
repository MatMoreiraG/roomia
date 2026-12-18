<#
.SYNOPSIS
Installs roomia and roomwrap on Windows, and lets roomwrap's sandboxes reach
localhost.

.DESCRIPTION
Run it from a clone of the roomia repository:

    git clone https://github.com/MatMoreiraG/roomia.git
    cd roomia
    powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1

It builds and installs, with cargo, into cargo's bin folder (usually
%USERPROFILE%\.cargo\bin, already on PATH after rustup):

- roomia, the CLI, from this checkout
- roomwrap, the Windows sandbox the senior role runs in, from its repository

roomia finds roomwrap.exe next to roomia.exe, so both go to the same folder.

Last, it runs `roomwrap --allow-loopback` once as an administrator, which
shows one Windows administrator prompt. That lets sandboxed agents with the
network on reach localhost (a dev server, a local model). Declining is fine:
everything else works, and you can run that command later from an elevated
prompt.

.PARAMETER RoomwrapRev
The roomwrap commit (40 hex digits) or release tag (vX.Y.Z) to build.
Default: the commit this script was tested with. Branches are refused. A
commit can't change; a tag can be moved by whoever controls the roomwrap
repository, so prefer a commit when that matters.

.PARAMETER SkipLoopback
Do not run the administrator step.
#>
[CmdletBinding()]
param(
    [string]$RoomwrapRev = 'd555d1eff065158d2f55be1bcc5e24287a4418c0',
    [switch]$SkipLoopback
)

$ErrorActionPreference = 'Stop'
$RoomwrapRepo = 'https://github.com/MatMoreiraG/roomwrap.git'

function Need([string]$Program, [string]$Hint) {
    if (-not (Get-Command $Program -ErrorAction SilentlyContinue)) {
        throw "$Program was not found on PATH. $Hint"
    }
}

function Run([string]$Program, [string[]]$Arguments) {
    Write-Host "> $Program $($Arguments -join ' ')"
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program failed with exit code $LASTEXITCODE"
    }
}

Need 'git' 'Install Git for Windows: https://git-scm.com/download/win'
Need 'cargo' 'Install Rust with rustup: https://rustup.rs (it also asks for the Visual Studio C++ build tools)'

$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
if (-not (Test-Path (Join-Path $repo 'crates\roomia-cli\Cargo.toml'))) {
    throw "Run this script from a roomia checkout; $repo is not one."
}

# Where cargo installs, chosen here and passed with --root, so the files checked and run below
# are the ones just built, never whatever PATH or a cargo config points to.
if ($env:CARGO_INSTALL_ROOT) {
    $root = $env:CARGO_INSTALL_ROOT
} elseif ($env:CARGO_HOME) {
    $root = $env:CARGO_HOME
} else {
    $root = Join-Path $env:USERPROFILE '.cargo'
}
$bin = Join-Path $root 'bin'

Write-Host 'Installing roomia...'
Run 'cargo' @('install', '--locked', '--root', $root, '--path', (Join-Path $repo 'crates\roomia-cli'))

Write-Host "Installing roomwrap ($RoomwrapRev)..."
$roomwrapArgs = @('install', '--locked', '--root', $root, '--git', $RoomwrapRepo, '--force')
if ($RoomwrapRev -cmatch '^[0-9a-f]{40}$') {
    $roomwrapArgs += @('--rev', $RoomwrapRev)
} elseif ($RoomwrapRev -cmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') {
    $roomwrapArgs += @('--tag', $RoomwrapRev)
} else {
    throw "-RoomwrapRev must be a full commit hash or a release tag like v1.2.3, not '$RoomwrapRev'."
}
$roomwrapArgs += 'roomwrap'
Run 'cargo' $roomwrapArgs

$roomia = Join-Path $bin 'roomia.exe'
$roomwrap = Join-Path $bin 'roomwrap.exe'
foreach ($installed in @($roomia, $roomwrap)) {
    if (-not (Test-Path -LiteralPath $installed -PathType Leaf)) {
        throw "cargo install did not leave $installed."
    }
}
foreach ($name in @('roomia', 'roomwrap')) {
    $found = (Get-Command $name -ErrorAction SilentlyContinue).Source
    $expected = Join-Path $bin "$name.exe"
    if (-not $found) {
        Write-Warning "$bin is not on PATH. Add it and open a new terminal."
    } elseif ($found -ne $expected) {
        Write-Warning "PATH finds $found before $expected. roomia uses the roomwrap.exe next to it."
    }
}

if ($SkipLoopback) {
    Write-Host 'Skipped the localhost step. Later, from an elevated prompt: roomwrap --allow-loopback'
} else {
    Write-Host 'Letting sandboxed agents reach localhost (one administrator prompt)...'
    # The elevated step runs a copy of the roomwrap.exe just built, in a new folder under
    # Program Files, which only administrators can write, and only if the copy is byte for byte
    # what was built. So nothing running as you can swap the file while the prompt is open.
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $roomwrap).Hash
    $source = $roomwrap.Replace("'", "''")
    $elevated = @"
`$ErrorActionPreference = 'Stop'
`$dir = Join-Path `$env:ProgramFiles ('roomwrap-setup-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path `$dir | Out-Null
try {
    `$exe = Join-Path `$dir 'roomwrap.exe'
    Copy-Item -LiteralPath '$source' -Destination `$exe
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath `$exe).Hash -ne '$hash') { exit 86 }
    & `$exe --allow-loopback
    exit `$LASTEXITCODE
} finally {
    Remove-Item -LiteralPath `$dir -Recurse -Force -ErrorAction SilentlyContinue
}
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($elevated))
    $powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    try {
        $step = Start-Process -FilePath $powershell `
            -ArgumentList @('-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded) `
            -Verb RunAs -Wait -PassThru -WindowStyle Hidden
        if ($step.ExitCode -eq 0) {
            Write-Host 'Done: sandboxed agents can reach localhost.'
        } elseif ($step.ExitCode -eq 86) {
            Write-Warning "roomwrap.exe changed after it was built, so the administrator step did not run it. Reinstall, or run 'roomwrap --allow-loopback' yourself from an elevated prompt."
        } else {
            Write-Warning "roomwrap --allow-loopback failed with exit code $($step.ExitCode). Agents still work, without localhost."
        }
    } catch {
        Write-Warning 'The administrator prompt was declined. Agents still work, without localhost. Later, from an elevated prompt: roomwrap --allow-loopback'
    }
}

Run $roomia @('--version')
Write-Host 'roomia is installed. Next: install and sign in to an agent CLI, then see "First run" in INSTALL.md.'
