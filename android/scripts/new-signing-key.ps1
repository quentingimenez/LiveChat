<#
.SYNOPSIS
Creates the signing key of the Android app, once, and stores it in the GitHub secrets.

.DESCRIPTION
Run it yourself, on your PC, from the repository root:

    powershell -File android\scripts\new-signing-key.ps1

It asks nothing: it makes a random password, creates a PKCS12 keystore (alias
`livechat`), writes the certificate fingerprint to
android/release-certificate.sha256 (to commit), and sends the keystore and its
password to the repository secrets ANDROID_KEYSTORE_BASE64 and
ANDROID_KEYSTORE_PASSWORD with `gh secret set`. The password is never shown: it
is written to a file next to the keystore, `<keystore>.password.txt`.

Keep the keystore file and the password in your password manager: Android only
installs an update signed with the same key. Without them, every phone has to
uninstall the app before installing the next version.

.PARAMETER KeystorePath
Where the keystore is written. Outside the repository by default.

.PARAMETER SkipSecrets
Only create the keystore and the fingerprint file; do not touch the GitHub secrets.

.PARAMETER AskPassword
Type the password yourself instead of letting the script make one. No password file is written.
#>
[CmdletBinding()]
param(
    [string]$KeystorePath = (Join-Path $HOME 'livechat-android-release.p12'),
    [switch]$SkipSecrets,
    [switch]$AskPassword
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$fingerprintPath = Join-Path $repoRoot 'android\release-certificate.sha256'

function Find-Keytool {
    $candidates = @()
    if ($env:JAVA_HOME) { $candidates += (Join-Path $env:JAVA_HOME 'bin\keytool.exe') }
    $candidates += (Join-Path $repoRoot '..\toolchains\jdk-21\bin\keytool.exe')
    foreach ($candidate in $candidates) {
        if (Test-Path $candidate) { return (Resolve-Path $candidate).Path }
    }
    $command = Get-Command keytool -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    throw 'keytool not found: install a JDK or set JAVA_HOME.'
}

if (Test-Path $KeystorePath) {
    throw "$KeystorePath already exists. A second key would lock the installed apps out of updates: keep the existing one."
}
if (Test-Path $fingerprintPath) {
    throw "$fingerprintPath already exists: the app already has a signing key."
}

$keytool = Find-Keytool
$passwordPath = "$KeystorePath.password.txt"
if ($AskPassword) {
    $first = Read-Host 'Keystore password (12 characters or more)' -AsSecureString
    $second = Read-Host 'Same password again' -AsSecureString
    $plain = [System.Net.NetworkCredential]::new('', $first).Password
    if ($plain -cne [System.Net.NetworkCredential]::new('', $second).Password) { throw 'The two passwords differ.' }
    if ($plain.Length -lt 12) { throw 'Password too short: 12 characters or more.' }
} else {
    if (Test-Path $passwordPath) { throw "$passwordPath already exists: move it away first." }
    # 32 letters and digits from the system random generator. Letters and digits
    # only: the password crosses a pipe to gh and an environment variable.
    $alphabet = 'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'
    $random = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    $buffer = New-Object byte[] 1
    $chars = New-Object System.Text.StringBuilder
    # Rejection sampling: a plain modulo would favour the first letters.
    $limit = 256 - (256 % $alphabet.Length)
    while ($chars.Length -lt 32) {
        $random.GetBytes($buffer)
        if ($buffer[0] -lt $limit) { [void]$chars.Append($alphabet[$buffer[0] % $alphabet.Length]) }
    }
    $random.Dispose()
    $plain = $chars.ToString()
}

# keytool reads the password from the environment of this process only: it
# never appears on a command line.
$env:LIVECHAT_KEYSTORE_PASSWORD = $plain
try {
    & $keytool -genkeypair -keystore $KeystorePath -storetype PKCS12 -alias livechat `
        -keyalg RSA -keysize 4096 -validity 10950 -dname 'CN=LiveChat Android' `
        -storepass:env LIVECHAT_KEYSTORE_PASSWORD -keypass:env LIVECHAT_KEYSTORE_PASSWORD
    if ($LASTEXITCODE -ne 0) { throw "keytool failed with exit code $LASTEXITCODE" }

    # English output whatever the language of Windows: the fingerprint line is read below.
    $listing = & $keytool '-J-Duser.language=en' -list -v -keystore $KeystorePath -alias livechat -storepass:env LIVECHAT_KEYSTORE_PASSWORD
    if ($LASTEXITCODE -ne 0) { throw "keytool could not read the new keystore (exit code $LASTEXITCODE)" }
    $match = [regex]::Match(($listing -join "`n"), 'SHA-?256:\s*([0-9A-Fa-f:]{95})')
    if (-not $match.Success) {
        # A keystore without its fingerprint file and password is useless: leave nothing behind.
        Remove-Item $KeystorePath -ErrorAction SilentlyContinue
        throw 'Could not read the certificate fingerprint from keytool.'
    }
    $fingerprint = $match.Groups[1].Value.Replace(':', '').ToLowerInvariant()
    [System.IO.File]::WriteAllText($fingerprintPath, "$fingerprint`n")
    # Never shown on screen: the file is the only copy until it is saved elsewhere.
    if (-not $AskPassword) { [System.IO.File]::WriteAllText($passwordPath, $plain) }

    if (-not $SkipSecrets) {
        Push-Location $repoRoot
        try {
            [Convert]::ToBase64String([System.IO.File]::ReadAllBytes($KeystorePath)) | & gh secret set ANDROID_KEYSTORE_BASE64
            if ($LASTEXITCODE -ne 0) { throw 'gh secret set ANDROID_KEYSTORE_BASE64 failed.' }
            $plain | & gh secret set ANDROID_KEYSTORE_PASSWORD
            if ($LASTEXITCODE -ne 0) { throw 'gh secret set ANDROID_KEYSTORE_PASSWORD failed.' }
        } finally {
            Pop-Location
        }
    }
} finally {
    Remove-Item Env:LIVECHAT_KEYSTORE_PASSWORD -ErrorAction SilentlyContinue
    $plain = $null
}

Write-Host ''
Write-Host "Keystore: $KeystorePath"
Write-Host "Certificate SHA-256: $fingerprint"
Write-Host 'Next:'
if ($AskPassword) {
    Write-Host '  1. Save the keystore file and its password in your password manager.'
} else {
    Write-Host "Password file: $passwordPath"
    Write-Host '  1. Save both files in your password manager, then delete the password file.'
}
Write-Host '  2. Commit android/release-certificate.sha256.'
if ($SkipSecrets) { Write-Host '  3. Set the secrets ANDROID_KEYSTORE_BASE64 and ANDROID_KEYSTORE_PASSWORD yourself.' }
