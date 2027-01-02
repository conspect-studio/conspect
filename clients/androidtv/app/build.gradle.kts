import java.io.File

plugins {
    alias(libs.plugins.android.application)
}

// Release identity (ADR-0115): versionCode and versionName come ONLY from the release tag
// android/vMAJOR.MINOR.PATCH via release/play_release.py, passed as -PconspectVersionCode / -PconspectVersionName.
// No wall clock, commit count or CI run number. Untagged builds keep code 1 / 0.1.0 and can never reach Play
// (Play already refuses a code that does not exceed the bootstrap code).
val releaseVersionCode = providers.gradleProperty("conspectVersionCode").map(String::toInt).orElse(1)
val releaseVersionName = providers.gradleProperty("conspectVersionName").orElse("0.1.0")

android {
    namespace = "studio.conspect.cast.tv"
    compileSdk = 37

    defaultConfig {
        applicationId = "studio.conspect.cast.tv"
        minSdk = 24 // Play automatic protection rejects API 23 bundles (#821).
        targetSdk = 36
        versionCode = releaseVersionCode.get()
        versionName = releaseVersionName.get()
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        ndk {
            // Native code: libmoq_ffi (MoQ), libjnidispatch (JNA) and libsrtdroid. Only ABIs every one of them ships
            // and a device can run: no x86 (libmoq_ffi has none), no mips/armeabi (JNA only). #1070.
            abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
        }
    }

    packaging {
        jniLibs {
            // Stored uncompressed and page-aligned in the APK so they map in place (16 KB pages, #1070).
            useLegacyPackaging = false
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // The unsigned AAB is the reproducible artifact; signing happens once, afterwards, with the
            // upload key from 1Password (release/sign-aab.sh). No signing config, no key path in Gradle.
            signingConfig = null
            // Keep volatile VCS metadata out of the bundle so two clean builds are byte-identical.
            vcsInfo.include = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        buildConfig = true
    }

    lint {
        abortOnError = true
        warningsAsErrors = false
        // Print every finding in the CI log, not only the first (the HTML report is not uploaded).
        textReport = true
        textOutput = File("stdout")
        lintConfig = file("lint.xml")
    }

    testOptions {
        unitTests.isReturnDefaultValues = true
        unitTests.isIncludeAndroidResources = true // IdleScreenTest inflates the real layout
    }
}


dependencies {
    implementation(libs.media3.exoplayer)
    implementation(libs.media3.exoplayer.hls)
    implementation(libs.media3.extractor)
    implementation(libs.media3.session)
    implementation(libs.media3.ui)
    implementation(libs.androidx.media)
    implementation(libs.play.services.cast.tv)
    implementation(libs.srtdroid.core)
    // MoQ (#1070). JNA must be the Android AAR (it carries libjnidispatch.so); the plain jar it would pull
    // transitively has desktop natives only.
    implementation(libs.moq) { exclude(group = "net.java.dev.jna", module = "jna") }
    implementation(libs.moq.ffi) { exclude(group = "net.java.dev.jna", module = "jna") }
    implementation("net.java.dev.jna:jna:${libs.versions.jna.get()}@aar")
    implementation(libs.kotlinx.coroutines.android)
    implementation(libs.androidx.browser)

    testImplementation(libs.junit)
    testRuntimeOnly("net.java.dev.jna:jna:${libs.versions.jna.get()}@jar") // desktop natives for the JVM tests only
    testImplementation(libs.org.json)
    testImplementation(libs.robolectric)
    testImplementation(libs.kotlinx.coroutines.test)

    androidTestImplementation(libs.androidx.test.ext.junit)
    androidTestImplementation(libs.androidx.test.runner)
}
