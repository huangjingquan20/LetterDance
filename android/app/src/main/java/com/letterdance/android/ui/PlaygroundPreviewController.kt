package com.letterdance.android.ui

import android.text.Editable
import android.text.Layout
import android.text.Spannable
import android.text.TextWatcher
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.widget.EditText
import android.widget.FrameLayout
import androidx.core.content.ContextCompat
import com.letterdance.android.R
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.engine.TextChangeAnalyzer
import com.letterdance.android.engine.TextChangeResult
import com.letterdance.android.overlay.KineticOverlayView
import kotlin.math.abs

/**
 * 本地试验场实时预览控制器：
 * - 仅在全局无障碍服务未生效 (`!ServiceStateBridge.isGloballyActive(config.enabled)`) 时挂载 `TextWatcher` 与局部 `KineticOverlayView`。
 * - 当全局服务接管屏幕渲染时立即解绑监听器并清空隐藏本地叠加层，杜绝双层重影。
 * - 密码框静默测试：密码框获取焦点或发生输入变化时仅调用 `overlayView.cancelAll()`，绝不读取 `CharSequence` 或生成任何粒子。
 */
class PlaygroundPreviewController(
    overlayContainer: FrameLayout,
    private val normalEditText: EditText,
    private val passwordEditText: EditText,
) {
    private val context = overlayContainer.context
    private val overlayView = KineticOverlayView(context).apply {
        reportServiceBridgeState = false
        layoutParams = FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT,
        )
    }

    private val locationBuffer = IntArray(2)
    private var currentConfig: LetterDanceConfig = LetterDanceConfig()
    private var isPreviewActive: Boolean = false
    private var watchersAttached: Boolean = false
    private var isDisposed: Boolean = false
    private var beforeNormalText: String = ""

    private val normalTextWatcher = object : TextWatcher {
        override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {
            if (!isPreviewActive) return
            beforeNormalText = s?.toString().orEmpty()
        }

        override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
            if (!isPreviewActive) return
            val afterNormalText = s?.toString().orEmpty()
            val isComposing = (s as? Spannable)?.let {
                BaseInputConnection.getComposingSpanStart(it) >= 0
            } == true
            val cfg = currentConfig
            val result = TextChangeAnalyzer.analyze(
                beforeText = beforeNormalText,
                afterText = afterNormalText,
                config = cfg,
                isPassword = false,
                isPinyinComposing = isComposing,
            )
            beforeNormalText = afterNormalText
            handleAnalyzerResult(normalEditText, result, cfg)
        }

        override fun afterTextChanged(s: Editable?) = Unit
    }

    private val passwordTextWatcher = object : TextWatcher {
        override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit

        override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
            // 密码框完全禁用动效：绝不读取 CharSequence，不触发任何粒子，仅清空已有本地叠加层。
            overlayView.cancelAll()
        }

        override fun afterTextChanged(s: Editable?) = Unit
    }

    private val passwordFocusChangeListener = View.OnFocusChangeListener { _, hasFocus ->
        if (hasFocus) {
            overlayView.cancelAll()
        }
    }

    init {
        overlayContainer.removeAllViews()
        overlayContainer.addView(overlayView)
    }

    fun updateState(previewActive: Boolean, config: LetterDanceConfig) {
        if (isDisposed) return
        val clean = config.sanitized()
        currentConfig = clean
        overlayView.updateConfig(clean)

        if (previewActive == isPreviewActive) {
            return
        }
        isPreviewActive = previewActive

        if (previewActive) {
            attachWatchersIfNeeded()
        } else {
            detachWatchers()
            beforeNormalText = ""
            overlayView.cancelAll()
            overlayView.visibility = View.GONE
        }
    }

    fun cancelAnimations() {
        overlayView.cancelAll()
    }

    fun dispose() {
        isDisposed = true
        isPreviewActive = false
        detachWatchers()
        overlayView.cancelAll()
    }

    private fun attachWatchersIfNeeded() {
        if (watchersAttached) return
        beforeNormalText = normalEditText.text?.toString().orEmpty()
        normalEditText.addTextChangedListener(normalTextWatcher)
        passwordEditText.addTextChangedListener(passwordTextWatcher)
        passwordEditText.onFocusChangeListener = passwordFocusChangeListener
        watchersAttached = true
    }

    private fun detachWatchers() {
        if (!watchersAttached) return
        normalEditText.removeTextChangedListener(normalTextWatcher)
        passwordEditText.removeTextChangedListener(passwordTextWatcher)
        if (passwordEditText.onFocusChangeListener === passwordFocusChangeListener) {
            passwordEditText.onFocusChangeListener = null
        }
        watchersAttached = false
    }

    private fun handleAnalyzerResult(
        targetEditText: EditText,
        result: TextChangeResult,
        config: LetterDanceConfig,
    ) {
        when (result) {
            TextChangeResult.NoOp -> Unit
            TextChangeResult.CancelAll -> overlayView.cancelAll()
            is TextChangeResult.SpawnBatch -> {
                targetEditText.post {
                    spawnFromEditTextLayout(
                        targetEditText = targetEditText,
                        batch = result,
                        config = config,
                    )
                }
            }
        }
    }

    private fun spawnFromEditTextLayout(
        targetEditText: EditText,
        batch: TextChangeResult.SpawnBatch,
        config: LetterDanceConfig,
    ) {
        if (isDisposed || !isPreviewActive) return
        if (!targetEditText.isAttachedToWindow || !overlayView.isAttachedToWindow) return

        val layout: Layout = targetEditText.layout ?: return
        val lineCount = layout.lineCount
        if (lineCount <= 0) return

        val textLength = layout.getLineEnd(lineCount - 1)
        if (textLength <= 0) return

        targetEditText.getLocationOnScreen(locationBuffer)
        val viewScreenX = locationBuffer[0].toFloat()
        val viewScreenY = locationBuffer[1].toFloat()

        val contentLeft = viewScreenX + targetEditText.totalPaddingLeft - targetEditText.scrollX
        val contentTop = viewScreenY + targetEditText.totalPaddingTop - targetEditText.scrollY
        val visibleTop = viewScreenY + targetEditText.paddingTop - 8f
        val visibleBottom = viewScreenY + targetEditText.height - targetEditText.paddingBottom + 8f

        val density = targetEditText.resources.displayMetrics.density
        val fontSizePx = targetEditText.textSize
        val fm = targetEditText.paint.fontMetrics
        val glyphHeight = (fm.descent - fm.ascent).coerceAtLeast(fontSizePx)

        val bgColor = ContextCompat.getColor(context, R.color.playground_surface)
        val fgColor = targetEditText.currentTextColor

        val events = ArrayList<SpawnGlyphEvent>(batch.glyphs.size)
        for (glyph in batch.glyphs) {
            if (glyph.startIndex >= textLength) continue
            val safeStart = glyph.startIndex.coerceIn(0, textLength)
            val safeEnd = glyph.endIndex.coerceIn(safeStart, textLength)

            val line = layout.getLineForOffset(safeStart)
            val xStart = layout.getPrimaryHorizontal(safeStart)
            val endOnSameLine = safeEnd > safeStart &&
                layout.getLineForOffset((safeEnd - 1).coerceAtLeast(safeStart)) == line

            val measuredFallbackWidth = targetEditText.paint
                .measureText(glyph.text)
                .coerceAtLeast(fontSizePx * 0.5f)

            val (glyphLeft, glyphWidth) = if (endOnSameLine) {
                val xEnd = layout.getPrimaryHorizontal(safeEnd)
                val delta = abs(xEnd - xStart)
                val width = if (delta >= 2f) delta else measuredFallbackWidth
                minOf(xStart, xEnd) to width
            } else {
                xStart to measuredFallbackWidth
            }

            // 反向对齐 KineticOverlayView 的居中基线公式，保证升起落回时与原生字符 0px 咬合。
            val lineBaselineScreenY = contentTop + layout.getLineBaseline(line).toFloat()
            val expectedPivotY = lineBaselineScreenY + (fm.ascent + fm.descent) * 0.5f
            val top = expectedPivotY - glyphHeight * 0.5f
            val bottom = expectedPivotY + glyphHeight * 0.5f
            if (bottom < visibleTop || top > visibleBottom) continue

            val left = contentLeft + glyphLeft
            val right = left + glyphWidth

            events.add(
                SpawnGlyphEvent.fromBounds(
                    left = left,
                    top = top,
                    right = right,
                    bottom = bottom,
                    density = density,
                    fontSizePx = fontSizePx,
                    bgColor = bgColor,
                    useBgMask = config.enableBgMask,
                    bgColorValid = true,
                    fgColor = fgColor,
                    charText = glyph.text,
                    delayMs = glyph.delayMs,
                ),
            )
        }

        if (events.isNotEmpty()) {
            overlayView.spawnBatch(
                events = events,
                isImeCommit = batch.isImeCommit,
                config = config,
            )
        }
    }
}
