<#
.SYNOPSIS
    Builds the soundboard microphone component for the overlay installer:
    lc_mic_apo.dll (the APO audiodg loads) and lc-mic-setup.exe (its
    elevated helper).

.DESCRIPTION
    Release build with the C runtime linked statically (audiodg loads the DLL
    on PCs where the Visual C++ runtime may be missing), for the explicit
    x86_64-pc-windows-msvc target so the RUSTFLAGS reach neither the build
    scripts nor the overlay's own build cache, in a target folder of its own.

    Both files are copied to apps/lc-overlay/mic/, which tauri.mic.conf.json
    bundles into the installer's mic/ folder. The script then reads the
    import table of each file and fails if one still imports a C runtime DLL.

    Used by release-build.ps1 and by the overlay-tauri workflow.

.PARAMETER TargetDir
    Cargo target folder. Default: target/mic at the root of the repository.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File apps/lc-overlay/scripts/build-mic.ps1
#>
[CmdletBinding()]
param(
    [string]$TargetDir = ''
)

$ErrorActionPreference = 'Stop'

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$appDir = Split-Path -Parent $scriptDir
$repoRoot = Split-Path -Parent (Split-Path -Parent $appDir)
if (-not $TargetDir) {
    $TargetDir = Join-Path $repoRoot 'target\mic'
}
$target = 'x86_64-pc-windows-msvc'
$files = @('lc_mic_apo.dll', 'lc-mic-setup.exe')
# C runtime DLLs a statically linked binary must not import.
$runtimePattern = '^(vcruntime\d+(_\d+)?|msvcp\d+(_\w+)?|ucrtbased?|api-ms-win-crt-[\w-]+)\.dll$'

# Names of the DLLs a PE file imports (import directory only: Rust uses no
# delay-loaded imports).
function Get-PeImports([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes($path)
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x00004550) { throw "$path is not a PE file" }
    $sectionCount = [BitConverter]::ToUInt16($bytes, $pe + 6)
    $optionalSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
    $optional = $pe + 24
    $magic = [BitConverter]::ToUInt16($bytes, $optional)
    $directories = $optional + $(if ($magic -eq 0x20B) { 112 } else { 96 })
    $importRva = [BitConverter]::ToUInt32($bytes, $directories + 8)
    $sections = $optional + $optionalSize
    $toOffset = {
        param([uint32]$rva)
        for ($i = 0; $i -lt $sectionCount; $i++) {
            $s = $sections + 40 * $i
            $va = [BitConverter]::ToUInt32($bytes, $s + 12)
            $size = [Math]::Max([BitConverter]::ToUInt32($bytes, $s + 8), [BitConverter]::ToUInt32($bytes, $s + 16))
            if ($rva -ge $va -and $rva -lt $va + $size) {
                return [int]($rva - $va + [BitConverter]::ToUInt32($bytes, $s + 20))
            }
        }
        throw "RVA 0x{0:X} of $path is in no section" -f $rva
    }
    $names = @()
    if ($importRva -eq 0) { return $names }
    $descriptor = & $toOffset $importRva
    while ($true) {
        $nameRva = [BitConverter]::ToUInt32($bytes, $descriptor + 12)
        if ($nameRva -eq 0) { break }
        $start = & $toOffset $nameRva
        $end = [Array]::IndexOf($bytes, [byte]0, $start)
        $names += [System.Text.Encoding]::ASCII.GetString($bytes, $start, $end - $start)
        $descriptor += 20
    }
    return $names
}

$previousFlags = $env:RUSTFLAGS
$previousErrorAction = $ErrorActionPreference
try {
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    # Cargo reports progress on stderr: in PowerShell 5.1 that would become an
    # error record and stop the script; the exit code decides.
    $ErrorActionPreference = 'Continue'
    Write-Host "[build-mic] cargo build --release ($target, crt-static) -> $TargetDir"
    & cargo build --release --locked --target $target -p lc-mic-apo -p lc-mic-setup --target-dir $TargetDir
    $exitCode = $LASTEXITCODE
}
finally {
    $env:RUSTFLAGS = $previousFlags
    $ErrorActionPreference = $previousErrorAction
}
if ($exitCode -ne 0) { throw "cargo build of the microphone component failed (exit $exitCode)" }

$output = Join-Path $TargetDir "$target\release"
$stage = Join-Path $appDir 'mic'
New-Item -ItemType Directory -Force -Path $stage | Out-Null
foreach ($file in $files) {
    $built = Join-Path $output $file
    if (-not (Test-Path -LiteralPath $built)) { throw "missing build output: $built" }
    $imports = @(Get-PeImports $built)
    $runtime = @($imports | Where-Object { $_ -match $runtimePattern })
    if ($runtime.Count -gt 0) {
        throw "$file imports the C runtime ($($runtime -join ', ')): the static CRT was not linked"
    }
    Copy-Item -LiteralPath $built -Destination $stage -Force
    $size = (Get-Item -LiteralPath $built).Length
    Write-Host ("[build-mic] {0} ({1:N0} o) imports: {2}" -f $file, $size, ($imports -join ', '))
}
Write-Host "[build-mic] staged in $stage"
