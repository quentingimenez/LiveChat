# Protects one promise of this public repository: where the production server
# keeps its files is never written here. deploy-server reads those paths from
# the environment (.env, or the GitHub variables of the repository) and refuses
# to run without them. run-tests.ps1 sets an example layout for every test.

function Use-HostPathEnvironment {
    param([hashtable]$Values, [scriptblock]$Body)
    $saved = @{}
    foreach ($name in Get-HostPathVariableNames) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
    try {
        foreach ($name in $Values.Keys) { [Environment]::SetEnvironmentVariable($name, $Values[$name], 'Process') }
        & $Body
    } finally {
        foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
    }
}

Test-Case 'Host paths: the deploy script uses the configured layout' {
    $s = Get-ServerDeployScript -Version '3.6.0' -Stamp '20261117-120000' -Canary
    Assert-True ($s.Contains("TEMPLATE='/srv/containers/livechat.xml'")) 'template'
    Assert-True ($s.Contains("TEMPLATE_NAME='livechat.xml'")) 'template file name, for the backup copy'
    Assert-True ($s.Contains("DATA='/srv/data/livechat'")) 'data'
    Assert-True ($s.Contains("BACKUP='/srv/backups/livechat/before-3.6.0-20261117-120000'")) 'backup'
    Assert-True ($s.Contains("UPDATE='/usr/local/bin/recreate-container'")) 'update command'
    Assert-True ($s.Contains("CANARY_DIR='/srv/data/livechat-canary'")) 'canary data next to the data'
    Assert-True ($s.Contains("CANARY_ENV='/srv/data/livechat-canary.env'")) 'canary env file next to the data'
}

Test-Case 'Host paths: another layout gives another script' {
    Use-HostPathEnvironment @{ LIVECHAT_HOST_DATA = '/opt/lc/data'; LIVECHAT_HOST_BACKUPS = '/opt/lc/backups' } {
        $s = Get-ServerDeployScript -Version '3.6.0' -Stamp '20261117-120000'
        Assert-True ($s.Contains("DATA='/opt/lc/data'")) 'data follows the environment'
        Assert-True ($s.Contains("BACKUP='/opt/lc/backups/before-3.6.0-20261117-120000'")) 'backup follows the environment'
        Assert-True (-not $s.Contains('/srv/data/livechat')) 'nothing left of the other layout'
    }
}

Test-Case 'Host paths: the rollback command uses the configured layout' {
    $r = Get-ServerRollbackCommand -Backup '/srv/backups/livechat/before-3.6.0-20261117-120000'
    Assert-True ($r.Contains('cp /srv/backups/livechat/before-3.6.0-20261117-120000/livechat.xml /srv/containers/livechat.xml')) "template restore: $r"
    Assert-True ($r.Contains('cp -a /srv/backups/livechat/before-3.6.0-20261117-120000/livechat.sqlite* /srv/data/livechat/')) "database restore: $r"
    Assert-True ($r.Contains('/usr/local/bin/recreate-container LiveChat')) "recreate: $r"
}

Test-Case 'Host paths: a missing path stops the deploy and is named' {
    Use-HostPathEnvironment @{ LIVECHAT_HOST_TEMPLATE = ''; LIVECHAT_HOST_UPDATE = '' } {
        Assert-Throws { Get-HostPaths } 'LIVECHAT_HOST_TEMPLATE'
        Assert-Throws { Get-HostPaths } 'LIVECHAT_HOST_UPDATE'
        Assert-Throws { Get-ServerDeployScript -Version '3.6.0' -Stamp '20261117-120000' } 'LIVECHAT_HOST_TEMPLATE'
        Assert-Throws { Get-ServerRollbackCommand -Backup '/srv/backups/livechat/before-3.6.0-20261117-120000' } 'LIVECHAT_HOST_TEMPLATE'
    }
}

Test-Case 'Host paths: a value that could change the root script is refused' {
    # The values end up in a bash script run as root on the host.
    $bad = "/srv/data'; rm -rf /; '", '/srv/da ta', '/srv/data;id', '/srv/$(id)', '/srv/`id`', 'srv/data',
        '/srv/data/', '/srv//data', '/srv/../etc', "/srv/data`nid", '/srv/data|id', '/srv/data&', '/'
    foreach ($value in $bad) {
        Use-HostPathEnvironment @{ LIVECHAT_HOST_DATA = $value } {
            Assert-Throws { Get-HostPaths } 'LIVECHAT_HOST_DATA'
            Assert-Throws { Get-ServerDeployScript -Version '3.6.0' -Stamp '20261117-120000' } 'LIVECHAT_HOST_DATA'
        }
    }
}

Test-Case 'Host paths: an invalid value is not repeated in the error' {
    Use-HostPathEnvironment @{ LIVECHAT_HOST_DATA = '/private/place with space' } {
        $message = ''
        try { Get-HostPaths } catch { $message = $_.Exception.Message }
        Assert-True ($message.Contains('LIVECHAT_HOST_DATA')) 'names the variable'
        Assert-True (-not $message.Contains('private')) 'does not print the value'
    }
}

Test-Case 'GitHub variables fill only the missing host paths' {
    $asked = New-Object System.Collections.ArrayList
    $fetch = {
        param($name)
        [void]$asked.Add($name)
        if ($name -eq 'LIVECHAT_HOST_UPDATE') { throw 'gh: variable not found' }
        "/from/github/$($name.ToLowerInvariant())"
    }.GetNewClosure()
    Use-HostPathEnvironment @{ LIVECHAT_HOST_TEMPLATE = ''; LIVECHAT_HOST_DATA = '/from/env'; LIVECHAT_HOST_BACKUPS = ''; LIVECHAT_HOST_UPDATE = '' } {
        Import-GitHubVariables -Fetch $fetch
        Assert-Equal '/from/github/livechat_host_template' $env:LIVECHAT_HOST_TEMPLATE 'missing value read from GitHub'
        Assert-Equal '/from/github/livechat_host_backups' $env:LIVECHAT_HOST_BACKUPS 'missing value read from GitHub'
        Assert-Equal '/from/env' $env:LIVECHAT_HOST_DATA 'the environment (.env included) wins'
        Assert-True (-not $env:LIVECHAT_HOST_UPDATE) 'a variable GitHub does not have stays missing'
        Assert-True (-not $asked.Contains('LIVECHAT_HOST_DATA')) 'GitHub is not asked for a value already set'
        Assert-Equal 3 $asked.Count 'one question per missing path'
        foreach ($name in $asked) { Assert-True ($name -like 'LIVECHAT_HOST_*') "only host paths are asked, got $name" }
    }
}

Test-Case 'GitHub variables are not asked when every host path is set' {
    $calls = New-Object System.Collections.ArrayList
    Import-GitHubVariables -Fetch { param($name) [void]$calls.Add($name); '/never' }.GetNewClosure()
    Assert-Equal 0 $calls.Count 'no call to GitHub'
}

Test-Case 'deploy-server reads the GitHub variables before it deploys' {
    $text = Get-Content -Raw ([IO.Path]::Combine($script:RepoRoot, 'scripts', 'release.ps1'))
    $branch = [regex]::Match($text, "(?s)'deploy-server' \{(.*?)\n    \}").Groups[1].Value
    $read = $branch.IndexOf('Import-GitHubVariables -Root $root')
    $deploy = $branch.IndexOf('Invoke-ServerDeploy')
    Assert-True ($read -ge 0) 'deploy-server never asks GitHub for the host paths'
    Assert-True ($deploy -gt $read) 'the host paths are read after the deploy started'
    # plan, check and bump run in CI and on forks: they must not need GitHub
    # variables. Only the commands that reach the host read them.
    $readers = @([regex]::Matches($text, "(?s)\n    '([a-z-]+)' \{(?:(?!\n    \}).)*?Import-GitHubVariables") |
        ForEach-Object { $_.Groups[1].Value })
    Assert-Equal 'deploy-server,install-backup' ($readers -join ',') 'only the host commands read the GitHub variables'
    Assert-Equal $readers.Count ([regex]::Matches($text, 'Import-GitHubVariables')).Count 'every read sits in a host command'
}

Test-Case 'No host layout of a real server in the repository' {
    # Words of the file layout of the production host's system. The example
    # layout of the tests (/srv/...) and of .env.example is free of them.
    $pattern = '/mnt/user|/boot/config|dockerMan|emhttp|dynamix|update_container|my-LiveChat'
    $hits = @(& git -C $script:RepoRoot grep -n -I -E $pattern -- . ':!scripts/release/tests/HostPaths.Tests.ps1')
    Assert-Equal 0 $hits.Count "host layout found in tracked files: $($hits -join ' | ')"
}
