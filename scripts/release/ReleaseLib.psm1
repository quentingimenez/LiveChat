# Release tooling for LiveChat: version model of each released component
# (server, overlay, extension, android), consistency check, bump, change listing and
# host deployment. Compatible with Windows PowerShell 5.1 and pwsh 7.

Set-StrictMode -Version 2.0

$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$script:TagPrefixes = @{ server = 'server-v'; overlay = 'overlay-v'; extension = 'extension-v'; android = 'android-v' }

function Get-ReleaseComponents {
    return @('server', 'overlay', 'extension', 'android')
}

function Assert-Component {
    param([string]$Component)
    if (-not $script:TagPrefixes.ContainsKey($Component)) {
        throw "unknown component '$Component' (expected server, overlay, extension or android)"
    }
}

function Get-TagPrefix {
    param([string]$Component)
    Assert-Component $Component
    return $script:TagPrefixes[$Component]
}

# ---------------------------------------------------------------- file I/O

function Read-TextFile {
    param([string]$Path)
    $bytes = [IO.File]::ReadAllBytes($Path)
    $hasBom = $bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF
    $offset = 0
    if ($hasBom) { $offset = 3 }
    return [pscustomobject]@{
        Text   = $script:Utf8NoBom.GetString($bytes, $offset, $bytes.Length - $offset)
        HasBom = $hasBom
    }
}

function Write-TextFile {
    param([string]$Path, [string]$Text, [bool]$HasBom)
    $body = $script:Utf8NoBom.GetBytes($Text)
    if ($HasBom) {
        $all = New-Object byte[] ($body.Length + 3)
        $all[0] = 0xEF; $all[1] = 0xBB; $all[2] = 0xBF
        [Array]::Copy($body, 0, $all, 3, $body.Length)
        $body = $all
    }
    [IO.File]::WriteAllBytes($Path, $body)
}

# ---------------------------------------------------------------- locators

# One location = where a version string sits in a file's text.
function New-Location {
    param([string]$Label, [System.Text.RegularExpressions.Group]$Group, [int]$Base = 0)
    return [pscustomobject]@{ Label = $Label; Index = $Base + $Group.Index; Length = $Group.Length; Value = $Group.Value }
}

# `version = "..."` of a TOML table (`[workspace.package]`, `[package]`).
function Find-TomlTableVersion {
    param([string]$Text, [string]$Table, [string]$Label)
    $header = [regex]::Match($Text, '(?m)^\[' + [regex]::Escape($Table) + '\][ \t]*\r?$')
    if (-not $header.Success) { throw "$Label : table [$Table] not found" }
    $start = $header.Index + $header.Length
    $next = [regex]::Match($Text.Substring($start), '(?m)^\[')
    $length = $Text.Length - $start
    if ($next.Success) { $length = $next.Index }
    $section = $Text.Substring($start, $length)
    $m = [regex]::Match($section, '(?m)^version[ \t]*=[ \t]*"([^"]+)"')
    if (-not $m.Success) { throw "$Label : no version in [$Table]" }
    return New-Location $Label $m.Groups[1] $start
}

# `version = "..."` right after `name = "<package>"` in Cargo.lock.
function Find-LockPackageVersion {
    param([string]$Text, [string]$Package, [string]$Label)
    $m = [regex]::Match($Text, '(?m)^name = "' + [regex]::Escape($Package) + '"\r?\nversion = "([^"]+)"')
    if (-not $m.Success) { throw "$Label : package $Package not found in Cargo.lock" }
    return New-Location $Label $m.Groups[1]
}

# Same, for the packages of a list that a lockfile actually contains: a lockfile
# only lists the packages of its own graph (fuzz/Cargo.lock has lc-domain,
# lc-media and lc-protocol, not the other server members), so the absent ones
# are skipped instead of failing.
function Find-LockPackageVersions {
    param([string]$Text, [string[]]$Packages, [string]$Label)
    foreach ($package in $Packages) {
        if ($Text -notmatch ('(?m)^name = "' + [regex]::Escape($package) + '"\r?$')) { continue }
        Find-LockPackageVersion $Text $package "$Label $package"
    }
}

# Top-level `"version"` of a JSON file indented with two spaces.
function Find-JsonTopVersion {
    param([string]$Text, [string]$Label)
    $m = [regex]::Match($Text, '(?m)^  "version"[ \t]*:[ \t]*"([^"]+)"')
    if (-not $m.Success) { throw "$Label : top-level version not found" }
    return New-Location $Label $m.Groups[1]
}

# `packages[""].version` of an npm v2/v3 lockfile.
function Find-NpmLockRootVersion {
    param([string]$Text, [string]$Label)
    $root = [regex]::Match($Text, '(?m)^    "": \{')
    if (-not $root.Success) { throw "$Label : packages[`"`"] not found" }
    $start = $root.Index + $root.Length
    $m = [regex]::Match($Text.Substring($start), '(?m)^      "version"[ \t]*:[ \t]*"([^"]+)"')
    if (-not $m.Success) { throw "$Label : packages[`"`"].version not found" }
    return New-Location $Label $m.Groups[1] $start
}

# ---------------------------------------------------------------- model

# Package names of the workspace members that inherit the workspace version
# (`version.workspace = true`): they all carry the server version.
function Get-ServerWorkspaceMembers {
    param([string]$Root)
    $workspace = (Read-TextFile (Join-Path $Root 'Cargo.toml')).Text
    $list = [regex]::Match($workspace, '(?s)members\s*=\s*\[(.*?)\]')
    if (-not $list.Success) { throw 'Cargo.toml: workspace members not found' }
    $names = @()
    foreach ($m in [regex]::Matches($list.Groups[1].Value, '"([^"]+)"')) {
        $manifest = (Read-TextFile (Join-Path (Join-Path $Root $m.Groups[1].Value) 'Cargo.toml')).Text
        if ($manifest -match '(?m)^version\.workspace[ \t]*=[ \t]*true') {
            $name = [regex]::Match($manifest, '(?m)^name[ \t]*=[ \t]*"([^"]+)"')
            if (-not $name.Success) { throw "$($m.Groups[1].Value)/Cargo.toml: package name not found" }
            $names += $name.Groups[1].Value
        }
    }
    return $names
}

# Files of a component, each with a scriptblock `{ param($text, $members) }`
# giving the version locations in its text. `$members` (server workspace
# members) is only used by the server's Cargo.lock.
function Get-ComponentFiles {
    param([string]$Component)
    Assert-Component $Component
    switch ($Component) {
        'server' {
            return @(
                @{ File = 'Cargo.toml'; Locate = { param($t) Find-TomlTableVersion $t 'workspace.package' 'Cargo.toml' } },
                @{ File = 'Cargo.lock'; Locate = {
                        param($t, $members)
                        foreach ($p in $members) { Find-LockPackageVersion $t $p "Cargo.lock $p" }
                    }
                },
                # fuzz/ is its own workspace: its lockfile repeats the version of
                # the server crates it links. verification-nightly runs
                # `cargo test --manifest-path fuzz/Cargo.toml --locked`, which
                # fails when a bump leaves those entries behind, so they belong
                # to the server component too.
                @{ File = 'fuzz/Cargo.lock'; Locate = {
                        param($t, $members)
                        Find-LockPackageVersions $t $members 'fuzz/Cargo.lock'
                    }
                }
            )
        }
        'overlay' {
            return @(
                @{ File = 'apps/lc-overlay/tauri.conf.json'; Locate = { param($t) Find-JsonTopVersion $t 'apps/lc-overlay/tauri.conf.json' } },
                @{ File = 'apps/lc-overlay/Cargo.toml'; Locate = { param($t) Find-TomlTableVersion $t 'package' 'apps/lc-overlay/Cargo.toml' } },
                @{ File = 'Cargo.lock'; Locate = { param($t) Find-LockPackageVersion $t 'lc-overlay' 'Cargo.lock lc-overlay' } }
            )
        }
        'extension' {
            # The extension manifest is generated per browser target, so
            # extension/package.json is the only source of the version.
            return @(
                @{ File = 'extension/package.json'; Locate = { param($t) Find-JsonTopVersion $t 'extension/package.json' } },
                @{ File = 'extension/package-lock.json'; Locate = {
                        param($t)
                        Find-JsonTopVersion $t 'extension/package-lock.json'
                        Find-NpmLockRootVersion $t 'extension/package-lock.json packages[""]'
                    }
                }
            )
        }
        'android' {
            # Gradle reads the version name from this file and derives the
            # version code from it (android/app/build.gradle.kts).
            return @(
                @{ File = 'android/version.json'; Locate = { param($t) Find-JsonTopVersion $t 'android/version.json' } }
            )
        }
    }
}

function Get-ComponentMembers {
    param([string]$Root, [string]$Component)
    if ($Component -eq 'server') { return @(Get-ServerWorkspaceMembers -Root $Root) }
    return @()
}

# Version locations of one file of a component, from its text.
function Get-VersionLocations {
    param([string]$Component, [string]$File, [string]$Text, [string[]]$Members)
    $spec = Get-ComponentFiles -Component $Component | Where-Object { $_.File -eq $File }
    if ($null -eq $spec) { throw "$File is not a version file of $Component" }
    return @(& $spec.Locate $Text $Members)
}

function Get-ComponentVersionSources {
    param([string]$Root, [string]$Component)
    $members = Get-ComponentMembers -Root $Root -Component $Component
    $sources = @()
    foreach ($spec in Get-ComponentFiles -Component $Component) {
        $text = (Read-TextFile (Join-Path $Root $spec.File)).Text
        foreach ($loc in @(& $spec.Locate $text $members)) {
            $sources += [pscustomobject]@{ File = $spec.File; Label = $loc.Label; Version = $loc.Value }
        }
    }
    return $sources
}

# The component version = the one of its first source file.
function Get-ComponentVersion {
    param([string]$Root, [string]$Component)
    return @(Get-ComponentVersionSources -Root $Root -Component $Component)[0].Version
}

function Test-VersionConsistency {
    param([string]$Root)
    $errors = @()
    foreach ($component in Get-ReleaseComponents) {
        $sources = @(Get-ComponentVersionSources -Root $Root -Component $component)
        $reference = $sources[0]
        foreach ($s in $sources) {
            if ($s.Version -ne $reference.Version) {
                $errors += "${component}: $($s.Label) ($($s.File)) is $($s.Version), $($reference.Label) is $($reference.Version)"
            }
        }
    }
    return $errors
}

# ---------------------------------------------------------------- versions and tags

function Test-ReleaseVersion {
    param([string]$Version)
    return $Version -match '^\d+\.\d+\.\d+$'
}

function Compare-SemVer {
    param([string]$A, [string]$B)
    $pa = $A.Split('.') | ForEach-Object { [int]$_ }
    $pb = $B.Split('.') | ForEach-Object { [int]$_ }
    for ($i = 0; $i -lt 3; $i++) {
        if ($pa[$i] -gt $pb[$i]) { return 1 }
        if ($pa[$i] -lt $pb[$i]) { return -1 }
    }
    return 0
}

function Invoke-Git {
    param([string]$Root, [Parameter(ValueFromRemainingArguments = $true)][string[]]$GitArgs)
    $out = & git -C $Root @GitArgs 2>&1
    if ($LASTEXITCODE -ne 0) { throw "git $($GitArgs -join ' ') failed: $out" }
    return @($out | ForEach-Object { "$_" })
}

# Highest final (X.Y.Z) release tag of a component, or $null.
function Get-LastReleaseTag {
    param([string]$Root, [string]$Component)
    $prefix = Get-TagPrefix $Component
    $best = $null
    foreach ($tag in Invoke-Git $Root tag --list "$prefix*") {
        $tag = $tag.Trim()
        if (-not $tag.StartsWith($prefix)) { continue }
        $version = $tag.Substring($prefix.Length)
        if (-not (Test-ReleaseVersion $version)) { continue }
        if ($null -eq $best -or (Compare-SemVer $version $best.Version) -gt 0) {
            $best = [pscustomobject]@{ Tag = $tag; Version = $version }
        }
    }
    return $best
}

# Writes Version in every version location of a component and returns the
# files written. Only the version characters change (BOM and line endings kept).
function Set-ComponentVersion {
    param([string]$Root, [string]$Component, [string]$Version)
    if (-not (Test-ReleaseVersion $Version)) { throw "invalid version '$Version' (expected X.Y.Z)" }
    $floor = Get-ComponentVersion -Root $Root -Component $Component
    $last = Get-LastReleaseTag -Root $Root -Component $Component
    if ($null -ne $last -and (Compare-SemVer $last.Version $floor) -gt 0) { $floor = $last.Version }
    if ((Compare-SemVer $Version $floor) -le 0) { throw "version must be greater than $floor" }

    $members = Get-ComponentMembers -Root $Root -Component $Component
    $written = @()
    foreach ($spec in Get-ComponentFiles -Component $Component) {
        $path = Join-Path $Root $spec.File
        $file = Read-TextFile $path
        $text = $file.Text
        $locations = @(& $spec.Locate $text $members) | Sort-Object Index -Descending
        foreach ($loc in $locations) {
            $text = $text.Substring(0, $loc.Index) + $Version + $text.Substring($loc.Index + $loc.Length)
        }
        Write-TextFile -Path $path -Text $text -HasBom $file.HasBom
        $written += $spec.File
    }
    return $written
}

# ---------------------------------------------------------------- changes

$script:ChangePaths = @{
    server    = @('crates/', 'apps/lc-server/', 'apps/lc-admin-web/', 'xtask/', 'deploy/', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml')
    overlay   = @('apps/lc-overlay/', 'crates/lc-protocol/', 'crates/lc-domain/')
    extension = @('extension/')
    android   = @('android/')
}
$script:SharedCratePaths = @('crates/lc-protocol/', 'crates/lc-domain/')

function Get-CommitsSince {
    param([string]$Root, [string]$Since, [string[]]$Paths)
    $range = 'HEAD'
    if ($Since) { $range = "$Since..HEAD" }
    $commits = @()
    foreach ($line in Invoke-Git $Root log "--format=%H%x09%s" $range '--' @Paths) {
        if (-not $line) { continue }
        $parts = $line.Split("`t", 2)
        $commits += [pscustomobject]@{ Sha = $parts[0]; Subject = $parts[1] }
    }
    return $commits
}

# Changes of a component since its last release tag (whole history when it
# has none). Overlay only: SharedCratesChanged = crates shared with the server
# changed since the last server tag (the server must then be released too).
function Get-ComponentChanges {
    param([string]$Root, [string]$Component)
    Assert-Component $Component
    $paths = $script:ChangePaths[$Component]
    $last = Get-LastReleaseTag -Root $Root -Component $Component
    $lastTag = $null
    if ($null -ne $last) { $lastTag = $last.Tag }

    $commits = @(Get-CommitsSince -Root $Root -Since $lastTag -Paths $paths)
    if ($lastTag) {
        $files = @(Invoke-Git $Root diff --name-only "$lastTag..HEAD" '--' @paths)
    } else {
        $files = @(Invoke-Git $Root log --name-only "--format=" HEAD '--' @paths)
    }
    $files = @($files | Where-Object { $_ } | Sort-Object -Unique)

    $shared = $false
    if ($Component -eq 'overlay') {
        $serverTag = Get-LastReleaseTag -Root $Root -Component server
        $since = $null
        if ($null -ne $serverTag) { $since = $serverTag.Tag }
        $shared = @(Get-CommitsSince -Root $Root -Since $since -Paths $script:SharedCratePaths).Count -gt 0
    }

    return [pscustomobject]@{
        Component           = $Component
        LastTag             = $lastTag
        CurrentVersion      = Get-ComponentVersion -Root $Root -Component $Component
        Commits             = $commits
        Files               = $files
        SharedCratesChanged = $shared
    }
}

# Version of a component at a git ref (read from its first version file).
function Get-ComponentVersionAt {
    param([string]$Root, [string]$Component, [string]$Ref)
    $spec = @(Get-ComponentFiles -Component $Component)[0]
    $text = (Invoke-Git $Root show "${Ref}:$($spec.File)") -join "`n"
    return @(& $spec.Locate $text @())[0].Value
}

# Components whose version changed between BaseRef and HEAD and whose release
# tag does not exist yet, or already points at HEAD (a re-run after a failed
# build dispatch must dispatch again; TagExists tells not to create it).
function Get-PendingReleaseTags {
    param([string]$Root, [string]$BaseRef)
    $head = "$(Invoke-Git $Root rev-parse HEAD)".Trim()
    $pending = @()
    foreach ($component in Get-ReleaseComponents) {
        $now = Get-ComponentVersionAt -Root $Root -Component $component -Ref 'HEAD'
        $before = Get-ComponentVersionAt -Root $Root -Component $component -Ref $BaseRef
        if ($now -eq $before) { continue }
        $tag = (Get-TagPrefix $component) + $now
        $exists = @(Invoke-Git $Root tag --list $tag | Where-Object { $_ }).Count -gt 0
        if ($exists -and "$(Invoke-Git $Root rev-list -n 1 $tag)".Trim() -ne $head) { continue }
        $pending += [pscustomobject]@{ Component = $component; Version = $now; Tag = $tag; TagExists = $exists }
    }
    return $pending
}

# ---------------------------------------------------------------- host deploy
#
# Le depot est public : l'hote SSH et l'URL publique ne sont pas versionnes.
# `deploy-server` les lit dans l'environnement (LIVECHAT_SSH_HOST,
# LIVECHAT_PUBLIC_URL) et refuse de tourner s'ils manquent ; `plan`, `bump` et
# `check` n'en ont pas besoin. LIVECHAT_SSH_EXE et LIVECHAT_IMAGE_NAME sont
# facultatifs (utiles pour un fork ou un autre emplacement de ssh.exe).

$script:SshExe = if ($env:LIVECHAT_SSH_EXE) { $env:LIVECHAT_SSH_EXE } else { 'C:/Windows/System32/OpenSSH/ssh.exe' }
$script:SshHost = $env:LIVECHAT_SSH_HOST
$script:PublicUrl = $env:LIVECHAT_PUBLIC_URL
$script:ImageName = if ($env:LIVECHAT_IMAGE_NAME) { $env:LIVECHAT_IMAGE_NAME } else { 'ghcr.io/quentingimenez/livechat-server' }
# Charge les variables de deploiement depuis `.env` a la racine du depot (fichier
# non versionne, ignore par .gitignore). Format KEY=VALUE, commentaires `#`,
# guillemets optionnels. Les variables deja presentes dans l'environnement
# gagnent, pour permettre une surcharge ponctuelle dans un shell.
function Import-DotEnv {
    param([string]$Root)
    if (-not $Root) { throw 'missing repository root for .env' }
    $path = Join-Path $Root '.env'
    if (-not (Test-Path -LiteralPath $path)) { return }
    foreach ($line in Get-Content -LiteralPath $path) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith('#')) { continue }
        $m = [regex]::Match($trimmed, '^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$')
        if (-not $m.Success) { continue }
        $name = $m.Groups[1].Value
        $value = $m.Groups[2].Value.Trim()
        if ($value.Length -ge 2) {
            $first = $value[0]
            $last = $value[$value.Length - 1]
            if (($first -eq '"' -and $last -eq '"') -or ($first -eq "'" -and $last -eq "'")) {
                $value = $value.Substring(1, $value.Length - 2)
            }
        }
        if (-not [Environment]::GetEnvironmentVariable($name, 'Process')) {
            [Environment]::SetEnvironmentVariable($name, $value, 'Process')
        }
    }
}

# Refuse un deploiement sans hote ni URL publique, avec un message qui nomme
# les variables d'environnement attendues.
function Assert-DeploySettings {
    param(
        [string]$SshHost = $script:SshHost,
        [string]$PublicUrl = $script:PublicUrl
    )
    $missing = @(
        if (-not $SshHost) { 'LIVECHAT_SSH_HOST' }
        if (-not $PublicUrl) { 'LIVECHAT_PUBLIC_URL' }
    )
    if ($missing.Count -gt 0) {
        throw "missing environment variable(s) for deploy-server: $($missing -join ', ')"
    }
}

# Where the host keeps the files of the server. The repository is public and
# never holds these paths: each one comes from an environment variable, set in
# `.env` or read from the GitHub variables of the repository
# (Import-GitHubVariables), which only its collaborators can read.
$script:HostPathVariables = [ordered]@{
    Template = 'LIVECHAT_HOST_TEMPLATE'   # file that describes the container, with its <Repository> image
    Data     = 'LIVECHAT_HOST_DATA'       # directory of the database
    Backups  = 'LIVECHAT_HOST_BACKUPS'    # directory that receives one backup per deploy
    Update   = 'LIVECHAT_HOST_UPDATE'     # command that recreates a container from its template
}

function Get-HostPathVariableNames {
    return [string[]]@($script:HostPathVariables.Values)
}

# The host paths, read from the environment at each call. Throws when one is
# missing, or is not a plain absolute path: the values are written into a bash
# script that runs as root on the host. An invalid value is never repeated.
function Get-HostPaths {
    $paths = @{}
    $missing = @()
    $invalid = @()
    foreach ($key in $script:HostPathVariables.Keys) {
        $name = $script:HostPathVariables[$key]
        $value = [Environment]::GetEnvironmentVariable($name, 'Process')
        if (-not $value) {
            $missing += $name
        } elseif ($value -cnotmatch '\A(/[A-Za-z0-9._-]+)+\z' -or $value -match '(^|/)\.\.?(/|$)') {
            $invalid += $name
        } else {
            $paths[$key] = $value
        }
    }
    if ($missing.Count -gt 0) {
        throw "missing host path(s) for deploy-server: $($missing -join ', ') (set them in .env or in the GitHub variables of the repository)"
    }
    if ($invalid.Count -gt 0) {
        throw "invalid host path(s): $($invalid -join ', ') (expected an absolute path made of letters, digits, '.', '_', '-' and '/')"
    }
    return $paths
}

# Reads from the GitHub variables of the repository the host paths the
# environment does not have yet (`.env` and the shell win). A variable GitHub
# does not have, or a `gh` that cannot answer, leaves the path missing:
# Get-HostPaths then names it.
function Import-GitHubVariables {
    param([string]$Root, [scriptblock]$Fetch)
    if (-not $Fetch) {
        $Fetch = {
            param($name)
            $out = & gh variable get $name 2>$null
            if ($LASTEXITCODE -ne 0) { throw "gh variable get $name failed" }
            return "$out"
        }
    }
    $names = @(Get-HostPathVariableNames | Where-Object { -not [Environment]::GetEnvironmentVariable($_, 'Process') })
    if ($names.Count -eq 0) { return }
    if ($Root) { Push-Location -LiteralPath $Root }
    $savedPreference = $ErrorActionPreference
    try {
        # Windows PowerShell 5.1 turns the stderr of a native command into an
        # error when the preference is Stop.
        $ErrorActionPreference = 'Continue'
        foreach ($name in $names) {
            $value = $null
            try { $value = & $Fetch $name } catch { $value = $null }
            $value = "$value".Trim()
            if ($value) { [Environment]::SetEnvironmentVariable($name, $value, 'Process') }
        }
    } finally {
        $ErrorActionPreference = $savedPreference
        if ($Root) { Pop-Location }
    }
}

# Bash run on the host (stdin of `ssh ... bash -s`): backup, template
# update, container recreate. On any error the container is started again
# and the rollback commands are printed.
function Get-ServerDeployScript {
    param([string]$Version, [string]$Stamp, [switch]$Canary)
    if (-not (Test-ReleaseVersion $Version)) { throw "invalid version '$Version' (expected X.Y.Z)" }
    if ($Stamp -notmatch '^\d{8}-\d{6}$') { throw "invalid stamp '$Stamp' (expected yyyyMMdd-HHmmss)" }
    $paths = Get-HostPaths
    $lines = @(
        '#!/bin/bash',
        'set -euo pipefail',
        "VERSION='$Version'",
        "IMAGE='$($script:ImageName):$Version'",
        "TEMPLATE='$($paths.Template)'",
        "TEMPLATE_NAME='$(($paths.Template -split '/')[-1])'",
        "DATA='$($paths.Data)'",
        "BACKUP='$($paths.Backups)/before-$Version-$Stamp'",
        "UPDATE='$($paths.Update)'",
        'STOPPED=0',
        'UPDATING=0',
        'PREV_IMAGE="$(sed -n ''s:.*<Repository>\(.*\)</Repository>.*:\1:p'' "$TEMPLATE" | head -n 1)"',
        'on_error() {',
        '  echo "DEPLOY FAILED (line $1)" >&2',
        '  if [ "$UPDATING" = 1 ] && [ -f "$BACKUP/$TEMPLATE_NAME" ]; then',
        '    cp "$BACKUP/$TEMPLATE_NAME" "$TEMPLATE"',
        '    "$UPDATE" LiveChat >/dev/null 2>&1 || true',
        '  fi',
        '  if [ "$STOPPED" = 1 ]; then docker start LiveChat >/dev/null 2>&1 || true; fi',
        '  echo "previous image: $PREV_IMAGE; container: $(docker ps -a --filter name=^LiveChat$ --format ''{{.Status}}'' 2>/dev/null)" >&2',
        '  echo "ROLLBACK (if needed): cp $BACKUP/$TEMPLATE_NAME $TEMPLATE; $UPDATE LiveChat; docker start LiveChat  (database backup in $BACKUP)" >&2',
        '}',
        'trap ''on_error $LINENO'' ERR',
        '[ -n "$PREV_IMAGE" ]',
        'echo "previous image: $PREV_IMAGE"',
        'docker pull "$IMAGE"',
        'docker stop -t 20 LiveChat',
        'STOPPED=1',
        'mkdir -p "$BACKUP"',
        'cp -a "$DATA"/livechat.sqlite* "$TEMPLATE" "$BACKUP"/',
        'for f in "$DATA"/livechat.sqlite* "$TEMPLATE"; do cmp "$f" "$BACKUP/$(basename "$f")"; done',
        'sed -i "s|<Repository>.*</Repository>|<Repository>$IMAGE</Repository>|" "$TEMPLATE"',
        'grep -q "<Repository>$IMAGE</Repository>" "$TEMPLATE"',
        'UPDATING=1',
        '"$UPDATE" LiveChat',
        'docker start LiveChat',
        'STOPPED=0',
        'UPDATING=0',
        'echo "DEPLOYED $VERSION BACKUP $BACKUP PREVIOUS $PREV_IMAGE"',
        # PowerShell appends a CRLF after piped text: exit before bash reads it.
        'exit 0'
    )
    if ($Canary) {
        # Canary gate: boot the new image as LiveChat-canary on a copy of the
        # backup, on the test bot env file, health-check it on 127.0.0.1:3001,
        # and only then let the deploy touch the template. The env file is
        # created once by the user on the host, never by this script
        # (.claude/skills/release/SKILL.md).
        $canaryVars = [string[]]@(
            "CANARY_DIR='$($paths.Data)-canary'",
            "CANARY_ENV='$($paths.Data)-canary.env'",
            'CANARY=0'
        )
        $envGate = [string[]]@(
            'if [ -f "$CANARY_ENV" ]; then',
            '  :',
            'else',
            '  echo "canary env file $CANARY_ENV missing - see the release skill" >&2',
            '  exit 1',
            'fi'
        )
        $canaryCleanup = [string[]]@(
            '  if [ "$CANARY" = 1 ]; then',
            '    echo "CANARY FAILED" >&2',
            '    docker rm -f LiveChat-canary >/dev/null 2>&1 || true',
            '  fi'
        )
        $canaryGate = [string[]]@(
            'docker rm -f LiveChat-canary >/dev/null 2>&1 || true',
            'rm -rf "$CANARY_DIR"',
            'mkdir -p "$CANARY_DIR/media"',
            'cp -a "$BACKUP"/livechat.sqlite* "$CANARY_DIR"/',
            'chown -R 10001:10001 "$CANARY_DIR"',
            'CANARY=1',
            'docker run -d --name LiveChat-canary -p 127.0.0.1:3001:3000 -v "$CANARY_DIR":/app/data --env-file "$CANARY_ENV" -e API_URL=http://127.0.0.1:3001 "$IMAGE"',
            'body=""',
            'canary_ok=0',
            'for i in $(seq 1 45); do',
            '  body="$(curl -fsS --max-time 5 http://127.0.0.1:3001/health 2>/dev/null || true)"',
            '  if echo "$body" | grep -q "\"version\":\"$VERSION\"" && echo "$body" | grep -q ''"db":"ok"'' && echo "$body" | grep -q ''"discord":"ok"''; then',
            '    canary_ok=1',
            '    break',
            '  fi',
            '  sleep 2',
            'done',
            'if [ "$canary_ok" != 1 ]; then',
            '  echo "canary health check failed" >&2',
            '  false',
            'fi',
            'if [ "$(docker logs LiveChat-canary 2>&1 | grep -c ''Discord pr'')" -lt 1 ]; then',
            '  echo "canary did not log in to discord" >&2',
            '  false',
            'fi',
            'docker rm -f LiveChat-canary >/dev/null 2>&1 || true',
            'CANARY=0',
            'echo "CANARY OK $VERSION"'
        )
        $varsAdded = $false
        $withCanary = New-Object System.Collections.Generic.List[string]
        foreach ($line in $lines) {
            if ($line -ceq 'sed -i "s|<Repository>.*</Repository>|<Repository>$IMAGE</Repository>|" "$TEMPLATE"') { $withCanary.AddRange($canaryGate) }
            $withCanary.Add($line)
            if (-not $varsAdded -and $line -ceq 'UPDATING=0') {
                $varsAdded = $true
                $withCanary.AddRange($canaryVars)
            } elseif ($line -ceq '[ -n "$PREV_IMAGE" ]') {
                $withCanary.AddRange($envGate)
            } elseif ($line -ceq '  echo "DEPLOY FAILED (line $1)" >&2') {
                $withCanary.AddRange($canaryCleanup)
            }
        }
        $lines = $withCanary.ToArray()
    }
    return ($lines -join "`n") + "`n"
}

# Checks run on the host once /health reports the new version: the Discord
# bot logged in, and /admin/ is refused for a non-allowed source address.
# ASCII only: `Discord pr` matches the "Discord pret" line without
# depending on the host locale.
# Checks run on the host after the container restart. The /admin/ probe goes
# through the host's local TLS proxy (port 4433) with the public host name, so
# it reaches the app without depending on NAT hairpin. The host name comes from
# the public URL (LIVECHAT_PUBLIC_URL), never from a placeholder.
function Get-ServerCheckScript {
    param([string]$PublicUrl = $script:PublicUrl)
    if (-not $PublicUrl) { throw 'LIVECHAT_PUBLIC_URL is required for the admin check' }
    $publicHost = ([Uri]$PublicUrl).Host
    if (-not $publicHost) { throw "invalid public URL '$PublicUrl' (expected https://host)" }
    return (@(
            'set -u',
            'echo "discord_ready=$(docker logs --since 15m LiveChat 2>&1 | grep -c ''Discord pr'' || true)"',
            "echo `"admin_status=`$(curl -sk -o /dev/null -w '%{http_code}' --resolve ${publicHost}:4433:127.0.0.1 https://${publicHost}:4433/admin/ || true)`"",
            'exit 0'
        ) -join "`n") + "`n"
}

# An image reference (repository[:tag][@digest]): only these characters are
# accepted, so it travels through the `ssh ... bash -s` pipe without escaping
# or injection.
function Test-ImageReference {
    param([string]$Reference)
    if (-not $Reference) { return $false }
    return [bool]($Reference -match '^[A-Za-z0-9._\-/:@]+$')
}

# Image to remove once the deployment is verified: the previous one, when it
# comes from the same repository, differs from the deployed image and is still
# a valid reference. An image from another repository (fork, local build) is
# kept: it is not necessarily re-downloadable from a registry.
function Select-ImageToPrune {
    param([string]$Previous, [string]$Image, [string]$ImageName = $script:ImageName)
    if (-not $Previous) { return $null }
    if ($Previous -eq $Image) { return $null }
    if (-not (Test-ImageReference $Image)) { return $null }
    if ($Previous -notmatch ('^' + [regex]::Escape($ImageName) + ':')) { return $null }
    if (-not (Test-ImageReference $Previous)) { return $null }
    return $Previous
}

# Bash run on the host after the new container passed the health and admin
# checks: remove the image the template carried before, so a host does not
# keep one image per release. Only the size is read from `docker image
# inspect` (never Config.Env). A missing or still referenced image leaves the
# deployment successful: the script reports it and exits 0.
function Get-ServerPruneScript {
    param([string]$Previous, [string]$Image)
    if (-not (Test-ImageReference $Previous)) { throw "invalid image reference '$Previous'" }
    if (-not (Test-ImageReference $Image)) { throw "invalid image reference '$Image'" }
    return (@(
            'set -u',
            "PREV='$Previous'",
            "KEEP='$Image'",
            'if [ "$PREV" = "$KEEP" ]; then',
            '  echo "PRUNE skipped (previous image is the deployed one)"',
            '  exit 0',
            'fi',
            'if ! docker image inspect "$PREV" >/dev/null 2>&1; then',
            '  echo "PRUNE absent $PREV"',
            '  exit 0',
            'fi',
            'SIZE="$(docker image inspect --format ''{{.Size}}'' "$PREV" 2>/dev/null || echo 0)"',
            'if docker image rm "$PREV" >/dev/null 2>&1; then',
            '  echo "PRUNE removed $PREV $SIZE"',
            'else',
            '  echo "PRUNE failed $PREV"',
            'fi',
            'exit 0'
        ) -join "`n") + "`n"
}

# Commands that put the previous image and database back, printed when a
# deploy fails after the host script succeeded (new image unhealthy).
function Get-ServerRollbackCommand {
    param([string]$Backup)
    $paths = Get-HostPaths
    $name = ($paths.Template -split '/')[-1]
    return "docker stop -t 20 LiveChat; cp $Backup/$name $($paths.Template); " +
        "cp -a $Backup/livechat.sqlite* $($paths.Data)/; $($paths.Update) LiveChat; docker start LiveChat"
}

# Backup dir and previous image from the host script's `DEPLOYED ...` line.
function Get-DeployResult {
    param([string[]]$Lines)
    foreach ($line in $Lines) {
        $m = [regex]::Match($line, '^\s*DEPLOYED (\S+) BACKUP (\S+) PREVIOUS (\S+)\s*$')
        if ($m.Success) { return [pscustomobject]@{ Version = $m.Groups[1].Value; Backup = $m.Groups[2].Value; Previous = $m.Groups[3].Value } }
    }
    throw 'no DEPLOYED line in the host output'
}

function Invoke-RemoteBash {
    param([string]$Script)
    # Windows PowerShell 5.1 writes piped text with the console input encoding:
    # when it is UTF-8 it carries a BOM, which breaks the script's first line.
    $savedInput = [Console]::InputEncoding
    $savedOutput = $OutputEncoding
    try {
        [Console]::InputEncoding = $script:Utf8NoBom
        $OutputEncoding = $script:Utf8NoBom
        $out = $Script | & $script:SshExe -o BatchMode=yes $script:SshHost 'bash -s' 2>&1
        $code = $LASTEXITCODE
    } finally {
        [Console]::InputEncoding = $savedInput
        $OutputEncoding = $savedOutput
    }
    $text = @($out | ForEach-Object { "$_" })
    $text | ForEach-Object { Write-Host "  [host] $_" }
    if ($code -ne 0) { throw "remote script failed (exit $code)" }
    return $text
}

function Wait-ServerHealth {
    param([string]$Version, [int]$TimeoutSec = 120)
    # The public proxy requires TLS 1.3, which Windows PowerShell 5.1 leaves off.
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]'Tls12, Tls13'
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $last = 'no answer'
    while ((Get-Date) -lt $deadline) {
        try {
            $h = Invoke-RestMethod -Uri "$($script:PublicUrl)/health" -TimeoutSec 10
            $last = "version=$($h.version) db=$($h.db) discord=$($h.discord)"
            if ($h.version -eq $Version -and $h.db -eq 'ok' -and $h.discord -eq 'ok') { return $h }
        } catch {
            $last = $_.Exception.Message
        }
        Start-Sleep -Seconds 5
    }
    throw "/health did not report $Version with db and discord ok within $TimeoutSec s (last: $last)"
}

# Deploys server image Version on the host, then checks /health, the
# Discord login and the /admin/ restriction. Throws on the first failure.
function Invoke-ServerDeploy {
    param([string]$Version, [switch]$Canary)
    # L'environnement est relu ici : un shell qui vient de definir les variables
    # n'a pas besoin de reimporter le module.
    if ($env:LIVECHAT_SSH_HOST) { $script:SshHost = $env:LIVECHAT_SSH_HOST }
    if ($env:LIVECHAT_PUBLIC_URL) { $script:PublicUrl = $env:LIVECHAT_PUBLIC_URL }
    if ($env:LIVECHAT_IMAGE_NAME) { $script:ImageName = $env:LIVECHAT_IMAGE_NAME }
    Assert-DeploySettings
    # Before anything reaches the host: a missing or unsafe path stops here.
    [void](Get-HostPaths)
    $stamp =(Get-Date).ToString('yyyyMMdd-HHmmss')
    $script = Get-ServerDeployScript -Version $Version -Stamp $stamp -Canary:$Canary
    Write-Host "Deploying $($script:ImageName):$Version on $($script:SshHost)"
    $result = Get-DeployResult -Lines (Invoke-RemoteBash $script)
    try {
        $h = Wait-ServerHealth -Version $Version
        Write-Host "health: version=$($h.version) protocol=$($h.protocolVersion) db=$($h.db) discord=$($h.discord)"
        $checks = Invoke-RemoteBash (Get-ServerCheckScript)
        $ready = [int](($checks | Where-Object { $_ -like 'discord_ready=*' }) -replace '^discord_ready=', '')
        $admin = (($checks | Where-Object { $_ -like 'admin_status=*' }) -replace '^admin_status=', '')
        if ($ready -lt 1) { throw "no 'Discord pret' line in the container logs" }
        if ($admin -ne '403') { throw "/admin/ from a non-allowed address returned $admin instead of 403" }
    } catch {
        Write-Host "DEPLOY CHECK FAILED: $($_.Exception.Message)"
        Write-Host "Previous image: $($result.Previous); backup: $($result.Backup)"
        Write-Host "ROLLBACK (on the host): $(Get-ServerRollbackCommand -Backup $result.Backup)"
        throw
    }
    $image = "$($script:ImageName):$Version"
    $prune = Select-ImageToPrune -Previous $result.Previous -Image $image
    if ($prune) {
        # Le conteneur tourne sur la nouvelle image et ses verifications sont
        # passees : l'ancienne ne sert plus qu'a remplir les disques de l'hote.
        try {
            $lines = Invoke-RemoteBash (Get-ServerPruneScript -Previous $prune -Image $image)
            $removed = @($lines | Where-Object { $_ -like 'PRUNE removed *' })
            if ($removed.Count -gt 0) {
                $size = ($removed[0] -split ' ')[-1]
                $megabytes = [math]::Round([double]$size / 1MB, 1)
                Write-Host "Previous image removed: $prune ($megabytes MB)."
            } else {
                Write-Host "Previous image kept: $prune (gone or still referenced); remove it with: docker image rm $prune"
            }
        } catch {
            Write-Host "WARNING: previous image $prune not removed ($($_.Exception.Message)); remove it with: docker image rm $prune"
        }
    } elseif ($result.Previous) {
        Write-Host "Previous image kept: $($result.Previous) (not a $($script:ImageName) image)."
    }
    Write-Host "Server $Version deployed and checked (backup $($result.Backup))."
}

# Off-site copy of the snapshots and media (deploy/backup/offsite.sh). The
# rclone configuration holds the credentials of the remote: it is created once
# by the user on the host (mode 600) and only its path travels, like the host
# paths. Neither value is ever in the repository.
$script:OffsiteVariables = [ordered]@{
    RcloneConfig = 'LIVECHAT_HOST_RCLONE_CONFIG'   # rclone.conf on the host
    Remote       = 'LIVECHAT_RCLONE_REMOTE'        # name of the remote in that file
}
$script:OffsiteHeredoc = 'LIVECHAT_OFFSITE_EOF'

# The off-site settings, read from the environment at each call. Throws when one
# is missing or could change the root script it is written into.
function Get-OffsiteSettings {
    $missing = @()
    $invalid = @()
    $settings = @{}
    foreach ($key in $script:OffsiteVariables.Keys) {
        $name = $script:OffsiteVariables[$key]
        $value = [Environment]::GetEnvironmentVariable($name, 'Process')
        if (-not $value) {
            $missing += $name
            continue
        }
        $valid = if ($key -eq 'Remote') {
            $value -cmatch '\A[A-Za-z0-9_-]+\z'
        } else {
            $value -cmatch '\A(/[A-Za-z0-9._-]+)+\z' -and $value -notmatch '(^|/)\.\.?(/|$)'
        }
        if ($valid) { $settings[$key] = $value } else { $invalid += $name }
    }
    if ($missing.Count -gt 0) {
        throw "missing setting(s) for install-backup: $($missing -join ', ') (set them in .env)"
    }
    if ($invalid.Count -gt 0) {
        throw "invalid setting(s): $($invalid -join ', ') (an absolute path of letters, digits, '.', '_', '-' and '/'; a remote name of letters, digits, '_' and '-')"
    }
    return $settings
}

# Arguments of offsite.sh for this host, without the optional --drill.
function Get-OffsiteArguments {
    $paths = Get-HostPaths
    $settings = Get-OffsiteSettings
    return [ordered]@{
        Script       = "$($paths.Backups)/offsite.sh"
        Data         = $paths.Data
        RcloneConfig = $settings.RcloneConfig
        Remote       = $settings.Remote
    }
}

# Line to give to the host scheduler (every 6 hours).
function Get-OffsiteScheduleCommand {
    $a = Get-OffsiteArguments
    return "$($a.Script) --data $($a.Data) --rclone-config $($a.RcloneConfig) --remote $($a.Remote)"
}

# Bash run on the host (stdin of `ssh ... bash -s`): writes offsite.sh beside the
# deploy backups through a quoted heredoc (no expansion of its text), then runs
# it once with a restore drill.
function Get-OffsiteInstallScript {
    param([Parameter(Mandatory = $true)][string]$ScriptText)
    if ($ScriptText -match "(?m)^$($script:OffsiteHeredoc)\s*$") {
        throw "the script contains a line $($script:OffsiteHeredoc), which would end the heredoc early"
    }
    $a = Get-OffsiteArguments
    $paths = Get-HostPaths
    $text = $ScriptText.Replace("`r`n", "`n")
    if (-not $text.EndsWith("`n")) { $text += "`n" }
    $lines = @(
        '#!/bin/bash',
        'set -euo pipefail',
        "BACKUPS='$($paths.Backups)'",
        'mkdir -p "$BACKUPS"',
        "cat > `"`$BACKUPS/offsite.sh.new`" <<'$($script:OffsiteHeredoc)'",
        ($text + $script:OffsiteHeredoc),
        'chmod 700 "$BACKUPS/offsite.sh.new"',
        'mv "$BACKUPS/offsite.sh.new" "$BACKUPS/offsite.sh"',
        "`"`$BACKUPS/offsite.sh`" --data '$($a.Data)' --rclone-config '$($a.RcloneConfig)' --remote '$($a.Remote)' --drill",
        'echo "OFFSITE INSTALLED"',
        # PowerShell appends a CRLF after piped text: exit before bash reads it.
        'exit 0'
    )
    return ($lines -join "`n") + "`n"
}

# Installs deploy/backup/offsite.sh on the host and runs it once with a drill.
function Invoke-OffsiteInstall {
    param([Parameter(Mandatory = $true)][string]$Root)
    if ($env:LIVECHAT_SSH_HOST) { $script:SshHost = $env:LIVECHAT_SSH_HOST }
    if ($env:LIVECHAT_PUBLIC_URL) { $script:PublicUrl = $env:LIVECHAT_PUBLIC_URL }
    Assert-DeploySettings
    $text = [IO.File]::ReadAllText((Join-Path $Root 'deploy/backup/offsite.sh'))
    $script = Get-OffsiteInstallScript -ScriptText $text
    Write-Host "Installing the off-site backup on $($script:SshHost)"
    $lines = Invoke-RemoteBash $script
    if (-not ($lines | Where-Object { $_ -eq 'OFFSITE INSTALLED' })) { throw 'no OFFSITE INSTALLED line in the host output' }
    Write-Host 'Off-site copy and restore drill passed. Schedule this command every 6 hours on the host:'
    Write-Host "  $(Get-OffsiteScheduleCommand)"
}

Export-ModuleMember -Function Get-ReleaseComponents, Get-ComponentVersionSources, Get-ComponentVersion,
    Get-ServerWorkspaceMembers, Get-VersionLocations, Test-VersionConsistency, Test-ReleaseVersion,
    Compare-SemVer, Get-LastReleaseTag, Get-TagPrefix, Set-ComponentVersion,
    Get-ComponentChanges, Get-PendingReleaseTags, Get-ServerDeployScript, Get-ServerCheckScript,
    Get-ServerRollbackCommand, Get-ServerPruneScript, Select-ImageToPrune, Get-DeployResult,
    Assert-DeploySettings, Import-DotEnv, Invoke-ServerDeploy, Get-HostPaths, Get-HostPathVariableNames,
    Import-GitHubVariables, Get-OffsiteSettings, Get-OffsiteScheduleCommand, Get-OffsiteInstallScript,
    Invoke-OffsiteInstall
