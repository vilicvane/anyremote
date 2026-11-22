#Requires -Version 7.0
$ErrorActionPreference = 'Stop'
$manifest = Join-Path (Split-Path $PSScriptRoot -Parent) 'Cargo.toml'
$metadata = cargo metadata --manifest-path $manifest --locked --no-deps --format-version 1
if ($LASTEXITCODE -ne 0) { throw 'Could not read Cargo workspace metadata' }

# Cargo represents publish = false as an empty registry list. Including only
# publishable members also lets Cargo verify path dependencies as a group.
$selection = foreach ($package in ($metadata | ConvertFrom-Json).packages) {
    if ($null -eq $package.publish -or $package.publish.Count -gt 0) {
        '--package'
        $package.name
    }
}
if (!$selection) { throw 'No publishable crates in the workspace' }
cargo package --manifest-path $manifest --locked @selection
if ($LASTEXITCODE -ne 0) { throw 'Crate package verification failed' }
