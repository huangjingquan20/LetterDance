package com.letterdance.android.service

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import com.letterdance.android.config.ConfigRepository

/**
 * 开机广播接收器：按用户 `bootAutoStart` 设置同步快捷设置磁贴与状态控制通知（若服务已由系统绑定）。
 */
class BootReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent?) {
        if (intent?.action != Intent.ACTION_BOOT_COMPLETED) return
        val cfg = ConfigRepository.getInstance(context).current()
        if (!cfg.bootAutoStart) return

        LetterDanceTileService.requestTileSync(context)
        if (ServiceStateBridge.serviceConnected.value && cfg.keepAliveNotification) {
            KeepAliveNotificationHelper.sync(context, cfg)
        }
    }
}
