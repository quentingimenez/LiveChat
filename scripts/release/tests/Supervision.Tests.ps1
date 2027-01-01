# Backups (AUD-A5-014): the wiring that the off-site copy relies on, and the
# workflows that GitHub must accept.
#
# - release.ps1 install-backup puts deploy/backup/offsite.sh on the host as it is
#   in the repository, from the paths of the environment, and runs it once with
#   a restore drill;
# - the required job of release-check runs the tests of that script;
# - no workflow holds a run line that YAML refuses.
# Named after CiGateView.Tests.ps1: it uses its workflow helpers (files are
# dot-sourced in name order).

function Use-OffsiteEnvironment {
    param([hashtable]$Values, [scriptblock]$Body)
    $names = @('LIVECHAT_HOST_RCLONE_CONFIG', 'LIVECHAT_RCLONE_REMOTE')
    $saved = @{}
    foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
    try {
        foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $null, 'Process') }
        foreach ($name in $Values.Keys) { [Environment]::SetEnvironmentVariable($name, $Values[$name], 'Process') }
        & $Body
    } finally {
        foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
    }
}

$script:OffsiteExample = @{ LIVECHAT_HOST_RCLONE_CONFIG = '/srv/secrets/rclone.conf'; LIVECHAT_RCLONE_REMOTE = 'cloud' }

Test-Case 'install-backup: the script reaches the host as it is in the repository' {
    Use-OffsiteEnvironment $script:OffsiteExample {
        $text = [IO.File]::ReadAllText((Join-Path $script:RepoRoot 'deploy/backup/offsite.sh')).Replace("`r`n", "`n")
        $s = Get-OffsiteInstallScript -ScriptText $text
        Assert-True ($s.Contains("<<'LIVECHAT_OFFSITE_EOF'`n$text")) 'script copied verbatim through a quoted heredoc'
        Assert-True ($s.Contains("BACKUPS='/srv/backups/livechat'")) 'installed beside the deploy backups'
        Assert-True ($s.Contains('chmod 700 "$BACKUPS/offsite.sh.new"')) 'only root may run or read it'
        Assert-True ($s.Contains('mv "$BACKUPS/offsite.sh.new" "$BACKUPS/offsite.sh"')) 'replaced in one move'
        Assert-True ($s.Contains("""`$BACKUPS/offsite.sh"" --data '/srv/data/livechat' --rclone-config '/srv/secrets/rclone.conf' --remote 'cloud' --drill")) 'first run with a drill'
        Assert-True ($s.IndexOf('mv "$BACKUPS') -lt $s.IndexOf('"$BACKUPS/offsite.sh" --data')) 'run after the install'
        Assert-True ($s.Contains('set -euo pipefail')) 'stops at the first error'
    }
}

Test-Case 'install-backup: the schedule line uses the configured layout' {
    Use-OffsiteEnvironment $script:OffsiteExample {
        Assert-Equal "/srv/backups/livechat/offsite.sh --data /srv/data/livechat --rclone-config /srv/secrets/rclone.conf --remote cloud" (Get-OffsiteScheduleCommand) 'schedule line'
    }
}

Test-Case 'install-backup: missing or unsafe settings are refused and named' {
    Use-OffsiteEnvironment @{} {
        Assert-Throws { Get-OffsiteSettings } 'LIVECHAT_HOST_RCLONE_CONFIG'
        Assert-Throws { Get-OffsiteSettings } 'LIVECHAT_RCLONE_REMOTE'
    }
    foreach ($remote in 'cloud;id', 'cloud:x', "cloud'", 'a b', '$(id)') {
        Use-OffsiteEnvironment @{ LIVECHAT_HOST_RCLONE_CONFIG = '/srv/secrets/rclone.conf'; LIVECHAT_RCLONE_REMOTE = $remote } {
            Assert-Throws { Get-OffsiteSettings } 'LIVECHAT_RCLONE_REMOTE'
        }
    }
    foreach ($path in "/srv/x'; id; '", 'relative/rclone.conf', '/srv/../etc/passwd', '/srv/a b') {
        Use-OffsiteEnvironment @{ LIVECHAT_HOST_RCLONE_CONFIG = $path; LIVECHAT_RCLONE_REMOTE = 'cloud' } {
            Assert-Throws { Get-OffsiteSettings } 'LIVECHAT_HOST_RCLONE_CONFIG'
        }
    }
}

Test-Case 'install-backup: a script that would end the heredoc early is refused' {
    Use-OffsiteEnvironment $script:OffsiteExample {
        Assert-Throws { Get-OffsiteInstallScript -ScriptText "echo hi`nLIVECHAT_OFFSITE_EOF`nrm -rf /`n" } 'LIVECHAT_OFFSITE_EOF'
    }
}

Test-Case 'release-check runs the tests of the off-site script in its required job' {
    $workflow = Get-GateWorkflowText 'release-check.yml'
    $job = [regex]::Match($workflow, '(?ms)^  check:[ \t]*\r?\n(.*?)(?=^  [A-Za-z_][A-Za-z0-9_-]*:[ \t]*\r?$|\z)').Groups[1].Value
    $step = Get-GateStepBlock $job 'Test the off-site backup script'
    Assert-True ($step -match '(?m)^        run: node --test deploy/backup/\*\.test\.mjs[ \t]*\r?$') 'the step must run every test of deploy/backup'
    Assert-True ($step -notmatch '(?m)^\s+(continue-on-error|if):') 'the step must neither continue on error nor be skipped'
}

Test-Case 'no workflow has a plain run line that YAML refuses' {
    # A plain (unquoted, one-line) scalar cannot hold ': ': GitHub then refuses
    # the whole file ("Invalid workflow file") and the workflow never runs. Two
    # nightlies did that once, with a French message.
    $dir = [IO.Path]::Combine($script:RepoRoot, '.github', 'workflows')
    $bad = @()
    foreach ($file in Get-ChildItem -LiteralPath $dir -Filter '*.yml') {
        $lines = Get-Content -LiteralPath $file.FullName -Encoding UTF8
        for ($i = 0; $i -lt $lines.Count; $i++) {
            $match = [regex]::Match($lines[$i], '^\s*(?:- )?run: (.*)$')
            if (-not $match.Success) { continue }
            $value = $match.Groups[1].Value
            if ($value -match '^[|>''"]') { continue }
            if ($value -match ': ') { $bad += "$($file.Name):$($i + 1)" }
        }
    }
    Assert-Equal '' ($bad -join ', ') 'plain run lines that contain ": "'
}
