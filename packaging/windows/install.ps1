<#
.SYNOPSIS
Installs roomia, its desktop app and roomwrap on Windows, and lets roomwrap's
sandboxes reach localhost.

.DESCRIPTION
Run it from a clone of the roomia repository:

    git clone https://github.com/MatMoreiraG/roomia.git
    cd roomia
    powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1

It builds and installs, with cargo, into cargo's bin folder (usually
%USERPROFILE%\.cargo\bin, already on PATH after rustup):

- roomia, the CLI, and roomia-plugin-host, which runs plugins, from this
  checkout
- roomia-app, the desktop app, from this checkout, with a "roomia" shortcut in
  the Start menu
- roomwrap, the Windows sandbox the senior role runs in, from its repository

roomia finds roomwrap.exe next to roomia.exe, and the app finds roomia.exe
and roomia-plugin-host.exe next to itself, so all go to the same folder.

Last, it does what `roomwrap --allow-loopback` does, as an administrator,
with Windows' own CheckNetIsolation (nothing built here runs elevated),
which shows one Windows administrator prompt. That lets sandboxed agents with the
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

.PARAMETER SkipApp
Do not build the desktop app, which takes the longest, or add its shortcut.

.PARAMETER SkipRoomwrap
Do not build roomwrap. roomia then refuses to start the sandboxed roles until
roomwrap is installed next to it; CI uses this while roomwrap's repository is
private.
#>
[CmdletBinding()]
param(
    [string]$RoomwrapRev = 'fc86091779e678534626750c3a45f6cdf8bfdd5f',
    [switch]$SkipLoopback,
    [switch]$SkipApp,
    [switch]$SkipRoomwrap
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

# Windows keeps a running program's file locked, so an upgrade would stop halfway with old and
# new files side by side.
$running = Get-Process -Name 'roomia', 'roomia-app', 'roomia-plugin-host' -ErrorAction SilentlyContinue
if ($running) {
    throw "Close roomia first: $(($running.Name | Sort-Object -Unique) -join ', ') is running."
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
Run 'cargo' @('install', '--locked', '--root', $root, '--path', (Join-Path $repo 'crates\roomia-plugin-host'))
if (-not $SkipApp) {
    Write-Host 'Installing the desktop app...'
    Run 'cargo' @('install', '--locked', '--root', $root, '--path', (Join-Path $repo 'app\roomia-app'))
}

if ($SkipRoomwrap) {
    Write-Warning 'Skipped roomwrap: the sandboxed roles will not start until it is installed next to roomia.exe.'
} else {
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
}

$roomia = Join-Path $bin 'roomia.exe'
$roomwrap = Join-Path $bin 'roomwrap.exe'
$app = Join-Path $bin 'roomia-app.exe'
$files = @($roomia, (Join-Path $bin 'roomia-plugin-host.exe'))
if (-not $SkipRoomwrap) { $files += $roomwrap }
if (-not $SkipApp) { $files += $app }
foreach ($installed in $files) {
    if (-not (Test-Path -LiteralPath $installed -PathType Leaf)) {
        throw "cargo install did not leave $installed."
    }
}
foreach ($name in @('roomia', 'roomwrap')) {
    if ($SkipRoomwrap -and $name -eq 'roomwrap') { continue }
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
    # Nothing built here runs as an administrator: the elevated step only asks Windows' own
    # CheckNetIsolation to exempt roomwrap's 16 fixed app container names (rw.loopback.0 to
    # rw.loopback.15) from the loopback block, which is all `roomwrap --allow-loopback` does.
    # The script is fixed text with no path or value from this machine in it.
    $elevated = @'
$ErrorActionPreference = 'Stop'
$check = Join-Path ([Environment]::SystemDirectory) 'CheckNetIsolation.exe'
foreach ($sid in @(
        'S-1-15-2-4016642594-3636618011-2081281281-2658856147-2142929836-2720103642-1625546462',
        'S-1-15-2-1382939327-1382183779-2831961716-3104166558-1809183084-2875651095-2234446666',
        'S-1-15-2-1389486636-873520823-517768898-684196117-2719723066-3123862759-3989267434',
        'S-1-15-2-3432125184-4206106509-1278292891-3450388667-1276726877-3786974268-3236001814',
        'S-1-15-2-1182294224-2961940169-2244978875-3688749824-1875039866-4187558027-2331860617',
        'S-1-15-2-3564913618-848891897-2341641505-4168172922-3547056259-2498305579-1624996124',
        'S-1-15-2-676091887-2403884219-2254686772-2293542819-2832829509-1699210794-3892345713',
        'S-1-15-2-3434474844-302984877-4032770267-1602188596-1419167984-4195869987-2513970316',
        'S-1-15-2-1006640097-1327562655-2188854540-2044333200-3343376219-2245045718-3673449499',
        'S-1-15-2-3309422193-2241480175-2004624112-4243034943-802586100-3789134437-1799197845',
        'S-1-15-2-765164954-1826246109-922143027-1870896031-3681441625-405860924-1949909679',
        'S-1-15-2-1926355572-3878869480-449977702-1358729192-2063403186-202962732-771560262',
        'S-1-15-2-2532940274-2350802562-1130631196-2980081440-1305115608-3289976991-604131999',
        'S-1-15-2-351146617-1864747828-2896895489-1963761758-2146698233-1325662811-4046095190',
        'S-1-15-2-3379134185-689245709-1142378396-3218636508-38574502-3241623899-754308806',
        'S-1-15-2-222220859-3827701507-975033483-2381902613-915276634-3732361404-578005983'
    )) {
    & $check LoopbackExempt -a "-p=$sid" | Out-Null
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
exit 0
'@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($elevated))
    $powershell = Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'
    try {
        $step = Start-Process -FilePath $powershell `
            -ArgumentList @('-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded) `
            -Verb RunAs -Wait -PassThru -WindowStyle Hidden
        if ($step.ExitCode -eq 0) {
            Write-Host 'Done: sandboxed agents can reach localhost.'
        } else {
            Write-Warning "CheckNetIsolation failed with exit code $($step.ExitCode). Agents still work, without localhost. Later, from an elevated prompt: roomwrap --allow-loopback"
        }
    } catch {
        Write-Warning 'The administrator prompt was declined. Agents still work, without localhost. Later, from an elevated prompt: roomwrap --allow-loopback'
    }
}

if (-not $SkipApp) {
    # The shortcut starts the app in the user's folder, from the file just installed.
    $programs = [Environment]::GetFolderPath('Programs')
    $link = Join-Path $programs 'roomia.lnk'
    # A fresh shortcut: CreateShortcut opens an existing one and would keep its arguments.
    Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
    $shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
    $shortcut.TargetPath = $app
    $shortcut.WorkingDirectory = $env:USERPROFILE
    $shortcut.Description = 'roomia'
    $shortcut.Save()
    Write-Host "Added roomia to the Start menu ($programs)."
}

Run $roomia @('--version')
Write-Host 'roomia is installed. Next: install and sign in to an agent CLI, then see "First run" in INSTALL.md.'
