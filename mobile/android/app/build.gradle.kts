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

    implementation(libs.okhttp)
    implementation(libs.okhttp.sse)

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
}

tasks.withType<Test>().configureEach {
    inputs.dir(rootProject.file("../../contracts/inbox-v2"))
        .withPathSensitivity(org.gradle.api.tasks.PathSensitivity.RELATIVE)
}
