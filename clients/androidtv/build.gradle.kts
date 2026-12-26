// AGP 9 built-in Kotlin compiles with the KGP on the buildscript classpath. Pin 2.4.20: the MoQ bindings
// (dev.moq:moq-android 0.5.3, moq-ffi-android 0.4.27) are compiled with Kotlin 2.4 metadata (#1070).
buildscript {
    dependencies {
        classpath(libs.kotlin.gradle.plugin)
    }
}

plugins {
    alias(libs.plugins.android.application) apply false
}
