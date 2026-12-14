import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.kotlin.jvm)
    // FakeServer, the local stand-in for lc-server, is shared with the tests of :app.
    `java-test-fixtures`
    jacoco
}

// Bytecode for Android (Java 17), compiled by whatever JDK runs Gradle.
java {
    sourceCompatibility = JavaVersion.toVersion(libs.versions.jvmTarget.get())
    targetCompatibility = JavaVersion.toVersion(libs.versions.jvmTarget.get())
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.fromTarget(libs.versions.jvmTarget.get())
    }
}

val pitestClasspath: Configuration = configurations.create("pitestClasspath") { isCanBeConsumed = false }

dependencies {
    implementation(libs.serialization.json)

    testImplementation(platform(libs.junit.bom))
    testImplementation(libs.junit.jupiter)
    testImplementation(libs.kotlin.test)
    testImplementation(libs.kotest.property)
    testRuntimeOnly(libs.junit.launcher)

    pitestClasspath(libs.pitest.cli)
    pitestClasspath(libs.pitest.junit5)
}

tasks.test {
    useJUnitPlatform()
}

// Line and branch coverage of the unit tests (the JaCoCo agent rides along
// with `test`); ./gradlew coverage writes the reports of both modules.
jacoco {
    toolVersion = libs.versions.jacoco.get()
}

tasks.jacocoTestReport {
    dependsOn(tasks.test)
    reports {
        xml.required = true
        html.required = true
        csv.required = false
    }
}

// Mutation testing of the pure logic. `-Ppitest.classes=a.B,a.C*` limits the
// run to the classes of a diff; the default mutates the whole module.
tasks.register<JavaExec>("pitest") {
    group = "verification"
    description = "Mutation testing of android/core with PIT."
    dependsOn(tasks.testClasses)

    // Plain values only: a task that holds a SourceSet cannot be stored in the configuration cache.
    val sourceDirs =
        sourceSets.main
            .get()
            .kotlin.srcDirs
            .joinToString(",")
    // With test fixtures the tests see the module as a jar, and PIT only mutates class folders.
    val mainClasses: FileCollection =
        sourceSets.main
            .get()
            .output.classesDirs
    val testClasspath: FileCollection = mainClasses + sourceSets.test.get().runtimeClasspath
    val reports = layout.buildDirectory.dir("reports/pitest")
    val targets = providers.gradleProperty("pitest.classes").orElse("livechat.share.core.*")

    classpath = pitestClasspath
    mainClass = "org.pitest.mutationtest.commandline.MutationCoverageReport"
    argumentProviders.add(
        CommandLineArgumentProvider {
            listOf(
                "--reportDir",
                reports.get().asFile.path,
                "--targetClasses",
                targets.get(),
                "--targetTests",
                "livechat.share.core.*Test",
                // Tests and their helpers share the package of the code: never mutate them.
                "--excludedClasses",
                "livechat.share.core.*Test*,livechat.share.core.FakeServer*",
                "--sourceDirs",
                sourceDirs,
                "--mutableCodePaths",
                mainClasses.files.joinToString(","),
                "--classPath",
                testClasspath.files.joinToString(","),
                "--outputFormats",
                "XML,HTML",
                "--timestampedReports",
                "false",
                "--threads",
                "3",
                "--verbose",
                "false",
            )
        },
    )
}
