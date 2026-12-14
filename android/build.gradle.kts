plugins {
    alias(libs.plugins.android.application) apply false
    alias(libs.plugins.kotlin.jvm) apply false
}

// ktlint publishes a thin jar and a bundled one: ask for the thin one and its dependencies.
val ktlint: Configuration =
    configurations.create("ktlint") {
        isCanBeConsumed = false
        attributes {
            attribute(Usage.USAGE_ATTRIBUTE, objects.named(Usage.JAVA_RUNTIME))
            attribute(Category.CATEGORY_ATTRIBUTE, objects.named(Category.LIBRARY))
            attribute(Bundling.BUNDLING_ATTRIBUTE, objects.named(Bundling.EXTERNAL))
        }
    }

dependencies {
    ktlint(libs.ktlint.cli)
}

val ktlintSources = listOf("**/src/**/*.kt", "**/*.gradle.kts", "!**/build/**")

tasks.register<JavaExec>("ktlintCheck") {
    group = "verification"
    description = "Checks the Kotlin code style."
    classpath = ktlint
    mainClass = "com.pinterest.ktlint.Main"
    args(ktlintSources)
}

tasks.register<JavaExec>("ktlintFormat") {
    group = "formatting"
    description = "Fixes the Kotlin code style."
    classpath = ktlint
    mainClass = "com.pinterest.ktlint.Main"
    jvmArgs("--add-opens=java.base/java.lang=ALL-UNNAMED")
    args(listOf("--format") + ktlintSources)
}

// Coverage reports of the unit tests, XML and HTML:
// core/build/reports/jacoco/test/ and app/build/reports/coverage/test/debug/.
tasks.register("coverage") {
    group = "verification"
    description = "Coverage reports of the unit tests of both modules."
    dependsOn(":core:jacocoTestReport", ":app:createDebugUnitTestCoverageReport")
}

// The one verification command, replayed as is by .github/workflows/android.yml.
tasks.register("verify") {
    group = "verification"
    description = "Style, lint, unit tests and debug build of the whole project."
    dependsOn("ktlintCheck", ":core:test", ":app:lintDebug", ":app:testDebugUnitTest", ":app:assembleDebug")
}
