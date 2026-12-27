plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "dev.fairlycertain.shelf"
    compileSdk {
        version = release(37)
    }

    defaultConfig {
        applicationId = "dev.fairlycertain.shelf"
        minSdk = 30
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"

        buildConfigField("boolean", "ALLOW_LOOPBACK_HTTP", "false")
        buildConfigField("boolean", "IS_PERSONAL_FLAVOUR", "false")

        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    flavorDimensions += "distribution"
    productFlavors {
        create("play") {
            dimension = "distribution"
            applicationId = "dev.fairlycertain.shelf"
            buildConfigField("boolean", "IS_PERSONAL_FLAVOUR", "false")
        }
        create("personal") {
            dimension = "distribution"
            applicationId = "dev.fairlycertain.shelf.personal"
            buildConfigField("boolean", "IS_PERSONAL_FLAVOUR", "true")
        }
    }

    buildTypes {
        debug {
            buildConfigField("boolean", "ALLOW_LOOPBACK_HTTP", "true")
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            buildConfigField("boolean", "ALLOW_LOOPBACK_HTTP", "false")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    sourceSets {
        getByName("main") {
            kotlin.directories.add("vendor/uniffi")
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        buildConfig = true
        compose = true
    }

    testOptions {
        unitTests.isReturnDefaultValues = false
        unitTests.all {
            it.systemProperty(
                "shelf.contractsDir",
                rootProject.file("../../contracts/inbox-v2").absolutePath,
            )
            it.systemProperty(
                "jna.library.path",
                rootProject.file("app/vendor/host-jni").absolutePath,
            )
        }
    }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)

    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.ui.graphics)
    implementation(libs.androidx.compose.ui.tooling.preview)
    implementation(libs.androidx.compose.foundation)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.compose.material.icons.extended)

    implementation(libs.kotlinx.coroutines.android)

    implementation("net.java.dev.jna:jna:5.17.0@aar")

    implementation(libs.tink.android)
    implementation(libs.androidx.datastore)
    implementation(libs.androidx.work.runtime.ktx)

    implementation(libs.androidx.camera.core)
    implementation(libs.androidx.camera.camera2)
    implementation(libs.androidx.camera.lifecycle)
    implementation(libs.androidx.camera.view)
    implementation(libs.zxing.core)

    debugImplementation(libs.androidx.compose.ui.tooling)

    testImplementation(libs.junit)
    testImplementation(libs.org.json)
    testImplementation(libs.kotlinx.coroutines.test)
    testImplementation(libs.jna.jvm)
}

val verifyMobileFfiArtifacts = tasks.register("verifyMobileFfiArtifacts") {
    val jniLib = layout.projectDirectory.file("src/main/jniLibs/arm64-v8a/libshelf_mobile_ffi.so").asFile
    val bindingsDir = layout.projectDirectory.dir("vendor/uniffi").asFile
    doLast {
        if (!jniLib.isFile || !bindingsDir.isDirectory) {
            throw GradleException(
                "Missing vendored shelf-mobile-ffi artifacts (${jniLib.path}, ${bindingsDir.path}). " +
                    "Run `./mobile/scripts/build-mobile-deps.sh --android` from the repo root first.",
            )
        }
    }
}

val verifyHostJniArtifacts = tasks.register("verifyHostJniArtifacts") {
    val hostJniDir = layout.projectDirectory.dir("vendor/host-jni").asFile
    doLast {
        val hasHostLib = hostJniDir.isDirectory &&
            (hostJniDir.listFiles()?.any { it.extension == "dylib" || it.extension == "so" } == true)
        if (!hasHostLib) {
            throw GradleException(
                "Missing host JNI library in ${hostJniDir.path} for Android JVM unit tests. " +
                    "Run `./mobile/scripts/build-mobile-deps.sh --android` from the repo root first.",
            )
        }
    }
}

tasks.named("preBuild") {
    dependsOn(verifyMobileFfiArtifacts)
}

tasks.withType<Test>().configureEach {
    dependsOn(verifyHostJniArtifacts)
    inputs.dir(rootProject.file("../../contracts/inbox-v2"))
        .withPathSensitivity(org.gradle.api.tasks.PathSensitivity.RELATIVE)
}
