package com.letterdance.android.engine

import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.config.PasswordMaskMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TextChangeAnalyzerTest {

    @Test
    fun `password mode always returns CancelAll and never emits bullets or reads text`() {
        val bulletCfg = LetterDanceConfig(passwordMaskMode = PasswordMaskMode.BULLET, staggerMs = 26)
        val disableCfg = LetterDanceConfig(passwordMaskMode = PasswordMaskMode.DISABLE, staggerMs = 26)

        for (cfg in listOf(bulletCfg, disableCfg)) {
            // 纯删除 -> CancelAll
            assertEquals(
                TextChangeResult.CancelAll,
                TextChangeAnalyzer.analyze(
                    beforeText = "secret_should_never_be_read",
                    afterText = "secret_should_never_be_rea",
                    config = cfg,
                    isPassword = true,
                    addedCount = 0,
                    removedCount = 1,
                    fromIndex = 26,
                ),
            )

            // 新增 0..8 字符（包括单字输入、2 字输入与粘贴）一律 CancelAll，绝不生成 '●' 粒子
            for (added in listOf(0, 1, 2, 3, 8)) {
                assertEquals(
                    TextChangeResult.CancelAll,
                    TextChangeAnalyzer.analyze(
                        beforeText = "myRealSecret",
                        afterText = "myRealSecret!",
                        config = cfg,
                        isPassword = true,
                        addedCount = added,
                        removedCount = 0,
                        fromIndex = 4,
                    ),
                )
                assertEquals(
                    TextChangeResult.CancelAll,
                    TextChangeAnalyzer.analyzePassword(
                        addedCount = added,
                        removedCount = 0,
                        fromIndex = 0,
                        config = cfg,
                    ),
                )
            }
        }
    }

    @Test
    fun `surrogate pair emoji diff never splits utf16 surrogate pairs`() {
        val cfg = LetterDanceConfig()

        // 两个共享高代理 (\uD83D) 的 emoji 替换
        val replacedHigh = TextChangeAnalyzer.analyze("😀", "😁", cfg) as TextChangeResult.SpawnBatch
        assertEquals(1, replacedHigh.glyphs.size)
        assertEquals("😁", replacedHigh.glyphs[0].text)
        assertEquals(0, replacedHigh.glyphs[0].startIndex)
        assertEquals(2, replacedHigh.glyphs[0].endIndex)

        // 两个共享低代理 (\uDE00) 的代理对替换
        val replacedLow = TextChangeAnalyzer.analyze("\uD83D\uDE00", "\uD83E\uDE00", cfg) as TextChangeResult.SpawnBatch
        assertEquals(1, replacedLow.glyphs.size)
        assertEquals("\uD83E\uDE00", replacedLow.glyphs[0].text)
        assertEquals(0, replacedLow.glyphs[0].startIndex)
        assertEquals(2, replacedLow.glyphs[0].endIndex)

        // 在已有 emoji 后继续追加新 emoji
        val appended = TextChangeAnalyzer.analyze("hi 😀", "hi 😀🎉", cfg) as TextChangeResult.SpawnBatch
        assertEquals(1, appended.glyphs.size)
        assertEquals("🎉", appended.glyphs[0].text)
        assertEquals(5, appended.glyphs[0].startIndex)
        assertEquals(7, appended.glyphs[0].endIndex)

        // 删除 emoji -> CancelAll
        assertEquals(TextChangeResult.CancelAll, TextChangeAnalyzer.analyze("hi 😀", "hi ", cfg))
    }

    @Test
    fun `deletion newline whitespace and bulk paste rules match desktop`() {
        val cfg = LetterDanceConfig()

        assertEquals(TextChangeResult.CancelAll, TextChangeAnalyzer.analyze("hello", "hell", cfg))
        assertEquals(TextChangeResult.CancelAll, TextChangeAnalyzer.analyze("hello", "", cfg))
        assertEquals(TextChangeResult.CancelAll, TextChangeAnalyzer.analyze("hello", "hello\n", cfg))
        assertEquals(TextChangeResult.CancelAll, TextChangeAnalyzer.analyze("hello", "hello\r\n", cfg))

        // 纯空白不打断现有粒子
        assertEquals(TextChangeResult.NoOp, TextChangeAnalyzer.analyze("hello", "hello ", cfg))
        assertEquals(TextChangeResult.NoOp, TextChangeAnalyzer.analyze("hello", "hello   ", cfg))

        // 大段粘贴 (>12 code points) -> CancelAll
        assertEquals(
            TextChangeResult.CancelAll,
            TextChangeAnalyzer.analyze("hi ", "hi 1234567890123", cfg),
        )
        // 初次聚焦长文本保护
        assertEquals(
            TextChangeResult.CancelAll,
            TextChangeAnalyzer.analyze("", "1234567890123", cfg),
        )
        // 12 个 emoji (= 12 code points, 24 UTF-16 chars) 不超过阈值，仍可正常分析
        val twelveEmoji = "😀".repeat(12)
        val okEmoji = TextChangeAnalyzer.analyze("", twelveEmoji, cfg)
        assertTrue(okEmoji is TextChangeResult.SpawnBatch)
        assertEquals(12, (okEmoji as TextChangeResult.SpawnBatch).glyphs.size)
    }

    @Test
    fun `ime chinese commit detects pinyin replacement and sets delay to zero`() {
        val cfg = LetterDanceConfig(staggerMs = 26)

        val commit = TextChangeAnalyzer.analyze("wo ni'hao ", "wo 你好", cfg) as TextChangeResult.SpawnBatch
        assertTrue(commit.isImeCommit)
        assertEquals(listOf("你", "好"), commit.glyphs.map { it.text })
        assertEquals(listOf(3, 4), commit.glyphs.map { it.startIndex })
        assertEquals(listOf(0, 0), commit.glyphs.map { it.delayMs })

        // 8 字长词中文整词上屏
        val longCommit = TextChangeAnalyzer.analyze(
            "jintiantianqi",
            "今天天气真的很好",
            cfg,
        ) as TextChangeResult.SpawnBatch
        assertTrue(longCommit.isImeCommit)
        assertEquals(8, longCommit.glyphs.size)
        assertTrue(longCommit.glyphs.all { it.delayMs == 0 })

        // 仅剥离拼音撇号时不重复上浮
        assertEquals(
            TextChangeResult.NoOp,
            TextChangeAnalyzer.analyze("ha'ha'ha", "hahaha", cfg),
        )
    }

    @Test
    fun `imeShowPinyin false skips composing or replacing ascii pinyin while keeping english and hanzi`() {
        val hidePinyinCfg = LetterDanceConfig(imeShowPinyin = false, staggerMs = 26)

        // 组词中的 ASCII 拼音字母及分词撇号插入跳过
        assertEquals(
            TextChangeResult.NoOp,
            TextChangeAnalyzer.analyze("n", "ni", hidePinyinCfg, isPinyinComposing = true),
        )
        assertEquals(
            TextChangeResult.NoOp,
            TextChangeAnalyzer.analyze("nih", "ni'h", hidePinyinCfg, isPinyinComposing = true),
        )
        // 替换拼音串（无 composing 标志时也可识别拼音替换）跳过
        assertEquals(
            TextChangeResult.NoOp,
            TextChangeAnalyzer.analyze("nih", "ni'a", hidePinyinCfg, isPinyinComposing = false),
        )

        // 最终汉字上屏仍正常生效
        val committed = TextChangeAnalyzer.analyze("ni'hao", "你好", hidePinyinCfg) as TextChangeResult.SpawnBatch
        assertTrue(committed.isImeCommit)
        assertEquals(listOf("你", "好"), committed.glyphs.map { it.text })

        // 非组词状态的常规英文输入仍正常生效
        val english = TextChangeAnalyzer.analyze("he", "hel", hidePinyinCfg, isPinyinComposing = false)
            as TextChangeResult.SpawnBatch
        assertFalse(english.isImeCommit)
        assertEquals(listOf("l"), english.glyphs.map { it.text })
    }

    @Test
    fun `regular multi char insert emits staggered delays`() {
        val cfg = LetterDanceConfig(staggerMs = 26)
        val result = TextChangeAnalyzer.analyze("a", "a bc", cfg) as TextChangeResult.SpawnBatch
        assertFalse(result.isImeCommit)
        assertEquals(listOf("b", "c"), result.glyphs.map { it.text })
        assertEquals(listOf(2, 3), result.glyphs.map { it.startIndex })
        assertEquals(listOf(0, 26), result.glyphs.map { it.delayMs })
    }
}
