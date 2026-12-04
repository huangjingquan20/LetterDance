package com.letterdance.android.engine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CaretLocatorMultiAppTest {

    private val deterministicWidthMeasurer: (String, Float) -> Float = { text, fontPx ->
        var w = 0f
        var i = 0
        while (i < text.length) {
            val cp = Character.codePointAt(text, i)
            val count = Character.charCount(cp)
            w += when {
                count > 1 -> fontPx * 1.15f // Emoji 代理对
                cp > 0x2E80 -> fontPx * 1.0f // CJK 全角
                else -> fontPx * 0.55f // Latin / 数字 / 标点
            }
            i += count
        }
        w
    }

    @Test
    fun `app input profiles cover WeChat Douyin DeepSeek QQ XHS Doubao Kimi Compose WebView and generic`() {
        val wechat = AppInputProfile.resolve("com.tencent.mm", "com.tencent.mm.ui.widget.MMEditText")
        assertEquals("wechat", wechat.id)
        assertTrue(wechat.prefersMultiLine)
        assertTrue(wechat.supportsExtraDataCharLocation)

        val douyin = AppInputProfile.resolve("com.ss.android.ugc.aweme", "com.bytedance.ies.dmt.ui.widget.DmtEditText")
        assertEquals("douyin", douyin.id)
        assertTrue(douyin.prefersMultiLine)

        val douyinLite = AppInputProfile.resolve("com.ss.android.ugc.aweme.lite", "android.widget.EditText")
        assertEquals("douyin", douyinLite.id)

        val lynx = AppInputProfile.resolve("com.ss.android.ugc.aweme", "com.lynx.tasm.ui.LynxTextInput")
        assertEquals("lynx", lynx.id)
        assertFalse(lynx.supportsExtraDataCharLocation)
        assertTrue(lynx.looksLikeCustomCanvasOrWeb)

        val deepseek = AppInputProfile.resolve("com.deepseek.chat", "io.flutter.embedding.android.FlutterView")
        assertEquals("deepseek_flutter", deepseek.id)
        assertFalse(deepseek.supportsExtraDataCharLocation)
        assertTrue(deepseek.looksLikeCustomCanvasOrWeb)
        assertTrue(deepseek.prefersMultiLine)

        val qq = AppInputProfile.resolve("com.tencent.mobileqq", "android.widget.EditText")
        assertEquals("qq", qq.id)

        val xhs = AppInputProfile.resolve("com.xingin.xhs", null)
        assertEquals("xiaohongshu", xhs.id)

        val doubao = AppInputProfile.resolve("com.larus.nova", null)
        assertEquals("doubao", doubao.id)

        val kimi = AppInputProfile.resolve("com.moonshot.kimichat", null)
        assertEquals("kimi", kimi.id)

        val compose = AppInputProfile.resolve("com.example.app", "androidx.compose.ui.platform.AndroidComposeView")
        assertEquals("compose", compose.id)
        assertTrue(compose.supportsExtraDataCharLocation)

        val webview = AppInputProfile.resolve("com.example.browser", "android.webkit.WebView")
        assertEquals("webview_xweb", webview.id)
        assertTrue(webview.looksLikeCustomCanvasOrWeb)

        val xwebChild = AppInputProfile.resolve(
            packageName = "com.tencent.mm",
            className = "android.widget.EditText",
            parentClassName = "com.tencent.tbs.core.webkit.WebView",
        )
        assertEquals("webview_xweb", xwebChild.id)

        val generic = AppInputProfile.resolve("com.android.settings", "android.widget.EditText")
        assertEquals("generic", generic.id)
        assertTrue(generic.supportsExtraDataCharLocation)
        assertFalse(generic.looksLikeCustomCanvasOrWeb)
    }

    @Test
    fun `tier 1 translates local coordinates and interpolates missing neighbor rects`() {
        val nodeBounds = GlyphRect(left = 100f, top = 800f, right = 900f, bottom = 920f)
        val glyphs = listOf(
            AnalyzedGlyph("你", startIndex = 0, endIndex = 1, delayMs = 0),
            AnalyzedGlyph("好", startIndex = 1, endIndex = 2, delayMs = 0),
            AnalyzedGlyph("😀", startIndex = 2, endIndex = 4, delayMs = 0),
        )
        // 模拟 WebView 返回相对坐标 (top = 16 < 800 - 48) 且第 2 个字缺失（部分命中）
        val rawLocalRects = listOf<GlyphRect?>(
            GlyphRect(20f, 16f, 54f, 60f), // '你' -> 平移后 [120, 816, 154, 860]
            null, // '好' 缺失，需依据相邻 '你' 插值
            GlyphRect(90f, 16f, 130f, 60f), // '😀' 高代理 -> 平移后 [190, 816, 230, 860]
            null, // '😀' 低代理
        )

        val located = CaretLocator.resolveNativeOrInterpolated(
            rawRects = rawLocalRects,
            minStart = 0,
            glyphs = glyphs,
            nodeBounds = nodeBounds,
            fallbackFontPx = 36f,
            widthMeasurer = deterministicWidthMeasurer,
        )

        assertEquals(3, located.size)
        // '你' 准确平移到屏幕坐标
        assertEquals(120f, located[0].boundsRect().left, 0.01f)
        assertEquals(816f, located[0].boundsRect().top, 0.01f)
        // '好' 由左侧邻居 '你' 右边缘 (154f) 插值得到，且严格位于 nodeBounds 内
        assertEquals(154f, located[1].boundsRect().left, 0.01f)
        assertEquals(816f, located[1].boundsRect().top, 0.01f)
        assertTrue(located[1].boundsRect().right > 154f)
        // '😀' 准确平移到屏幕坐标
        assertEquals(190f, located[2].boundsRect().left, 0.01f)
        assertEquals(816f, located[2].boundsRect().top, 0.01f)
    }

    @Test
    fun `tier 2 static layout wraps mixed CJK Latin Emoji and scrolls viewport to bottom lines`() {
        val density = 2.0f
        val fontPx = 36f // estLineH = 45.36f
        // 4 行微信/DeepSeek 多行框：宽 360px, 高 200px (usableW ≈ 312px, usableH ≈ 168px)
        val nodeBounds = GlyphRect(left = 40f, top = 500f, right = 400f, bottom = 700f)
        val linesText = "第一行文本测试\n第二行Hello World\n第三行继续输入中\n第四行😀🎉测试\n第五行超长自动换行abcdefg"
        val targetStart = linesText.length - 1
        val glyphs = listOf(
            AnalyzedGlyph("g", startIndex = targetStart, endIndex = linesText.length, delayMs = 0),
        )

        // selectionEnd < 0 时自动使用 fallbackSelectionEnd (glyph.endIndex)
        val located = CaretLocator.locateFallbackPure(
            nodeBounds = nodeBounds,
            isMultiLine = true,
            selectionEnd = -1,
            afterText = linesText,
            glyphs = glyphs,
            density = density,
            fallbackFontPx = fontPx,
            isPassword = false,
            profile = AppInputProfile.WECHAT,
            widthMeasurer = deterministicWidthMeasurer,
        )

        assertEquals(1, located.size)
        val rect = located[0].boundsRect()
        // 粒子必须锚定在可见底行附近，且严格夹紧在 nodeBounds 内部
        assertTrue("Expected left >= 40, got ${rect.left}", rect.left >= nodeBounds.left)
        assertTrue("Expected right <= 400, got ${rect.right}", rect.right <= nodeBounds.right)
        assertTrue("Expected top >= 500, got ${rect.top}", rect.top >= nodeBounds.top)
        assertTrue("Expected bottom <= 700, got ${rect.bottom}", rect.bottom <= nodeBounds.bottom)
        assertTrue(
            "Expected scrolled bottom-line placement (top > 600), got ${rect.top}",
            rect.top > 600f,
        )
    }

    @Test
    fun `tier 2 single line centers vertically and scrolls horizontally to selectionEnd`() {
        val density = 2.0f
        val fontPx = 36f // estLineH = 45.36f, < 1.75 * 45.36 (79.38) -> 单行垂直居中
        val nodeBounds = GlyphRect(left = 50f, top = 300f, right = 350f, bottom = 370f)
        val longText = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
        val lastIdx = longText.length - 1
        val glyphs = listOf(
            AnalyzedGlyph("Z", startIndex = lastIdx, endIndex = longText.length, delayMs = 0),
        )

        val located = CaretLocator.locateFallbackPure(
            nodeBounds = nodeBounds,
            isMultiLine = false,
            selectionEnd = longText.length,
            afterText = longText,
            glyphs = glyphs,
            density = density,
            fallbackFontPx = fontPx,
            isPassword = false,
            profile = AppInputProfile.GENERIC,
            widthMeasurer = deterministicWidthMeasurer,
        )

        assertEquals(1, located.size)
        val rect = located[0].boundsRect()
        // 单行垂直居中检查
        val centerY = (rect.top + rect.bottom) * 0.5f
        assertEquals(nodeBounds.centerY, centerY, 2.0f)
        // 水平 scrollX 锚定在框右侧可视区，绝不溢出 nodeBounds
        assertTrue("Expected glyph near right visible end (>250), got ${rect.left}", rect.left > 250f)
        assertTrue(rect.right <= nodeBounds.right)
    }

    @Test
    fun `tier 4 ime anchor fallback produces clean strip strictly above imeTopPx`() {
        val imeTopPx = 1480
        val displayW = 1080
        val density = 2.5f
        val fontPx = 42f

        val strip = CaretLocator.buildImeAnchorStripBounds(
            imeTopPx = imeTopPx,
            displayWidthPx = displayW,
            density = density,
            fallbackFontPx = fontPx,
        )
        assertNotNull(strip)
        assertTrue(strip!!.bottom < imeTopPx.toFloat())
        assertTrue(strip.top >= 0f)
        assertTrue(strip.left > 0f && strip.right < displayW.toFloat())

        val located = CaretLocator.locateFallbackPure(
            nodeBounds = strip,
            isMultiLine = false,
            selectionEnd = 2,
            afterText = "hi",
            glyphs = listOf(AnalyzedGlyph("i", startIndex = 1, endIndex = 2, delayMs = 0)),
            density = density,
            fallbackFontPx = fontPx,
            isPassword = false,
            profile = AppInputProfile.DEEPSEEK_FLUTTER,
            forceSingleLineCenter = true,
            widthMeasurer = deterministicWidthMeasurer,
        )
        assertEquals(1, located.size)
        val rect = located[0].boundsRect()
        assertTrue(rect.bottom <= imeTopPx.toFloat())
        assertTrue(rect.left >= strip.left && rect.right <= strip.right)
    }

    @Test
    fun `password fields never locate or emit glyphs in pure fallback`() {
        val nodeBounds = GlyphRect(left = 50f, top = 300f, right = 350f, bottom = 370f)
        val located = CaretLocator.locateFallbackPure(
            nodeBounds = nodeBounds,
            isMultiLine = false,
            selectionEnd = 1,
            afterText = "a",
            glyphs = listOf(AnalyzedGlyph("●", startIndex = 0, endIndex = 1, delayMs = 0)),
            density = 2.0f,
            fallbackFontPx = 36f,
            isPassword = true,
            profile = AppInputProfile.GENERIC,
            widthMeasurer = deterministicWidthMeasurer,
        )
        assertTrue(located.isEmpty())
    }

    private fun LocatedGlyph.boundsRect(): GlyphRect {
        // 注意：在 JVM 单元测试中 android.graphics.RectF 字段可能返回 0，
        // 但 resolveNativeOrInterpolated 与 locateFallbackPure 直接赋值 RectF.left/top/right/bottom 字段。
        return GlyphRect(screenRect.left, screenRect.top, screenRect.right, screenRect.bottom)
    }
}
