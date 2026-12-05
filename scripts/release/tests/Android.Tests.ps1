# The Android app as a released component, and the invariants of its workflow.
#
# Protected here:
# - `android` is a component like the others: one version file, bump, plan,
#   pending tag `android-vX.Y.Z`, and a build workflow that release.yml starts;
# - the signing key is only visible to the signing step, and its password never
#   travels in argv;
# - an Android release never takes the repository "Latest" flag (it belongs to
#   the overlay, whose latest.json the installed overlays read);
# - the file names the installed apps and the board rely on are the ones the
#   workflow publishes.

$script:AndroidWorkflowPath = Join-Path $script:RepoRoot '.github/workflows/android.yml'
$script:AndroidWorkflow = Get-Content -Raw $script:AndroidWorkflowPath
$script:ReleaseWorkflow = Get-Content -Raw (Join-Path $script:RepoRoot '.github/workflows/release.yml')

function Get-AndroidStep {
    param([string]$Name)
    return [regex]::Match($script:AndroidWorkflow, "(?ms)^      - name: $([regex]::Escape($Name))[ \t]*\r?\n(.*?)(?=^      - name:|^      # |^  [A-Za-z_][A-Za-z0-9_-]*:|\z)").Groups[1].Value
}

Test-Case 'android is a released component with its own tag prefix' {
    Assert-True ((Get-ReleaseComponents) -contains 'android') "components: $((Get-ReleaseComponents) -join ', ')"
    Assert-Equal 'android-v' (Get-TagPrefix android) 'tag prefix'
    Assert-Throws { Get-TagPrefix ios } 'expected server, overlay, extension or android'
}

Test-Case 'Bump android rewrites only the version of android/version.json' {
    $repo = New-TestRepo
    $path = Join-Path $repo 'android/version.json'
    $before = [IO.File]::ReadAllText($path)
    $current = Get-ComponentVersion -Root $repo -Component android
    $serverBefore = Get-ComponentVersion -Root $repo -Component server
    $written = @(Set-ComponentVersion -Root $repo -Component android -Version '7.8.9')
    Assert-Equal 1 $written.Count "written: $($written -join ', ')"
    Assert-Equal 'android/version.json' $written[0] 'written file'
    Assert-Equal $before.Replace("`"$current`"", '"7.8.9"') ([IO.File]::ReadAllText($path)) 'only the version changed'
    Assert-Equal '7.8.9' (Get-ComponentVersion -Root $repo -Component android) 'new version'
    Assert-Equal $serverBefore (Get-ComponentVersion -Root $repo -Component server) 'server untouched'
    Assert-Equal 0 @(Test-VersionConsistency -Root $repo).Count 'still consistent'
    Assert-Throws { Set-ComponentVersion -Root $repo -Component android -Version '7.8.9' } 'must be greater than 7.8.9'
}

Test-Case 'Plan lists android changes and nothing else under android' {
    $repo = New-TestRepo
    Invoke-TestGit $repo tag -a 'android-v0.0.1' -m android | Out-Null
    Add-TestCommit $repo 'android/app/src/main/kotlin/A.kt' 'Change the Android app'
    Add-TestCommit $repo 'extension/src/a.ts' 'Change the extension'
    $android = Get-ComponentChanges -Root $repo -Component android
    Assert-Equal 'android-v0.0.1' $android.LastTag 'last tag'
    Assert-Equal 1 @($android.Commits).Count 'android commits'
    Assert-Equal 'Change the Android app' @($android.Commits)[0].Subject 'subject'
    Assert-True (@($android.Files) -contains 'android/app/src/main/kotlin/A.kt') "files: $(@($android.Files) -join ', ')"
    $server = Get-ComponentChanges -Root $repo -Component server
    Assert-True (-not (@($server.Files) | Where-Object { $_ -like 'android/*' })) 'an android change is not a server change'
}

Test-Case 'Pending tag after an android bump' {
    $repo = New-TestRepo
    $base = (Invoke-TestGit $repo rev-parse HEAD | Select-Object -First 1).Trim()
    Set-ComponentVersion -Root $repo -Component android -Version '90.1.2' | Out-Null
    Invoke-TestGit $repo commit -q -am 'Release android 90.1.2' | Out-Null
    $pending = @(Get-PendingReleaseTags -Root $repo -BaseRef $base)
    Assert-Equal 1 $pending.Count 'pending count'
    Assert-Equal 'android' $pending[0].Component 'component'
    Assert-Equal 'android-v90.1.2' $pending[0].Tag 'tag'
}

Test-Case 'release.yml starts a build workflow for every component' {
    foreach ($component in Get-ReleaseComponents) {
        $case = [regex]::Match($script:ReleaseWorkflow, "(?m)^\s+$component\) gh workflow run ([a-z-]+\.yml) --ref `"\`$tag`"")
        Assert-True $case.Success "release.yml has no build for the component '$component': its tag would be pushed and nothing built"
        $workflowPath = Join-Path $script:RepoRoot ".github/workflows/$($case.Groups[1].Value)"
        Assert-True (Test-Path -LiteralPath $workflowPath) "$($case.Groups[1].Value) does not exist"
        Assert-True ((Get-Content -Raw $workflowPath) -match '(?m)^  workflow_dispatch:') "$($case.Groups[1].Value) cannot be started by release.yml (no workflow_dispatch)"
    }
    Assert-True ($script:AndroidWorkflow -match '(?m)^      - "android-v\*"') 'android.yml must build android-v* tags'
}

Test-Case 'Android release job only runs on a tag or a manual run' {
    $release = [regex]::Match($script:AndroidWorkflow, '(?ms)^  release:[ \t]*\r?\n(.*)\z').Groups[1].Value
    Assert-True ($release.Length -gt 0) 'release job not found'
    $jobIf = [regex]::Match($release, '(?ms)^    if:[ \t]*(.*?)(?=^    [A-Za-z_][A-Za-z0-9_-]*:[ \t]|\z)').Groups[1].Value
    Assert-True ($jobIf -match "github\.event_name\s*!=\s*'pull_request'") "the release job must skip pull requests (if: '$($jobIf.Trim())')"
    Assert-True ($jobIf -match "startsWith\(github\.ref, 'refs/tags/android-v'\)") 'the release job must run on android-v tags'
    Assert-True ($jobIf -notmatch "refs/heads/main") 'a push to main must not sign an APK'
    foreach ($publish in @('Create GitHub Release (version tag)', 'Update GitHub Release (android-latest)')) {
        $step = Get-AndroidStep $publish
        Assert-True ($step.Length -gt 0) "step '$publish' not found"
        Assert-True ($step -match "(?m)^        if: startsWith\(github\.ref, 'refs/tags/android-v'\)[ \t]*\r?$") "'$publish' must only run on a version tag: a manual run keeps its APK as an artifact"
    }
}

Test-Case 'Android signing key is scoped to the signing step' {
    $release = [regex]::Match($script:AndroidWorkflow, '(?ms)^  release:[ \t]*\r?\n(.*)\z').Groups[1].Value
    Assert-True ($release -notmatch '(?m)^    env:\s*$') 'the release job must not define a job-level env block'
    Assert-True ($script:AndroidWorkflow -notmatch '(?m)^env:\s*\r?\n(?:  .*\r?\n)*  ANDROID_KEYSTORE') 'the key must not be in the workflow env'
    Assert-Equal 1 ([regex]::Matches($script:AndroidWorkflow, 'secrets\.ANDROID_KEYSTORE_BASE64').Count) 'the keystore secret must be referenced exactly once'
    Assert-Equal 1 ([regex]::Matches($script:AndroidWorkflow, 'secrets\.ANDROID_KEYSTORE_PASSWORD').Count) 'the password secret must be referenced exactly once'
    Assert-Equal 2 ([regex]::Matches($script:AndroidWorkflow, 'secrets\.').Count) 'no other secret in the Android workflow'

    $sign = Get-AndroidStep 'Sign the APK'
    Assert-True ($sign.Length -gt 0) 'signing step not found'
    Assert-True ($sign -match '(?m)^        env:\s*$') 'signing step must define a step-level env block'
    Assert-True ($sign -match '(?m)^          ANDROID_KEYSTORE_BASE64:\s*\$\{\{\s*secrets\.ANDROID_KEYSTORE_BASE64\s*\}\}\s*$') 'keystore mapping'
    Assert-True ($sign -match '(?m)^          ANDROID_KEYSTORE_PASSWORD:\s*\$\{\{\s*secrets\.ANDROID_KEYSTORE_PASSWORD\s*\}\}\s*$') 'password mapping'
    Assert-True ($sign -match 'sh android/scripts/sign-release\.sh') 'signing step must call the signing script'
    Assert-True ($sign -notmatch 'gradlew') 'the signing step must not run a build'

    $build = Get-AndroidStep 'Verify and build the unsigned APK'
    Assert-True ($build -match '\./gradlew --console=plain verify :app:assembleRelease') 'the release is built by the verified build'
    Assert-True ($build -notmatch 'ANDROID_KEYSTORE') 'the build step must not see the signing key'
    Assert-True ($release -match 'persist-credentials:\s*false') 'the release checkout must not persist credentials'
}

Test-Case 'Android signing script keeps the password out of argv and checks the certificate' {
    $script = Get-Content -Raw (Join-Path $script:RepoRoot 'android/scripts/sign-release.sh')
    Assert-True ($script -match '--ks-pass env:ANDROID_KEYSTORE_PASSWORD') 'store password must be read from the environment'
    Assert-True ($script -match '--key-pass env:ANDROID_KEYSTORE_PASSWORD') 'key password must be read from the environment'
    Assert-True ($script -notmatch 'pass:') 'no password in argv (pass:<value>)'
    Assert-True ($script -notmatch '(?m)^\s*set -[a-z]*x') 'the script must not trace its commands'
    Assert-True ($script -match 'apksigner" verify --print-certs') 'the signed APK must be verified'
    Assert-True ($script -match 'release-certificate\.sha256') 'the certificate must be compared with the committed fingerprint'
    Assert-True ($script -match '\[ "\$actual" = "\$expected" \] \|\| fail') 'a wrong certificate must fail the release'
    $gradle = Get-Content -Raw (Join-Path $script:RepoRoot 'android/app/build.gradle.kts')
    Assert-True ($gradle -notmatch 'storePassword|keyPassword|storeFile') 'Gradle must never hold the signing key'
}

Test-Case 'Android releases never take the Latest flag' {
    $uses = [regex]::Matches($script:AndroidWorkflow, 'softprops/action-gh-release@[0-9a-f]{40}').Count
    Assert-Equal 2 $uses 'two pinned release steps (version tag, android-latest)'
    Assert-Equal $uses ([regex]::Matches($script:AndroidWorkflow, '(?m)^          make_latest: false[ \t]*\r?$').Count) 'every release step must set make_latest: false'
    Assert-True ($script:AndroidWorkflow -notmatch 'make_latest:\s*(true|legacy)') 'Latest belongs to the overlay'
}

Test-Case 'Android workflow pins every action and verifies what it downloads' {
    foreach ($use in [regex]::Matches($script:AndroidWorkflow, '(?m)^\s+uses:\s*(\S+)')) {
        Assert-True ($use.Groups[1].Value -match '@[0-9a-f]{40}$') "action not pinned to a commit: $($use.Groups[1].Value)"
    }
    $jar = Join-Path $script:RepoRoot 'android/gradle/wrapper/gradle-wrapper.jar'
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $jar).Hash.ToLowerInvariant()
    Assert-True ($script:AndroidWorkflow -match "(?m)^  GRADLE_WRAPPER_JAR_SHA256: $hash[ \t]*\r?$") "the workflow must pin the checksum of the committed wrapper jar ($hash)"
    # Job bodies: the text between two keys indented by exactly two spaces, after `jobs:`.
    $jobsText = $script:AndroidWorkflow.Substring($script:AndroidWorkflow.IndexOf("`njobs:"))
    $jobs = @([regex]::Split($jobsText, '(?m)^  (?=[A-Za-z_][A-Za-z0-9_-]*:[ \t]*\r?$)') | Where-Object { $_ -match 'gradlew' })
    Assert-Equal 3 $jobs.Count 'jobs that run Gradle'
    foreach ($job in $jobs) {
        $id = ($job -split ':')[0]
        $checkAt = $job.IndexOf('sha256sum -c -')
        $gradleAt = $job.IndexOf('./gradlew')
        Assert-True ($checkAt -ge 0 -and $checkAt -lt $gradleAt) "job '$id' must check the wrapper jar before running it"
    }
    $properties = Get-Content -Raw (Join-Path $script:RepoRoot 'android/gradle/wrapper/gradle-wrapper.properties')
    Assert-True ($properties -match '(?m)^distributionSha256Sum=[0-9a-f]{64}\r?$') 'the Gradle distribution must be pinned by checksum'
    $metadata = Get-Content -Raw (Join-Path $script:RepoRoot 'android/gradle/verification-metadata.xml')
    Assert-True ($metadata -match '<verify-metadata>true</verify-metadata>') 'dependency checksums must cover the metadata files too'
    Assert-True ($script:AndroidWorkflow -match 'echo "\$OSV_SCANNER_SHA256  \$RUNNER_TEMP/osv-scanner" \| sha256sum -c -') 'the audit tool must be checked before it runs'
    Assert-True ($script:AndroidWorkflow -match '--lockfile android/app/gradle\.lockfile') 'the audit must read the locked runtime classpath'
    Assert-True (Test-Path -LiteralPath (Join-Path $script:RepoRoot 'android/app/gradle.lockfile')) 'android/app/gradle.lockfile is missing'
}

Test-Case 'Android workflow publishes the files the app and the board read' {
    # The installed apps read version.json of the rolling release; the board
    # draws a QR code to livechat-android.apk of the same release.
    $gradle = Get-Content -Raw (Join-Path $script:RepoRoot 'android/app/build.gradle.kts')
    Assert-True ($gradle -match '\$repository/releases/download/android-latest/version\.json') 'update manifest address of the app'
    $board = Get-Content -Raw (Join-Path $script:RepoRoot 'apps/lc-overlay/web/app/core/android-pairing.js')
    Assert-True ($board -match 'releases/download/android-latest/livechat-android\.apk') 'install address of the board'
    $latest = Get-AndroidStep 'Update GitHub Release (android-latest)'
    Assert-True ($latest -match '(?m)^          tag_name: android-latest[ \t]*\r?$') 'rolling tag'
    Assert-True ($latest -match '(?m)^            dist/latest/livechat-android\.apk[ \t]*\r?$') 'rolling APK'
    Assert-True ($latest -match '(?m)^            dist/latest/version\.json[ \t]*\r?$') 'rolling manifest'
    $prepare = Get-AndroidStep 'Prepare the rolling release files'
    Assert-True ($prepare -match 'releases/download/android-v\$version/livechat-android-\$version\.apk') 'version.json must point at the APK of the version release'
    Assert-True ($prepare -match "'\{version: \`$version, apkUrl: \`$apkUrl\}'") 'version.json fields read by the app'
}
