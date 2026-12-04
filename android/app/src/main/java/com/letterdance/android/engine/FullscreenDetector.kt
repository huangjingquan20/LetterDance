package com.letterdance.android.engine

import android.accessibilityservice.AccessibilityService
import android.graphics.Point
import android.graphics.Rect
import android.os.Build
import android.view.WindowManager
import android.view.accessibility.AccessibilityWindowInfo

/**
 * 纯 Kotlin 窗口几何快照（避免 JVM 单元测试中 `android.graphics.Rect` / `AccessibilityWindowInfo` 被 stub 返回 0 的陷阱）。
 */
data class WindowSnapshot(
    val type: Int,
    val left: Int,
    val top: Int,
    val right: Int,
    val bottom: Int,
    val isActive: Boolean = false,
    val isFocused: Boolean = false,
    val packageName: String? = null,
) {
    val width: Int
        get() = (right - left).coerceAtLeast(0)

    val height: Int
        get() = (bottom - top).coerceAtLeast(0)

    val isEmpty: Boolean
        get() = width <= 0 || height <= 0
}

/**
 * 全屏应用窗口检测器（用于全屏游戏/视频播放时自动暂停粒子动效）。
 *
 * 兼容 Android 15 Edge-to-Edge 及短视频评论弹层场景：
 * - 若 `TYPE_INPUT_METHOD` 软键盘窗口可见（`height > 80`），立即返回 `false`（在全屏视频上方打开抖音评论输入法时绝不误杀动效）。
 * - 若当前激活/聚焦应用窗口高度 `< 85%` 屏幕高度（底部评论弹窗/半屏输入面板），返回 `false`。
 * - 只有当状态栏与导航栏系统窗口均不可见、且活跃应用窗口覆盖屏幕显示边界时，才判定为沉浸式全屏。
 */
class FullscreenDetector(private val service: AccessibilityService) {

    fun isAppFullscreen(activePackage: String? = null): Boolean {
        val rawWindows = runCatching { service.windows }.getOrNull() ?: return false
        if (rawWindows.isEmpty()) return false

        val (displayW, displayH) = queryDisplaySize()
        if (displayW <= 0 || displayH <= 0) return false

        val snapshots = snapshotWindows(rawWindows)
        return isFullscreenFromWindows(
            windows = snapshots,
            displayW = displayW,
            displayH = displayH,
            activePackage = activePackage,
        )
    }

    internal fun queryDisplaySize(): Pair<Int, Int> {
        val wm = service.getSystemService(WindowManager::class.java) ?: return 0 to 0
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.maximumWindowMetrics.bounds
            bounds.width() to bounds.height()
        } else {
            @Suppress("DEPRECATION")
            val point = Point()
            @Suppress("DEPRECATION")
            wm.defaultDisplay?.getRealSize(point)
            point.x to point.y
        }
    }

    companion object {
        private const val EDGE_TOLERANCE_PX = 4
        const val MIN_IME_HEIGHT_PX = 80
        const val BOTTOM_SHEET_HEIGHT_RATIO = 0.85f

        /**
         * 将系统 `AccessibilityWindowInfo` 列表转换为纯 Kotlin 快照。
         */
        fun snapshotWindows(rawWindows: List<AccessibilityWindowInfo>): List<WindowSnapshot> {
            val rect = Rect()
            val snapshots = ArrayList<WindowSnapshot>(rawWindows.size)
            for (win in rawWindows) {
                win.getBoundsInScreen(rect)
                val pkg = if (win.type == AccessibilityWindowInfo.TYPE_APPLICATION) {
                    runCatching { win.root?.packageName?.toString() }.getOrNull()
                } else {
                    null
                }
                snapshots.add(
                    WindowSnapshot(
                        type = win.type,
                        left = rect.left,
                        top = rect.top,
                        right = rect.right,
                        bottom = rect.bottom,
                        isActive = win.isActive,
                        isFocused = win.isFocused,
                        packageName = pkg,
                    ),
                )
            }
            return snapshots
        }

        /**
         * 纯 Kotlin 全屏判定逻辑（可在 JVM 单元测试中直接覆盖全屏视频弹输入法与真全屏游戏场景）。
         */
        fun isFullscreenFromWindows(
            windows: List<WindowSnapshot>,
            displayW: Int,
            displayH: Int,
            activePackage: String? = null,
        ): Boolean {
            if (windows.isEmpty() || displayW <= 0 || displayH <= 0) return false

            // 1. 软键盘正在展示时，绝不拦截输入（解决抖音/快手全屏视频上方评论区被误判全屏屏蔽的问题）
            val hasVisibleIme = windows.any { win ->
                win.type == AccessibilityWindowInfo.TYPE_INPUT_METHOD &&
                    !win.isEmpty &&
                    win.height > MIN_IME_HEIGHT_PX
            }
            if (hasVisibleIme) return false

            val appWindows = windows.filter {
                it.type == AccessibilityWindowInfo.TYPE_APPLICATION && !it.isEmpty
            }
            val appWindowCount = appWindows.size

            // 2. 当前激活或聚焦的应用窗口为半屏/底部输入弹窗（< 85% 屏高）时，不允许误判为全屏游戏
            val hasFocusedSheetDialog = appWindows.any { win ->
                val pkgMatches = activePackage.isNullOrEmpty() ||
                    win.packageName == null ||
                    win.packageName == activePackage
                pkgMatches &&
                    (win.isActive || win.isFocused) &&
                    win.height < (displayH * BOTTOM_SHEET_HEIGHT_RATIO)
            }
            if (hasFocusedSheetDialog) return false

            var hasVisibleSystemBar = false
            var appCoversDisplay = false

            for (win in windows) {
                if (win.isEmpty) continue
                when (win.type) {
                    AccessibilityWindowInfo.TYPE_SYSTEM -> {
                        val isTopOrBottomBar =
                            (win.top <= EDGE_TOLERANCE_PX && win.width >= displayW * 0.4f && win.height <= displayH * 0.25f) ||
                                (win.bottom >= displayH - EDGE_TOLERANCE_PX && win.width >= displayW * 0.4f && win.height <= displayH * 0.25f) ||
                                (win.left <= EDGE_TOLERANCE_PX && win.height >= displayH * 0.4f && win.width <= displayW * 0.25f) ||
                                (win.right >= displayW - EDGE_TOLERANCE_PX && win.height >= displayH * 0.4f && win.width <= displayW * 0.25f)
                        if (isTopOrBottomBar) {
                            hasVisibleSystemBar = true
                        }
                    }

                    AccessibilityWindowInfo.TYPE_APPLICATION -> {
                        val pkgMatches = activePackage.isNullOrEmpty() ||
                            win.packageName == null ||
                            win.packageName == activePackage
                        if (pkgMatches && (win.isActive || win.isFocused || appWindowCount == 1)) {
                            val covers = win.left <= EDGE_TOLERANCE_PX &&
                                win.top <= EDGE_TOLERANCE_PX &&
                                win.right >= displayW - EDGE_TOLERANCE_PX &&
                                win.bottom >= displayH - EDGE_TOLERANCE_PX
                            if (covers) {
                                appCoversDisplay = true
                            }
                        }
                    }
                }
            }

            return appCoversDisplay && !hasVisibleSystemBar
        }
    }
}
