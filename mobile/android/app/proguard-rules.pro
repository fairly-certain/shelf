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

# R8 full mode (AGP 9+) strips default constructors on RoomDatabase subclasses
# because room-runtime:2.6.1 (used by WorkManager) ships only a bare
# `-keep class * extends androidx.room.RoomDatabase` without `{ <init>(); }`.
-keep class * extends androidx.room.RoomDatabase {
    <init>();
}

# JNA (used by UniFFI Kotlin bindings via direct mapping).
-keep class com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure {
    <fields>;
    <methods>;
}
-keepclassmembers class * extends com.sun.jna.Union {
    <fields>;
    <methods>;
}
-keep class * implements com.sun.jna.Callback { *; }
-keep class * implements com.sun.jna.Library { *; }
-dontwarn java.awt.**
-dontwarn javax.swing.**
-dontwarn com.sun.jna.**

# UniFFI generated bindings for shelf-mobile-ffi.
-keep class uniffi.shelf_mobile_ffi.** { *; }
-keepclassmembers class uniffi.shelf_mobile_ffi.** {
    native <methods>;
    *;
}
