# Build a release and copy it to release\EZ-smooth-v<version>.exe (the version from Cargo.toml).
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$env:Path += ";$env:USERPROFILE\.cargo\bin"
$ver = (Select-String Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
# cargo writes progress to stderr; Windows PowerShell would treat that as an error
$ErrorActionPreference = 'Continue'
cargo build --release 2>&1 | ForEach-Object { "$_" }
$ErrorActionPreference = 'Stop'
if ($LASTEXITCODE) { exit $LASTEXITCODE }
New-Item -ItemType Directory -Force release | Out-Null
$out = "release\EZ-smooth-v$ver.exe"
Copy-Item target\release\EZ-smooth.exe $out -Force
Write-Host "built $out"
