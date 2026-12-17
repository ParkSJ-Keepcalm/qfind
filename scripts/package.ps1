$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '..')
$previous = $env:QFIND_PAYLOAD_DIR
try {
    $metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
    $version = ($metadata.packages | Where-Object name -eq 'qfind-setup').version
    if (-not $version) { throw 'Missing qfind-setup version' }
    $release = Join-Path $metadata.target_directory 'release'
    $env:QFIND_PAYLOAD_DIR = $release
    cargo build --release --workspace --exclude qfind-setup
    if ($LASTEXITCODE) { throw 'Payload build failed' }
    cargo build --release -p qfind-setup
    if ($LASTEXITCODE) { throw 'Setup build failed' }

    New-Item -ItemType Directory -Force dist | Out-Null
    $symbols = "dist/symbols-$version"
    New-Item -ItemType Directory -Force $symbols | Out-Null
    foreach ($exe in Get-ChildItem -LiteralPath $release -File -Filter '*.exe') {
        $pdb = Join-Path $release ($exe.BaseName.Replace('-', '_') + '.pdb')
        if (Test-Path -LiteralPath $pdb) {
            Copy-Item -LiteralPath $pdb -Destination $symbols -Force
        } elseif ($exe.BaseName -eq 'qfind' -or $exe.BaseName -like 'qfind-*') {
            throw "Missing symbols for $($exe.Name)"
        }
    }
    Copy-Item (Join-Path $release 'qfind-setup.exe') "dist/qfind-setup-$version.exe" -Force
    $files = @('install.ps1', 'uninstall.ps1', 'README.md', 'LICENSE')
    foreach ($name in 'qfind', 'qfind-svc', 'qfind-scan-worker', 'qfind-watch-worker', 'qfind-content-worker') {
        $files += Join-Path $release "$name.exe"
    }
    Compress-Archive -LiteralPath $files -DestinationPath "dist/qfind-$version.zip" -Force
} finally {
    $env:QFIND_PAYLOAD_DIR = $previous
    Pop-Location
}
