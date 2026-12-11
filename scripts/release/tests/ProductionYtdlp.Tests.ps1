# Guards for the yt-dlp of CI.
#
# Protected here:
# - media-ffmpeg and the nightly `ignored` job install yt-dlp with
#   scripts/ci/install-production-ytdlp.sh, at the version and SHA-256 pinned in
#   deploy/server.Dockerfile, never the yt-dlp of the distribution: the merge of
#   yt-dlp is tested with the one production runs;
# - the Dockerfile pins both values once, in the form the script reads.
# The script itself is tested by scripts/ci/tests/install-production-ytdlp.test.mjs,
# which reads nothing outside scripts/ci (CiGateView.Tests.ps1); these checks
# read the real files.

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
