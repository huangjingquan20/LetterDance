package com.letterdance.android.engine

import com.letterdance.android.config.LetterDanceConfig

/**
 * Diff 分析后提取出的待发射字符单元（UTF-16 索引区间精确对应 `afterText`）。
 */
data class AnalyzedGlyph(
    val text: String,
    val startIndex: Int,
    val endIndex: Int,
    val delayMs: Int,
)

/**
 * 文本变更分析输出指令。
 */
sealed interface TextChangeResult {
    data object NoOp : TextChangeResult
    data object CancelAll : TextChangeResult
    data class SpawnBatch(
        val glyphs: List<AnalyzedGlyph>,
        val isImeCommit: Boolean,
        val isPasswordBullet: Boolean = false,
    ) : TextChangeResult
}

/**
 * 纯 Kotlin 文本 Diff 与输入法/密码隐私分类器（无 Android 运行时依赖，支持完整 JVM 单元测试）。
 *
 * 隐私不变量：当 `isPassword == true` 时，绝不读取、索引、存储或返回 `beforeText` / `afterText` 的任何字符。
 */
object TextChangeAnalyzer {

    /**
     * 纯密码框变更分析：无论增删字符数量或配置如何，始终返回 [TextChangeResult.CancelAll]
     * 以彻底禁用密码框动效，且绝不触及 `beforeText` / `afterText` 任何字符。
     */
    @Suppress("UNUSED_PARAMETER")
    fun analyzePassword(
        addedCount: Int,
        removedCount: Int,
        fromIndex: Int,
        config: LetterDanceConfig,
    ): TextChangeResult = TextChangeResult.CancelAll

    /**
     * 分析文本前后变化并返回对应动画指令。
     *
     * @param isPassword 若为 `true`，优先走密码分支且绝不读取 `beforeText` / `afterText` 内容。
     * @param addedCount 仅在 `isPassword == true` 时使用的新增字符数。
     * @param removedCount 仅在 `isPassword == true` 时使用的删除字符数。
     * @param fromIndex 仅在 `isPassword == true` 时使用的变更起始下标。
     * @param isPinyinComposing 调用方是否观测到处于 CJK 拼音预编辑状态。
     */
    fun analyze(
        beforeText: String?,
        afterText: String?,
        config: LetterDanceConfig,
        isPassword: Boolean = false,
        addedCount: Int = 0,
        removedCount: Int = 0,
        fromIndex: Int = 0,
        isPinyinComposing: Boolean = false,
    ): TextChangeResult {
        if (isPassword) {
            return analyzePassword(
                addedCount = addedCount,
                removedCount = removedCount,
                fromIndex = fromIndex,
                config = config,
            )
        }

        val cleanCfg = config.sanitized()
        val before = beforeText.orEmpty()
        val after = afterText.orEmpty()
        if (before == after) {
            return TextChangeResult.NoOp
        }

        // 初次聚焦已有长文本的输入框冷启动保护
        if (before.isEmpty() && Character.codePointCount(after, 0, after.length) > LetterDanceConfig.MAX_BULK_INSERT_CHARS) {
            return TextChangeResult.CancelAll
        }

        val (prefix, beforeEnd, afterEnd) = computeSurrogateSafeDiffBounds(before, after)
        val removed = before.substring(prefix, beforeEnd)
        val inserted = after.substring(prefix, afterEnd)

        if (inserted.isEmpty()) {
            return if (removed.isNotEmpty()) {
                TextChangeResult.CancelAll
            } else {
                TextChangeResult.NoOp
            }
        }

        // 回车/换行立即清空既有粒子并静默
        if (inserted.indexOf('\n') >= 0 || inserted.indexOf('\r') >= 0) {
            return TextChangeResult.CancelAll
        }

        // 大段粘贴/自动填充保护（超过 12 个 code point）
        val insertedCodePoints = Character.codePointCount(inserted, 0, inserted.length)
        if (insertedCodePoints > LetterDanceConfig.MAX_BULK_INSERT_CHARS) {
            return TextChangeResult.CancelAll
        }

        // 回车直接提交英文拼音串时，部分 IME 仅剥离分词撇号（ha'ha'ha -> hahaha），不重复上浮
        if (removed.indexOf('\'') >= 0 && removed.filter { it != '\'' } == inserted) {
            return TextChangeResult.NoOp
        }

        val nonWsTokens = extractNonWhitespaceTokens(after, prefix, afterEnd)
        if (nonWsTokens.isEmpty()) {
            return TextChangeResult.NoOp
        }

        val hasCjkHan = nonWsTokens.any { containsCjkHan(it.text) }
        val isRemovedPinyin = isNonEmptyPinyinOrSpace(removed)
        val isInsertedPurePinyin = nonWsTokens.all { isPurePinyin(it.text) }

        // 中文 IME 整词上屏：removed 为非空纯 ASCII 拼音/撇号/空格 且 inserted 包含 1..8 汉字（或直接整词上屏多字汉字）
        val isImeCommit = hasCjkHan &&
            nonWsTokens.size in 1..LetterDanceConfig.MAX_IME_COMMIT_GLYPHS &&
            (isRemovedPinyin || (removed.isEmpty() && nonWsTokens.size > 1))

        if (isImeCommit) {
            val glyphs = nonWsTokens.map { token ->
                AnalyzedGlyph(
                    text = token.text,
                    startIndex = token.startIndex,
                    endIndex = token.endIndex,
                    delayMs = 0,
                )
            }
            return TextChangeResult.SpawnBatch(
                glyphs = glyphs,
                isImeCommit = true,
                isPasswordBullet = false,
            )
        }

        // 若关闭了拼音预编辑动效，则跳过替换/组词中的纯 ASCII 拼音字母
        if (!cleanCfg.imeShowPinyin && isInsertedPurePinyin && (isPinyinComposing || isRemovedPinyin)) {
            return TextChangeResult.NoOp
        }

        val glyphs = nonWsTokens.mapIndexed { idx, token ->
            AnalyzedGlyph(
                text = token.text,
                startIndex = token.startIndex,
                endIndex = token.endIndex,
                delayMs = idx * cleanCfg.staggerMs,
            )
        }
        return TextChangeResult.SpawnBatch(
            glyphs = glyphs,
            isImeCommit = false,
            isPasswordBullet = false,
        )
    }

    private data class DiffBounds(
        val prefix: Int,
        val beforeEnd: Int,
        val afterEnd: Int,
    )

    private data class TokenSpan(
        val text: String,
        val startIndex: Int,
        val endIndex: Int,
    )

    private fun computeSurrogateSafeDiffBounds(before: String, after: String): DiffBounds {
        val minLen = minOf(before.length, after.length)
        var prefix = 0
        while (prefix < minLen && before[prefix] == after[prefix]) {
            prefix++
        }
        // 避免在 UTF-16 高低代理对中间截断（如两个不同 emoji 共用高代理 \uD83D）
        if (prefix > 0 && (
                (prefix < before.length && Character.isSurrogatePair(before[prefix - 1], before[prefix])) ||
                    (prefix < after.length && Character.isSurrogatePair(after[prefix - 1], after[prefix]))
                )
        ) {
            prefix--
        }

        var beforeEnd = before.length
        var afterEnd = after.length
        while (beforeEnd > prefix && afterEnd > prefix && before[beforeEnd - 1] == after[afterEnd - 1]) {
            beforeEnd--
            afterEnd--
        }
        if (
            (beforeEnd > prefix && beforeEnd < before.length &&
                Character.isSurrogatePair(before[beforeEnd - 1], before[beforeEnd])) ||
            (afterEnd > prefix && afterEnd < after.length &&
                Character.isSurrogatePair(after[afterEnd - 1], after[afterEnd]))
        ) {
            beforeEnd++
            afterEnd++
        }

        return DiffBounds(prefix = prefix, beforeEnd = beforeEnd, afterEnd = afterEnd)
    }

    private fun extractNonWhitespaceTokens(
        text: String,
        startOffset: Int,
        endOffset: Int,
    ): List<TokenSpan> {
        val tokens = mutableListOf<TokenSpan>()
        var i = startOffset
        while (i < endOffset) {
            val cp = Character.codePointAt(text, i)
            val count = Character.charCount(cp)
            val next = (i + count).coerceAtMost(endOffset)
            if (!Character.isWhitespace(cp) && !Character.isISOControl(cp)) {
                tokens.add(
                    TokenSpan(
                        text = text.substring(i, next),
                        startIndex = i,
                        endIndex = next,
                    ),
                )
            }
            i = next
        }
        return tokens
    }

    fun isPinyinCodePoint(cp: Int): Boolean {
        return (cp in 'a'.code..'z'.code) || (cp in 'A'.code..'Z'.code) || cp == '\''.code
    }

    fun containsCjkHan(text: String): Boolean {
        var i = 0
        while (i < text.length) {
            val cp = Character.codePointAt(text, i)
            if (Character.UnicodeScript.of(cp) == Character.UnicodeScript.HAN) {
                return true
            }
            i += Character.charCount(cp)
        }
        return false
    }

    private fun isPurePinyin(text: String): Boolean {
        if (text.isEmpty()) return false
        var i = 0
        while (i < text.length) {
            val cp = Character.codePointAt(text, i)
            if (!isPinyinCodePoint(cp)) return false
            i += Character.charCount(cp)
        }
        return true
    }

    private fun isNonEmptyPinyinOrSpace(text: String): Boolean {
        if (text.isEmpty()) return false
        var hasAsciiAlpha = false
        var i = 0
        while (i < text.length) {
            val cp = Character.codePointAt(text, i)
            if (cp in 'a'.code..'z'.code || cp in 'A'.code..'Z'.code) {
                hasAsciiAlpha = true
            } else if (cp != '\''.code && !Character.isWhitespace(cp)) {
                return false
            }
            i += Character.charCount(cp)
        }
        return hasAsciiAlpha
    }
}
