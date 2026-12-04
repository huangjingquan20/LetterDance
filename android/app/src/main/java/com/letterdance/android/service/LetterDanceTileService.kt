package com.letterdance.android.service

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.provider.Settings
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import com.letterdance.android.config.ConfigRepository
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch

/**
 * 系统快捷设置磁贴：一键暂停/恢复全局打字动效；若无障碍服务尚未开启，则直接引导至无障碍设置。
 */
class LetterDanceTileService : TileService() {

    private val tileScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var collectJob: Job? = null

    override fun onStartListening() {
        super.onStartListening()
        collectJob?.cancel()
        val repo = ConfigRepository.getInstance(this)
        collectJob = tileScope.launch {
            combine(ServiceStateBridge.serviceConnected, repo.configFlow) { connected, cfg ->
                connected to cfg.enabled
            }.collect { (connected, enabled) ->
                updateTileUi(connected, enabled)
            }
        }
    }

    override fun onStopListening() {
        collectJob?.cancel()
        collectJob = null
        super.onStopListening()
    }

    override fun onDestroy() {
        tileScope.cancel()
        super.onDestroy()
    }

    override fun onClick() {
        super.onClick()
        val repo = ConfigRepository.getInstance(this)
        if (!ServiceStateBridge.serviceConnected.value) {
            val intent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).apply {
                flags = Intent.FLAG_ACTIVITY_NEW_TASK
            }
            openActivitySafely(intent)
            return
        }

        repo.update { it.copy(enabled = !it.enabled) }
        val updated = repo.current()
        if (!updated.enabled) {
            ServiceStateBridge.requestCancelAll()
        }
        KeepAliveNotificationHelper.sync(this, updated)
        updateTileUi(connected = true, enabled = updated.enabled)
    }

    private fun updateTileUi(connected: Boolean, enabled: Boolean) {
        val tile = qsTile ?: return
        tile.label = "字母跳动"
        when {
            !connected -> {
                tile.state = Tile.STATE_INACTIVE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = "未开启无障碍"
                }
            }
            enabled -> {
                tile.state = Tile.STATE_ACTIVE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = "运行中"
                }
            }
            else -> {
                tile.state = Tile.STATE_INACTIVE
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = "已暂停"
                }
            }
        }
        runCatching { tile.updateTile() }
    }

    private fun openActivitySafely(intent: Intent) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val pi = PendingIntent.getActivity(
                this,
                3001,
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            runCatching { startActivityAndCollapse(pi) }
        } else {
            startActivityAndCollapseLegacy(intent)
        }
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    @Suppress("DEPRECATION")
    private fun startActivityAndCollapseLegacy(intent: Intent) {
        runCatching { startActivityAndCollapse(intent) }
    }

    companion object {
        fun requestTileSync(context: Context) {
            runCatching {
                requestListeningState(
                    context.applicationContext,
                    ComponentName(context.applicationContext, LetterDanceTileService::class.java),
                )
            }
        }
    }
}
