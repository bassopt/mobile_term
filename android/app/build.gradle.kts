import java.util.Properties

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

// Release signing: reads ~/.android/mobileterm-release/signing.properties, falling back to
// ~/.android/guacrust-release/signing.properties or environment variables (never committed).
val signingProps = Properties().apply {
    val home = System.getProperty("user.home")
    val candidates = listOf(
        File(home, ".android/mobileterm-release/signing.properties"),
        File(home, ".android/guacrust-release/signing.properties"),
    )
    candidates.firstOrNull { it.isFile }?.inputStream()?.use { load(it) }
}
fun signing(varName: String, fallbackEnv: String, propName: String): String? =
    System.getenv(varName) ?: System.getenv(fallbackEnv) ?: signingProps.getProperty(propName)

val releaseStoreFile = signing("MOBILETERM_KEYSTORE_FILE", "GUACRUST_KEYSTORE_FILE", "storeFile")
val releaseStorePassword = signing("MOBILETERM_KEYSTORE_PASSWORD", "GUACRUST_KEYSTORE_PASSWORD", "storePassword")
val releaseKeyAlias = signing("MOBILETERM_KEY_ALIAS", "GUACRUST_KEY_ALIAS", "keyAlias")
val releaseKeyPassword = signing("MOBILETERM_KEY_PASSWORD", "GUACRUST_KEY_PASSWORD", "keyPassword")
val hasReleaseSigning = releaseStoreFile != null && File(releaseStoreFile).isFile &&
    releaseStorePassword != null && releaseKeyAlias != null && releaseKeyPassword != null

android {
    namespace = "org.mobileterm.debian"
    compileSdk = 37

    defaultConfig {
        applicationId = "org.mobileterm.debian"
        minSdk = 35
        targetSdk = 37
        versionCode = 12
        versionName = "0.3.0"
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    if (hasReleaseSigning) {
        signingConfigs {
            create("release") {
                storeFile = File(releaseStoreFile!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isDebuggable = false
            isMinifyEnabled = true
            isShrinkResources = true
            if (hasReleaseSigning) signingConfig = signingConfigs.getByName("release")
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
    }

    buildFeatures {
        compose = true
    }

    // The bundled Debian image is already compressed.
    androidResources {
        noCompress += "xz"
    }

    // proot and its loader are executed as programs, so they must be unpacked to disk.
    packaging {
        jniLibs.useLegacyPackaging = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    implementation(platform(libs.compose.bom))
    implementation(libs.compose.ui)
    implementation(libs.compose.material3)
    implementation(libs.androidx.core)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.compose)
    implementation(libs.kotlinx.coroutines)
    implementation(libs.jna) { artifact { type = "aar" } }
}
