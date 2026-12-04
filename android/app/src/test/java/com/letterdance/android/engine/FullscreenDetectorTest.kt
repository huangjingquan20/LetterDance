package com.letterdance.android.engine

import android.view.accessibility.AccessibilityWindowInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FullscreenDetectorTest {

    @Test
    fun `ime over fullscreen short video never suppresses typing`() {
        val displayW = 1080
        val displayH = 2400
        val windows = listOf(
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.ss.android.ugc.aweme",
            ),
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_INPUT_METHOD,
                left = 0,
                top = 1480,
                right = displayW,
                bottom = displayH,
                isActive = false,
                isFocused = false,
            ),
        )

        assertFalse(
            FullscreenDetector.isFullscreenFromWindows(
                windows = windows,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.ss.android.ugc.aweme",
            ),
        )
        assertEquals(1480, EditableNodeResolver.computeImeTopPxFromWindows(windows))
    }

    @Test
    fun `bottom comment sheet dialog over fullscreen video is not treated as fullscreen`() {
        val displayW = 1080
        val displayH = 2400
        val windows = listOf(
            // 底层全屏视频窗口已失去焦点
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = false,
                isFocused = false,
                packageName = "com.ss.android.ugc.aweme",
            ),
            // 底部评论弹窗高度 900px (< 85% * 2400)
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 1500,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.ss.android.ugc.aweme",
            ),
        )

        assertFalse(
            FullscreenDetector.isFullscreenFromWindows(
                windows = windows,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.ss.android.ugc.aweme",
            ),
        )
    }

    @Test
    fun `true fullscreen game without system bars or ime returns true`() {
        val displayW = 2400
        val displayH = 1080
        val windows = listOf(
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.tencent.tmgp.sgame",
            ),
            // 仅一个高度 <= 80 的不可见或微条窗口不视为弹出键盘
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_INPUT_METHOD,
                left = 0,
                top = 1040,
                right = displayW,
                bottom = 1080,
            ),
        )

        assertTrue(
            FullscreenDetector.isFullscreenFromWindows(
                windows = windows,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.tencent.tmgp.sgame",
            ),
        )
        assertEquals(0, EditableNodeResolver.computeImeTopPxFromWindows(windows))
    }

    @Test
    fun `edge to edge normal app with system status bar returns false`() {
        val displayW = 1080
        val displayH = 2400
        val windows = listOf(
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_SYSTEM,
                left = 0,
                top = 0,
                right = displayW,
                bottom = 96,
            ),
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.tencent.mm",
            ),
        )

        assertFalse(
            FullscreenDetector.isFullscreenFromWindows(
                windows = windows,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.tencent.mm",
            ),
        )
    }

    @Test
    fun `editable candidate scorer picks tightest focused editable descendant and clamps above ime`() {
        val candidates = listOf(
            // 大容器伪可编辑包装层
            EditableCandidateInfo(
                id = 1,
                isEditable = true,
                isFocused = false,
                hasSetTextAction = true,
                looksEditableClass = false,
                matchesEventText = false,
                left = 0,
                top = 0,
                right = 1080,
                bottom = 2200,
                depth = 1,
            ),
            // 紧凑聚焦输入框
            EditableCandidateInfo(
                id = 2,
                isEditable = true,
                isFocused = true,
                hasSetTextAction = true,
                looksEditableClass = true,
                matchesEventText = true,
                left = 48,
                top = 1280,
                right = 920,
                bottom = 1410,
                depth = 4,
            ),
            // 另一个未聚焦但更小的输入框
            EditableCandidateInfo(
                id = 3,
                isEditable = true,
                isFocused = false,
                hasSetTextAction = true,
                looksEditableClass = true,
                matchesEventText = false,
                left = 48,
                top = 200,
                right = 500,
                bottom = 280,
                depth = 3,
            ),
        )

        val winner = EditableNodeResolver.selectBestCandidate(candidates)
        assertNotNull(winner)
        assertEquals(2, winner!!.id)

        // 高容器底边应被夹紧到软键盘上方 imeTopPx
        val clamped = EditableNodeResolver.clampBoundsAboveIme(
            left = 0,
            top = 120,
            right = 1080,
            bottom = 2400,
            imeTopPx = 1450,
        )
        assertEquals(1450f, clamped.bottom, 0.01f)
        assertEquals(120f, clamped.top, 0.01f)
    }
}
