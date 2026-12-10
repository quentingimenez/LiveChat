# Guards for the yt-dlp of CI and for what ci-gate can test.
#
# Protected here:
# - media-ffmpeg and the nightly `ignored` job install yt-dlp with
#   scripts/ci/install-production-ytdlp.sh, at the version and SHA-256 pinned in
#   deploy/server.Dockerfile, never the yt-dlp of the distribution: the merge of
#   yt-dlp is tested with the one production runs;
# - the Dockerfile pins both values once, in the form the script reads;
# - ci-gate runs scripts/ci/tests from a checkout of the base branch reduced to
#   the root and scripts/ci: release-check runs the same tests from such a
#   checkout of the head, so that a test reading another file fails in its own
#   pull request, not in every pull request after its merge.
# The script itself is tested by scripts/ci/tests/install-production-ytdlp.test.mjs,
# which reads nothing outside scripts/ci; these checks read the real files.

function Get-WorkflowText {
    param([string]$Name)
    return Get-Content -Raw (Join-Path $script:RepoRoot ".github/workflows/$Name")
}

# The block of a step, from its `- name:` line to the next step.
function Get-StepBlock {
    param([string]$Workflow, [string]$Name)
    $pattern = "(?ms)^      - name: $([regex]::Escape($Name))[ \t]*\r?\n(.*?)(?=^      - name:|\z)"
    return [regex]::Match($Workflow, $pattern).Groups[1].Value
}

$script:YtdlpStep = 'run: bash scripts/ci/install-production-ytdlp.sh "$RUNNER_TEMP/yt-dlp"'

Test-Case 'the Dockerfile pins the yt-dlp version and SHA-256 once, as the CI script reads them' {
    $dockerfile = Get-Content -Raw (Join-Path $script:RepoRoot 'deploy/server.Dockerfile')
    $version = [regex]::Matches($dockerfile, '(?m)^ARG YTDLP_VERSION=(.*?)\r?$')
    $sha256 = [regex]::Matches($dockerfile, '(?m)^ARG YTDLP_SHA256=(.*?)\r?$')
    Assert-Equal 1 $version.Count 'deploy/server.Dockerfile must pin ARG YTDLP_VERSION once'
    Assert-Equal 1 $sha256.Count 'deploy/server.Dockerfile must pin ARG YTDLP_SHA256 once'
    Assert-True ($version[0].Groups[1].Value -cmatch '^\d{4}\.\d{2}\.\d{2}(\.\d+)?$') "YTDLP_VERSION is not a yt-dlp release: $($version[0].Groups[1].Value)"
    Assert-True ($sha256[0].Groups[1].Value -cmatch '^[0-9a-f]{64}$') "YTDLP_SHA256 is not a lowercase SHA-256: $($sha256[0].Groups[1].Value)"
}

Test-Case 'media-ffmpeg and the nightly install the yt-dlp of production, never the one of apt' {
    $nightly = Get-WorkflowText 'verification-nightly.yml'
    $ignored = [regex]::Match($nightly, '(?ms)^  ignored:[ \t]*\r?\n(.*?)(?=^  [A-Za-z_][A-Za-z0-9_-]*:[ \t]*(?:#.*)?\r?$|\z)').Groups[1].Value
    Assert-True ($ignored.Length -gt 0) 'the ignored job is missing from verification-nightly.yml'
    $jobs = @(
        @{ Name = 'media-ffmpeg.yml'; Text = (Get-WorkflowText 'media-ffmpeg.yml') },
        @{ Name = 'verification-nightly.yml, job ignored'; Text = $ignored }
    )
    foreach ($job in $jobs) {
        $step = Get-StepBlock $job.Text "Install production's yt-dlp"
        Assert-True ($step.Contains($script:YtdlpStep)) "$($job.Name) must install yt-dlp with scripts/ci/install-production-ytdlp.sh"
    }
    foreach ($name in @('media-ffmpeg.yml', 'verification-nightly.yml')) {
        foreach ($line in ((Get-WorkflowText $name) -split "\r?\n" | Where-Object { $_ -match 'apt-get install' })) {
            Assert-True ($line -notmatch '\byt-dlp\b') "${name} installs the yt-dlp of the distribution: $($line.Trim())"
        }
    }
}

Test-Case 'release-check runs the CI script tests from the checkout ci-gate makes' {
    $gate = Get-StepBlock (Get-WorkflowText 'ci-gate.yml') 'Checkout gate scripts (base)'
    Assert-True ($gate -match '(?m)^\s+sparse-checkout: scripts/ci\r?$') 'ci-gate no longer checks out scripts/ci alone: update the reduced checkout of release-check with it'
    Assert-True ($gate -notmatch 'sparse-checkout-cone-mode') 'ci-gate left the cone mode: update the reduced checkout of release-check with it'
    $step = Get-StepBlock (Get-WorkflowText 'release-check.yml') 'Test the CI gate as ci-gate checks it out'
    Assert-True ($step.Length -gt 0) 'release-check must test scripts/ci from a checkout reduced as ci-gate reduces it'
    Assert-True ($step.Contains('git -C "$view" sparse-checkout set --cone scripts/ci')) 'the reduced checkout must keep scripts/ci alone, in cone mode'
    Assert-True ($step.Contains('node --test scripts/ci/tests/*.test.mjs')) 'the reduced checkout must run the tests ci-gate runs'
}
