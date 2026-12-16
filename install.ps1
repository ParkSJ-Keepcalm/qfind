# qfind installer. Run from the folder that contains the five .exe files
# (the release zip), in PowerShell:  powershell -ExecutionPolicy Bypass -File install.ps1
# It asks for administrator rights once (needed for the indexing service).
param([switch]$Elevated)
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$files = 'qfind.exe', 'qfind-svc.exe', 'qfind-scan-worker.exe', 'qfind-watch-worker.exe', 'qfind-content-worker.exe'
foreach ($f in $files) {
    if (-not (Test-Path (Join-Path $here $f))) { throw "missing $f next to install.ps1" }
}
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    # Elevate for the copy + service part, then finish as the normal user.
    $p = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$($MyInvocation.MyCommand.Path)`"", '-Elevated')
    if ($p.ExitCode -ne 0) { throw "installation failed (code $($p.ExitCode))" }
    $exe = Join-Path $env:ProgramFiles 'qfind\qfind.exe'
    Set-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name qfind -Value "`"$exe`" --background"
    Start-Process $exe
    Write-Host 'qfind installed. Ctrl+Alt+F opens the search window.'
    return
}
try {
    $dst = Join-Path $env:ProgramFiles 'qfind'
    if (Get-Service qfind -ErrorAction SilentlyContinue) {
        & (Join-Path $dst 'qfind-svc.exe') uninstall | Out-Null
    }
    Get-Process qfind -ErrorAction SilentlyContinue | Stop-Process -Force
    New-Item -ItemType Directory -Force $dst | Out-Null
    foreach ($f in $files) { Copy-Item (Join-Path $here $f) (Join-Path $dst $f) -Force }
    & (Join-Path $dst 'qfind-svc.exe') install
    if ($LASTEXITCODE -ne 0) { exit 1 }
    exit 0
} catch {
    Write-Error $_
    exit 1
}
