param(
    [string]$RustBin,
    [string]$CargoHome,
    [string]$DllTool,
    [string]$PythonExe,
    [switch]$Offline,
    [int]$Jobs = 2,
    [switch]$Soak,
    [ValidateRange(10, 86400)][int]$SoakSeconds = 600,
    [ValidateRange(1, 60)][int]$SoakIntervalSeconds = 2
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if ($Jobs -lt 1 -or $Jobs -gt 16) { throw 'Jobs must be in [1,16]' }

function Ensure-LocalDirectory([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { New-Item -ItemType Directory -Path $path | Out-Null }
    $item = Get-Item -LiteralPath $path -Force
    if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected an ordinary local directory: $path"
    }
    $item.FullName
}

function Invoke-CheckedNative([string]$exe, [string[]]$arguments, [string]$step) {
    & $exe @arguments
    if ($LASTEXITCODE -ne 0) { throw "$step failed (exit $LASTEXITCODE)" }
}

function Remove-OwnedFile([string]$path) {
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        try { Remove-Item -LiteralPath $path -ErrorAction Stop }
        catch { Write-Warning "Could not remove temporary file: $path" }
    }
}

function Publish-VerifiedBinary([string]$candidate, [string]$outputPath, [string]$expectedHash) {
    # Copy and replace on the destination volume. No in-place write to an existing EXE.
    $nonce = [Guid]::NewGuid().ToString('N')
    $staged = "$outputPath.$nonce.pending"
    $backup = "$outputPath.$nonce.backup"
    $displaced = "$outputPath.$nonce.rollback"
    $hadPrevious = Test-Path -LiteralPath $outputPath
    if ($hadPrevious) {
        $previous = Get-Item -LiteralPath $outputPath -Force
        if ($previous.PSIsContainer -or ($previous.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected an ordinary destination file: $outputPath"
        }
    }
    $installed = $false
    $committed = $false
    $rollbackIncomplete = $false
    try {
        [IO.File]::Copy($candidate, $staged, $false)
        if ((Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne $expectedHash) {
            throw 'Staged release checksum mismatch'
        }
        if ($hadPrevious) { [IO.File]::Replace($staged, $outputPath, $backup) }
        else { [IO.File]::Move($staged, $outputPath) }
        $installed = $true
        $result = Get-FileHash -LiteralPath $outputPath -Algorithm SHA256
        if ($result.Hash -ne $expectedHash) { throw 'Published release checksum mismatch' }
        $committed = $true
        $result
    } catch {
        # In particular, a process holding the old binary open is not killed.
        # Recover an existing backup even if Replace itself reported an error.
        try {
            if (Test-Path -LiteralPath $backup -PathType Leaf) {
                if (Test-Path -LiteralPath $outputPath -PathType Leaf) {
                    [IO.File]::Replace($backup, $outputPath, $displaced)
                } else {
                    [IO.File]::Move($backup, $outputPath)
                }
            } elseif (!$hadPrevious -and $installed) {
                Remove-Item -LiteralPath $outputPath -ErrorAction Stop
            }
        } catch {
            $rollbackIncomplete = $true
            throw "Publish failed and rollback did not finish. Preserve and inspect: $backup ; $outputPath ; $staged ; $displaced"
        }
        throw
    } finally {
        if (!$rollbackIncomplete) {
            Remove-OwnedFile $staged
            Remove-OwnedFile $displaced
            if ($committed) { Remove-OwnedFile $backup }
        }
    }
}

$names = @('PATH','RUSTC','CARGO_HOME','CARGO_TARGET_DIR','CARGO_ENCODED_RUSTFLAGS','CARGO_BUILD_JOBS',
           'PYTHON','PYTHONDONTWRITEBYTECODE','PYTHONOPTIMIZE')
$saved = @{}
foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name,'Process') }
$gate = $null
$stage = $null
$cache = $null
Push-Location -LiteralPath $root
try {
    if ($RustBin) {
        $bin = (Resolve-Path -LiteralPath $RustBin).Path
        $cargo = Join-Path $bin 'cargo.exe'
        $rustc = Join-Path $bin 'rustc.exe'
        if (!(Test-Path -LiteralPath $cargo -PathType Leaf) -or !(Test-Path -LiteralPath $rustc -PathType Leaf)) {
            throw 'RustBin must contain cargo.exe and rustc.exe'
        }
        $env:PATH = "$bin;$env:PATH"
        $env:RUSTC = $rustc
    } else {
        $cargo = (Get-Command cargo.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    }
    if ($CargoHome) { $env:CARGO_HOME = (Resolve-Path -LiteralPath $CargoHome).Path }
    if ($DllTool) {
        $dll = (Resolve-Path -LiteralPath $DllTool).Path
        $env:PATH = "$(Split-Path -Parent $dll);$env:PATH"
        $env:CARGO_ENCODED_RUSTFLAGS = @('-C',"dlltool=$dll",'-C','link-self-contained=yes') -join [char]31
    }

    $python = if ($PythonExe) { (Resolve-Path -LiteralPath $PythonExe).Path } else {
        (Get-Command python.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    }
    if (!(Test-Path -LiteralPath $python -PathType Leaf)) { throw 'PythonExe must be a Python executable' }
    $node = (Get-Command node.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $tsc = (Get-Command tsc.cmd,tsc.exe -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1).Source
    if (!$tsc) { throw 'TypeScript compiler not found; put tsc.cmd or tsc.exe on PATH' }

    $env:PYTHON = $python
    $env:PYTHONDONTWRITEBYTECODE = '1'
    $env:PYTHONOPTIMIZE = '0'
    Invoke-CheckedNative $python @('-B','-c','import sys; assert sys.version_info >= (3, 11) and __debug__') 'Python prerequisite'

    $cache = Ensure-LocalDirectory (Join-Path $root '.build-cache')
    $gate = [IO.File]::Open((Join-Path $cache 'release.lock'), [IO.FileMode]::OpenOrCreate,
                            [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    $stage = Ensure-LocalDirectory (Join-Path $cache ("release-" + [Guid]::NewGuid().ToString('N')))
    $targetDir = Ensure-LocalDirectory (Join-Path $root 'target')
    $env:CARGO_TARGET_DIR = $targetDir
    $env:CARGO_BUILD_JOBS = [string]$Jobs
    $manifest = Join-Path $root 'Cargo.toml'
    $flags = @('--locked','--manifest-path',$manifest)
    if ($Offline) { $flags += '--offline' }

    $metadata = & $cargo metadata --format-version=1 --no-deps @flags
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $package = @(($metadata -join "`n" | ConvertFrom-Json).packages | Where-Object {
        [IO.Path]::GetFullPath($_.manifest_path) -eq $manifest -and $_.name -eq 'ahao-system-monitor'
    })
    if ($package.Count -ne 1) { throw 'Cannot identify the root package' }
    $expectedVersion = $package[0].version
    $viewVersion = (Get-Content -LiteralPath 'sdk/view/package.json' -Raw | ConvertFrom-Json).version
    if ($viewVersion -ne $expectedVersion) { throw 'Rust and presentation SDK versions disagree' }

    Invoke-CheckedNative $cargo (@('test','--target-dir',$targetDir) + $flags) 'Rust tests'
    # Use Cargo's actual binary path. A target triple/config can insert an extra
    # directory; assuming target/release/... would silently test an old EXE.
    $artifacts = @(& $cargo build --release --bin ahao-system-monitor --target-dir $targetDir --message-format=json-render-diagnostics @flags |
        ForEach-Object {
            if (!$_.TrimStart().StartsWith('{')) { Write-Host $_; return }
            $record = $_ | ConvertFrom-Json
            if ($record.reason -eq 'compiler-message' -and $record.message.rendered) {
                Write-Host $record.message.rendered
            }
            if ($record.reason -eq 'compiler-artifact' -and $record.package_id -eq $package[0].id -and
                $record.target.name -eq 'ahao-system-monitor' -and ($record.target.kind -contains 'bin') -and $record.executable) {
                $record.executable
            }
        })
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    $artifacts = @($artifacts | Select-Object -Unique)
    if ($artifacts.Count -ne 1) { throw 'Cargo did not identify exactly one release executable' }
    $artifact = Get-Item -LiteralPath $artifacts[0] -Force
    $targetPrefix = $targetDir + [IO.Path]::DirectorySeparatorChar
    if ($artifact.PSIsContainer -or ($artifact.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        $artifact.Name -ne 'ahao-system-monitor.exe' -or
        !$artifact.FullName.StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Unexpected compiler artifact'
    }
    $candidate = Join-Path $stage 'ahao-system-monitor.exe'
    [IO.File]::Copy($artifact.FullName, $candidate, $false)
    $candidateHash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash

    Invoke-CheckedNative $python @('-B','-m','unittest','discover','-s','sdk/tests','-p','test_client.py','-v') 'Python SDK tests'
    Invoke-CheckedNative $node @('--test','sdk/tests/client.test.mjs') 'Node SDK tests'
    $viewOutput = Join-Path $stage 'view'
    Invoke-CheckedNative $tsc @('-p','sdk/view/tsconfig.json','--outDir',$viewOutput,'--newLine','lf') 'TypeScript build'
    foreach ($name in 'index.mjs','index.d.mts') {
        $actual = (Get-FileHash -LiteralPath (Join-Path $viewOutput $name) -Algorithm SHA256).Hash
        $committed = (Get-FileHash -LiteralPath (Join-Path 'sdk/view/lib' $name) -Algorithm SHA256).Hash
        if ($actual -ne $committed) { throw "Generated SDK drift: sdk/view/lib/$name (rebuild and review)" }
    }
    Invoke-CheckedNative $node @('--test','sdk/view/index.test.mjs') 'Presentation SDK tests'

    Invoke-CheckedNative $python @('-B','sdk/tests/live_examples.py',$candidate) 'Live Python and Node SDKs'
    Invoke-CheckedNative $node @('sdk/view/live-example.mjs',$candidate) 'Live presentation integration'
    $metrics = & $python -B scripts/smoke_metrics.py $candidate
    if ($LASTEXITCODE -ne 0) { throw 'Native metrics smoke failed' }
    $metrics -join "`n" | Write-Host
    if (($metrics -join "`n" | ConvertFrom-Json).version -ne $expectedVersion) {
        throw 'Candidate version reported by hello disagrees with Cargo'
    }
    if ($Soak) {
        Invoke-CheckedNative $python @('-B','scripts/soak_metrics.py',$candidate,'--duration',
           [string]$SoakSeconds,'--interval',[string]$SoakIntervalSeconds) 'Sustained sampling'
    }
    if ((Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash -ne $candidateHash) {
        throw 'Tested candidate changed'
    }
    # This is the first write to the release directory: all gates passed.
    $dist = Ensure-LocalDirectory (Join-Path $root 'dist')
    Publish-VerifiedBinary $candidate (Join-Path $dist 'ahao-system-monitor.exe') $candidateHash
} finally {
    try {
        if ($stage) {
            # Remove only known files in this invocation's unique staging directory.
            foreach ($name in 'ahao-system-monitor.exe','view/index.mjs','view/index.d.mts') {
                Remove-OwnedFile (Join-Path $stage $name)
            }
            foreach ($dir in (Join-Path $stage 'view'),$stage) {
                if (Test-Path -LiteralPath $dir -PathType Container) {
                    try { [IO.Directory]::Delete($dir,$false) }
                    catch { Write-Warning "Preserved non-empty or busy staging directory: $dir" }
                }
            }
        }
    } finally {
        if ($gate) { $gate.Dispose() }
        Pop-Location
        foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name,$saved[$name],'Process') }
    }
}
