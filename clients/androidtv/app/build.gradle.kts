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

    testImplementation(libs.junit)
    testImplementation(libs.org.json)
    testImplementation(libs.robolectric)

    androidTestImplementation(libs.androidx.test.ext.junit)
    androidTestImplementation(libs.androidx.test.runner)
}
