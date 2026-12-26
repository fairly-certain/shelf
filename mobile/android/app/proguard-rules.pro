# Shelf Android ProGuard / R8 rules

# Keep Tink protobuf/registry metadata referenced via ServiceLoader or reflection.
-keepclassmembers class * extends com.google.crypto.tink.shaded.protobuf.GeneratedMessageLite {
    <fields>;
}
-dontwarn com.google.errorprone.annotations.**
-dontwarn javax.annotation.**
-dontwarn org.conscrypt.**
-dontwarn org.bouncycastle.**
-dontwarn org.openjsse.**

# WorkManager workers instantiated reflectively by WorkerFactory.
-keep class dev.fairlycertain.shelf.data.ClipUploadWorker {
    public <init>(android.content.Context, androidx.work.WorkerParameters);
}
