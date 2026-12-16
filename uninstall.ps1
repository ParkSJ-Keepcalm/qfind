# qfind uninstaller: stops and removes the service, the program files, the
# index files and the autostart entry. Your own files are never touched.
param([switch]$Elevated)
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Remove-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name qfind -ErrorAction SilentlyContinue
    Get-Process qfind -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Process powershell -Verb RunAs -Wait -ArgumentList @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$($MyInvocation.MyCommand.Path)`"", '-Elevated')
    Remove-Item -Recurse -Force (Join-Path $env:APPDATA 'qfind') -ErrorAction SilentlyContinue
    Write-Host 'qfind removed.'
    return
}
$dst = Join-Path $env:ProgramFiles 'qfind'
$svc = Join-Path $dst 'qfind-svc.exe'
if (Test-Path $svc) { & $svc uninstall | Out-Null }
Remove-Item -Recurse -Force $dst -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force (Join-Path $env:ProgramData 'qfind') -ErrorAction SilentlyContinue
