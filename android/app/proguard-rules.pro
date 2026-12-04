# Keep Android component entry points referenced from AndroidManifest.xml
-keep class com.letterdance.android.service.LetterDanceAccessibilityService { *; }
-keep class com.letterdance.android.service.LetterDanceTileService { *; }
-keep class com.letterdance.android.service.BootReceiver { *; }
-keep class com.letterdance.android.service.NotificationActionReceiver { *; }
-keep class com.letterdance.android.ui.MainActivity { *; }

# Keep frozen bridge and config contracts intact under R8
-keep class com.letterdance.android.service.ServiceStateBridge { *; }
-keep class com.letterdance.android.service.ServiceDiagnostics { *; }
-keep class com.letterdance.android.config.** { *; }

# Preserve enum values() / valueOf() for config enums
-keepclassmembers enum com.letterdance.android.config.* {
    public static **[] values();
    public static ** valueOf(java.lang.String);
}
