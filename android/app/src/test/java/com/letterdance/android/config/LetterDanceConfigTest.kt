package com.letterdance.android.config

import com.letterdance.android.service.ServiceDiagnostics
import com.letterdance.android.service.ServiceStateBridge
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LetterDanceConfigTest {
    @Test
    fun `defaults match desktop contract`() {
        val cfg = LetterDanceConfig()
        assertEquals(5, cfg.configVersion)
        assertTrue(cfg.enabled)
        assertEquals(PerformanceTier.BALANCED, cfg.performanceTier)
        assertEquals(8L, PerformanceTier.HIGH.frameIntervalMs)
        assertEquals(16L, PerformanceTier.BALANCED.frameIntervalMs)
        assertEquals(33L, PerformanceTier.ECO.frameIntervalMs)
        assertEquals(220, cfg.durationMs)
        assertEquals(7.0f, cfg.floatDistanceDp, 0.001f)
        assertEquals(0.0f, cfg.jitterAmplitudeDp, 0.001f)
        assertEquals(0.0f, cfg.jitterRotationDeg, 0.001f)
        assertEquals(26, cfg.staggerMs)
        assertTrue(cfg.enableBgMask)
        assertEquals(18.0f, cfg.fontSizeSp, 0.001f)
        assertEquals("#FFFFFF", cfg.primaryColorHex)
        assertEquals(0xFFFFFFFF.toInt(), LetterDanceConfig.DEFAULT_PRIMARY_COLOR_INT)
        assertEquals(0xFF111827.toInt(), LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT)
        assertEquals(1.0f, cfg.opacity, 0.001f)
        assertEquals(PasswordMaskMode.DISABLE, cfg.passwordMaskMode)
        assertTrue(cfg.imeShowPinyin)
        assertTrue(cfg.autoDisableFullscreen)
        assertTrue(cfg.keepAliveNotification)
        assertFalse(cfg.bootAutoStart)
        assertEquals(3, LetterDanceConfig.MAX_CONCURRENT_GLYPHS)
        assertEquals(8, LetterDanceConfig.MAX_IME_COMMIT_GLYPHS)
        assertEquals(12, LetterDanceConfig.MAX_BULK_INSERT_CHARS)
        assertEquals(30_000L, LetterDanceConfig.RECENT_RECT_COOLDOWN_MS)
    }

    @Test
    fun `sanitized handles NaN Infinity and out-of-range values safely`() {
        val dirty = LetterDanceConfig(
            durationMs = 9999,
            floatDistanceDp = Float.NaN,
            jitterAmplitudeDp = Float.POSITIVE_INFINITY,
            jitterRotationDeg = Float.NEGATIVE_INFINITY,
            staggerMs = -5,
            fontSizeSp = Float.NaN,
            primaryColorHex = "not-a-color",
            opacity = Float.POSITIVE_INFINITY,
            passwordMaskMode = PasswordMaskMode.BULLET,
            blacklistPackages = setOf("  com.example.app ", " "),
        )
        val clean = dirty.sanitized()
        assertEquals(600, clean.durationMs)
        assertEquals(7.0f, clean.floatDistanceDp, 0.001f)
        assertEquals(0.0f, clean.jitterAmplitudeDp, 0.001f)
        assertEquals(0.0f, clean.jitterRotationDeg, 0.001f)
        assertEquals(0, clean.staggerMs)
        assertEquals(18.0f, clean.fontSizeSp, 0.001f)
        assertEquals("#FFFFFF", clean.primaryColorHex)
        assertEquals(1.0f, clean.opacity, 0.001f)
        assertEquals(PasswordMaskMode.DISABLE, clean.passwordMaskMode)
        assertEquals(setOf("com.example.app"), clean.blacklistPackages)

        // 旧版蓝色或任意自定义色在 sanitized() 时强制归一化为纯白 #FFFFFF；密码模式强制归一化为 DISABLE
        assertEquals("#FFFFFF", LetterDanceConfig(primaryColorHex = "#3B82F6").sanitized().primaryColorHex)
        assertEquals("#FFFFFF", LetterDanceConfig(primaryColorHex = "#10B981").sanitized().primaryColorHex)
        assertEquals(
            PasswordMaskMode.DISABLE,
            LetterDanceConfig(passwordMaskMode = PasswordMaskMode.BULLET).sanitized().passwordMaskMode,
        )
    }

    @Test
    fun `parseHexColorInt strictly checks ASCII 6 hex digits`() {
        assertEquals(0xFF3B82F6.toInt(), LetterDanceConfig.parseHexColorInt("#3b82f6"))
        assertEquals(0xFF3B82F6.toInt(), LetterDanceConfig.parseHexColorInt(" 3B82F6 "))
        assertNull(LetterDanceConfig.parseHexColorInt("#+12345"))
        assertNull(LetterDanceConfig.parseHexColorInt("#12345"))
        assertNull(LetterDanceConfig.parseHexColorInt("#1234567"))
        assertNull(LetterDanceConfig.parseHexColorInt("#中文测试12"))
        assertNull(LetterDanceConfig.parseHexColorInt(""))

        val rgb = LetterDanceConfig(primaryColorHex = "#FF8000").parsePrimaryColorRgb()
        assertEquals(Triple(255, 128, 0), rgb)
    }

    @Test
    fun `blacklist matching is case insensitive`() {
        val cfg = LetterDanceConfig()
        assertTrue(cfg.isPackageBlacklisted("COM.AGILEBITS.ONEPASSWORD"))
        assertTrue(cfg.isPackageBlacklisted(" com.mihoyo.yuanshen "))
        assertFalse(cfg.isPackageBlacklisted("com.whatsapp"))
        assertFalse(cfg.isPackageBlacklisted("  "))
    }

    @Test
    fun `presets apply cleanly and json roundtrip preserves fields`() {
        assertEquals(4, AnimationPreset.ALL.size)
        val repo = ConfigRepository.createInMemoryForTest()
        repo.update { AnimationPreset.BOUNCY_JOY.applyTo(it).copy(primaryColorHex = "#10b981") }
        assertEquals(AnimationPreset.BOUNCY_JOY, AnimationPreset.matchingOrNull(repo.current()))

        val json = repo.exportJson()
        val repo2 = ConfigRepository.createInMemoryForTest()
        val imported = repo2.importJson("\uFEFF$json")
        assertTrue(imported.isSuccess)
        assertEquals(repo.current(), imported.getOrNull())
        assertEquals("#FFFFFF", repo2.current().primaryColorHex)

        // 导入旧版含 #3B82F6 与 "bullet" 密码模式的 JSON 也自动归一化为纯白 #FFFFFF 与 DISABLE
        val legacyJson = json
            .replace("#FFFFFF", "#3B82F6")
            .replace("\"password_mask_mode\": \"disable\"", "\"password_mask_mode\": \"bullet\"")
        val legacyImported = repo2.importJson(legacyJson)
        assertTrue(legacyImported.isSuccess)
        assertEquals("#FFFFFF", repo2.current().primaryColorHex)
        assertEquals(PasswordMaskMode.DISABLE, repo2.current().passwordMaskMode)

        // PasswordMaskMode.fromWireValue 保持向后兼容解析，但未知值回退为 DISABLE
        assertEquals(PasswordMaskMode.BULLET, PasswordMaskMode.fromWireValue("bullet"))
        assertEquals(PasswordMaskMode.DISABLE, PasswordMaskMode.fromWireValue("disable"))
        assertEquals(PasswordMaskMode.DISABLE, PasswordMaskMode.fromWireValue("pulse_only"))
        assertEquals(PasswordMaskMode.DISABLE, PasswordMaskMode.fromWireValue("unknown"))
        assertEquals(PasswordMaskMode.DISABLE, PasswordMaskMode.fromWireValue(null))

        val bad = repo2.importJson("{not valid json")
        assertTrue(bad.isFailure)
        assertNotNull(bad.exceptionOrNull())
    }

    @Test
    fun `service state bridge tracks connection diagnostics and callbacks`() {
        ServiceStateBridge.clearServiceCallbacks()
        ServiceStateBridge.setServiceConnected(false)
        assertFalse(ServiceStateBridge.isGloballyActive(true))

        var canceled = 0
        var toggled = 0
        var opened = 0
        ServiceStateBridge.registerServiceCallbacks(
            onCancelAll = { canceled++ },
            onToggleEnabled = { toggled++ },
            onOpenSettings = { opened++ },
        )
        ServiceStateBridge.setServiceConnected(true)
        assertTrue(ServiceStateBridge.isGloballyActive(true))
        assertFalse(ServiceStateBridge.isGloballyActive(false))

        ServiceStateBridge.updateDiagnostics {
            it.copy(globallyActive = true, overlayVisible = true, activeParticleCount = 2)
        }
        assertEquals(2, ServiceStateBridge.diagnostics.value.activeParticleCount)

        ServiceStateBridge.requestCancelAll()
        ServiceStateBridge.requestToggleEnabled()
        ServiceStateBridge.requestOpenSettings()
        assertEquals(1, canceled)
        assertEquals(1, toggled)
        assertEquals(1, opened)

        ServiceStateBridge.setServiceConnected(false)
        assertEquals(
            ServiceDiagnostics(connected = false, globallyActive = false, overlayVisible = false, activeParticleCount = 0),
            ServiceStateBridge.diagnostics.value,
        )
        ServiceStateBridge.clearServiceCallbacks()
    }
}
