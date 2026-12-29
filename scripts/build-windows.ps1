param(
    [string]$RustBin,
    [string]$CargoHome,
    [string]$DllTool,
    [switch]$Offline,
    [int]$Jobs = 2
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if ($Jobs -lt 1 -or $Jobs -gt 16) { throw 'Jobs must be in [1,16]' }
$names = @('PATH','RUSTC','CARGO_HOME','CARGO_TARGET_DIR','CARGO_ENCODED_RUSTFLAGS','CARGO_BUILD_JOBS')
$saved = @{}
foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name,'Process') }
Push-Location -LiteralPath $root
try {
    if ($RustBin) {
        $bin = (Resolve-Path -LiteralPath $RustBin).Path
        $cargo = Join-Path $bin 'cargo.exe'
        $rustc = Join-Path $bin 'rustc.exe'
        if (!(Test-Path -LiteralPath $cargo -PathType Leaf) -or !(Test-Path -LiteralPath $rustc -PathType Leaf)) { throw 'RustBin must contain cargo.exe and rustc.exe' }
        $env:PATH = "$bin;$env:PATH"
        $env:RUSTC = $rustc
    } else {
        $cargo = (Get-Command cargo.exe -ErrorAction Stop).Source
    }
    if ($CargoHome) { $env:CARGO_HOME = (Resolve-Path -LiteralPath $CargoHome).Path }
    if ($DllTool) {
        $dll = (Resolve-Path -LiteralPath $DllTool).Path
        $env:PATH = "$(Split-Path -Parent $dll);$env:PATH"
        $env:CARGO_ENCODED_RUSTFLAGS = @('-C',"dlltool=$dll",'-C','link-self-contained=yes') -join [char]31
    }
    $env:CARGO_TARGET_DIR = Join-Path $root 'target'
    $env:CARGO_BUILD_JOBS = [string]$Jobs
    $flags = @('--locked')
    if ($Offline) { $flags += '--offline' }
    & $cargo test @flags
    if ($LASTEXITCODE -ne 0) { throw 'cargo test failed' }
    & $cargo build --release @flags
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    $artifact = Join-Path $root 'target\release\ahao-system-monitor.exe'
    if (!(Test-Path -LiteralPath $artifact -PathType Leaf)) { throw 'Expected native executable was not generated' }
    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Path $dist -Force | Out-Null
    $outputPath = Join-Path $dist 'ahao-system-monitor.exe'
    Copy-Item -LiteralPath $artifact -Destination $outputPath -Force
    Get-FileHash -LiteralPath $outputPath -Algorithm SHA256
} finally {
    Pop-Location
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name,$saved[$name],'Process') }
}
