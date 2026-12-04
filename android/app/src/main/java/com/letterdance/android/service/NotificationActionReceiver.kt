package com.letterdance.android.service

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import com.letterdance.android.config.ConfigRepository

/**
 * 接收状态栏通知快捷操作广播（暂停/恢复动效、清空粒子、打开设置）。
 */
class NotificationActionReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        when (action) {
            ACTION_TOGGLE_ENABLED -> {
                val repo = ConfigRepository.getInstance(context)
                repo.update { it.copy(enabled = !it.enabled) }
                val updated = repo.current()
                if (!updated.enabled) {
                    ServiceStateBridge.requestCancelAll()
                }
                ServiceStateBridge.updateDiagnostics {
                    it.copy(globallyActive = ServiceStateBridge.isGloballyActive(updated.enabled))
                }
                KeepAliveNotificationHelper.sync(context, updated)
                LetterDanceTileService.requestTileSync(context)
            }

            ACTION_CANCEL_ALL -> {
                ServiceStateBridge.requestCancelAll()
            }

            ACTION_OPEN_SETTINGS -> {
                val launchIntent = Intent().apply {
                    setClassName(context.packageName, "com.letterdance.android.ui.MainActivity")
                    flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
                }
                runCatching { context.startActivity(launchIntent) }
            }
        }
    }

    companion object {
        const val ACTION_TOGGLE_ENABLED = "com.letterdance.android.action.TOGGLE_ENABLED"
        const val ACTION_CANCEL_ALL = "com.letterdance.android.action.CANCEL_ALL"
        const val ACTION_OPEN_SETTINGS = "com.letterdance.android.action.OPEN_SETTINGS"
    }
}
