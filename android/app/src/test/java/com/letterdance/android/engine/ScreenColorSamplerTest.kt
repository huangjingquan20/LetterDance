package com.letterdance.android.engine

import com.letterdance.android.config.LetterDanceConfig
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ScreenColorSamplerTest {

    @Test
    fun `fallbackColors strictly locks to pure white mask and dark ink text`() {
        val masked = ScreenColorSampler.fallbackColors(enableBgMask = true)
        assertTrue(masked.bgColorValid)
        assertEquals(0xFFFFFFFF.toInt(), masked.bgColor)
        assertEquals(LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT, masked.fgColor)

        val unmasked = ScreenColorSampler.fallbackColors(enableBgMask = false)
        assertFalse(unmasked.bgColorValid)
        assertEquals(0, unmasked.bgColor)
        assertEquals(LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT, unmasked.fgColor)
    }

    @Test
    fun `uniform light and dark backgrounds produce bgColorValid true with contrasting fg`() {
        val lightPixels = IntArray(8) { 0xFFFAFAFC.toInt() }
        val lightRes = ScreenColorSampler.evaluateBorderUniformity(lightPixels, enableBgMask = true)
        assertTrue(lightRes.bgColorValid)
        assertEquals(0xFFFAFAFC.toInt(), lightRes.bgColor)
        assertEquals(0xFF111827.toInt(), lightRes.fgColor)

        val darkPixels = IntArray(8) { 0xFF1E1E22.toInt() }
        val darkRes = ScreenColorSampler.evaluateBorderUniformity(darkPixels, enableBgMask = true)
        assertTrue(darkRes.bgColorValid)
        assertEquals(0xFF1E1E22.toInt(), darkRes.bgColor)
        assertEquals(0xFFF9FAFB.toInt(), darkRes.fgColor)

        // 边界色差刚好 18 仍判定均匀
        val edgePixels = intArrayOf(0xFF808080.toInt(), 0xFF928080.toInt())
        val edgeRes = ScreenColorSampler.evaluateBorderUniformity(edgePixels, enableBgMask = true)
        assertTrue(edgeRes.bgColorValid)
    }

    @Test
    fun `gradient or textured border falls back to pure white when mask enabled and unmasked dark ink when disabled`() {
        val gradientPixels = intArrayOf(0xFF808080.toInt(), 0xFF938080.toInt()) // spread = 19 > 18

        val maskedFallback = ScreenColorSampler.evaluateBorderUniformity(gradientPixels, enableBgMask = true)
        assertTrue(maskedFallback.bgColorValid)
        assertEquals(0xFFFFFFFF.toInt(), maskedFallback.bgColor)
        assertEquals(0xFF111827.toInt(), maskedFallback.fgColor)

        val unmaskedFallback = ScreenColorSampler.evaluateBorderUniformity(gradientPixels, enableBgMask = false)
        assertFalse(unmaskedFallback.bgColorValid)
        assertEquals(0, unmaskedFallback.bgColor)
        assertEquals(0xFF111827.toInt(), unmaskedFallback.fgColor)
    }

    @Test
    fun `calibrateMarginsFromPixels detects left margin and line height clamped within 6dp to 24dp`() {
        val density = 2.0f
        val width = 100
        val height = 60
        val bg = 0xFFFFFFFF.toInt()
        val ink = 0xFF111827.toInt()
        val pixels = IntArray(width * height) { bg }

        // 在 x = 28..48 (14dp..24dp), y = 12..42 (高度 31px) 绘制模拟文字像素块
        for (y in 12..42) {
            for (x in 28..48) {
                pixels[y * width + x] = ink
            }
        }

        val calibration = ScreenColorSampler.calibrateMarginsFromPixels(
            pixels = pixels,
            width = width,
            height = height,
            bgColor = bg,
            density = density,
            nowMs = 1234L,
        )
        assertNotNull(calibration)
        assertEquals(28f, calibration!!.padLeftPx, 0.01f)
        assertNotNull(calibration.lineHeightPx)
        assertTrue(calibration.lineHeightPx!! in 30f..50f)
        assertEquals(1234L, calibration.timestampMs)

        // 水平边距夹紧校验 [6dp, 24dp]
        assertEquals(12f, ScreenColorSampler.clampHorizontalMarginPx(2f, density), 0.01f)
        assertEquals(48f, ScreenColorSampler.clampHorizontalMarginPx(80f, density), 0.01f)

        // 全白无文字区域返回 null
        val blankPixels = IntArray(width * height) { bg }
        assertNull(
            ScreenColorSampler.calibrateMarginsFromPixels(
                pixels = blankPixels,
                width = width,
                height = height,
                bgColor = bg,
                density = density,
            ),
        )
    }
}
