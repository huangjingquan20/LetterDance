package com.letterdance.android.overlay

import android.content.Context
import android.graphics.PixelFormat
import android.os.Build
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.service.ServiceStateBridge

/**
 * 全局无障碍透明浮层窗口控制器 (`TYPE_ACCESSIBILITY_OVERLAY`)。
 *
 * 必须使用 `AccessibilityService` 自身上下文构造以绑定合法的 WindowToken。
 */
class OverlayWindowController(private val serviceContext: Context) {

    private val windowManager: WindowManager =
        serviceContext.getSystemService(WindowManager::class.java)

    val overlayView: KineticOverlayView = KineticOverlayView(serviceContext).apply {
        reportServiceBridgeState = true
    }

    private val layoutParams: WindowManager.LayoutParams = WindowManager.LayoutParams(
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
            WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
            WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
            WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
        PixelFormat.TRANSLUCENT,
    ).apply {
        gravity = Gravity.TOP or Gravity.START
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
        title = "LetterDanceOverlay"
    }

    private var attached: Boolean = false

    fun attach(): Boolean {
        if (attached) return true
        return runCatching {
            windowManager.addView(overlayView, layoutParams)
            attached = true
            true
        }.onFailure { err ->
            ServiceStateBridge.updateDiagnostics { diag ->
                diag.copy(lastError = "overlay_attach_failed:${err.javaClass.simpleName}")
            }
        }.getOrDefault(false)
    }

    fun detach() {
        overlayView.cancelAll()
        if (!attached) return
        runCatching {
            windowManager.removeViewImmediate(overlayView)
        }
        attached = false
    }

    fun updateConfig(config: LetterDanceConfig) {
        overlayView.updateConfig(config)
    }

    fun spawnBatch(
        events: List<SpawnGlyphEvent>,
        isImeCommit: Boolean,
        config: LetterDanceConfig,
    ) {
        if (events.isEmpty()) return
        if (!attached && !attach()) return
        overlayView.spawnBatch(events, isImeCommit, config)
    }

    fun cancelAll() {
        overlayView.cancelAll()
    }

    fun isOverlayVisible(): Boolean = attached && overlayView.visibility == View.VISIBLE
}
