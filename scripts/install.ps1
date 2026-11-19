# Run from the GitPilot workspace root (the folder with Cargo.toml and crates/) on Windows PowerShell.
$ErrorActionPreference = 'Stop'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'Rust/Cargo not found. Install Rust using rustup first.'
}
if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    throw 'Git not found. Run: winget install --id Git.Git -e'
}
if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    throw 'GitHub CLI not found. Run: winget install --id GitHub.cli -e'
}
cargo install --path crates/gitpilot-cli --force --locked
if ($LASTEXITCODE -ne 0) { throw 'GitPilot build/install failed' }
Write-Host 'Installed gitpilot. Restart your terminal if the command is not found.'
Write-Host 'Next: gitpilot auth login'
Write-Host 'Then: gitpilot'
