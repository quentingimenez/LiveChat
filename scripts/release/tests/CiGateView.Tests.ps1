# Guards for what ci-gate can test.
#
# ci-gate runs scripts/ci/tests from a checkout of the base branch reduced to
# the root and scripts/ci. release-check runs the same tests from such a
# checkout of the head (scripts/release/test-ci-gate-view.sh), so that a test
# reading another file fails in its own pull request, not in every pull request
# after its merge.
#
# Protected here:
# - the script fails on a test that reads outside scripts/ci, passes on one
#   that does not, shows the tests exactly the files ci-gate checks out, and
#   leaves neither its checkout nor a worktree or a config key behind;
# - release-check runs it in its required job, in a step nothing lets pass on a
#   failure;
# - ci-gate still checks out scripts/ci alone, in cone mode.

# The bash that runs the script: on Windows, the one of Git for Windows next to
# git, never the bash of WSL that `bash` may name.
function Get-GateViewBash {
    $onWindows = ($PSVersionTable.PSEdition -eq 'Desktop') -or $IsWindows
    if (-not $onWindows) { return (Get-Command bash -ErrorAction Stop).Source }
    $git = (Get-Command git -ErrorAction Stop).Source
    $root = Split-Path -Parent (Split-Path -Parent $git)
    foreach ($bash in @((Join-Path $root 'bin\bash.exe'), (Join-Path (Split-Path -Parent $root) 'bin\bash.exe'))) {
        if (Test-Path -LiteralPath $bash) { return $bash }
    }
    throw "no bash of Git for Windows next to $git"
}

function Write-GateFixture {
    param([string]$Dir, [string]$File, [string]$Text)
    $target = Join-Path $Dir $File
    $parent = Split-Path -Parent $target
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
    [IO.File]::WriteAllText($target, $Text)
}

# Runs the script in the repository `Dir` with its temporary files in `Temp`,
# then gives TMPDIR back as it was: set to the same value, or unset.
function Invoke-GateView {
    param([string]$Dir, [string]$Temp, [string[]]$Arguments = @())
    $ErrorActionPreference = 'Continue'
    $viewScript = (Join-Path $script:RepoRoot 'scripts/release/test-ci-gate-view.sh') -replace '\\', '/'
    $hadTmpdir = Test-Path Env:TMPDIR
    $tmpdir = $env:TMPDIR
    $env:TMPDIR = $Temp -replace '\\', '/'
    Push-Location $Dir
    try {
        $output = & (Get-GateViewBash) $viewScript @Arguments 2>&1 | ForEach-Object { "$_" }
        return [pscustomobject]@{ Code = $LASTEXITCODE; Output = ($output -join "`n") }
    } finally {
        Pop-Location
        if ($hadTmpdir) { $env:TMPDIR = $tmpdir } else { Remove-Item Env:TMPDIR -ErrorAction SilentlyContinue }
    }
}

function Get-GateWorkflowText {
    param([string]$Name)
    return Get-Content -Raw (Join-Path $script:RepoRoot ".github/workflows/$Name")
}

function Get-GateStepBlock {
    param([string]$Workflow, [string]$Name)
    $pattern = "(?ms)^      - name: $([regex]::Escape($Name))[ \t]*\r?\n(.*?)(?=^      - name:|\z)"
    return [regex]::Match($Workflow, $pattern).Groups[1].Value
}

Test-Case 'the view of ci-gate fails on a test reading outside scripts/ci and leaves nothing behind' {
    $dir = Join-Path ([IO.Path]::GetTempPath()) ("lc-gate-view-" + [guid]::NewGuid().ToString('N').Substring(0, 12))
    $temp = Join-Path $dir 'temp'
    $repo = Join-Path $dir 'repo'
    New-Item -ItemType Directory -Path $temp, $repo | Out-Null
    [void]$script:TempDirs.Add($dir)
    Write-GateFixture $repo 'README.md' "fixture`n"
    Write-GateFixture $repo 'scripts/direct.txt' "in the cone`n"
    Write-GateFixture $repo 'scripts/other/left-out.txt' "out of the cone`n"
    Write-GateFixture $repo 'deploy/server.Dockerfile' "FROM scratch`n"
    Write-GateFixture $repo 'scripts/ci/tests/view.test.mjs' (@(
        "import test from 'node:test';",
        "import assert from 'node:assert/strict';",
        "import { existsSync } from 'node:fs';",
        "test('the files ci-gate checks out, and none other', () => {",
        "  for (const file of ['README.md', 'scripts/direct.txt', 'scripts/ci/tests/view.test.mjs']) {",
        "    assert.ok(existsSync(file), file);",
        "  }",
        "  for (const file of ['deploy', 'scripts/other']) assert.ok(!existsSync(file), file);",
        "});",
        "") -join "`n")
    Invoke-TestGit $repo init -q | Out-Null
    Invoke-TestGit $repo add -A | Out-Null
    Invoke-TestGit $repo commit -q -m sound | Out-Null
    $sound = ([string](Invoke-TestGit $repo rev-parse HEAD)).Trim()
    Write-GateFixture $repo 'scripts/ci/tests/outside.test.mjs' (@(
        "import test from 'node:test';",
        "import { readFileSync } from 'node:fs';",
        "test('reads outside scripts/ci', () => { readFileSync('deploy/server.Dockerfile'); });",
        "") -join "`n")
    Invoke-TestGit $repo add -A | Out-Null
    Invoke-TestGit $repo commit -q -m outside | Out-Null

    $runs = @(
        @{ Name = 'sound commit'; Arguments = @($sound); Fails = $false },
        @{ Name = 'head reading outside scripts/ci'; Arguments = @(); Fails = $true }
    )
    foreach ($run in $runs) {
        $done = Invoke-GateView $repo $temp $run.Arguments
        if ($run.Fails) {
            Assert-True ($done.Code -ne 0) "$($run.Name): the script passed: $($done.Output)"
            Assert-True ($done.Output -match 'ENOENT') "$($run.Name): no ENOENT in $($done.Output)"
        } else {
            Assert-Equal 0 $done.Code "$($run.Name): $($done.Output)"
        }
        $left = @(Get-ChildItem -Force -LiteralPath $temp)
        Assert-Equal 0 $left.Count "$($run.Name): the checkout was left in $temp"
        $worktrees = @(& git -C $repo worktree list --porcelain | Where-Object { $_ -like 'worktree *' })
        Assert-Equal 1 $worktrees.Count "$($run.Name): a worktree was left"
        $config = (& git -C $repo config --local --list) -join "`n"
        Assert-True ($config -notmatch '(?i)worktreeconfig|sparse') "$($run.Name): the config changed: $config"
    }
}

Test-Case 'running the view of ci-gate gives TMPDIR back as it found it' {
    $dir = Join-Path ([IO.Path]::GetTempPath()) ("lc-gate-view-" + [guid]::NewGuid().ToString('N').Substring(0, 12))
    New-Item -ItemType Directory -Path $dir | Out-Null
    [void]$script:TempDirs.Add($dir)
    $hadTmpdir = Test-Path Env:TMPDIR
    $tmpdir = $env:TMPDIR
    try {
        # An unknown commit: the script stops before it checks anything out.
        $env:TMPDIR = 'tmpdir-set-before'
        [void](Invoke-GateView $dir $dir @('no-such-commit'))
        Assert-Equal 'tmpdir-set-before' $env:TMPDIR 'a TMPDIR set before the run must keep its value'
        Remove-Item Env:TMPDIR
        [void](Invoke-GateView $dir $dir @('no-such-commit'))
        Assert-True (-not (Test-Path Env:TMPDIR)) "a TMPDIR unset before the run must stay unset, got <$env:TMPDIR>"
    } finally {
        if ($hadTmpdir) { $env:TMPDIR = $tmpdir } else { Remove-Item Env:TMPDIR -ErrorAction SilentlyContinue }
    }
}

Test-Case 'release-check runs the view of ci-gate in a step that cannot pass on a failure' {
    $workflow = Get-GateWorkflowText 'release-check.yml'
    $job = [regex]::Match($workflow, '(?ms)^  check:[ \t]*\r?\n(.*?)(?=^  [A-Za-z_][A-Za-z0-9_-]*:[ \t]*\r?$|\z)').Groups[1].Value
    Assert-True ($job -match '(?m)^    name: versions & release tooling[ \t]*\r?$') 'the job check of release-check, required on main, is missing'
    $settings = $job.Substring(0, [Math]::Max(0, $job.IndexOf('    steps:')))
    Assert-True ($settings -notmatch '(?m)^\s+(continue-on-error|if):') 'the job of the step must neither continue on error nor be skipped'
    $step = Get-GateStepBlock $job 'Test the CI gate as ci-gate checks it out'
    Assert-True ($step.Length -gt 0) 'the required job must run scripts/ci/tests as ci-gate checks them out'
    Assert-True ($step -match '(?m)^        run: bash scripts/release/test-ci-gate-view\.sh[ \t]*\r?$') 'the step must only run scripts/release/test-ci-gate-view.sh'
    Assert-True ($step -notmatch '\|\|') 'the step must not mask the code of the script'
    Assert-True ($step -notmatch '(?m)^\s+(continue-on-error|if):') 'the step must neither continue on error nor be skipped'
}

Test-Case 'ci-gate still checks out scripts/ci alone, as the view reproduces it' {
    $gate = Get-GateStepBlock (Get-GateWorkflowText 'ci-gate.yml') 'Checkout gate scripts (base)'
    Assert-True ($gate -match '(?m)^\s+sparse-checkout: scripts/ci\r?$') 'ci-gate no longer checks out scripts/ci alone: update scripts/release/test-ci-gate-view.sh with it'
    Assert-True ($gate -notmatch 'sparse-checkout-cone-mode') 'ci-gate left the cone mode: update scripts/release/test-ci-gate-view.sh with it'
}
