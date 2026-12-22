// The HatchZip Android app. docs/android.md is the design.
//
// Paparazzi (the screenshot tests) follows AGP and Compose closely, so an
// update of either has to pass verifyPaparazzi. It is held at alpha05.1, which
// still renders these screens as recorded. alpha06, the first release built
// for API 37 and Compose 1.13, came out on 2026-12-18 and is inside the 7 day
// cooldown (.github/dependabot.yml) until 2026-12-25. Its layoutlib 17 may
// change the images.
plugins {
    id("com.android.application") version "9.5.3"
    // AGP 9 compiles Kotlin itself; this only pins the Kotlin version it uses.
    id("org.jetbrains.kotlin.android") version "2.5.0" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.5.0"
    id("app.cash.paparazzi") version "2.0.0-alpha05.1"
}

android {
    namespace = "dev.hatchzip.app"
    // Compose 1.13 refuses to build against anything older than 37.1. How the
    // app behaves on a phone follows targetSdk, not this.
    compileSdk {
        version = release(37) {
            minorApiLevel = 1
        }
    }

    defaultConfig {
        applicationId = "dev.hatchzip.app"
        // Android 11, the oldest version the probe and the core's Android
        // lint target cover.
        minSdk = 30
        // Play's current requirement.
        targetSdk = 36
        // CI passes both from the tag (ci/version.sh). Any other build
        // takes the workspace version from Cargo.toml, as version.sh does
        // off a tag, so About never shows a made-up number.
        versionCode = (findProperty("hatchzip.versionCode") as String?)?.toInt() ?: 1
        versionName = findProperty("hatchzip.versionName") as String? ?: workspaceVersion()

        // The emulator job runs these with `am instrument`; see ci/emulator.sh.
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        // The ABIs the app ships, the ones cargoNdk below builds. armeabi-v7a
        // is for older and Android Go phones.
        ndk {
            abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
        }
    }

    buildTypes {
        // A debug build runs the fake engine; About says so.
        debug {
            versionNameSuffix = "-debug"
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Unsigned on purpose: the maintainer signs release APKs offline.
            signingConfig = null
        }
    }

    // Two builds of the same app. `play` sells HatchZip Pro through Play
    // Billing (src/play); `free` is the GitHub and F-Droid build, with no
    // billing library at all and everything Pro unlocks already on
    // (src/free). The engine and crates/core are the same in both.
    flavorDimensions += "store"
    productFlavors {
        create("play") {
            dimension = "store"
        }
        create("free") {
            dimension = "store"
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

// The engine bridge, crates/android, built by cargo-ndk into src/main/jniLibs
// (ignored by git), where the APK picks it up. It needs cargo-ndk and an NDK
// r28 or later in ANDROID_NDK_HOME; the unit and screenshot tests don't.
// With RAR: UnRAR's C++ is compiled by the NDK's clang and linked with its
// static libc++ (vendor/unrar-ng-sys/HATCHZIP.md).
val abis = listOf("arm64-v8a", "armeabi-v7a", "x86_64")
val cargoNdk = tasks.register<Exec>("cargoNdk") {
    description = "Builds libhatchzip_android.so for each ABI"
    workingDir = rootDir.resolve("../..")
    commandLine(
        listOf("cargo", "ndk", "--platform", "30") +
            abis.flatMap { listOf("-t", it) } +
            listOf(
                "-o", file("src/main/jniLibs").path,
                "build", "--release", "--locked", "-p", "hatchzip-android", "--features", "rar",
            ),
    )
    // Aligned for 16 KB pages, which newer phones use. NDK r28 does this by
    // default; saying it keeps an older NDK from shipping 4 KB alignment.
    val pages = "-C link-arg=-Wl,-z,max-page-size=16384"
    environment("CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS", pages)
    environment("CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS", pages)
    // cargo-ndk copies every .so the build made, and sevenz-rust2 builds one
    // of its own that nothing loads: the bridge links it statically.
    doLast {
        fileTree("src/main/jniLibs") { exclude("*/libhatchzip_android.so") }.forEach { it.delete() }
    }
}
tasks.matching { it.name.startsWith("merge") && it.name.endsWith("JniLibFolders") }.configureEach {
    dependsOn(cargoNdk)
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.12.00")
    implementation(composeBom)
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.activity:activity-compose:1.12.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.10.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-savedstate:2.10.0")
    debugImplementation("androidx.compose.ui:ui-tooling")

    // Play Billing, in the play build only. Its manifest adds
    // com.android.vending.BILLING; the network permissions its datatransport
    // dependency declares are removed in src/play/AndroidManifest.xml.
    "playImplementation"("com.android.billingclient:billing:9.2.1")

    testImplementation("junit:junit:4.13.2")
    // android.jar's org.json is only stubs on the JVM; NativeEngine's tests
    // read real JSON.
    testImplementation("org.json:json:20261213")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")

    // Instrumented tests, run on an emulator by .github/workflows/android.yml.
    // They drive the app from outside through UiAutomator, the way a person
    // and the system picker would, so they need no hooks in the app.
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation("androidx.test.uiautomator:uiautomator:2.4.1")
    // AboutTest drives the Compose tree inside the app instead.
    androidTestImplementation(composeBom)
    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
}

/** The `[workspace.package]` version in the repository's Cargo.toml. */
fun workspaceVersion(): String {
    val cargo = rootDir.resolve("../../Cargo.toml").readLines()
    return cargo.dropWhile { it.trim() != "[workspace.package]" }
        .drop(1)
        .takeWhile { !it.startsWith("[") }
        .firstNotNullOfOrNull { Regex("""^version\s*=\s*"([^"]+)"""").find(it.trim())?.groupValues?.get(1) }
        ?: error("no [workspace.package] version in Cargo.toml")
}
