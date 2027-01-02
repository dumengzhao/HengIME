plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "im.heng.ime"
    compileSdk = 35
    ndkVersion = System.getenv("HENG_NDK") ?: "30.0.14904198"

    defaultConfig {
        applicationId = "im.heng.ime"
        minSdk = 24
        targetSdk = 35
        val tagVersion = System.getenv("HENG_VERSION")
        versionName = tagVersion ?: "0.1.0"
        versionCode = if (tagVersion == null) 1 else {
            require(Regex("""(0|[1-9][0-9]{0,2})(\.(0|[1-9][0-9]{0,2})){2}""").matches(tagVersion))
            val (major, minor, patch) = tagVersion.split('.').map { it.toInt() }
            (major * 1_000_000 + minor * 1000 + patch).also { require(it > 1) }
        }

        ndk {
            abiFilters += listOf("arm64-v8a")
        }

        externalNativeBuild {
            cmake {
                arguments += listOf("-DANDROID_STL=none")
            }
        }
    }

    buildTypes {
        release {
            // The pre-CI debug app uses a different certificate. Keep its local data intact.
            applicationIdSuffix = ".release"
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
        debug {
            isDebuggable = true
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    androidResources {
        noCompress += listOf("hdict")
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = System.getenv("HENG_CMAKE") ?: "4.1.2"
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = true
        }
    }

    testOptions {
        unitTests.isReturnDefaultValues = true
    }
}

dependencies {
    implementation("androidx.viewpager:viewpager:1.0.0")
    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("com.google.android.material:material:1.12.0")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20240303")
}
