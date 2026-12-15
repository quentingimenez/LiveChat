# Guards for the commit-msg hook of .husky (commitlint, AGENTS.md).
#
# husky 9 runs .husky/commit-msg through its wrapper .husky/_/commit-msg, but
# the worktrees the Claude app makes point core.hooksPath at .husky itself, so
# git runs the file directly. Git for Windows cannot start a hook that has no
# shebang ("Exec format error"): every commit failed in those worktrees, and
# agents skipped the hook. Git on Linux falls back to sh, so there only the
# shebang test fails on such a hook; on Windows all three do.
#
# Protected here:
# - every hook in .husky starts with a shebang line and has no carriage return;
# - git runs .husky/commit-msg straight from .husky with the message file, and
#   a message commitlint refuses makes the hook fail.

$script:HuskyDir = Join-Path $script:RepoRoot '.husky'

# Runs .husky/commit-msg as git does when core.hooksPath is .husky, with an
# `npx` stand-in first in PATH that logs its arguments and exits with NpxExit.
function Invoke-HuskyCommitMsg {
    param([int]$NpxExit)
    $ErrorActionPreference = 'Continue'
    $dir = Join-Path ([IO.Path]::GetTempPath()) ("lc-hook-test-" + [guid]::NewGuid().ToString('N').Substring(0, 12))
    New-Item -ItemType Directory -Path $dir | Out-Null
    [void]$script:TempDirs.Add($dir)

    $stub = (@'
#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_NPX_LOG"
exit "$FAKE_NPX_EXIT"
'@ -replace "`r", '') + "`n"
    $npx = Join-Path $dir 'npx'
    [IO.File]::WriteAllText($npx, $stub)
    $onWindows = ($PSVersionTable.PSEdition -eq 'Desktop') -or $IsWindows
    if (-not $onWindows) { & chmod +x $npx }

    $message = (Join-Path $dir 'msg') -replace '\\', '/'
    [IO.File]::WriteAllText($message, "fix(hooks): sample message`n")
    $log = (Join-Path $dir 'npx.log') -replace '\\', '/'
    $hooksPath = $script:HuskyDir -replace '\\', '/'

    $saved = @{ PATH = $env:PATH; FAKE_NPX_LOG = $env:FAKE_NPX_LOG; FAKE_NPX_EXIT = $env:FAKE_NPX_EXIT }
    $env:PATH = $dir + [IO.Path]::PathSeparator + $env:PATH
    $env:FAKE_NPX_LOG = $log
    $env:FAKE_NPX_EXIT = "$NpxExit"
    try {
        $output = & git -C $script:RepoRoot -c "core.hooksPath=$hooksPath" hook run commit-msg -- $message 2>&1 |
            ForEach-Object { "$_" }
        $code = $LASTEXITCODE
    } finally {
        foreach ($name in $saved.Keys) {
            if ($null -eq $saved[$name]) { Remove-Item "Env:$name" -ErrorAction SilentlyContinue }
            else { Set-Item "Env:$name" $saved[$name] }
        }
    }
    $logText = if (Test-Path -LiteralPath $log) { (Get-Content -Raw -LiteralPath $log).Trim() } else { '' }
    return [pscustomobject]@{ Code = $code; Output = ($output -join "`n"); Log = $logText; Message = $message }
}

Test-Case 'every hook in .husky starts with a shebang line' {
    $hooks = @(Get-ChildItem -LiteralPath $script:HuskyDir -File)
    Assert-True ($hooks.Count -gt 0) 'no hook found in .husky'
    foreach ($hook in $hooks) {
        $text = [IO.File]::ReadAllText($hook.FullName)
        Assert-True ($text -match '^#![^\r\n]+\n') `
            "$($hook.Name) must start with a shebang line, or Git for Windows cannot start it"
        Assert-True (-not $text.Contains("`r")) `
            "$($hook.Name) must end its lines with LF, or sh reads its interpreter as 'sh\r'"
    }
}

Test-Case 'git runs .husky/commit-msg directly and hands commitlint the message file' {
    $run = Invoke-HuskyCommitMsg -NpxExit 0
    Assert-Equal 0 $run.Code "the hook failed: $($run.Output)"
    Assert-True ($run.Log.EndsWith("commitlint --edit $($run.Message)")) `
        "npx was not asked to check the message file: <$($run.Log)>"
}

Test-Case 'a message commitlint refuses fails the hook run straight from .husky' {
    $run = Invoke-HuskyCommitMsg -NpxExit 1
    Assert-True ($run.Log.Length -gt 0) "the hook did not run: $($run.Output)"
    Assert-True ($run.Code -ne 0) 'the hook passed although commitlint refused the message'
}
