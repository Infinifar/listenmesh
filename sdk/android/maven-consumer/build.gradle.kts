plugins {
    id("com.android.application") version "9.4.1"
}

val sdkVersion = providers.gradleProperty("sdkVersion").get()
android {
    namespace = "org.example.roomconsumer"
    compileSdk = 36
    defaultConfig {
        applicationId = "org.example.roomconsumer"
        minSdk = 23
        targetSdk = 35
        // The app stays at one version code while changing its SDK dependency.
        versionCode = 1
        versionName = sdkVersion
        ndk { abiFilters += setOf("arm64-v8a", "x86_64") }
    }
    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    packaging.jniLibs.useLegacyPackaging = false
    buildTypes.getByName("release") {
        isMinifyEnabled = true
        proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
        signingConfig = signingConfigs.getByName("debug")
    }
}

dependencies {
    implementation("io.github.infinifar:listenmesh-android:$sdkVersion")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5")
}
