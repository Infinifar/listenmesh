plugins {
    id("com.android.application") version "9.4.1"
}

val sdkArchive = file("listenmesh.aar")

android {
    namespace = "io.github.infinifar.listenmesh.verification"
    compileSdk = 36

    defaultConfig {
        applicationId = "io.github.infinifar.listenmesh.verification"
        minSdk = 23
        targetSdk = 35
        versionCode = 1
        versionName = "1.0"
        ndk { abiFilters += setOf("arm64-v8a", "x86_64") }
    }

    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }

    packaging.jniLibs.useLegacyPackaging = false

    if (sdkArchive.isFile) {
        buildTypes.getByName("release") {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            signingConfig = signingConfigs.getByName("debug")
        }
    }
}

dependencies {
    if (sdkArchive.isFile) implementation(files(sdkArchive))
    implementation("androidx.media3:media3-exoplayer:1.11.2")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5")
}
