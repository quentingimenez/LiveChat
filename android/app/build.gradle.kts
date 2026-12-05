plugins {
    alias(libs.plugins.android.application)
}

// The version lives in android/version.json, where the release tooling
// (scripts/release/ReleaseLib.psm1) reads and bumps it.
val releaseVersion: List<Int> =
    providers
        .fileContents(rootProject.layout.projectDirectory.file("version.json"))
        .asText
        .map { text ->
            val match =
                Regex("\"version\"\\s*:\\s*\"(\\d+)\\.(\\d+)\\.(\\d+)\"").find(text)
                    ?: error("android/version.json must hold \"version\": \"X.Y.Z\"")
            match.groupValues.drop(1).map(String::toInt)
        }.get()

val repository = "https://github.com/quentingimenez/LiveChat"

android {
    namespace = "livechat.share"
    compileSdk =
        libs.versions.compileSdk
            .get()
            .toInt()
    buildToolsVersion = libs.versions.buildTools.get()

    defaultConfig {
        applicationId = "io.github.quentingimenez.livechat"
        minSdk =
            libs.versions.minSdk
                .get()
                .toInt()
        targetSdk =
            libs.versions.targetSdk
                .get()
                .toInt()

        val (major, minor, patch) = releaseVersion
        // Android only installs an update whose code is greater: keep the order of X.Y.Z.
        require(minor < 100 && patch < 100) { "minor and patch must stay below 100 (versionCode)" }
        versionCode = major * 10_000 + minor * 100 + patch
        versionName = "$major.$minor.$patch"

        buildConfigField("String", "RELEASES_PREFIX", "\"$repository/releases/download/\"")
        buildConfigField("String", "UPDATE_MANIFEST_URL", "\"$repository/releases/download/android-latest/version.json\"")

        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    buildFeatures {
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.toVersion(libs.versions.jvmTarget.get())
        targetCompatibility = JavaVersion.toVersion(libs.versions.jvmTarget.get())
    }

    buildTypes {
        release {
            // Small app, no reflection to protect: an unshrunk build is the one the tests run.
            isMinifyEnabled = false
            // Signed in CI by a separate step, the only one that sees the key.
            signingConfig = null
        }
    }

    testOptions {
        unitTests {
            isIncludeAndroidResources = true
        }
    }

    lint {
        abortOnError = true
        warningsAsErrors = true
        checkDependencies = true
        // Versions are pinned on purpose and raised by hand with their checksums.
        disable += setOf("GradleDependency", "NewerVersionAvailable", "AndroidGradlePluginVersion", "OldTargetApi")
    }
}

// What ships in the APK is locked in app/gradle.lockfile: the dependency audit
// (job `android (audit)`) reads that file, and a build that resolves anything
// else fails. Update it with:
//   ./gradlew :app:dependencies --configuration releaseRuntimeClasspath --write-locks
configurations.matching { it.name == "releaseRuntimeClasspath" }.configureEach {
    resolutionStrategy.activateDependencyLocking()
}

dependencies {
    implementation(project(":core"))
    implementation(libs.code.scanner)

    testImplementation(testFixtures(project(":core")))
    testImplementation(libs.junit4)
    testImplementation(libs.kotlin.test)
    testImplementation(libs.robolectric)
    testImplementation(libs.androidx.test.core)

    androidTestImplementation(libs.kotlin.test)
    androidTestImplementation(libs.androidx.test.core)
    androidTestImplementation(libs.androidx.test.runner)
    androidTestImplementation(libs.androidx.test.junit)
}
