package com.letterdance.android.engine

import android.graphics.RectF
import com.letterdance.android.config.LetterDanceConfig
import java.util.ArrayDeque
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt
import kotlin.math.sin

/**
 * 纯 Kotlin 矩形坐标（避免 JVM 单元测试中 `android.graphics.RectF` 方法被 stub 返回 0 的陷阱）。
 */
data class GlyphRect(
    val left: Float,
    val top: Float,
    val right: Float,
    val bottom: Float,
) {
    val width: Float
        get() = (right - left).coerceAtLeast(1f)

    val height: Float
        get() = (bottom - top).coerceAtLeast(1f)

    val centerX: Float
        get() = (left + right) * 0.5f

    val centerY: Float
        get() = (top + bottom) * 0.5f

    fun toRectF(): RectF = RectF(left, top, right, bottom)
}

/**
 * 单个待上浮字符的生成事件。
 */
data class SpawnGlyphEvent(
    val screenRect: RectF,
    val density: Float,
    val fontSizePx: Float,
    val bgColor: Int,
    val useBgMask: Boolean,
    val bgColorValid: Boolean,
    val fgColor: Int,
    val charText: String,
    val delayMs: Int = 0,
    val bounds: GlyphRect = GlyphRect(
        left = screenRect.left,
        top = screenRect.top,
        right = screenRect.right,
        bottom = screenRect.bottom,
    ),
) {
    companion object {
        /**
         * 便于 JVM 纯单元测试与无需预先构造 `RectF` 的场景直接创建事件。
         */
        fun fromBounds(
            left: Float,
            top: Float,
            right: Float,
            bottom: Float,
            density: Float = 1.0f,
            fontSizePx: Float = 18.0f,
            bgColor: Int = 0xFFFFFFFF.toInt(),
            useBgMask: Boolean = true,
            bgColorValid: Boolean = true,
            fgColor: Int = 0xFF111827.toInt(),
            charText: String,
            delayMs: Int = 0,
        ): SpawnGlyphEvent {
            val rect = RectF().apply {
                this.left = left
                this.top = top
                this.right = right
                this.bottom = bottom
            }
            return SpawnGlyphEvent(
                screenRect = rect,
                density = density,
                fontSizePx = fontSizePx,
                bgColor = bgColor,
                useBgMask = useBgMask,
                bgColorValid = bgColorValid,
                fgColor = fgColor,
                charText = charText,
                delayMs = delayMs,
                bounds = GlyphRect(left, top, right, bottom),
            )
        }
    }
}

/**
 * 单帧求解后的粒子渲染快照。
 */
data class ParticleSnapshot(
    val id: Long,
    val screenRect: RectF,
    val bounds: GlyphRect,
    val fontSizePx: Float,
    val maskActive: Boolean,
    val bgColor: Int,
    val bgColorValid: Boolean,
    val fgColor: Int,
    val charText: String,
    val dx: Float,
    val dy: Float,
    val rotationDeg: Float,
    val alpha: Float,
)

/**
 * 1:1 复刻桌面端 `src/animator.rs` 的纯数学动画物理引擎与活跃粒子池。
 *
 * - 5 次牛顿迭代求解 `cubic-bezier(0.22, 1.0, 0.36, 1.0)`。
 * - 支持 `animation-fill-mode: both`（错峰等待期提前遮罩底层原字）。
 * - 常规输入池上限 `MAX_CONCURRENT_GLYPHS = 3`，IME 整词提交上限 `MAX_IME_COMMIT_GLYPHS = 8`。
 * - 30 秒同矩形冷却防重、远距离跳变清理、亚像素吸附归零。
 */
class KineticAnimator {
    private data class Particle(
        val id: Long,
        val bounds: GlyphRect,
        val density: Float,
        val fontSizePx: Float,
        val bgColor: Int,
        val useBgMask: Boolean,
        val bgColorValid: Boolean,
        val fgColor: Int,
        val charText: String,
        val createdAtMs: Long,
        val delayS: Float,
        val durationS: Float,
        val riseDp: Float,
        val jitterAmpDp: Float,
        val jitterRotDeg: Float,
        val baseAlpha: Float,
        val dirSign: Float,
    ) {
        fun isExpired(nowMs: Long): Boolean {
            val elapsedS = (nowMs - createdAtMs).toFloat() / 1000.0f
            return elapsedS >= (delayS + durationS)
        }

        fun snapshot(nowMs: Long): ParticleSnapshot? {
            val elapsedS = (nowMs - createdAtMs).toFloat() / 1000.0f
            val totalS = delayS + durationS
            if (elapsedS < 0.0f || elapsedS >= totalS) {
                return null
            }

            val scaleDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
            val risePx = riseDp * scaleDensity

            // 1. 处于 `animation-delay` 错峰等待期：提前开启遮罩 (`animation-fill-mode: both`)，字符透明
            if (elapsedS < delayS) {
                return ParticleSnapshot(
                    id = id,
                    screenRect = bounds.toRectF(),
                    bounds = bounds,
                    fontSizePx = fontSizePx,
                    maskActive = useBgMask,
                    bgColor = bgColor,
                    bgColorValid = bgColorValid,
                    fgColor = fgColor,
                    charText = charText,
                    dx = 0.0f,
                    dy = risePx,
                    rotationDeg = 0.0f,
                    alpha = 0.0f,
                )
            }

            val u = ((elapsedS - delayS) / durationS).coerceIn(0.0f, 1.0f)
            val ease = cubicBezierKinetic(u)
            val jitterPx = jitterAmpDp * scaleDensity

            var dy = risePx * (1.0f - ease)
            val alpha = (ease * baseAlpha).coerceIn(0.0f, 1.0f)

            var dx: Float
            var rot: Float
            if (jitterPx <= 0.01f && jitterRotDeg <= 0.01f) {
                dx = 0.0f
                rot = 0.0f
            } else {
                val tailFade = (1.0f - smoothstep(0.68f, 1.0f, u)).coerceIn(0.0f, 1.0f)
                val decay = exp(-7.0f * u) * tailFade
                dx = dirSign * jitterPx * decay * sin(u * 3.0f * TAU)
                rot = dirSign * jitterRotDeg * decay * cos(u * 2.5f * TAU)
            }

            // 末尾亚像素吸附归零，确保 1:1 咬合原生字符边缘零重影
            if (abs(dx) < 0.08f || u > 0.96f) {
                dx = 0.0f
            }
            if (abs(dy) < 0.2f || u > 0.96f) {
                dy = 0.0f
            }
            if (abs(rot) < 0.05f || u > 0.96f) {
                rot = 0.0f
            }

            return ParticleSnapshot(
                id = id,
                screenRect = bounds.toRectF(),
                bounds = bounds,
                fontSizePx = fontSizePx,
                maskActive = useBgMask,
                bgColor = bgColor,
                bgColorValid = bgColorValid,
                fgColor = fgColor,
                charText = charText,
                dx = dx,
                dy = dy,
                rotationDeg = rot,
                alpha = alpha,
            )
        }
    }

    private data class RecentRect(
        val rect: GlyphRect,
        val timestampMs: Long,
    )

    private val lock = Any()
    private val particles = mutableListOf<Particle>()
    private val recentRects = ArrayDeque<RecentRect>(RECENT_RECT_CAP)
    private var nextId = 1L

    fun isEmpty(): Boolean = synchronized(lock) {
        particles.isEmpty()
    }

    fun activeCount(): Int = synchronized(lock) {
        particles.size
    }

    /**
     * 立即清空所有粒子与近期防重记录（用于退格/删除/导航键/切换焦点打断）。
     */
    fun cancelAll() = synchronized(lock) {
        particles.clear()
        recentRects.clear()
    }

    /**
     * 批量注入新字符粒子。
     */
    fun spawnBatch(
        events: List<SpawnGlyphEvent>,
        isImeCommit: Boolean,
        config: LetterDanceConfig,
        nowMs: Long = monotonicNowMs(),
    ) = synchronized(lock) {
        if (events.isEmpty()) return

        val cleanCfg = config.sanitized()
        pruneExpiredLocked(nowMs)
        while (recentRects.isNotEmpty()) {
            val head = recentRects.peekFirst() ?: break
            if ((nowMs - head.timestampMs) > LetterDanceConfig.RECENT_RECT_COOLDOWN_MS) {
                recentRects.removeFirst()
            } else {
                break
            }
        }

        val maxCap = if (isImeCommit) {
            LetterDanceConfig.MAX_IME_COMMIT_GLYPHS
        } else {
            LetterDanceConfig.MAX_CONCURRENT_GLYPHS
        }
        val keepStart = (events.size - maxCap).coerceAtLeast(0)
        val kept = events.subList(keepStart, events.size)
        val baseDelayMs = kept.first().delayMs
        val batchDirSign = if (nextId % 2L == 0L) 1.0f else -1.0f

        val firstBounds = kept[0].bounds
        val lastParticle = particles.lastOrNull()
        if (lastParticle != null) {
            val jumpX = abs(lastParticle.bounds.left - firstBounds.left)
            val jumpY = abs(lastParticle.bounds.top - firstBounds.top)
            if (jumpX > 1400.0f || jumpY > 1000.0f) {
                particles.clear()
                recentRects.clear()
            }
        }

        if (isImeCommit) {
            val commitMinLeft = kept.minOf { it.bounds.left }
            val commitTop = firstBounds.top
            val rowTol = (firstBounds.height * 0.85f).roundToInt().coerceAtLeast(16).toFloat()
            particles.removeAll { p ->
                abs(p.bounds.top - commitTop) <= rowTol && p.bounds.centerX >= commitMinLeft
            }
            recentRects.removeAll { r ->
                abs(r.rect.top - commitTop) <= rowTol && r.rect.centerX >= commitMinLeft
            }
        }

        for ((idx, ev) in kept.withIndex()) {
            val overlapsActive = particles.any { rectsSubstantiallyOverlap(it.bounds, ev.bounds) }
            val overlapsRecent = recentRects.any { rectsSubstantiallyOverlap(it.rect, ev.bounds) }
            if (overlapsActive || overlapsRecent) {
                continue
            }

            while (particles.size >= maxCap) {
                particles.removeAt(0)
            }

            val id = nextId
            nextId = if (nextId == Long.MAX_VALUE) 1L else nextId + 1L
            val dirSign = when {
                isImeCommit -> batchDirSign
                id % 2L == 0L -> 1.0f
                else -> -1.0f
            }
            val relDelayMs = if (isImeCommit) {
                0
            } else {
                (ev.delayMs - baseDelayMs)
                    .coerceAtLeast(0)
                    .coerceAtMost(idx * cleanCfg.staggerMs)
            }

            val safeDensity = if (ev.density.isFinite()) ev.density.coerceAtLeast(0.75f) else 1.0f
            val safeFontPx = if (ev.fontSizePx.isFinite()) ev.fontSizePx.coerceIn(8.0f, 160.0f) else 18.0f * safeDensity

            particles.add(
                Particle(
                    id = id,
                    bounds = ev.bounds,
                    density = safeDensity,
                    fontSizePx = safeFontPx,
                    bgColor = ev.bgColor,
                    useBgMask = ev.useBgMask && cleanCfg.enableBgMask,
                    bgColorValid = ev.bgColorValid,
                    fgColor = ev.fgColor,
                    charText = ev.charText,
                    createdAtMs = nowMs,
                    delayS = (relDelayMs / 1000.0f).coerceIn(0.0f, 0.3f),
                    durationS = (cleanCfg.durationMs / 1000.0f).coerceIn(0.10f, 0.6f),
                    riseDp = cleanCfg.floatDistanceDp,
                    jitterAmpDp = cleanCfg.jitterAmplitudeDp,
                    jitterRotDeg = cleanCfg.jitterRotationDeg,
                    baseAlpha = cleanCfg.opacity,
                    dirSign = dirSign,
                ),
            )

            if (recentRects.size >= RECENT_RECT_CAP) {
                recentRects.removeFirst()
            }
            recentRects.addLast(RecentRect(ev.bounds, nowMs))
        }
    }

    fun pruneExpired(nowMs: Long = monotonicNowMs()) = synchronized(lock) {
        pruneExpiredLocked(nowMs)
    }

    fun snapshots(nowMs: Long = monotonicNowMs()): List<ParticleSnapshot> = synchronized(lock) {
        if (particles.isEmpty()) return emptyList()
        val result = ArrayList<ParticleSnapshot>(particles.size)
        for (p in particles) {
            val snap = p.snapshot(nowMs)
            if (snap != null) {
                result.add(snap)
            }
        }
        result
    }

    fun computeBoundingBox(snapshots: List<ParticleSnapshot>): GlyphRect? {
        if (snapshots.isEmpty()) return null
        var minX = Float.POSITIVE_INFINITY
        var minY = Float.POSITIVE_INFINITY
        var maxX = Float.NEGATIVE_INFINITY
        var maxY = Float.NEGATIVE_INFINITY
        for (s in snapshots) {
            val jitterPad = kotlin.math.ceil(abs(s.dx)) + if (abs(s.rotationDeg) > 0.1f) 6f else 0f
            val padX = 8f + jitterPad
            val padYTop = 6f + if (abs(s.rotationDeg) > 0.1f) 4f else 0f
            val padYBottom = kotlin.math.ceil(s.dy).coerceAtLeast(0f) + 6f
            minX = min(minX, s.bounds.left - padX)
            minY = min(minY, s.bounds.top - padYTop)
            maxX = max(maxX, s.bounds.right + padX)
            maxY = max(maxY, s.bounds.bottom + padYBottom)
        }
        return GlyphRect(minX, minY, maxX, maxY)
    }

    private fun pruneExpiredLocked(nowMs: Long) {
        particles.removeAll { it.isExpired(nowMs) }
    }

    companion object {
        private const val RECENT_RECT_CAP = 128
        private const val TAU = (2.0 * PI).toFloat()

        fun monotonicNowMs(): Long = System.nanoTime() / 1_000_000L

        /**
         * 精确求解 CSS `cubic-bezier(0.22, 1.0, 0.36, 1.0)`（5 次牛顿迭代）。
         */
        fun cubicBezierKinetic(x: Float): Float {
            val clampedX = x.coerceIn(0.0f, 1.0f)
            if (clampedX <= 0.0f) return 0.0f
            if (clampedX >= 1.0f) return 1.0f

            val x1 = 0.22f
            val y1 = 1.0f
            val x2 = 0.36f
            val y2 = 1.0f

            var t = clampedX
            for (i in 0 until 5) {
                val inv = 1.0f - t
                val bx = 3.0f * inv * inv * t * x1 + 3.0f * inv * t * t * x2 + t * t * t
                val err = bx - clampedX
                if (abs(err) < 1e-5f) break
                val dbx = 3.0f * inv * inv * x1 +
                    6.0f * inv * t * (x2 - x1) +
                    3.0f * t * t * (1.0f - x2)
                if (abs(dbx) < 1e-5f) break
                t = (t - err / dbx).coerceIn(0.0f, 1.0f)
            }

            val inv = 1.0f - t
            return (3.0f * inv * inv * t * y1 + 3.0f * inv * t * t * y2 + t * t * t).coerceIn(0.0f, 1.0f)
        }

        fun smoothstep(edge0: Float, edge1: Float, x: Float): Float {
            val t = ((x - edge0) / (edge1 - edge0)).coerceIn(0.0f, 1.0f)
            return t * t * (3.0f - 2.0f * t)
        }

        internal fun rectsSubstantiallyOverlap(a: GlyphRect, b: GlyphRect): Boolean {
            if (abs(a.top - b.top) > 6.0f) {
                return false
            }
            if (abs(a.left - b.left) <= 3.0f) {
                return true
            }
            val overlapW = (min(a.right, b.right) - max(a.left, b.left)).coerceAtLeast(0.0f)
            val minW = min(a.width, b.width).coerceAtLeast(1.0f)
            return overlapW >= minW * 0.45f
        }
    }
}
