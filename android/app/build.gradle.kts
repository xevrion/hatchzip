// The HatchZip Android app. docs/android.md is the design.
//
// Versions are pinned close to the ones Paparazzi (the screenshot tests) is
// built against, since its layout renderer follows AGP and Compose closely.
plugins {
    id("com.android.application") version "9.0.1"
    // AGP 9 compiles Kotlin itself; this only pins the Kotlin version it uses.
    id("org.jetbrains.kotlin.android") version "2.3.0" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.3.0"
    id("app.cash.paparazzi") version "2.0.0-alpha05.1"
}

android {
    namespace = "dev.hatchzip.app"
    compileSdk = 36

    defaultConfig {
        applicationId = "dev.hatchzip.app"
        // Android 11, the oldest version the probe and the core's Android
        // lint target cover.
        minSdk = 30
        // Play's current requirement.
        targetSdk = 36
        // CI passes both from the tag (ci/version.sh); a local build keeps
        // these.
        versionCode = (findProperty("hatchzip.versionCode") as String?)?.toInt() ?: 1
        versionName = findProperty("hatchzip.versionName") as String? ?: "0.1.0"

        // The emulator job runs these with `am instrument`; see ci/emulator.sh.
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        // The two ABIs milestone 1 ships. The native library arrives with
        // the engine bridge; the filter is here so nothing else slips in.
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Unsigned on purpose: the maintainer signs release APKs offline.
            signingConfig = null
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }

    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

// No release build until the engine bridge exists: the only engine so far
// is FakeEngine in src/debug, which extracts nothing. The release build type
// above stays configured for when the bridge lands.
androidComponents {
    beforeVariants(selector().withBuildType("release")) { variant ->
        variant.enable = false
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.05.01")
    implementation(composeBom)
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.activity:activity-compose:1.12.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.10.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
    debugImplementation("androidx.compose.ui:ui-tooling")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.10.2")

    // Instrumented tests, run on an emulator by .github/workflows/android.yml.
    // They drive the app from outside through UiAutomator, the way a person
    // and the system picker would, so they need no hooks in the app.
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation("androidx.test.uiautomator:uiautomator:2.3.0")
}
