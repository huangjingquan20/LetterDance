package com.letterdance.android.engine

import android.content.Context
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Layout
import android.text.StaticLayout
import android.text.TextPaint
import android.util.TypedValue
import android.view.accessibility.AccessibilityNodeInfo
import com.letterdance.android.config.LetterDanceConfig
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * 字符屏幕定位结果。
 */
data class LocatedGlyph(
    val glyph: AnalyzedGlyph,
    val screenRect: RectF,
    val fontSizePx: Float,
)

data class CaretLocateResult(
    val glyphs: List<LocatedGlyph>,
    val strategy: String,
)

/**
 * 4 级渐进式字符光标屏幕坐标定位管道：
 * - **Tier 1 (`native_extra_data`)**：通过 `EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY` 请求逐字屏幕矩形，
 *   自动识别并平移 OEM/WebView 局部坐标；支持部分命中 + 相邻字符插值；对明确不支持的框架（如 Flutter/DeepSeek）
 *   跳过 16ms 重试，0ms 立即直通 Tier 2/3。
 * - **Tier 2/3 (`static_layout_fallback`)**：基于真实 Android `StaticLayout.Builder`（含纯 Kotlin 兜底排版器）
 *   精确计算 CJK/Latin/标点/Emoji 折行、智能单/多行垂直居中、垂直/水平视口滚动锚定及选区下标兜底。
 * - **Tier 4 (`ime_anchor_fallback`)**：当 `sourceNode == null` 且窗口扫描未找到可编辑节点（非密码框）时，
 *   若检测到软键盘顶部 `imeTopPx > 0`，在键盘上方安全输入带内锚定展示，避免静默丢字。
 */
class CaretLocator(context: Context) {

    private val appContext = context.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())
    private val measurePaint = TextPaint(Paint.ANTI_ALIAS_FLAG)
    private val cancelGeneration = AtomicLong(0L)
    private val pendingRetries = mutableSetOf<Runnable>()

    fun cancelPending() {
        cancelGeneration.incrementAndGet()
        pendingRetries.forEach { mainHandler.removeCallbacks(it) }
        pendingRetries.clear()
    }

    fun locateGlyphs(
        sourceNode: AccessibilityNodeInfo?,
        afterText: String,
        glyphs: List<AnalyzedGlyph>,
        config: LetterDanceConfig,
        isPassword: Boolean,
        profile: AppInputProfile = AppInputProfile.GENERIC,
        imeTopPx: Int = 0,
        displayWidthPx: Int = 0,
        fallbackSelectionEnd: Int = -1,
        calibration: LayoutCalibration? = null,
        onLocated: (CaretLocateResult) -> Unit,
    ) {
        if (isPassword || glyphs.isEmpty()) {
            onLocated(CaretLocateResult(emptyList(), STRATEGY_NONE))
            return
        }

        val dm = appContext.resources.displayMetrics
        val density = if (dm.density.isFinite()) dm.density.coerceAtLeast(0.75f) else 1.0f
        val cleanCfg = config.sanitized()
        val chosenFontSp = if (
            abs(cleanCfg.fontSizeSp - LetterDanceConfig.DEFAULT_FONT_SIZE_SP) < 0.25f &&
            profile.id != AppInputProfile.GENERIC.id
        ) {
            profile.defaultFontSp
        } else {
            cleanCfg.fontSizeSp
        }
        val fallbackFontPx = TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_SP,
            chosenFontSp,
            dm,
        ).coerceIn(10f, 160f)

        if (sourceNode == null) {
            if (!isPassword && imeTopPx > 0) {
                val safeDisplayW = if (displayWidthPx > 0) {
                    displayWidthPx
                } else {
                    dm.widthPixels.coerceAtLeast((360f * density).roundToInt())
                }
                val imeLocated = locateWithImeAnchorFallback(
                    imeTopPx = imeTopPx,
                    displayWidthPx = safeDisplayW,
                    afterText = afterText,
                    glyphs = glyphs,
                    density = density,
                    fallbackFontPx = fallbackFontPx,
                    profile = profile,
                    fallbackSelectionEnd = fallbackSelectionEnd,
                )
                onLocated(
                    CaretLocateResult(
                        glyphs = imeLocated,
                        strategy = if (imeLocated.isNotEmpty()) STRATEGY_IME_ANCHOR_FALLBACK else STRATEGY_NONE,
                    ),
                )
            } else {
                onLocated(CaretLocateResult(emptyList(), STRATEGY_NONE))
            }
            return
        }

        val rawNodeBounds = Rect()
        sourceNode.getBoundsInScreen(rawNodeBounds)
        if (rawNodeBounds.isEmpty) {
            if (!isPassword && imeTopPx > 0) {
                val safeDisplayW = if (displayWidthPx > 0) {
                    displayWidthPx
                } else {
                    dm.widthPixels.coerceAtLeast((360f * density).roundToInt())
                }
                val imeLocated = locateWithImeAnchorFallback(
                    imeTopPx = imeTopPx,
                    displayWidthPx = safeDisplayW,
                    afterText = afterText,
                    glyphs = glyphs,
                    density = density,
                    fallbackFontPx = fallbackFontPx,
                    profile = profile,
                    fallbackSelectionEnd = fallbackSelectionEnd,
                )
                onLocated(
                    CaretLocateResult(
                        glyphs = imeLocated,
                        strategy = if (imeLocated.isNotEmpty()) STRATEGY_IME_ANCHOR_FALLBACK else STRATEGY_NONE,
                    ),
                )
            } else {
                onLocated(CaretLocateResult(emptyList(), STRATEGY_NONE))
            }
            return
        }

        val minVisibleH = (24f * density).roundToInt().coerceAtLeast(12)
        val clampedGlyphRect = EditableNodeResolver.clampBoundsAboveIme(
            left = rawNodeBounds.left,
            top = rawNodeBounds.top,
            right = rawNodeBounds.right,
            bottom = rawNodeBounds.bottom,
            imeTopPx = imeTopPx,
            minVisibleHeightPx = minVisibleH,
        )
        val effectiveBounds = Rect(
            clampedGlyphRect.left.roundToInt(),
            clampedGlyphRect.top.roundToInt(),
            clampedGlyphRect.right.roundToInt(),
            clampedGlyphRect.bottom.roundToInt(),
        )

        val isMultiLine = sourceNode.isMultiLine
        val nodeSelectionEnd = sourceNode.textSelectionEnd
        val effectiveSelectionEnd = when {
            afterText.isNotEmpty() && nodeSelectionEnd in 0..afterText.length -> nodeSelectionEnd
            afterText.isNotEmpty() && fallbackSelectionEnd in 0..afterText.length -> fallbackSelectionEnd
            nodeSelectionEnd >= 0 -> nodeSelectionEnd
            else -> fallbackSelectionEnd
        }

        val advertisedExtraData = runCatching { sourceNode.availableExtraData }.getOrNull()
        val advertisesCharLocation = advertisedExtraData?.contains(
            AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY,
        ) == true
        val canAttemptExtraData = advertisesCharLocation || profile.supportsExtraDataCharLocation

        // 零延迟快进路径：Flutter/DeepSeek/Lynx 等明确不支持字符坐标 ExtraData 的控件 0ms 直通 Tier 2/3
        if (!canAttemptExtraData) {
            val fallback = locateWithBoundsFallback(
                nodeBounds = effectiveBounds,
                isMultiLine = isMultiLine,
                selectionEnd = effectiveSelectionEnd,
                afterText = afterText,
                glyphs = glyphs,
                density = density,
                fallbackFontPx = fallbackFontPx,
                isPassword = false,
                profile = profile,
                calibration = calibration,
            )
            onLocated(CaretLocateResult(fallback, STRATEGY_STATIC_LAYOUT_FALLBACK))
            return
        }

        // Tier 1：尝试 native_extra_data（含局部坐标平移 + 部分命中相邻插值）
        val firstAttempt = tryLocateWithExtraData(sourceNode, glyphs, effectiveBounds, fallbackFontPx)
        if (firstAttempt.isNotEmpty()) {
            onLocated(CaretLocateResult(firstAttempt, STRATEGY_NATIVE_EXTRA_DATA))
            return
        }

        // 若 WebView/自绘控件未声明支持且首帧失败，同样 0ms 直接切入 Tier 2/3
        val shouldRetryExtraData = advertisesCharLocation ||
            (profile.supportsExtraDataCharLocation && !profile.looksLikeCustomCanvasOrWeb)
        if (!shouldRetryExtraData) {
            val fallback = locateWithBoundsFallback(
                nodeBounds = effectiveBounds,
                isMultiLine = isMultiLine,
                selectionEnd = effectiveSelectionEnd,
                afterText = afterText,
                glyphs = glyphs,
                density = density,
                fallbackFontPx = fallbackFontPx,
                isPassword = false,
                profile = profile,
                calibration = calibration,
            )
            onLocated(CaretLocateResult(fallback, STRATEGY_STATIC_LAYOUT_FALLBACK))
            return
        }

        // 原生控件首帧布局尚未完成时，延迟 16ms 重试一次 Tier 1
        val snapshotGen = cancelGeneration.get()
        val nodeCopy = obtainNodeCopy(sourceNode)
        val initialBoundsCopy = Rect(effectiveBounds)

        lateinit var retryRunnable: Runnable
        retryRunnable = Runnable {
            pendingRetries.remove(retryRunnable)
            try {
                if (cancelGeneration.get() != snapshotGen) {
                    return@Runnable
                }
                val refreshed = nodeCopy?.let { node ->
                    val freshBounds = Rect()
                    node.getBoundsInScreen(freshBounds)
                    val targetBounds = if (!freshBounds.isEmpty) {
                        val clamped = EditableNodeResolver.clampBoundsAboveIme(
                            left = freshBounds.left,
                            top = freshBounds.top,
                            right = freshBounds.right,
                            bottom = freshBounds.bottom,
                            imeTopPx = imeTopPx,
                            minVisibleHeightPx = minVisibleH,
                        )
                        Rect(
                            clamped.left.roundToInt(),
                            clamped.top.roundToInt(),
                            clamped.right.roundToInt(),
                            clamped.bottom.roundToInt(),
                        )
                    } else {
                        initialBoundsCopy
                    }
                    tryLocateWithExtraData(node, glyphs, targetBounds, fallbackFontPx)
                }.orEmpty()

                if (refreshed.isNotEmpty()) {
                    onLocated(CaretLocateResult(refreshed, STRATEGY_NATIVE_EXTRA_DATA))
                } else {
                    val fallback = locateWithBoundsFallback(
                        nodeBounds = initialBoundsCopy,
                        isMultiLine = isMultiLine,
                        selectionEnd = effectiveSelectionEnd,
                        afterText = afterText,
                        glyphs = glyphs,
                        density = density,
                        fallbackFontPx = fallbackFontPx,
                        isPassword = false,
                        profile = profile,
                        calibration = calibration,
                    )
                    onLocated(CaretLocateResult(fallback, STRATEGY_STATIC_LAYOUT_FALLBACK))
                }
            } finally {
                recycleIfLegacy(nodeCopy)
            }
        }
        pendingRetries.add(retryRunnable)
        mainHandler.postDelayed(retryRunnable, RETRY_DELAY_MS)
    }

    private fun tryLocateWithExtraData(
        node: AccessibilityNodeInfo,
        glyphs: List<AnalyzedGlyph>,
        nodeBounds: Rect,
        fallbackFontPx: Float,
    ): List<LocatedGlyph> {
        val minStart = glyphs.minOf { it.startIndex }.coerceAtLeast(0)
        val maxEnd = glyphs.maxOf { it.endIndex }.coerceAtLeast(minStart + 1)
        val maxArgLen = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_ARG_MAX_LENGTH
        } else {
            FALLBACK_EXTRA_DATA_MAX_LENGTH
        }
        val length = (maxEnd - minStart).coerceIn(1, maxArgLen)

        val args = Bundle().apply {
            putInt(AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_ARG_START_INDEX, minStart)
            putInt(AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_ARG_LENGTH, length)
        }

        val ok = runCatching {
            node.refreshWithExtraData(
                AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY,
                args,
            )
        }.getOrDefault(false)
        if (!ok) return emptyList()

        val rawRects = extractCharacterRects(node.extras) ?: return emptyList()
        if (rawRects.isEmpty()) return emptyList()

        val convertedRects = rawRects.map { rect ->
            if (rect == null ||
                !rect.left.isFinite() || !rect.top.isFinite() ||
                !rect.right.isFinite() || !rect.bottom.isFinite()
            ) {
                null
            } else {
                GlyphRect(rect.left, rect.top, rect.right, rect.bottom)
            }
        }
        val boundsRect = GlyphRect(
            left = nodeBounds.left.toFloat(),
            top = nodeBounds.top.toFloat(),
            right = nodeBounds.right.toFloat(),
            bottom = nodeBounds.bottom.toFloat(),
        )
        return resolveNativeOrInterpolated(
            rawRects = convertedRects,
            minStart = minStart,
            glyphs = glyphs,
            nodeBounds = boundsRect,
            fallbackFontPx = fallbackFontPx,
        ) { text, fontPx ->
            measurePaint.textSize = fontPx
            measurePaint.measureText(text)
        }
    }

    private fun extractCharacterRects(extras: Bundle?): Array<RectF?>? {
        if (extras == null) return null
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelableArray(
                AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY,
                RectF::class.java,
            )
        } else {
            @Suppress("DEPRECATION")
            val parcelables = extras.getParcelableArray(
                AccessibilityNodeInfo.EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY,
            ) ?: return null
            Array(parcelables.size) { idx -> parcelables[idx] as? RectF }
        }
    }

    /**
     * Tier 2/3 `static_layout_fallback` 兜底定位（兼容现有调用方并支持 `AppInputProfile`、
     * 滚动视口锚定、智能多行推断及屏幕边距校准）。
     */
    internal fun locateWithBoundsFallback(
        nodeBounds: Rect,
        isMultiLine: Boolean,
        selectionEnd: Int,
        afterText: String,
        glyphs: List<AnalyzedGlyph>,
        density: Float,
        fallbackFontPx: Float,
        isPassword: Boolean,
        profile: AppInputProfile = AppInputProfile.GENERIC,
        calibration: LayoutCalibration? = null,
    ): List<LocatedGlyph> {
        if (isPassword || nodeBounds.isEmpty || glyphs.isEmpty()) return emptyList()
        val boundsRect = GlyphRect(
            left = nodeBounds.left.toFloat(),
            top = nodeBounds.top.toFloat(),
            right = nodeBounds.right.toFloat(),
            bottom = nodeBounds.bottom.toFloat(),
        )
        return locateFallbackPure(
            nodeBounds = boundsRect,
            isMultiLine = isMultiLine,
            selectionEnd = selectionEnd,
            afterText = afterText,
            glyphs = glyphs,
            density = density,
            fallbackFontPx = fallbackFontPx,
            isPassword = isPassword,
            profile = profile,
            calibration = calibration,
            widthMeasurer = { text, fontPx ->
                measurePaint.textSize = fontPx
                measurePaint.measureText(text)
            },
            androidLayoutProvider = { text, fontPx, usableWidthPx, cursorOffset ->
                buildAndroidStaticLayoutSnapshot(
                    text = text,
                    fontSizePx = fontPx,
                    usableWidthPx = usableWidthPx,
                    cursorOffset = cursorOffset,
                    glyphs = glyphs,
                )
            },
        )
    }

    /**
     * Tier 4 `ime_anchor_fallback`：当 `sourceNode == null` 且未检索到可编辑节点时，
     * 在软键盘上方 `imeTopPx` 处构造安全输入带并输出横向居中锚点。
     */
    internal fun locateWithImeAnchorFallback(
        imeTopPx: Int,
        displayWidthPx: Int,
        afterText: String,
        glyphs: List<AnalyzedGlyph>,
        density: Float,
        fallbackFontPx: Float,
        profile: AppInputProfile = AppInputProfile.GENERIC,
        fallbackSelectionEnd: Int = -1,
    ): List<LocatedGlyph> {
        val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
        val stripBounds = buildImeAnchorStripBounds(
            imeTopPx = imeTopPx,
            displayWidthPx = displayWidthPx,
            density = safeDensity,
            fallbackFontPx = fallbackFontPx,
        ) ?: return emptyList()

        return locateFallbackPure(
            nodeBounds = stripBounds,
            isMultiLine = false,
            selectionEnd = fallbackSelectionEnd,
            afterText = afterText,
            glyphs = glyphs,
            density = safeDensity,
            fallbackFontPx = fallbackFontPx,
            isPassword = false,
            profile = profile,
            calibration = null,
            forceSingleLineCenter = true,
            widthMeasurer = { text, fontPx ->
                measurePaint.textSize = fontPx
                measurePaint.measureText(text)
            },
            androidLayoutProvider = null,
        )
    }

    private fun buildAndroidStaticLayoutSnapshot(
        text: String,
        fontSizePx: Float,
        usableWidthPx: Int,
        cursorOffset: Int,
        glyphs: List<AnalyzedGlyph>,
    ): StaticLayoutSnapshot? {
        if (text.isEmpty() || usableWidthPx <= 0) return null
        measurePaint.textSize = fontSizePx
        val layout = runCatching {
            StaticLayout.Builder
                .obtain(text, 0, text.length, measurePaint, usableWidthPx)
                .setAlignment(Layout.Alignment.ALIGN_NORMAL)
                .setIncludePad(false)
                .build()
        }.getOrNull() ?: return null
        if (layout.lineCount <= 0) return null

        val safeCursor = cursorOffset.coerceIn(0, text.length)
        val cursorLine = layout.getLineForOffset(safeCursor).coerceIn(0, layout.lineCount - 1)
        val cursorLineBottom = layout.getLineBottom(cursorLine).toFloat()

        val spans = HashMap<Int, GlyphLayoutSpan>(glyphs.size)
        for (i in glyphs.indices) {
            val g = glyphs[i]
            if (g.startIndex >= text.length) continue
            val safeStart = g.startIndex.coerceIn(0, text.length)
            val safeEnd = g.endIndex.coerceIn(safeStart, text.length)
            val line = layout.getLineForOffset(safeStart).coerceIn(0, layout.lineCount - 1)
            val xStart = layout.getPrimaryHorizontal(safeStart)
            val measuredFallback = measurePaint.measureText(g.text).coerceAtLeast(fontSizePx * 0.35f)
            val endOnSameLine = safeEnd > safeStart &&
                layout.getLineForOffset((safeEnd - 1).coerceAtLeast(safeStart)) == line
            val (leftX, width) = if (endOnSameLine) {
                val xEnd = layout.getPrimaryHorizontal(safeEnd)
                val delta = abs(xEnd - xStart)
                min(xStart, xEnd) to if (delta >= 2f) delta else measuredFallback
            } else {
                xStart to measuredFallback
            }
            spans[i] = GlyphLayoutSpan(
                lineIndex = line,
                leftX = leftX,
                rightX = leftX + width,
                lineTop = layout.getLineTop(line).toFloat(),
                lineBottom = layout.getLineBottom(line).toFloat(),
            )
        }

        return StaticLayoutSnapshot(
            totalHeight = layout.height.toFloat(),
            lineCount = layout.lineCount,
            cursorLineBottom = cursorLineBottom,
            glyphSpans = spans,
        )
    }

    @Suppress("DEPRECATION")
    private fun obtainNodeCopy(node: AccessibilityNodeInfo): AccessibilityNodeInfo? {
        return runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                AccessibilityNodeInfo(node)
            } else {
                AccessibilityNodeInfo.obtain(node)
            }
        }.getOrNull()
    }

    @Suppress("DEPRECATION")
    private fun recycleIfLegacy(node: AccessibilityNodeInfo?) {
        if (node != null && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            runCatching { node.recycle() }
        }
    }

    internal data class GlyphLayoutSpan(
        val lineIndex: Int,
        val leftX: Float,
        val rightX: Float,
        val lineTop: Float,
        val lineBottom: Float,
    )

    internal data class StaticLayoutSnapshot(
        val totalHeight: Float,
        val lineCount: Int,
        val cursorLineBottom: Float,
        val glyphSpans: Map<Int, GlyphLayoutSpan>,
    )

    companion object {
        const val STRATEGY_NATIVE_EXTRA_DATA = "native_extra_data"
        const val STRATEGY_STATIC_LAYOUT_FALLBACK = "static_layout_fallback"
        const val STRATEGY_IME_ANCHOR_FALLBACK = "ime_anchor_fallback"
        const val STRATEGY_BOUNDS_FALLBACK = STRATEGY_STATIC_LAYOUT_FALLBACK
        const val STRATEGY_NONE = "none"
        private const val RETRY_DELAY_MS = 16L
        private const val FALLBACK_EXTRA_DATA_MAX_LENGTH = 20_000
        private const val EXTRA_DATA_TOLERANCE_PX = 12f
        private const val LOCAL_COORD_OFFSET_THRESHOLD_PX = 48f

        internal fun isRectInsideBounds(
            rect: GlyphRect,
            nodeBounds: GlyphRect,
            tolerancePx: Float = EXTRA_DATA_TOLERANCE_PX,
        ): Boolean {
            if (!rect.left.isFinite() || !rect.top.isFinite() ||
                !rect.right.isFinite() || !rect.bottom.isFinite()
            ) {
                return false
            }
            val w = rect.right - rect.left
            val h = rect.bottom - rect.top
            if (w < 1f || h < 4f || w > 500f || h > 500f) {
                return false
            }
            return rect.right >= nodeBounds.left - tolerancePx &&
                rect.left <= nodeBounds.right + tolerancePx &&
                rect.bottom >= nodeBounds.top - tolerancePx &&
                rect.top <= nodeBounds.bottom + tolerancePx
        }

        /**
         * 校验并修正 OEM / WebView 返回的局部矩形（若 `rect.top < nodeBounds.top - 48f` 且按
         * `(nodeBounds.left, nodeBounds.top)` 平移后落入 `nodeBounds` 范围内，则自动转换至屏幕坐标）。
         */
        internal fun normalizeCandidateRect(
            candidate: GlyphRect,
            nodeBounds: GlyphRect,
            tolerancePx: Float = EXTRA_DATA_TOLERANCE_PX,
        ): GlyphRect? {
            if (!candidate.left.isFinite() || !candidate.top.isFinite() ||
                !candidate.right.isFinite() || !candidate.bottom.isFinite()
            ) {
                return null
            }
            val w = candidate.right - candidate.left
            val h = candidate.bottom - candidate.top
            if (w < 1f || h < 4f || w > 500f || h > 500f) {
                return null
            }
            if (isRectInsideBounds(candidate, nodeBounds, tolerancePx)) {
                return candidate
            }
            if (candidate.top < nodeBounds.top - LOCAL_COORD_OFFSET_THRESHOLD_PX ||
                candidate.left < nodeBounds.left - LOCAL_COORD_OFFSET_THRESHOLD_PX
            ) {
                val translated = GlyphRect(
                    left = candidate.left + nodeBounds.left,
                    top = candidate.top + nodeBounds.top,
                    right = candidate.right + nodeBounds.left,
                    bottom = candidate.bottom + nodeBounds.top,
                )
                if (isRectInsideBounds(translated, nodeBounds, tolerancePx)) {
                    return translated
                }
            }
            return null
        }

        /**
         * Tier 1 原生矩形解析（含局部坐标转换及部分命中时的相邻字符宽度插值，避免全盘丢弃）。
         */
        internal fun resolveNativeOrInterpolated(
            rawRects: List<GlyphRect?>,
            minStart: Int,
            glyphs: List<AnalyzedGlyph>,
            nodeBounds: GlyphRect,
            fallbackFontPx: Float,
            widthMeasurer: (String, Float) -> Float,
        ): List<LocatedGlyph> {
            if (glyphs.isEmpty() || rawRects.isEmpty()) return emptyList()

            val resolved = arrayOfNulls<GlyphRect>(glyphs.size)
            var hitCount = 0

            for (gIdx in glyphs.indices) {
                val glyph = glyphs[gIdx]
                val relStart = glyph.startIndex - minStart
                val relEnd = (glyph.endIndex - minStart).coerceAtMost(rawRects.size)
                if (relStart < 0 || relStart >= rawRects.size) continue

                var merged: GlyphRect? = null
                for (idx in relStart until relEnd) {
                    val candidate = rawRects[idx] ?: continue
                    val normalized = normalizeCandidateRect(candidate, nodeBounds) ?: continue
                    merged = if (merged == null) {
                        normalized
                    } else {
                        GlyphRect(
                            left = min(merged.left, normalized.left),
                            top = min(merged.top, normalized.top),
                            right = max(merged.right, normalized.right),
                            bottom = max(merged.bottom, normalized.bottom),
                        )
                    }
                }
                if (merged != null) {
                    resolved[gIdx] = merged
                    hitCount++
                }
            }

            if (hitCount == 0) return emptyList()

            val firstHit = resolved.firstNotNullOf { it }
            val estFontPx = (firstHit.height * 0.78f).coerceIn(10f, 160f)
            val chosenFontPx = if (estFontPx.isFinite() && estFontPx > 0f) estFontPx else fallbackFontPx
            val measuredWidths = FloatArray(glyphs.size) { idx ->
                widthMeasurer(glyphs[idx].text, chosenFontPx).coerceAtLeast(chosenFontPx * 0.35f)
            }

            val results = ArrayList<LocatedGlyph>(glyphs.size)
            for (gIdx in glyphs.indices) {
                val direct = resolved[gIdx]
                val finalRect = if (direct != null) {
                    direct
                } else {
                    val anchorIdx = findNearestAnchorIndex(resolved, gIdx) ?: continue
                    val anchor = resolved[anchorIdx]!!
                    val anchorH = anchor.height.coerceIn(10f, nodeBounds.height)
                    val glyphW = measuredWidths[gIdx].coerceAtMost(nodeBounds.width)
                    val rawLeft = if (anchorIdx < gIdx) {
                        var offset = 0f
                        for (k in (anchorIdx + 1) until gIdx) {
                            offset += measuredWidths[k]
                        }
                        anchor.right + offset
                    } else {
                        var offset = 0f
                        for (k in gIdx until anchorIdx) {
                            offset += measuredWidths[k]
                        }
                        anchor.left - offset
                    }
                    clampInsideBounds(rawLeft, anchor.top, glyphW, anchorH, nodeBounds)
                }

                val glyphFontPx = ((finalRect.height * 0.78f).coerceIn(10f, 160f)).let {
                    if (it.isFinite() && it > 0f) it else chosenFontPx
                }
                results.add(
                    LocatedGlyph(
                        glyph = glyphs[gIdx],
                        screenRect = RectF().apply {
                            left = finalRect.left
                            top = finalRect.top
                            right = finalRect.right
                            bottom = finalRect.bottom
                        },
                        fontSizePx = glyphFontPx,
                    ),
                )
            }
            return results
        }

        private fun findNearestAnchorIndex(resolved: Array<GlyphRect?>, targetIdx: Int): Int? {
            for (dist in 1..resolved.size) {
                val leftIdx = targetIdx - dist
                if (leftIdx >= 0 && resolved[leftIdx] != null) return leftIdx
                val rightIdx = targetIdx + dist
                if (rightIdx < resolved.size && resolved[rightIdx] != null) return rightIdx
            }
            return null
        }

        internal fun buildImeAnchorStripBounds(
            imeTopPx: Int,
            displayWidthPx: Int,
            density: Float,
            fallbackFontPx: Float,
        ): GlyphRect? {
            if (imeTopPx <= 0 || displayWidthPx <= 0) return null
            val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
            val stripH = (48f * safeDensity).coerceAtLeast(fallbackFontPx * 1.5f)
            val gapPx = 8f * safeDensity
            val stripBottom = (imeTopPx - gapPx).coerceAtLeast(stripH)
            val stripTop = (stripBottom - stripH).coerceAtLeast(0f)
            val marginH = (16f * safeDensity).coerceAtMost(displayWidthPx * 0.1f)
            val stripLeft = marginH
            val stripRight = (displayWidthPx - marginH).coerceAtLeast(stripLeft + 48f * safeDensity)
            return GlyphRect(
                left = stripLeft,
                top = stripTop,
                right = stripRight,
                bottom = stripBottom,
            )
        }

        /**
         * Tier 2/3 纯 Kotlin 静态排版兜底定位器（同时服务于真实 `StaticLayout` 快照与 JVM 单元测试）。
         */
        internal fun locateFallbackPure(
            nodeBounds: GlyphRect,
            isMultiLine: Boolean,
            selectionEnd: Int,
            afterText: String,
            glyphs: List<AnalyzedGlyph>,
            density: Float,
            fallbackFontPx: Float,
            isPassword: Boolean,
            profile: AppInputProfile = AppInputProfile.GENERIC,
            calibration: LayoutCalibration? = null,
            forceSingleLineCenter: Boolean = false,
            widthMeasurer: (String, Float) -> Float,
            androidLayoutProvider: ((text: String, fontPx: Float, usableWidthPx: Int, cursorOffset: Int) -> StaticLayoutSnapshot?)? = null,
        ): List<LocatedGlyph> {
            if (isPassword || glyphs.isEmpty() || nodeBounds.width <= 1f || nodeBounds.height <= 1f) return emptyList()

            val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
            val boundsW = nodeBounds.width
            val boundsH = nodeBounds.height
            val fontSizePx = fallbackFontPx.coerceAtMost((boundsH * 0.85f).coerceAtLeast(10f))

            val rawPadH = calibration?.padLeftPx ?: (profile.padHDp * safeDensity)
            val padH = rawPadH.coerceAtMost(boundsW * 0.15f).coerceAtLeast(0f)
            val padV = (profile.padVDp * safeDensity).coerceAtMost(boundsH * 0.15f).coerceAtLeast(0f)
            val usableW = (boundsW - 2f * padH).coerceAtLeast(fontSizePx)
            val estLineH = (fontSizePx * 1.26f).coerceIn(12f, boundsH)
            val cellH = estLineH

            val result = ArrayList<LocatedGlyph>(glyphs.size)

            val safeText = afterText
            val effectiveSelectionEnd = if (selectionEnd >= 0) {
                selectionEnd
            } else {
                glyphs.last().endIndex
            }
            val effectiveMultiLine = !forceSingleLineCenter && (
                isMultiLine ||
                    safeText.contains('\n') ||
                    boundsH >= estLineH * 1.85f ||
                    profile.prefersMultiLine
                )

            if (!effectiveMultiLine) {
                val safeCursor = effectiveSelectionEnd.coerceIn(0, safeText.length)
                val cursorX = widthMeasurer(safeText.substring(0, safeCursor), fontSizePx)
                val scrollX = if (cursorX > usableW) (cursorX - usableW).coerceAtLeast(0f) else 0f

                for ((idx, glyph) in glyphs.withIndex()) {
                    val glyphW = widthMeasurer(glyph.text, fontSizePx).coerceAtLeast(fontSizePx * 0.35f)
                    val textBeforeW = if (glyph.startIndex in 0..safeText.length) {
                        widthMeasurer(safeText.substring(0, glyph.startIndex), fontSizePx)
                    } else {
                        idx * glyphW
                    }
                    val effectiveScrollX = max(scrollX, (textBeforeW + glyphW - usableW).coerceAtLeast(0f))
                    val rawLeft = nodeBounds.left + padH + textBeforeW - effectiveScrollX
                    val rawTop = nodeBounds.centerY - cellH * 0.5f
                    val clamped = clampInsideBounds(rawLeft, rawTop, glyphW, cellH, nodeBounds)
                    result.add(
                        LocatedGlyph(
                            glyph = glyph,
                            screenRect = RectF().apply {
                                left = clamped.left
                                top = clamped.top
                                right = clamped.right
                                bottom = clamped.bottom
                            },
                            fontSizePx = fontSizePx,
                        ),
                    )
                }
                return result
            }

            // 多行分支：优先使用真实 Android StaticLayout.Builder，若在纯 JVM 单测环境则回退至纯 Kotlin 折行布局
            val safeCursor = effectiveSelectionEnd.coerceIn(0, safeText.length)
            val usableWInt = usableW.roundToInt().coerceAtLeast(1)
            val layoutSnapshot = androidLayoutProvider?.invoke(safeText, fontSizePx, usableWInt, safeCursor)
                ?: buildPureKotlinLayoutSnapshot(
                    text = safeText,
                    fontSizePx = fontSizePx,
                    lineHeightPx = estLineH,
                    usableWidth = usableW,
                    cursorOffset = safeCursor,
                    glyphs = glyphs,
                    widthMeasurer = widthMeasurer,
                )

            val usableH = (boundsH - 2f * padV).coerceAtLeast(cellH)
            val scrollY = if (layoutSnapshot.totalHeight > usableH) {
                (layoutSnapshot.cursorLineBottom - usableH).coerceAtLeast(0f)
            } else {
                0f
            }
            val shouldCenterSingleLine = boundsH < estLineH * 1.75f &&
                !safeText.contains('\n') &&
                layoutSnapshot.lineCount <= 1

            for ((idx, glyph) in glyphs.withIndex()) {
                val glyphW = widthMeasurer(glyph.text, fontSizePx).coerceAtLeast(fontSizePx * 0.35f)
                val span = layoutSnapshot.glyphSpans[idx]
                val rawLeft: Float
                val rawTop: Float
                val resolvedW: Float
                if (span != null) {
                    resolvedW = (span.rightX - span.leftX).coerceAtLeast(glyphW)
                    rawLeft = nodeBounds.left + padH + span.leftX
                    rawTop = if (shouldCenterSingleLine) {
                        nodeBounds.centerY - cellH * 0.5f
                    } else {
                        val spanH = (span.lineBottom - span.lineTop).coerceAtLeast(cellH)
                        val centeredTopInLine = span.lineTop + (spanH - cellH) * 0.5f
                        nodeBounds.top + padV + centeredTopInLine - scrollY
                    }
                } else {
                    resolvedW = glyphW
                    rawLeft = nodeBounds.left + padH + idx * glyphW
                    rawTop = if (shouldCenterSingleLine) {
                        nodeBounds.centerY - cellH * 0.5f
                    } else {
                        nodeBounds.top + padV
                    }
                }

                val clamped = clampInsideBounds(rawLeft, rawTop, resolvedW, cellH, nodeBounds)
                result.add(
                    LocatedGlyph(
                        glyph = glyph,
                        screenRect = RectF().apply {
                            left = clamped.left
                            top = clamped.top
                            right = clamped.right
                            bottom = clamped.bottom
                        },
                        fontSizePx = fontSizePx,
                    ),
                )
            }
            return result
        }

        /**
         * 纯 Kotlin 折行布局计算器（供 JVM 单元测试与 `StaticLayout` 不可用场景使用），
         * 支持 CJK / Latin / 标点 / UTF-16 代理对 Emoji 自动换行及精确 `cursorLineBottom` 追踪。
         */
        internal fun buildPureKotlinLayoutSnapshot(
            text: String,
            fontSizePx: Float,
            lineHeightPx: Float,
            usableWidth: Float,
            cursorOffset: Int,
            glyphs: List<AnalyzedGlyph>,
            widthMeasurer: (String, Float) -> Float,
        ): StaticLayoutSnapshot {
            if (text.isEmpty()) {
                return StaticLayoutSnapshot(
                    totalHeight = lineHeightPx,
                    lineCount = 1,
                    cursorLineBottom = lineHeightPx,
                    glyphSpans = emptyMap(),
                )
            }

            val glyphAtStart = HashMap<Int, List<Int>>()
            for (gIdx in glyphs.indices) {
                glyphAtStart.getOrPut(glyphs[gIdx].startIndex) { mutableListOf() }.let {
                    (it as MutableList<Int>).add(gIdx)
                }
            }

            val spans = HashMap<Int, GlyphLayoutSpan>(glyphs.size)
            var lineIdx = 0
            var cursorX = 0f
            var cursorLine = 0

            val safeCursor = cursorOffset.coerceIn(0, text.length)
            var i = 0
            while (i < text.length) {
                val cp = Character.codePointAt(text, i)
                val charCount = Character.charCount(cp)
                val nextIdx = (i + charCount).coerceAtMost(text.length)

                if (i == safeCursor) {
                    cursorLine = lineIdx
                }

                if (cp == '\n'.code) {
                    lineIdx++
                    cursorX = 0f
                    i = nextIdx
                    if (i == safeCursor) {
                        cursorLine = lineIdx
                    }
                    continue
                }

                val token = text.substring(i, nextIdx)
                val tokenW = widthMeasurer(token, fontSizePx).coerceAtLeast(fontSizePx * 0.35f)
                if (cursorX > 0f && cursorX + tokenW > usableWidth) {
                    lineIdx++
                    cursorX = 0f
                }

                val lineTop = lineIdx * lineHeightPx
                val lineBottom = lineTop + lineHeightPx
                val matchedGlyphIndices = glyphAtStart[i]
                if (matchedGlyphIndices != null) {
                    for (gIdx in matchedGlyphIndices) {
                        val g = glyphs[gIdx]
                        val gW = if (g.endIndex == nextIdx) {
                            tokenW
                        } else {
                            widthMeasurer(g.text, fontSizePx).coerceAtLeast(tokenW)
                        }
                        spans[gIdx] = GlyphLayoutSpan(
                            lineIndex = lineIdx,
                            leftX = cursorX,
                            rightX = cursorX + gW,
                            lineTop = lineTop,
                            lineBottom = lineBottom,
                        )
                    }
                }

                cursorX += tokenW
                i = nextIdx
                if (i == safeCursor) {
                    cursorLine = lineIdx
                }
            }

            val totalLines = lineIdx + 1
            return StaticLayoutSnapshot(
                totalHeight = totalLines * lineHeightPx,
                lineCount = totalLines,
                cursorLineBottom = (cursorLine + 1) * lineHeightPx,
                glyphSpans = spans,
            )
        }

        private fun clampInsideBounds(
            rawLeft: Float,
            rawTop: Float,
            rawW: Float,
            rawH: Float,
            bounds: GlyphRect,
        ): GlyphRect {
            val clampedW = rawW.coerceIn(1f, bounds.width)
            val clampedH = rawH.coerceIn(1f, bounds.height)
            val maxLeft = (bounds.right - clampedW).coerceAtLeast(bounds.left)
            val maxTop = (bounds.bottom - clampedH).coerceAtLeast(bounds.top)
            val left = rawLeft.coerceIn(bounds.left, maxLeft)
            val top = rawTop.coerceIn(bounds.top, maxTop)
            return GlyphRect(
                left = left,
                top = top,
                right = (left + clampedW).coerceAtMost(bounds.right),
                bottom = (top + clampedH).coerceAtMost(bounds.bottom),
            )
        }
    }
}
