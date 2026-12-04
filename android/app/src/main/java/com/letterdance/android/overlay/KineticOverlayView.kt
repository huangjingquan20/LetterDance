package com.letterdance.android.overlay

import android.content.Context
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.util.AttributeSet
import android.view.Choreographer
import android.view.View
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.KineticAnimator
import com.letterdance.android.engine.ParticleSnapshot
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.service.ServiceStateBridge
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * 透明穿透粒子绘制视图：
 * - 同时支持作为全屏无障碍浮层根视图 (`OverlayWindowController`) 与本地实验场内嵌视图 (`PlaygroundPreviewController`)。
 * - 绘制前通过 `getLocationOnScreen` 扣除自身屏幕原点，确保 Android 15 Edge-to-Edge / 刘海屏坐标零误差对齐。
 * - 使用 `Choreographer.FrameCallback` 按 `PerformanceTier.frameIntervalMs` 节拍驱动；无粒子时立即 `View.GONE` 并停止回调，保持 0% 空闲 CPU。
 */
class KineticOverlayView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0,
) : View(context, attrs, defStyleAttr) {

    private val animator = KineticAnimator()
    private val locationBuffer = IntArray(2)
    private val maskRect = RectF()

    private val maskPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
    }

    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG).apply {
        style = Paint.Style.FILL
        textAlign = Paint.Align.CENTER
    }

    @Volatile
    private var currentConfig: LetterDanceConfig = LetterDanceConfig()

    private data class ConfigGeometry(
        val orientation: Int,
        val screenWidthDp: Int,
        val screenHeightDp: Int,
        val densityDpi: Int,
    ) {
        companion object {
            fun from(cfg: Configuration): ConfigGeometry = ConfigGeometry(
                orientation = cfg.orientation,
                screenWidthDp = cfg.screenWidthDp,
                screenHeightDp = cfg.screenHeightDp,
                densityDpi = cfg.densityDpi,
            )
        }
    }

    private var latestSnapshots: List<ParticleSnapshot> = emptyList()
    private var isLoopRunning: Boolean = false
    private var lastRenderFrameTimeMs: Long = 0L
    private var lastConfigGeometry: ConfigGeometry? = resources.configuration?.let {
        ConfigGeometry.from(it)
    }

    /**
     * 若为 `true`（全屏无障碍浮层模式），在空置隐藏与活跃渲染时自动同步更新 `ServiceStateBridge`。
     * 本地 Playground 预览模式保持 `false`。
     */
    var reportServiceBridgeState: Boolean = false

    private var stateListener: ((overlayVisible: Boolean, activeCount: Int) -> Unit)? = null

    init {
        isClickable = false
        isFocusable = false
        isFocusableInTouchMode = false
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        visibility = GONE
    }

    private val frameCallback = object : Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            if (!isAttachedToWindow) {
                isLoopRunning = false
                return
            }

            val nowMs = KineticAnimator.monotonicNowMs()
            val intervalMs = currentConfig.performanceTier.frameIntervalMs
            if (lastRenderFrameTimeMs != 0L && (nowMs - lastRenderFrameTimeMs) < intervalMs) {
                if (!animator.isEmpty()) {
                    Choreographer.getInstance().postFrameCallback(this)
                    return
                }
            }

            animator.pruneExpired(nowMs)
            val snapshots = animator.snapshots(nowMs)
            if (snapshots.isEmpty()) {
                latestSnapshots = emptyList()
                stopAnimationLoopAndHide()
                return
            }

            latestSnapshots = snapshots
            lastRenderFrameTimeMs = nowMs
            notifyState(overlayVisible = true, activeCount = snapshots.size)
            invalidate()
            Choreographer.getInstance().postFrameCallback(this)
        }
    }

    fun setOnOverlayStateChangedListener(
        listener: ((overlayVisible: Boolean, activeCount: Int) -> Unit)?,
    ) {
        stateListener = listener
    }

    fun updateConfig(config: LetterDanceConfig) {
        currentConfig = config.sanitized()
    }

    fun hasActiveParticles(): Boolean = !animator.isEmpty()

    fun spawnBatch(
        events: List<SpawnGlyphEvent>,
        isImeCommit: Boolean = false,
        config: LetterDanceConfig = currentConfig,
    ) {
        if (events.isEmpty()) return
        val clean = config.sanitized()
        currentConfig = clean
        val nowMs = KineticAnimator.monotonicNowMs()
        animator.spawnBatch(events, isImeCommit, clean, nowMs)
        if (animator.isEmpty()) {
            if (latestSnapshots.isEmpty()) {
                stopAnimationLoopAndHide()
            }
            return
        }

        val initialSnaps = animator.snapshots(nowMs)
        latestSnapshots = initialSnaps
        lastRenderFrameTimeMs = 0L
        if (visibility != VISIBLE) {
            visibility = VISIBLE
        }
        notifyState(overlayVisible = true, activeCount = initialSnaps.size)
        invalidate()
        startLoopIfNeeded()
    }

    fun cancelAll() {
        animator.cancelAll()
        latestSnapshots = emptyList()
        stopAnimationLoopAndHide()
    }

    override fun onConfigurationChanged(newConfig: Configuration?) {
        super.onConfigurationChanged(newConfig)
        val next = newConfig?.let { ConfigGeometry.from(it) } ?: return
        val prev = lastConfigGeometry
        lastConfigGeometry = next
        // Android 15 首次 GONE -> VISIBLE relayoutWindow() 会下发未变更几何的初始配置同步；
        // 仅在屏幕方向、尺寸或 DPI 真正改变时清空粒子。
        if (prev != null && next != prev) {
            cancelAll()
        }
    }

    override fun onDetachedFromWindow() {
        Choreographer.getInstance().removeFrameCallback(frameCallback)
        isLoopRunning = false
        super.onDetachedFromWindow()
    }

    override fun onDraw(canvas: Canvas) {
        val snapshots = latestSnapshots
        if (snapshots.isEmpty()) return

        getLocationOnScreen(locationBuffer)
        val originX = locationBuffer[0].toFloat()
        val originY = locationBuffer[1].toFloat()
        val cornerRadius = 2.0f * resources.displayMetrics.density

        // Pass 1：背景遮罩层（仅在背景色均匀有效时绘制，彻底遮蔽底层静止原字且避免渐变区方框）
        for (s in snapshots) {
            if (!s.maskActive || !s.bgColorValid) continue
            maskRect.set(
                s.bounds.left - originX,
                s.bounds.top - originY,
                s.bounds.right - originX,
                s.bounds.bottom - originY,
            )
            maskPaint.color = s.bgColor or (0xFF shl 24)
            canvas.drawRoundRect(maskRect, cornerRadius, cornerRadius, maskPaint)
        }

        // Pass 2：抗锯齿字形上浮层
        for (s in snapshots) {
            if (s.alpha <= 0.005f || s.charText.isEmpty()) continue

            val localLeft = s.bounds.left - originX
            val localTop = s.bounds.top - originY
            val cellW = s.bounds.width
            val cellH = s.bounds.height

            textPaint.textSize = s.fontSizePx.coerceIn(8.0f, 160.0f)
            val alphaInt = (s.alpha * 255.0f).roundToInt().coerceIn(0, 255)
            textPaint.color = (s.fgColor and 0x00FFFFFF) or (alphaInt shl 24)

            val fm = textPaint.fontMetrics
            val pivotX = localLeft + cellW * 0.5f + s.dx
            val pivotY = localTop + cellH * 0.5f + s.dy
            val baselineY = pivotY - (fm.ascent + fm.descent) * 0.5f

            if (abs(s.rotationDeg) >= 0.01f) {
                canvas.save()
                canvas.rotate(s.rotationDeg, pivotX, pivotY)
                canvas.drawText(s.charText, pivotX, baselineY, textPaint)
                canvas.restore()
            } else {
                canvas.drawText(s.charText, pivotX, baselineY, textPaint)
            }
        }
    }

    private fun startLoopIfNeeded() {
        if (!isLoopRunning && isAttachedToWindow) {
            isLoopRunning = true
            Choreographer.getInstance().postFrameCallback(frameCallback)
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        resources.configuration?.let { lastConfigGeometry = ConfigGeometry.from(it) }
        if (!animator.isEmpty()) {
            startLoopIfNeeded()
        }
    }

    private fun stopAnimationLoopAndHide() {
        Choreographer.getInstance().removeFrameCallback(frameCallback)
        isLoopRunning = false
        lastRenderFrameTimeMs = 0L
        if (visibility != GONE) {
            visibility = GONE
        }
        notifyState(overlayVisible = false, activeCount = 0)
        invalidate()
    }

    private fun notifyState(overlayVisible: Boolean, activeCount: Int) {
        if (reportServiceBridgeState) {
            ServiceStateBridge.updateDiagnostics { diag ->
                diag.copy(
                    overlayVisible = overlayVisible,
                    activeParticleCount = activeCount,
                )
            }
        }
        stateListener?.invoke(overlayVisible, activeCount)
    }
}
