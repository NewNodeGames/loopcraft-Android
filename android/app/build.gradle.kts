plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val hasReleaseKeystore = !System.getenv("LOOPCRAFT_KEYSTORE").isNullOrBlank()
val buildRust = providers.gradleProperty("buildRust").map { it.toBoolean() }.getOrElse(false)
val rustAbis = providers.gradleProperty("rustAbis")
    .map { it.split(",").map(String::trim).filter(String::isNotEmpty) }
    .getOrElse(listOf("arm64-v8a"))

android {
    namespace = "ai.storyteller.loopcraft"
    compileSdk = 35

    defaultConfig {
        applicationId = "ai.storyteller.loopcraft"
        // AAudio via cpal requires API 26+.
        minSdk = 26
        targetSdk = 35
        versionCode = 8
        versionName = "0.1.8"

        ndk {
            abiFilters.addAll(rustAbis)
        }
    }

    signingConfigs {
        if (hasReleaseKeystore) {
            create("release") {
                storeFile = file(System.getenv("LOOPCRAFT_KEYSTORE"))
                storePassword = System.getenv("LOOPCRAFT_KEYSTORE_PASS")
                keyAlias = System.getenv("LOOPCRAFT_KEY_ALIAS")
                keyPassword = System.getenv("LOOPCRAFT_KEY_PASS")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            signingConfig = if (hasReleaseKeystore) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        // IMPORTANT: Do NOT enable `prefab = true` with `android-activity 0.6.1`.
        // `android-activity` ships its own GameActivity native glue and conflicts with prefab.
        prefab = false
    }

    packaging {
        jniLibs {
            // Keep .so libraries uncompressed and page-aligned for Android 15+ 16 KB pages.
            useLegacyPackaging = false
        }
    }
}

dependencies {
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.core:core-ktx:1.15.0")
    // Must match the GameActivity version expected by `android-activity 0.6.1`.
    implementation("androidx.games:games-activity:4.4.0")
    implementation("androidx.documentfile:documentfile:1.0.1")
}

if (buildRust) {
    val buildRustLibs = tasks.register<Exec>("buildRustLibs") {
        workingDir = rootDir.parentFile
        // Ensure 16 KB ELF LOAD alignment on Android 15+ even with NDK r27.
        val existingFlags = System.getenv("CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS").orEmpty()
        environment(
            "CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS",
            listOf(existingFlags, "-C link-arg=-Wl,-z,max-page-size=16384")
                .filter(String::isNotBlank)
                .joinToString(" "),
        )
        val cmd = mutableListOf("cargo", "ndk")
        for (abi in rustAbis) {
            cmd.addAll(listOf("-t", abi))
        }
        cmd.addAll(
            listOf(
                "-o",
                layout.projectDirectory.dir("src/main/jniLibs").asFile.absolutePath,
                "--platform",
                "26",
                "build",
                "-p",
                "loopcraft-android",
                "--lib",
            ),
        )
        val isRelease = gradle.startParameter.taskNames.any { it.contains("Release", ignoreCase = true) }
        if (isRelease) {
            cmd.add("--release")
        }
        commandLine(cmd)
    }

    tasks.named("preBuild") {
        dependsOn(buildRustLibs)
    }
}
