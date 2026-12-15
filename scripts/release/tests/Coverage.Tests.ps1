# Guards for the coverage measure of every component (docs/tests.md, row
# « Couverture »).
#
# Protected here:
# - each component with executable code measures its coverage in CI and
#   publishes the report: Rust workspace (job `coverage (rust)`, on main), overlay
#   JS (`tests JS de l'overlay`), extension (`build`), admin console
#   (`admin-web`), Android (`android`); a report that silently stops being
#   uploaded would leave the row « en place » with nothing behind it;
# - the measure counts what it should: vitest reports every source file, not
#   only the ones a test imports, and JaCoCo sees the classes Robolectric loads
#   (without `includeNoLocationClasses` every class tested under Robolectric
#   reads 0 %, which is what the first measure of :app showed).

function Get-CoverageJob {
    param([string]$Workflow, [string]$JobId)
    $match = [regex]::Match($Workflow, "(?ms)^  $([regex]::Escape($JobId)):[ \t]*\r?\n(.*?)(?=^  [A-Za-z_][A-Za-z0-9_-]*:[ \t]*(?:#.*)?\r?$|\z)")
    return $match.Groups[1].Value
}

function Read-RepoFile {
    param([string]$Path)
    return Get-Content -Raw (Join-Path $script:RepoRoot $Path)
}

# The job uploads `$Path` with a SHA-pinned upload-artifact and summarises the
# report on the run page with scripts/ci/coverage-summary.mjs.
function Assert-PublishesCoverage {
    param([string]$Job, [string]$Label, [string]$Path)
    Assert-True ($Job.Length -gt 0) "$Label job not found"
    Assert-True ($Job -match 'coverage-summary\.mjs') "$Label must summarise its coverage on the run page"
    Assert-True ($Job -match '>> "\$GITHUB_STEP_SUMMARY"') "$Label must write the summary to GITHUB_STEP_SUMMARY"
    Assert-True ($Job -match 'actions/upload-artifact@[0-9a-f]{40}') "$Label must upload the report with a SHA-pinned action"
    Assert-True ($Job.Contains($Path)) "$Label must upload $Path"
    Assert-True ($Job -match 'if-no-files-found: error') "$Label must fail when the report is missing"
}

Test-Case 'the Rust workspace coverage job publishes lcov and HTML' {
    $config = Read-RepoFile '.cargo/config.toml'
    Assert-True ($config -match '(?m)^coverage = "llvm-cov nextest --workspace --all-features --locked --no-fail-fast"') `
        'the `cargo coverage` alias must keep the selection of the test jobs'
    $job = Get-CoverageJob (Read-RepoFile '.github/workflows/rust.yml') 'coverage'
    Assert-PublishesCoverage $job 'coverage (rust)' 'target/llvm-cov/lcov.info'
    Assert-True ($job -match '(?m)^    name: coverage \(rust\)') 'the Rust coverage job must keep its display name'
    Assert-True ($job.Contains('cargo coverage --no-report')) 'the job must run the `cargo coverage` alias'
    Assert-True ($job.Contains('cargo llvm-cov report --lcov --output-path target/llvm-cov/lcov.info')) 'the job must write the lcov report'
    Assert-True ($job.Contains('target/llvm-cov/html/')) 'the job must upload the HTML report'
    Assert-True ($job -match 'components: llvm-tools-preview') 'cargo-llvm-cov needs the llvm-tools component'
    Assert-True ($job -match 'cargo-llvm-cov@\d+\.\d+\.\d+') 'cargo-llvm-cov must be pinned'
    Assert-True ($job -notmatch '(?m)^    needs:') 'the coverage job must not wait for another job'

    # `cargo coverage` in Coder measures with the same cargo-llvm-cov as CI.
    $ciVersion = [regex]::Match($job, 'cargo-llvm-cov@(\d+\.\d+\.\d+)').Groups[1].Value
    $image = Read-RepoFile 'deploy/coder/Dockerfile'
    $imageVersion = [regex]::Match($image, '(?m)^ARG LLVM_COV_VERSION=(\S+?)\r?$').Groups[1].Value
    Assert-Equal $ciVersion $imageVersion 'deploy/coder/Dockerfile LLVM_COV_VERSION vs rust.yml'
    Assert-True ($image -match 'rustup component add [^\r\n]*llvm-tools-preview') 'the Coder image must ship llvm-tools for cargo-llvm-cov'
    Assert-True ($image.Contains('"cargo-llvm-cov@${LLVM_COV_VERSION}"')) 'the Coder image must install the pinned cargo-llvm-cov'
}

Test-Case 'the overlay JS tests run with coverage and publish it' {
    $job = Get-CoverageJob (Read-RepoFile '.github/workflows/overlay-tauri.yml') 'js-tests'
    Assert-PublishesCoverage $job 'tests JS de l''overlay' 'apps/lc-overlay/coverage/'
    Assert-True ($job -match '--experimental-test-coverage') 'the overlay tests must run with coverage'
    Assert-True ($job -match "--test-coverage-include='apps/lc-overlay/web/\*\*'") 'coverage must be limited to the product code (apps/lc-overlay/web)'
    Assert-True ($job -match '--test-reporter=lcov --test-reporter-destination=apps/lc-overlay/coverage/lcov\.info') 'the job must write the lcov report'
    Assert-True ($job -match '--expect apps/lc-overlay/web --ext \.js') 'the summary must list the sources no test loads'
}

Test-Case 'the extension and the admin console publish their vitest coverage' {
    $extension = (Read-RepoFile 'extension/package.json') | ConvertFrom-Json
    Assert-True ($extension.scripts.'ci:check' -match 'npm run test:coverage') 'ci:check must run the tests with coverage'
    Assert-Equal 'vitest run --coverage' $extension.scripts.'test:coverage' 'extension test:coverage'
    $build = Get-CoverageJob (Read-RepoFile '.github/workflows/extension.yml') 'build'
    Assert-PublishesCoverage $build 'extension build' 'extension/coverage/'

    $admin = (Read-RepoFile 'apps/lc-admin-web/package.json') | ConvertFrom-Json
    Assert-Equal 'vitest run --coverage' $admin.scripts.'test:coverage' 'admin test:coverage'
    $adminJob = Get-CoverageJob (Read-RepoFile '.github/workflows/rust.yml') 'admin-web'
    Assert-PublishesCoverage $adminJob 'admin-web' 'apps/lc-admin-web/coverage/'
    Assert-True ($adminJob.Contains('run: npm run test:coverage')) 'admin-web must run the suite with coverage'

    # Every source file counts, loaded by a test or not.
    $extConfig = Read-RepoFile 'extension/vitest.config.ts'
    Assert-True ($extConfig -match "include: \['src/\*\*/\*\.ts'\]") 'the extension coverage must include every source file'
    $adminConfig = Read-RepoFile 'apps/lc-admin-web/vite.config.ts'
    Assert-True ($adminConfig -match "include: \['src/\*\*/\*\.\{ts,tsx\}'\]") 'the admin coverage must include every source file'
    foreach ($config in @($extConfig, $adminConfig)) {
        Assert-True ($config -match "provider: 'v8'") 'vitest coverage must use the v8 provider installed by package.json'
        Assert-True ($config -match "'lcov'") 'vitest coverage must write the lcov report the summary reads'
    }
}

Test-Case 'the Android coverage sees the Robolectric tests and is published' {
    $app = Read-RepoFile 'android/app/build.gradle.kts'
    Assert-True ($app -match 'enableUnitTestCoverage = true') ':app must record the coverage of its unit tests'
    $hook = [regex]::Match($app, '(?ms)pluginManager\.withPlugin\("jacoco"\) \{(.*?)^\}').Groups[1].Value
    Assert-True ($hook.Length -gt 0) 'the JaCoCo test settings must wait for the jacoco plugin AGP applies late'
    Assert-True ($hook -match 'isIncludeNoLocationClasses = true') 'without includeNoLocationClasses every class tested under Robolectric reads 0 %'

    $root = Read-RepoFile 'android/build.gradle.kts'
    Assert-True ($root -match 'dependsOn\(":core:jacocoTestReport", ":app:createDebugUnitTestCoverageReport"\)') '`./gradlew coverage` must report both modules'

    $job = Get-CoverageJob (Read-RepoFile '.github/workflows/android.yml') 'verify'
    Assert-PublishesCoverage $job 'android' 'android/app/build/reports/coverage/test/debug/'
    Assert-True ($job.Contains('android/core/build/reports/jacoco/test/')) 'the android job must upload the :core report'
    Assert-True ($job.Contains('./gradlew --console=plain coverage')) 'the android job must write the coverage reports'
    $verifyAt = $job.IndexOf('./gradlew --console=plain verify')
    $coverageAt = $job.IndexOf('./gradlew --console=plain coverage')
    Assert-True ($verifyAt -ge 0 -and $verifyAt -lt $coverageAt) 'the reports must come after verify, which runs the tests'
}
