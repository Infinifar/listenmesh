pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

val sdkRepository = providers.gradleProperty("sdkRepository").get()
dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
        exclusiveContent {
            forRepository {
                maven { url = uri(sdkRepository) }
            }
            filter { includeGroup("io.github.infinifar") }
        }
    }
}
rootProject.name = "room-consumer"
