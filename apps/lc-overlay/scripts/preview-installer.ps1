<#
.SYNOPSIS
    Bundles the overlay's Windows installer around a tiny stand-in app, in a
    few seconds, to work on the installer without compiling the overlay.

.DESCRIPTION
    `cargo tauri bundle` renders installer/installer.nsi and runs makensis
    exactly as a release build does; only the bundled executable differs. The
    stand-in app writes its command line to `started.txt` next to itself, then
    stays alive. Like the overlay, closing its window does not end it, but the
    request Windows sends on behalf of an installer does.

    The bundler warns that it cannot write the bundle type in the stand-in: only
    the updater of the real app reads it.

    The script installs nothing. The result carries the real product name, so
    run it in Windows Sandbox (smoke-installer.ps1 refuses to run elsewhere),
    never on a PC where LiveChat is installed.

.PARAMETER Version
    Version written in the installer. Default: the one of tauri.conf.json.
    Two previews of different versions exercise updates and downgrades.

.PARAMETER Config
    Tauri configuration merged over tauri.conf.json: a file (path from
    apps/lc-overlay, for instance tauri.beta.conf.json) or a JSON string.

.PARAMETER OutDir
    Folder that receives the setup.exe. Default: target/installer-preview/out.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File apps/lc-overlay/scripts/preview-installer.ps1 -Version 9.9.9
#>
[CmdletBinding()]
param(
    [string]$Version = '',
    [string]$Config = '',
    [string]$OutDir = ''
)

$ErrorActionPreference = 'Stop'

$appDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$repoRoot = Split-Path -Parent (Split-Path -Parent $appDir)
$targetDir = Join-Path $repoRoot 'target\installer-preview'
if (-not $OutDir) { $OutDir = Join-Path $targetDir 'out' }
$releaseDir = Join-Path $targetDir 'release'
New-Item -ItemType Directory -Force $releaseDir, $OutDir | Out-Null

$standIn = Join-Path $releaseDir 'lc-overlay.exe'
$source = @'
using System;
using System.IO;
using System.Windows.Forms;

static class StandIn
{
    class Window : NativeWindow
    {
        protected override void WndProc(ref Message m)
        {
            if (m.Msg == 0x10) return; // WM_CLOSE
            if (m.Msg == 0x16 && m.WParam != IntPtr.Zero) Environment.Exit(0); // WM_ENDSESSION
            base.WndProc(ref m);
        }
    }

    static void Main(string[] args)
    {
        string folder = AppDomain.CurrentDomain.BaseDirectory;
        File.WriteAllText(Path.Combine(folder, "started.txt"), "started " + string.Join(" ", args));
        new Window().CreateHandle(new CreateParams { Caption = "LiveChat" });
        Application.Run();
    }
}
'@
$sourceFile = Join-Path $targetDir 'stand-in.cs'
[IO.File]::WriteAllText($sourceFile, $source)
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
& $csc /nologo /target:winexe /platform:x64 "/out:$standIn" $sourceFile
if ($LASTEXITCODE -ne 0) { throw "csc: exit code $LASTEXITCODE" }

$bundleArgs = @('tauri', 'bundle', '--ci', '--bundles', 'nsis')
if ($Version) {
    $versionFile = Join-Path $targetDir 'version.json'
    [IO.File]::WriteAllText($versionFile, "{`"version`":`"$Version`"}")
    $bundleArgs += '--config', $versionFile
}
if ($Config) { $bundleArgs += '--config', $Config }
# Last: the beta's configuration asks for signed updates.
$bundleArgs += '--config', 'tauri.unsigned.conf.json'

$previousTarget = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = $targetDir
Push-Location $appDir
try {
    Remove-Item (Join-Path $releaseDir 'bundle\nsis\*-setup.exe') -ErrorAction SilentlyContinue
    & cargo @bundleArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo tauri bundle: exit code $LASTEXITCODE" }
}
finally {
    Pop-Location
    $env:CARGO_TARGET_DIR = $previousTarget
}

$setup = Get-ChildItem (Join-Path $releaseDir 'bundle\nsis\*-setup.exe') | Select-Object -First 1
if (-not $setup) { throw 'no installer produced' }
Copy-Item $setup.FullName $OutDir -Force
Write-Output (Join-Path $OutDir $setup.Name)
