package com.letterdance.android.service

import android.text.InputType
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.TextChangeAnalyzer
import com.letterdance.android.engine.TextChangeResult
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ServiceAfterTextSelectionTest {

    @Test
    fun `rapid 14 char burst preserves all 14 glyphs even when live node text races ahead`() {
        val cfg = LetterDanceConfig()
        val initial = "dance"
        val burst = "abcdefghijklm1"
        val liveNodeText = initial + burst // 19 chars already landed in EditText before Event #1 runs

        var cachedBefore: String? = initial
        var totalSpawned = 0

        for (i in burst.indices) {
            val prevSnapshot = initial + burst.substring(0, i)
            val eventSnapshot = initial + burst.substring(0, i + 1)
            val afterText = LetterDanceAccessibilityService.selectSafeAfterText(
                eventText = eventSnapshot,
                nodeText = liveNodeText,
                eventBeforeText = prevSnapshot,
                cachedBeforeText = cachedBefore,
                fromIndex = prevSnapshot.length,
                addedCount = 1,
                removedCount = 0,
                isPassword = false,
            )
            assertEquals(eventSnapshot, afterText)

            val result = TextChangeAnalyzer.analyze(
                beforeText = cachedBefore,
                afterText = afterText,
                config = cfg,
                isPassword = false,
                isPinyinComposing = false,
            )
            cachedBefore = afterText
            assertTrue("Expected SpawnBatch at index $i, got $result", result is TextChangeResult.SpawnBatch)
            totalSpawned += (result as TextChangeResult.SpawnBatch).glyphs.size
        }

        assertEquals(14, totalSpawned)
    }

    @Test
    fun `cold start incremental snapshot beats raced nodeText while delta-only webview falls back to nodeText`() {
        // 冷启动无 beforeText/cachedBefore 时，合法增量快照优先于抢跑的 live nodeText
        val coldSnapshot = LetterDanceAccessibilityService.selectSafeAfterText(
            eventText = "dancea",
            nodeText = "danceabcdefghijklm1",
            eventBeforeText = null,
            cachedBeforeText = null,
            fromIndex = 5,
            addedCount = 1,
            removedCount = 0,
            isPassword = false,
        )
        assertEquals("dancea", coldSnapshot)

        // WebView 仅传增量字符 "x" 时（长度不符合 full snapshot），回退至 nodeText
        val webViewDelta = LetterDanceAccessibilityService.selectSafeAfterText(
            eventText = "x",
            nodeText = "xhello",
            eventBeforeText = null,
            cachedBeforeText = "hello",
            fromIndex = 0,
            addedCount = 1,
            removedCount = 0,
            isPassword = false,
        )
        assertEquals("xhello", webViewDelta)

        // 密码框恒返回空字符串，绝不读取文本
        val pwd = LetterDanceAccessibilityService.selectSafeAfterText(
            eventText = "secret",
            nodeText = "secret",
            eventBeforeText = "secre",
            cachedBeforeText = "secre",
            fromIndex = 5,
            addedCount = 1,
            removedCount = 0,
            isPassword = true,
        )
        assertEquals("", pwd)
    }

    @Test
    fun `ime commit followed immediately by next keystroke preserves ime commit snapshot`() {
        val after = LetterDanceAccessibilityService.selectSafeAfterText(
            eventText = "wo 你好",
            nodeText = "wo 你好a",
            eventBeforeText = "wo ni'hao ",
            cachedBeforeText = "wo ni'hao ",
            fromIndex = 3,
            addedCount = 2,
            removedCount = 7,
            isPassword = false,
        )
        assertEquals("wo 你好", after)
        val res = TextChangeAnalyzer.analyze("wo ni'hao ", after, LetterDanceConfig())
        assertTrue(res is TextChangeResult.SpawnBatch && res.isImeCommit)
        assertEquals(2, (res as TextChangeResult.SpawnBatch).glyphs.size)
    }

    @Test
    fun `isPasswordInputType detects all password variations without false positives`() {
        // 4 种系统密码 InputType 均需精准识别（含附加标志位）
        assertTrue(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD,
            ),
        )
        assertTrue(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
            ),
        )
        assertTrue(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD,
            ),
        )
        assertTrue(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD,
            ),
        )
        assertTrue(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or
                    InputType.TYPE_TEXT_VARIATION_PASSWORD or
                    InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS,
            ),
        )

        // 普通文本、邮箱、URI（与 NUMBER_PASSWORD 共享 0x10 变体位）及纯数字不能误判为密码框
        assertFalse(LetterDanceAccessibilityService.isPasswordInputType(InputType.TYPE_NULL))
        assertFalse(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_NORMAL,
            ),
        )
        assertFalse(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS,
            ),
        )
        assertFalse(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_WEB_EMAIL_ADDRESS,
            ),
        )
        assertFalse(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI,
            ),
        )
        assertFalse(
            LetterDanceAccessibilityService.isPasswordInputType(
                InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_NORMAL,
            ),
        )
        assertFalse(LetterDanceAccessibilityService.isPasswordInputType(InputType.TYPE_CLASS_PHONE))
        assertFalse(LetterDanceAccessibilityService.isPasswordField(null, null))
    }
}
