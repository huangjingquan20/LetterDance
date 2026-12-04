package com.letterdance.android.service

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import com.letterdance.android.R
import com.letterdance.android.config.LetterDanceConfig

/**
 * 状态栏常驻快捷控制通知助手（仅使用普通通知，绝不调用 `startForeground`）。
 */
object KeepAliveNotificationHelper {

    private const val CHANNEL_ID = "letterdance_service_status"
    private const val CHANNEL_NAME = "字母跳动快捷控制"
    private const val NOTIFICATION_ID = 1001
    private const val REQUEST_OPEN_SETTINGS = 2001
    private const val REQUEST_TOGGLE_ENABLED = 2002

    fun sync(context: Context, config: LetterDanceConfig) {
        val appContext = context.applicationContext
        if (!config.keepAliveNotification || !ServiceStateBridge.serviceConnected.value) {
            cancel(appContext)
            return
        }

        if (!hasNotificationPermission(appContext)) {
            return
        }

        val nm = appContext.getSystemService(NotificationManager::class.java) ?: return
        ensureChannel(nm)

        val openSettingsIntent = Intent().apply {
            setClassName(appContext.packageName, "com.letterdance.android.ui.MainActivity")
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val openPendingIntent = PendingIntent.getActivity(
            appContext,
            REQUEST_OPEN_SETTINGS,
            openSettingsIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val toggleIntent = Intent(appContext, NotificationActionReceiver::class.java).apply {
            action = NotificationActionReceiver.ACTION_TOGGLE_ENABLED
        }
        val togglePendingIntent = PendingIntent.getBroadcast(
            appContext,
            REQUEST_TOGGLE_ENABLED,
            toggleIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val statusText = if (config.enabled) {
            "字母跳动全局打字动效运行中 · 点击打开设置"
        } else {
            "字母跳动全局打字动效已暂停 · 点击快捷恢复"
        }
        val toggleActionTitle = if (config.enabled) "暂停" else "恢复"

        val notification = NotificationCompat.Builder(appContext, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle("字母跳动")
            .setContentText(statusText)
            .setContentIntent(openPendingIntent)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .addAction(0, toggleActionTitle, togglePendingIntent)
            .addAction(0, "设置", openPendingIntent)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(
                appContext,
                Manifest.permission.POST_NOTIFICATIONS,
            ) != PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        if (!NotificationManagerCompat.from(appContext).areNotificationsEnabled()) {
            return
        }

        try {
            NotificationManagerCompat.from(appContext).notify(NOTIFICATION_ID, notification)
        } catch (_: SecurityException) {
            // 通知权限可能在运行期被系统撤回，安全忽略
        }
    }

    fun cancel(context: Context) {
        runCatching {
            NotificationManagerCompat.from(context.applicationContext).cancel(NOTIFICATION_ID)
        }
    }

    fun hasNotificationPermission(context: Context): Boolean {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val granted = ContextCompat.checkSelfPermission(
                context,
                Manifest.permission.POST_NOTIFICATIONS,
            ) == PackageManager.PERMISSION_GRANTED
            if (!granted) return false
        }
        return NotificationManagerCompat.from(context).areNotificationsEnabled()
    }

    private fun ensureChannel(nm: NotificationManager) {
        val existing = nm.getNotificationChannel(CHANNEL_ID)
        if (existing != null && existing.name?.toString() == CHANNEL_NAME) return
        val channel = NotificationChannel(
            CHANNEL_ID,
            CHANNEL_NAME,
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "显示字母跳动无障碍服务运行状态并提供暂停/恢复快捷按钮"
            setShowBadge(false)
            enableLights(false)
            enableVibration(false)
        }
        nm.createNotificationChannel(channel)
    }
}
