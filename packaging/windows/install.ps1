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
The roomwrap commit, tag or branch to build. Default: main.

.PARAMETER SkipLoopback
Do not run the administrator step.
#>
[CmdletBinding()]
param(
    [string]$RoomwrapRev = 'main',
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

Write-Host 'Installing roomia...'
Run 'cargo' @('install', '--locked', '--path', (Join-Path $repo 'crates\roomia-cli'))

Write-Host "Installing roomwrap ($RoomwrapRev)..."
$roomwrapArgs = @('install', '--locked', '--git', $RoomwrapRepo, '--force')
if ($RoomwrapRev -match '^[0-9a-f]{7,40}$') {
    $roomwrapArgs += @('--rev', $RoomwrapRev)
} else {
    $roomwrapArgs += @('--branch', $RoomwrapRev)
}
$roomwrapArgs += 'roomwrap'
Run 'cargo' $roomwrapArgs

$roomia = (Get-Command roomia -ErrorAction SilentlyContinue).Source
$roomwrap = (Get-Command roomwrap -ErrorAction SilentlyContinue).Source
if (-not $roomia -or -not $roomwrap) {
    $bin = Join-Path $env:USERPROFILE '.cargo\bin'
    throw "roomia or roomwrap is not on PATH. Add $bin to PATH and open a new terminal."
}
if ((Split-Path $roomia) -ne (Split-Path $roomwrap)) {
    Write-Warning "roomwrap.exe ($roomwrap) is not next to roomia.exe ($roomia). roomia will still find it on PATH."
}

if ($SkipLoopback) {
    Write-Host 'Skipped the localhost step. Later, from an elevated prompt: roomwrap --allow-loopback'
} else {
    Write-Host 'Letting sandboxed agents reach localhost (one administrator prompt)...'
    try {
        $step = Start-Process -FilePath $roomwrap -ArgumentList '--allow-loopback' `
            -Verb RunAs -Wait -PassThru -WindowStyle Hidden
        if ($step.ExitCode -eq 0) {
            Write-Host 'Done: sandboxed agents can reach localhost.'
        } else {
            Write-Warning "roomwrap --allow-loopback failed with exit code $($step.ExitCode). Agents still work, without localhost."
        }
    } catch {
        Write-Warning 'The administrator prompt was declined. Agents still work, without localhost. Later, from an elevated prompt: roomwrap --allow-loopback'
    }
}

Run $roomia @('--version')
Write-Host 'roomia is installed. Next: install and sign in to an agent CLI, then see "First run" in INSTALL.md.'
