<#
.SYNOPSIS
    Installs, reinstalls, updates and uninstalls the overlay for real, silently
    and by clicking through the installer's window, and checks what is left on
    the machine after each step.

.DESCRIPTION
    Protects the promises of installer/ (see docs/rust/overlay-release.md):
    what the user ticks is what they get, a reinstall starts from what is
    already there, an update never touches the shortcuts nor the start with
    Windows, and the uninstaller removes what the installer added, and the
    settings only when asked.

    It writes to the profile of the current user and deletes
    %APPDATA%\LiveChat, so it only runs on a disposable machine: a GitHub
    runner or Windows Sandbox.

    The clicks are window messages sent to the installer's own controls, found
    by their text: a control that lost its accessible name fails the test.

.PARAMETER Installer
    Setup.exe to test.

.PARAMETER PreviousInstaller
    Optional setup.exe of an older version, installed first to test an update
    and the texts of the window. Without it these steps are skipped, and said so.

.PARAMETER Suite
    silent, window, update (needs -PreviousInstaller) or all (default). Each
    starts from a machine without LiveChat and leaves it that way.

.PARAMETER ShotDir
    Optional folder that receives a capture of each page of the window.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File smoke-installer.ps1 -Installer LiveChat_3.40.0_x64-setup.exe
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Installer,
    [string]$PreviousInstaller = '',
    [ValidateSet('silent', 'window', 'update', 'all')][string]$Suite = 'all',
    [string]$ShotDir = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

if (-not $env:GITHUB_ACTIONS -and $env:USERNAME -ne 'WDAGUtilityAccount') {
    throw 'smoke-installer.ps1 only runs on a GitHub runner or in Windows Sandbox: it uninstalls LiveChat and deletes its settings.'
}

$product = 'LiveChat'
$identifier = 'com.livechat'
$installDir = Join-Path $env:LOCALAPPDATA $product
$appExe = Join-Path $installDir 'lc-overlay.exe'
$startMenuLink = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
$desktopLink = Join-Path ([Environment]::GetFolderPath('Desktop')) "$product.lnk"
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$product"
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$approvedKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$configDir = Join-Path $env:APPDATA 'LiveChat'
$dataDir = Join-Path $env:LOCALAPPDATA $identifier
$heldFile = Join-Path $dataDir 'logs\overlay.log'

Add-Type -AssemblyName System.Windows.Forms
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text;

public static class Win
{
    delegate bool EnumProc(IntPtr window, IntPtr parameter);
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int Left, Top, Right, Bottom; }

    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr parameter);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr parameter);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll")] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr w, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr w, string l);
    [DllImport("user32.dll")] static extern int GetDlgCtrlID(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr window, uint which);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] static extern bool PrintWindow(IntPtr window, IntPtr dc, uint flags);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll")] static extern void keybd_event(byte key, byte scan, uint flags, IntPtr extra);
    [StructLayout(LayoutKind.Sequential)] struct ThreadInfo { public int Size, Flags; public IntPtr Active, Focus, Capture, Menu, Move, Caret; public Rect CaretRect; }
    [DllImport("user32.dll")] static extern bool GetGUIThreadInfo(uint thread, ref ThreadInfo info);

    static Win() { SetProcessDPIAware(); }

    static string Text(IntPtr window) { var b = new StringBuilder(1024); GetWindowTextW(window, b, 1024); return b.ToString(); }
    static string Class(IntPtr window) { var b = new StringBuilder(256); GetClassNameW(window, b, 256); return b.ToString(); }

    // Visible dialogs of a process.
    public static IntPtr[] Dialogs(int process)
    {
        var found = new List<IntPtr>();
        EnumWindows((w, p) => {
            uint owner; GetWindowThreadProcessId(w, out owner);
            if (owner == process && IsWindowVisible(w) && Class(w) == "#32770") found.Add(w);
            return true;
        }, IntPtr.Zero);
        return found.ToArray();
    }

    static List<IntPtr> Children(IntPtr window)
    {
        var found = new List<IntPtr>();
        EnumChildWindows(window, (w, p) => { if (IsWindowVisible(w)) found.Add(w); return true; }, IntPtr.Zero);
        return found;
    }

    // Texts of the visible controls, one per line.
    public static string Texts(IntPtr window)
    {
        var lines = new List<string>();
        foreach (var w in Children(window)) { var text = Text(w); if (text.Trim().Length > 0) lines.Add(text); }
        return string.Join("\n", lines.ToArray());
    }

    // Visible button (push button or check box) with exactly this text.
    public static IntPtr Button(IntPtr window, string text)
    {
        foreach (var w in Children(window)) if (Class(w) == "Button" && Text(w) == text) return w;
        return IntPtr.Zero;
    }

    // Descendant with this identifier, whatever its text.
    public static IntPtr Item(IntPtr window, int id)
    {
        foreach (var w in Children(window)) if (GetDlgCtrlID(w) == id) return w;
        return IntPtr.Zero;
    }

    public static void Write(IntPtr window, string text) { SendMessageW(window, 0x000C, IntPtr.Zero, text); }
    public static bool Enabled(IntPtr window) { return IsWindowEnabled(window); }
    public static int Checked(IntPtr window) { return (int)SendMessageW(window, 0x00F0, IntPtr.Zero, IntPtr.Zero); }
    // Gives the focus to the button first (WM_NEXTDLGCTL). When another window has
    // taken the front, BM_CLICK alone is lost on the button that had the focus. A
    // real click and the Enter key are not.
    public static void Click(IntPtr window)
    {
        PostMessageW(GetAncestor(window, 2), 0x0028, window, (IntPtr)1);
        PostMessageW(window, 0x00F5, IntPtr.Zero, IntPtr.Zero);
    }
    // Through the message loop, hence the keyboard handling of the dialog.
    public static void Key(IntPtr window, int key) { PostMessageW(window, 0x0100, (IntPtr)key, IntPtr.Zero); PostMessageW(window, 0x0101, (IntPtr)key, IntPtr.Zero); }
    public static void Close(IntPtr window) { PostMessageW(window, 0x0010, IntPtr.Zero, IntPtr.Zero); }

    // Whether the program of `window` has an active window, in front or not.
    public static bool Active(IntPtr window)
    {
        uint process; var info = new ThreadInfo(); info.Size = Marshal.SizeOf(info);
        return GetGUIThreadInfo(GetWindowThreadProcessId(window, out process), ref info) && info.Active != IntPtr.Zero;
    }

    // Windows only lets a program take the front after a key press: F24, which
    // nothing uses.
    public static bool TakeFront(IntPtr window)
    {
        keybd_event(0x87, 0, 0, IntPtr.Zero); keybd_event(0x87, 0, 2, IntPtr.Zero);
        SetForegroundWindow(window);
        return GetForegroundWindow() == window;
    }

    // Whether the process has a window, even a hidden one.
    public static bool HasWindow(int process)
    {
        bool found = false;
        EnumWindows((window, _) => { uint owner; GetWindowThreadProcessId(window, out owner); found = owner == process; return !found; }, IntPtr.Zero);
        return found;
    }

    // False when the window is already closed.
    public static bool Capture(IntPtr window, string path)
    {
        Rect r; if (!GetWindowRect(window, out r)) return false;
        using (var image = new Bitmap(r.Right - r.Left, r.Bottom - r.Top))
        {
            using (var g = Graphics.FromImage(image)) { var dc = g.GetHdc(); PrintWindow(window, dc, 2); g.ReleaseHdc(dc); }
            image.Save(path);
        }
        return true;
    }
}
'@

# --- Checks -------------------------------------------------------------------

$script:step = ''
$script:checks = 0

function Start-Step([string]$name) {
    $script:step = $name
    Write-Host "== $name"
}

function Assert-That([bool]$condition, [string]$message) {
    if (-not $condition) { throw "$($script:step) : $message" }
    $script:checks += 1
}

function Get-RegistryValue([string]$key, [string]$name) {
    $item = Get-ItemProperty -Path $key -Name $name -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $null }
    return $item.$name
}

function Get-LinkTarget([string]$path) {
    if (-not (Test-Path $path)) { return $null }
    return (New-Object -ComObject WScript.Shell).CreateShortcut($path).TargetPath
}

function New-Link([string]$path, [string]$target) {
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($path)
    $link.TargetPath = $target
    $link.Save()
}

# State of the three choices of the options page, as Windows sees them.
function Assert-Choices([bool]$startMenu, [bool]$desktop, [bool]$autostart, [string]$exe = $appExe) {
    foreach ($link in @(@('menu Démarrer', $startMenuLink, $startMenu), @('bureau', $desktopLink, $desktop))) {
        $target = Get-LinkTarget $link[1]
        if ($link[2]) { Assert-That ($target -eq $exe) "raccourci $($link[0]) : cible '$target', '$exe' attendue" }
        else { Assert-That ($null -eq $target) "raccourci $($link[0]) présent ('$target') alors qu'il n'est pas demandé" }
    }
    $run = Get-RegistryValue $runKey $product
    if ($autostart) {
        Assert-That ($run -eq "`"$exe`" --from-autostart") "démarrage avec Windows : valeur Run '$run'"
        # Like the app: an entry the Task Manager turned off does not start.
        $approved = Get-RegistryValue $approvedKey $product
        if ($null -ne $approved) {
            Assert-That (-not ($approved[4..11] | Where-Object { $_ -ne 0 })) 'démarrage avec Windows coupé dans le Gestionnaire des tâches'
        }
    }
    else { Assert-That ($null -eq $run) "démarrage avec Windows actif ('$run') alors qu'il n'est pas demandé" }
}

# --- Runs ---------------------------------------------------------------------

function Invoke-Quiet([string]$file, [string]$arguments) {
    $process = Start-Process $file -ArgumentList $arguments -Wait -PassThru
    Assert-That ($process.ExitCode -eq 0) "$(Split-Path -Leaf $file) $arguments : code $($process.ExitCode)"
}

function Uninstall-Quietly([string]$arguments = '') {
    Invoke-Quiet (Join-Path $installDir 'uninstall.exe') "/S $arguments".Trim()
}

function Wait-Until([scriptblock]$condition, [string]$what, [int]$seconds = 20) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $deadline) {
        $value = & $condition
        if ($value) { return $value }
        Start-Sleep -Milliseconds 100
    }
    throw "$($script:step) : $what (attendu pendant $seconds s)"
}

# The window of the installer once it shows `$button`.
function Wait-Page($process, [string]$button) {
    Wait-Until {
        foreach ($window in [Win]::Dialogs($process.Id)) {
            if ([Win]::Button($window, $button) -ne [IntPtr]::Zero) { return $window }
        }
    } "bouton « $button » absent de la fenêtre"
}

function Get-Control([IntPtr]$window, [string]$text) {
    $control = [Win]::Button($window, $text)
    Assert-That ($control -ne [IntPtr]::Zero) "contrôle « $text » absent ; textes de la fenêtre :`n$([Win]::Texts($window))"
    return $control
}

# Another window takes the front from `$window`, as an application that opens. A
# page still opening would take the focus back: it gets a moment first.
function Show-InFront([IntPtr]$window) {
    Start-Sleep -Milliseconds 500
    $form = New-Object System.Windows.Forms.Form -Property @{ Text = 'devant'; Width = 200; Height = 120 }
    $form.Show()
    [void](Wait-Until { [Win]::TakeFront($window) -and [Win]::TakeFront($form.Handle) -and -not [Win]::Active($window) } 'aucune fenêtre ne passe devant')
    return $form
}

function Save-Shot([IntPtr]$window, [string]$name) {
    if (-not $ShotDir) { return }
    Start-Sleep -Milliseconds 600
    Assert-That ([Win]::Capture($window, (Join-Path $ShotDir "$name.png"))) "fenêtre fermée avant la capture $name"
}

function Assert-Boxes([IntPtr]$window, [bool]$startMenu, [bool]$desktop, [bool]$autostart) {
    foreach ($box in @(@('Menu Démarrer', $startMenu), @('Bureau', $desktop), @('Lancer avec Windows', $autostart))) {
        $checked = [Win]::Checked((Get-Control $window $box[0])) -eq 1
        Assert-That ($checked -eq $box[1]) "case « $($box[0]) » : cochée = $checked, attendu $($box[1])"
    }
}

function Assert-Text([IntPtr]$window, [string]$text) {
    $texts = [Win]::Texts($window)
    Assert-That ($texts.Contains($text)) "texte « $text » absent ; textes de la fenêtre :`n$texts"
}

function Wait-End($process, [int]$seconds = 20) {
    [void](Wait-Until { $process.HasExited } 'la fenêtre ne se ferme pas' $seconds)
}

# Starts the installed application and checks that it keeps running. Windows
# asks an application to close through its windows: without one yet, it cannot.
function Start-App {
    $app = Start-Process $appExe -PassThru
    [void](Wait-Until { $app.HasExited -or [Win]::HasWindow($app.Id) } "l'application n'ouvre aucune fenêtre")
    Start-Sleep -Milliseconds 500
    Assert-That (-not $app.HasExited) "l'application s'arrête dès son lancement"
    return $app
}

function Stop-App {
    Get-Process lc-overlay -ErrorAction SilentlyContinue | Stop-Process -Force
    [void](Wait-Until { -not (Get-Process lc-overlay -ErrorAction SilentlyContinue) } "l'application ne s'arrête pas")
}

function Add-UserData {
    New-Item -ItemType Directory -Force $configDir, (Join-Path $dataDir 'logs') | Out-Null
    Set-Content (Join-Path $configDir 'config.json') '{}'
    Set-Content $heldFile 'log'
}

# --- Suites -------------------------------------------------------------------

function Test-Silent {
    Start-Step 'installation silencieuse, choix par défaut'
    Invoke-Quiet $Installer '/S'
    Assert-That (Test-Path $appExe) "$appExe absent"
    Assert-Choices $true $false $false
    Assert-That ((Get-RegistryValue $uninstallKey 'Publisher') -eq $product) 'éditeur absent des applications installées'

    Start-Step 'réinstallation silencieuse avec des choix explicites'
    Invoke-Quiet $Installer '/S /STARTMENU=0 /DESKTOP=1 /AUTOSTART=1'
    Assert-Choices $false $true $true

    Start-Step 'réinstallation silencieuse sans choix : ce qui est en place reste'
    Invoke-Quiet $Installer '/S'
    Assert-Choices $false $true $true

    Start-Step 'un choix explicite ne change pas les autres'
    Invoke-Quiet $Installer '/S /STARTMENU=1'
    Assert-Choices $true $true $true

    Start-Step 'une valeur inconnue ne change rien'
    Invoke-Quiet $Installer '/S /DESKTOP=non /STARTMENU= /AUTOSTART=2'
    Assert-Choices $true $true $true

    Start-Step 'une mise à jour ne touche à aucun choix'
    Invoke-Quiet $Installer '/S /UPDATE /STARTMENU=0 /DESKTOP=0 /AUTOSTART=0'
    Assert-Choices $true $true $true

    Start-Step 'démarrage coupé dans le Gestionnaire des tâches : il reste coupé, sauf demande'
    $disabled = [byte[]](3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8)
    Set-ItemProperty -Path $approvedKey -Name $product -Value $disabled -Type Binary
    Invoke-Quiet $Installer '/S /UPDATE'
    Assert-That ((Get-RegistryValue $approvedKey $product)[0] -eq 3) 'la mise à jour a réactivé le démarrage avec Windows'
    Invoke-Quiet $Installer '/S'
    Assert-Choices $true $true $false
    Set-ItemProperty -Path $approvedKey -Name $product -Value $disabled -Type Binary
    Invoke-Quiet $Installer '/S /AUTOSTART=1'
    Assert-Choices $true $true $true

    Start-Step '/NS : aucun raccourci'
    Invoke-Quiet $Installer '/S /NS'
    Assert-Choices $false $false $true

    Start-Step "un raccourci du même nom vers une autre application n'est pas supprimé"
    $other = Join-Path $env:WINDIR 'notepad.exe'
    New-Link $desktopLink $other
    Invoke-Quiet $Installer '/S /DESKTOP=0'
    Assert-That ((Get-LinkTarget $desktopLink) -eq $other) "raccourci d'une autre application supprimé par l'installeur"
    Uninstall-Quietly
    Assert-That ((Get-LinkTarget $desktopLink) -eq $other) "raccourci d'une autre application supprimé par le désinstalleur"
    Remove-Item $desktopLink

    Start-Step 'une application impossible à supprimer reste entière, et désinstallable'
    Invoke-Quiet $Installer '/S /STARTMENU=1 /DESKTOP=1 /AUTOSTART=1'
    Assert-Choices $true $true $true
    & icacls $appExe /deny "$($env:USERNAME):(D)" | Out-Null
    & icacls $installDir /deny "$($env:USERNAME):(DC)" | Out-Null
    # `_?=` runs the uninstaller in place: the exit code is its own.
    $process = Start-Process (Join-Path $installDir 'uninstall.exe') -ArgumentList '/S', "_?=$installDir" -Wait -PassThru
    & icacls $installDir /remove:d $env:USERNAME | Out-Null
    & icacls $appExe /remove:d $env:USERNAME | Out-Null
    Assert-That ($process.ExitCode -ne 0) 'désinstallation impossible, mais code de sortie 0'
    Assert-That (Test-Path $appExe) "$appExe supprimé : le refus n'a pas été essayé"
    Assert-That (Test-Path $uninstallKey) "LiveChat a disparu des applications installées alors qu'il est encore là"
    Assert-Choices $true $true $true

    Start-Step 'la désinstallation retire tout sauf les réglages'
    Add-UserData
    Uninstall-Quietly
    Assert-Choices $false $false $false
    Assert-That ($null -eq (Get-RegistryValue $approvedKey $product)) 'entrée du Gestionnaire des tâches restée après la désinstallation'
    Assert-That (-not (Test-Path $installDir)) "$installDir reste après la désinstallation"
    Assert-That (-not (Test-Path $uninstallKey)) 'LiveChat reste dans les applications installées'
    Assert-That (Test-Path (Join-Path $configDir 'config.json')) 'réglages supprimés sans que ce soit demandé'
    Assert-That (Test-Path $dataDir) 'données supprimées sans que ce soit demandé'

    Start-Step 'les réglages partagés restent tant que la bêta est installée'
    $betaKey = "$uninstallKey Next"
    New-Item $betaKey -Force | Out-Null
    Set-ItemProperty $betaKey 'UninstallString' 'uninstall.exe'
    Invoke-Quiet $Installer '/S'
    Uninstall-Quietly '/DELETEDATA=1'
    Assert-That (Test-Path (Join-Path $configDir 'config.json')) 'réglages de la bêta supprimés'
    Assert-That (-not (Test-Path $dataDir)) 'données restées alors que leur suppression est demandée'
    Remove-Item $betaKey -Recurse

    Start-Step 'la désinstallation supprime les réglages quand on le demande'
    Add-UserData
    Invoke-Quiet $Installer '/S'
    # WebView2 lets its files go a moment after the application closed.
    $held = Start-Job {
        $file = [IO.File]::Open($using:heldFile, 'Open', 'Read', 'Read')
        Start-Sleep -Seconds 3
        $file.Close()
    }
    [void](Wait-Until { try { [IO.File]::OpenWrite($heldFile).Close() } catch { $true } } 'fichier jamais retenu')
    Uninstall-Quietly '/DELETEDATA=1'
    Remove-Job $held -Force
    Assert-That (-not (Test-Path $configDir)) "réglages restés dans $configDir"
    Assert-That (-not (Test-Path $dataDir)) "données restées dans $dataDir"

    Start-Step 'installation dans un autre dossier, avec un espace'
    $elsewhere = Join-Path $env:USERPROFILE 'Mes applis\LiveChat'
    Invoke-Quiet $Installer "/S /DESKTOP=1 /AUTOSTART=1 /D=$elsewhere"
    Assert-Choices $true $true $true (Join-Path $elsewhere 'lc-overlay.exe')
    Invoke-Quiet (Join-Path $elsewhere 'uninstall.exe') '/S'
    Assert-That (-not (Test-Path $elsewhere)) "$elsewhere reste après la désinstallation"
    # The next install starts from the default folder again.
    Remove-Item 'HKCU:\Software\LiveChat' -Recurse -ErrorAction SilentlyContinue
}

function Test-Window {
    Start-Step "un échec n'est pas annoncé comme une réussite"
    # A folder takes the place of the application: its file cannot be written.
    New-Item -ItemType Directory -Force $appExe | Out-Null
    $process = Start-Process $Installer -ArgumentList '/S' -Wait -PassThru
    Assert-That ($process.ExitCode -ne 0) 'installation impossible, mais code de sortie 0'
    Assert-Choices $false $false $false
    Assert-That (-not (Test-Path $uninstallKey)) 'installation impossible, mais présente dans les applications installées'

    Start-Step 'fenêtre : un échec reste affiché, avec sa raison et une sortie'
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Installer'
    [Win]::Click((Get-Control $window 'Installer'))
    $close = Wait-Until { $b = [Win]::Button($window, 'Fermer'); if ($b -ne [IntPtr]::Zero -and [Win]::Enabled($b)) { $b } } '« Fermer » absent ou inactif'
    Assert-Text $window "L'installation a échoué"
    Assert-Text $window "Impossible d'écrire lc-overlay.exe"
    Save-Shot $window '0-failure'
    [Win]::Click($close)
    Wait-End $process
    Assert-That ($process.ExitCode -ne 0) 'installation impossible, mais code de sortie 0'

    Start-Step "un fichier libéré pendant l'installation ne l'empêche pas"
    $process = Start-Process $Installer -ArgumentList '/S' -PassThru
    Start-Sleep -Seconds 2
    Assert-That (-not $process.HasExited) 'installation abandonnée au premier refus'
    Remove-Item $appExe
    Wait-End $process
    Assert-That ($process.ExitCode -eq 0) "code $($process.ExitCode)"
    Assert-That (Test-Path $appExe -PathType Leaf) "$appExe absent"
    Uninstall-Quietly

    Start-Step 'fenêtre : un dossier où on ne peut pas écrire est refusé sur place'
    $locked = Join-Path $env:PUBLIC 'locked'
    New-Item -ItemType Directory -Force $locked | Out-Null
    & icacls $locked /deny "$($env:USERNAME):(WD,AD)" | Out-Null
    Assert-That ($LASTEXITCODE -eq 0) "icacls : code $LASTEXITCODE"
    $process = Start-Process $Installer -ArgumentList "/D=$locked\LiveChat" -PassThru
    $window = Wait-Page $process 'Installer'
    [Win]::Click((Get-Control $window 'Installer'))
    [void](Wait-Until { [Win]::Texts($window).Contains("Impossible d'écrire dans ce dossier") } 'dossier impossible accepté')
    Save-Shot $window '0-refused'
    [Win]::Key((Get-Control $window 'Installer'), 0x1B)
    Wait-End $process
    Assert-That (-not (Test-Path $uninstallKey)) 'Échap a installé'
    & icacls $locked /remove:d $env:USERNAME | Out-Null
    Remove-Item $locked

    Start-Step 'fenêtre : choix du dossier'
    $parent = Join-Path $env:USERPROFILE 'Mes applis'
    New-Item -ItemType Directory -Force $parent | Out-Null
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Installer'
    # Windows writes the picker in its own language: its controls are found by
    # their identifier (1152 the name of the folder, 1 the button that accepts).
    foreach ($accept in $false, $true) {
        [Win]::Click((Get-Control $window $installDir))
        $picker = Wait-Until { [Win]::Dialogs($process.Id) | Where-Object { $_ -ne $window -and [Win]::Item($_, 1152) -ne [IntPtr]::Zero } } "le sélecteur de dossier ne s'ouvre pas"
        if (-not $accept) {
            [Win]::Close($picker)
            [void](Wait-Until { @([Win]::Dialogs($process.Id)).Count -eq 1 } 'le sélecteur ne se ferme pas')
            Assert-Text $window $installDir
            continue
        }
        [Win]::Write([Win]::Item($picker, 1152), $parent)
        [Win]::Click([Win]::Item($picker, 1))
        [void](Wait-Until { [Win]::Button($window, "$parent\LiveChat") -ne [IntPtr]::Zero } 'dossier choisi non repris')
    }
    Save-Shot $window '1-folder'
    [Win]::Click((Get-Control $window 'Annuler'))
    Wait-End $process
    Remove-Item $parent

    Start-Step 'fenêtre : première installation'
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Installer'
    Save-Shot $window '1-options'
    Assert-Boxes $window $true $false $false
    Assert-Text $window $installDir
    [Win]::Click((Get-Control $window 'Menu Démarrer'))
    [Win]::Click((Get-Control $window 'Bureau'))
    [Win]::Click((Get-Control $window 'Lancer avec Windows'))
    [void](Wait-Until { [Win]::Checked((Get-Control $window 'Lancer avec Windows')) -eq 1 } 'la case ne se coche pas')
    Assert-Boxes $window $false $true $true
    Save-Shot $window '2-options-changed'
    [Win]::Click((Get-Control $window 'Installer'))
    $window = Wait-Page $process 'Lancer LiveChat'
    Save-Shot $window '3-done'
    Assert-Choices $false $true $true
    [Win]::Click((Get-Control $window 'Fermer'))
    Wait-End $process
    Assert-That (-not (Get-Process lc-overlay -ErrorAction SilentlyContinue)) "« Fermer » a lancé l'application"

    Start-Step "fenêtre : elle reprend ce qui est en place, et « Annuler » n'y touche pas"
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Réinstaller'
    Save-Shot $window '4-options-reinstall'
    Assert-Boxes $window $false $true $true
    Assert-That (-not [Win]::Enabled((Get-Control $window $installDir))) "le dossier d'une installation en place est modifiable"
    [Win]::Click((Get-Control $window 'Menu Démarrer'))
    [Win]::Click((Get-Control $window 'Annuler'))
    Wait-End $process
    Assert-Choices $false $true $true

    Start-Step 'fenêtre : LiveChat ouvert et gardé ouvert, rien ne change'
    $app = Start-App
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Réinstaller'
    [Win]::Click((Get-Control $window 'Menu Démarrer'))
    [Win]::Click((Get-Control $window 'Réinstaller'))
    $message = Wait-Page $process 'OK'
    Assert-Text $message 'LiveChat est ouvert.'
    [Win]::Close($message)
    $window = Wait-Page $process 'Fermer'
    Assert-Text $window 'LiveChat est encore ouvert.'
    Save-Shot $window '4-still-running'
    [Win]::Click((Get-Control $window 'Fermer'))
    Wait-End $process
    Assert-That (-not $app.HasExited) "l'application a été fermée malgré le refus"
    Assert-Choices $false $true $true
    Stop-App

    Start-Step "fenêtre : Entrée installe, LiveChat ouvert est fermé, « Lancer LiveChat » le rouvre"
    $app = Start-App
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Réinstaller'
    [Win]::Key((Get-Control $window 'Réinstaller'), 0x0D)
    $message = Wait-Page $process 'OK'
    Assert-Text $message 'LiveChat est ouvert.'
    [Win]::Click((Get-Control $message 'OK'))
    # LiveChat ends as soon as Windows asks. If the request does not reach it,
    # Windows waits for 30 seconds, then stops it by force.
    [void](Wait-Until { $app.HasExited } "l'ancienne instance tourne encore" 10)
    $window = Wait-Page $process 'Lancer LiveChat'
    [Win]::Click((Get-Control $window 'Lancer LiveChat'))
    Wait-End $process
    $running = Wait-Until { Get-Process lc-overlay -ErrorAction SilentlyContinue } "l'application n'est pas lancée"
    Assert-That ($running.Path -eq $appExe) "application lancée depuis $($running.Path)"
    Stop-App

    Start-Step 'désinstallation refusée quand LiveChat doit rester ouvert'
    $app = Start-App
    $process = Start-Process (Join-Path $installDir 'uninstall.exe') -ArgumentList "_?=$installDir" -PassThru
    $window = Wait-Page $process 'Désinstaller'
    # LiveChat, just started, may open in front of the page.
    $front = Show-InFront $window
    [Win]::Click((Get-Control $window 'Désinstaller'))
    $message = Wait-Page $process 'OK'
    $front.Close()
    [Win]::Close($message)
    $window = Wait-Page $process 'Fermer'
    Assert-Text $window 'La désinstallation a échoué'
    [Win]::Click((Get-Control $window 'Fermer'))
    Wait-End $process
    Assert-That (-not $app.HasExited) "l'application a été fermée malgré le refus"
    Assert-That (Test-Path $appExe) "$appExe supprimé malgré le refus"
    Assert-Choices $false $true $true
    Stop-App

    foreach ($beta in $true, $false) {
        Start-Step "fenêtre : désinstallation avec les réglages, bêta installée : $beta"
        $betaKey = "$uninstallKey Next"
        if ($beta) {
            New-Item $betaKey -Force | Out-Null
            Set-ItemProperty $betaKey 'UninstallString' 'uninstall.exe'
        }
        else { Invoke-Quiet $Installer '/S' }
        Add-UserData
        # `_?=` runs the uninstaller in place: the window belongs to this process.
        $process = Start-Process (Join-Path $installDir 'uninstall.exe') -ArgumentList "_?=$installDir" -PassThru
        $window = Wait-Page $process 'Désinstaller'
        if (-not $beta) { Save-Shot $window '5-uninstall' }
        $box = Get-Control $window 'Supprimer aussi mes réglages'
        Assert-That ([Win]::Checked($box) -eq 0) 'la suppression des réglages est cochée par défaut'
        [Win]::Click($box)
        [void](Wait-Until { [Win]::Checked($box) -eq 1 } 'la case ne se coche pas')
        [Win]::Click((Get-Control $window 'Désinstaller'))
        $window = Wait-Page $process 'Fermer'
        if (-not $beta) { Save-Shot $window '6-uninstalled' }
        # The settings are those of the beta too: the page says what was done.
        Assert-Text $window $(if ($beta) { 'Tes réglages sont gardés' } else { 'Tes réglages sont supprimés' })
        [Win]::Click((Get-Control $window 'Fermer'))
        Wait-End $process
        Assert-Choices $false $false $false
        Assert-That ((Test-Path $configDir) -eq $beta) "réglages dans $configDir : $(Test-Path $configDir), attendu $beta"
        Remove-Item $betaKey -Recurse -ErrorAction SilentlyContinue
    }
    Remove-Item $installDir -Recurse -Force -ErrorAction SilentlyContinue
}

function Test-Update {
    Start-Step "mise à jour automatique depuis l'installeur précédent"
    Invoke-Quiet $PreviousInstaller '/S'
    # The opposite of what a first install gives.
    Remove-Item $startMenuLink
    New-Link $desktopLink $appExe
    $process = Start-App
    # What the updater of the app runs (tauri-plugin-updater, passive mode).
    $update = Start-Process $Installer -ArgumentList '/P', '/UPDATE', '/R', '/ARGS', '--from-autostart' -PassThru
    if ($ShotDir) {
        # The window may only last an instant, and close before its capture.
        $dialog = Wait-Until { if ($update.HasExited) { 'done' } else { [Win]::Dialogs($update.Id) | Select-Object -First 1 } } 'ni fenêtre ni fin'
        if ($dialog -ne 'done') { [void][Win]::Capture($dialog, (Join-Path $ShotDir '7-update.png')) }
    }
    # Windows leaves 30 seconds to the previous version to close.
    Wait-End $update 45
    Assert-That ($update.ExitCode -eq 0) "mise à jour : code $($update.ExitCode)"
    Assert-That $process.HasExited "l'ancienne version tourne encore"
    Assert-Choices $false $true $false
    [void](Wait-Until { Get-Process lc-overlay -ErrorAction SilentlyContinue } "l'application n'est pas relancée")
    Stop-App

    Start-Step 'fenêtre : mise à jour'
    Uninstall-Quietly
    Invoke-Quiet $PreviousInstaller '/S'
    $process = Start-Process $Installer -PassThru
    $window = Wait-Page $process 'Mettre à jour'
    Save-Shot $window '8-options-update'
    [Win]::Click((Get-Control $window 'Mettre à jour'))
    $window = Wait-Page $process 'Lancer LiveChat'
    Save-Shot $window '9-updated'
    [Win]::Click((Get-Control $window 'Fermer'))
    Wait-End $process
    Uninstall-Quietly
}

# Started from a folder shared with Windows Sandbox, a program cannot ask
# another one to close: Windows waits for 30 seconds, then stops it by force.
function Copy-Local([string]$setup, [string]$folder) {
    $target = Join-Path $env:TEMP "livechat-installer-test\$folder"
    New-Item -ItemType Directory -Force $target | Out-Null
    return (Copy-Item $setup $target -Force -PassThru).FullName
}

# --- Main -----------------------------------------------------------------------

if ($ShotDir) { $ShotDir = (New-Item -ItemType Directory -Force $ShotDir).FullName }
$Installer = Copy-Local $Installer 'new'
if ($PreviousInstaller) { $PreviousInstaller = Copy-Local $PreviousInstaller 'previous' }
elseif ($Suite -eq 'update') { throw '-Suite update : -PreviousInstaller manque' }
# StartupApproved exists on a used Windows, not always on a fresh one.
if (-not (Test-Path $approvedKey)) { New-Item -Path $approvedKey -Force | Out-Null }

$suites = switch ($Suite) {
    'silent' { 'Test-Silent' }
    'window' { 'Test-Window' }
    'update' { 'Test-Update' }
    default { 'Test-Silent'; 'Test-Window'; if ($PreviousInstaller) { 'Test-Update' } }
}
try {
    foreach ($test in $suites) {
        $script:step = $test
        Assert-That (-not (Test-Path $installDir)) "$installDir existe déjà : machine non vierge"
        & $test
    }
}
catch {
    # What was on screen tells more than the message.
    foreach ($process in Get-Process '*-setup', 'uninstall', 'Un_*' -ErrorAction SilentlyContinue) {
        foreach ($window in [Win]::Dialogs($process.Id)) {
            Write-Host "-- fenêtre de $($process.Name) :`n$([Win]::Texts($window))"
            if ($ShotDir) { [void][Win]::Capture($window, (Join-Path $ShotDir "failure-$window.png")) }
        }
    }
    throw
}
if (-not $PreviousInstaller) { Write-Host '-- pas de -PreviousInstaller : mise à jour non essayée' }
Write-Host "installeur OK ($($script:checks) vérifications)"
