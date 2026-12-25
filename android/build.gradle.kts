plugins {
    id("com.android.application") version "8.10.1"
}

val minApi = 26
val abi = providers.gradleProperty("abi").getOrElse("arm64-v8a")
val nativeLibs = layout.buildDirectory.dir("generated/jniLibs")

android {
    namespace = "app.cloudstorage.gui"
    compileSdk = 36
    buildToolsVersion = "36.0.0"

    defaultConfig {
        applicationId = "app.cloudstorage.gui"
        minSdk = minApi
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
        ndk.abiFilters.add(abi)
    }
    sourceSets.getByName("main").jniLibs.srcDir(nativeLibs)
}

// cargo-ndk targets the minimum API, but Slint's Java helper needs compileSdk.
val androidJar = androidComponents.sdkComponents.sdkDirectory.map {
    it.file("platforms/android-${android.compileSdk}/android.jar")
}
val buildRust by tasks.registering(Exec::class) {
    workingDir = projectDir.parentFile
    environment("ANDROID_JAR", androidJar.get().asFile.absolutePath)
    commandLine(
        "cargo", "ndk", "--target", abi, "--platform", minApi.toString(),
        "-o", nativeLibs.get().asFile.absolutePath, "build", "--lib",
        "--profile", providers.gradleProperty("cargoProfile").getOrElse("release")
    )
}

tasks.named("preBuild") {
    dependsOn(buildRust)
}
