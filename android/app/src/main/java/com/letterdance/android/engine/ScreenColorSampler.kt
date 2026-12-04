package com.letterdance.android.engine

import android.accessibilityservice.AccessibilityService
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Rect
import android.graphics.RectF
import android.os.Build
import android.view.Display
import com.letterdance.android.config.LetterDanceConfig
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import kotlin.math.abs
import kotlin.math.ceil
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * 屏幕目标区域颜色采样结果。
 */
data class SampledColors(
    val bgColor: Int,
    val fgColor: Int,
    val bgColorValid: Boolean,
)

/**
 * 基于已捕获截图复用推算的输入框边距与行高微调参数（水平边距严格夹紧至 `[6dp, 24dp]`）。
 */
data class LayoutCalibration(
    val padLeftPx: Float,
    val lineHeightPx: Float? = null,
    val timestampMs: Long = 0L,
)

/**
 * 屏幕局部颜色与一致度采样器（API 30+ 使用 `AccessibilityService.takeScreenshot`）。
 *
 * 严格节流与内存保护：
 * - 按 `(windowId, rectBucket)` 及全局冷却 `>= 1200ms` 节流，绝不逐键截屏。
 * - 采样后立即在 `finally` 中关闭 `HardwareBuffer` 并回收所有临时 `Bitmap`。
 * - 仅当外围边框颜色足够均匀（`maxChannelSpread <= 18`）时才使用真实采样背景色与高对比前景色；
 *   遇到首帧/限流/`FLAG_SECURE`/色差 `> 18` 时，统一兜底为纯白 `#FFFFFF`（`enableBgMask=true`）+ 深墨色 `#111827`。
 * - 在同一次 `swBitmap` 分析中顺带轻量化校准文本内边距与行高（零额外截屏）。
 */
class ScreenColorSampler(private val service: AccessibilityService) {

    private data class BucketKey(
        val windowId: Int,
        val bucketX: Int,
        val bucketY: Int,
    )

    private data class CachedEntry(
        val colors: SampledColors,
        val timestampMs: Long,
    )

    private val cache = ConcurrentHashMap<BucketKey, CachedEntry>()
    private val lastAttemptByBucket = ConcurrentHashMap<BucketKey, Long>()
    private val calibrations = ConcurrentHashMap<BucketKey, LayoutCalibration>()
    private val screenshotExecutor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "letterdance-color-sampler").apply { isDaemon = true }
    }

    @Volatile
    private var lastGlobalScreenshotMs: Long = 0L

    @Volatile
    private var inFlight: Boolean = false

    fun clear() {
        cache.clear()
        lastAttemptByBucket.clear()
        calibrations.clear()
    }

    fun shutdown() {
        clear()
        screenshotExecutor.shutdownNow()
    }

    /**
     * 获取当前窗口与输入控件区域对应的已缓存排版校准参数（若不存在或已过期则返回 `null`）。
     */
    fun getCachedCalibration(windowId: Int, nodeBounds: Rect): LayoutCalibration? {
        if (nodeBounds.isEmpty) return null
        val key = nodeBucketKey(windowId, nodeBounds)
        val entry = calibrations[key] ?: return null
        val nowMs = KineticAnimator.monotonicNowMs()
        if ((nowMs - entry.timestampMs) > CALIBRATION_TTL_MS) {
            calibrations.remove(key, entry)
            return null
        }
        return entry
    }

    /**
     * 同步获取当前窗口/区域缓存的采样颜色（若缓存过期或缺失则立即返回安全的纯白/深墨兜底色，
     * 同时在满足 `>= 1200ms` 节流条件时异步刷新缓存以供后续字符使用）。
     */
    fun sampleOrFallback(
        windowId: Int,
        targetRect: RectF,
        config: LetterDanceConfig,
        nodeBounds: Rect? = null,
        density: Float = 1.0f,
    ): SampledColors {
        if (!config.enableBgMask) {
            return fallbackColors(enableBgMask = false)
        }

        val nowMs = KineticAnimator.monotonicNowMs()
        val key = BucketKey(
            windowId = windowId,
            bucketX = (targetRect.centerX() / BUCKET_SIZE_PX).toInt(),
            bucketY = (targetRect.centerY() / BUCKET_SIZE_PX).toInt(),
        )

        val cached = cache[key]
        if (cached != null && (nowMs - cached.timestampMs) <= CACHE_TTL_MS) {
            return cached.colors
        }

        val fallback = fallbackColors(enableBgMask = true)
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            return fallback
        }

        val lastBucketAttempt = lastAttemptByBucket[key] ?: 0L
        if ((nowMs - lastBucketAttempt) < THROTTLE_MS ||
            (nowMs - lastGlobalScreenshotMs) < THROTTLE_MS ||
            inFlight
        ) {
            return cached?.colors ?: fallback
        }

        lastAttemptByBucket[key] = nowMs
        lastGlobalScreenshotMs = nowMs
        inFlight = true

        val rectCopy = RectF(targetRect)
        val nodeBoundsCopy = nodeBounds?.takeIf { !it.isEmpty }?.let { Rect(it) }
        val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f

        runCatching {
            service.takeScreenshot(
                Display.DEFAULT_DISPLAY,
                screenshotExecutor,
                object : AccessibilityService.TakeScreenshotCallback {
                    override fun onSuccess(screenshot: AccessibilityService.ScreenshotResult) {
                        var hwBitmap: Bitmap? = null
                        var swBitmap: Bitmap? = null
                        val buffer = screenshot.hardwareBuffer
                        try {
                            hwBitmap = Bitmap.wrapHardwareBuffer(buffer, screenshot.colorSpace)
                            if (hwBitmap != null) {
                                swBitmap = hwBitmap.copy(Bitmap.Config.ARGB_8888, false)
                                if (swBitmap != null) {
                                    val sampled = analyzeBitmapRegion(
                                        bitmap = swBitmap,
                                        targetRect = rectCopy,
                                        enableBgMask = true,
                                    )
                                    val completedMs = KineticAnimator.monotonicNowMs()
                                    cache[key] = CachedEntry(
                                        colors = sampled,
                                        timestampMs = completedMs,
                                    )
                                    if (nodeBoundsCopy != null && sampled.bgColorValid) {
                                        calibrateFromBitmapRegion(
                                            bitmap = swBitmap,
                                            nodeBounds = nodeBoundsCopy,
                                            bgColor = sampled.bgColor,
                                            density = safeDensity,
                                            nowMs = completedMs,
                                        )?.let { calibration ->
                                            calibrations[nodeBucketKey(windowId, nodeBoundsCopy)] = calibration
                                        }
                                    }
                                }
                            }
                        } catch (_: Throwable) {
                            cache[key] = CachedEntry(
                                colors = fallbackColors(enableBgMask = true),
                                timestampMs = KineticAnimator.monotonicNowMs(),
                            )
                        } finally {
                            inFlight = false
                            swBitmap?.recycle()
                            hwBitmap?.recycle()
                            buffer.close()
                        }
                    }

                    override fun onFailure(errorCode: Int) {
                        inFlight = false
                        // 如 FLAG_SECURE 窗口或限流错误，缓存纯白/深墨安全兜底避免重复刷屏请求
                        cache[key] = CachedEntry(
                            colors = fallbackColors(enableBgMask = true),
                            timestampMs = KineticAnimator.monotonicNowMs(),
                        )
                    }
                },
            )
        }.onFailure {
            inFlight = false
        }

        return cached?.colors ?: fallback
    }

    private fun nodeBucketKey(windowId: Int, nodeBounds: Rect): BucketKey {
        return BucketKey(
            windowId = windowId,
            bucketX = (nodeBounds.centerX() / BUCKET_SIZE_PX).toInt(),
            bucketY = (nodeBounds.centerY() / BUCKET_SIZE_PX).toInt(),
        )
    }

    private fun analyzeBitmapRegion(
        bitmap: Bitmap,
        targetRect: RectF,
        enableBgMask: Boolean,
    ): SampledColors {
        val w = bitmap.width
        val h = bitmap.height
        if (w <= 4 || h <= 4) {
            return fallbackColors(enableBgMask)
        }

        val l = targetRect.left.roundToInt().coerceIn(0, w - 1)
        val t = targetRect.top.roundToInt().coerceIn(0, h - 1)
        val r = targetRect.right.roundToInt().coerceIn(l + 1, w)
        val b = targetRect.bottom.roundToInt().coerceIn(t + 1, h)

        val pad = 3
        val topY = (t - pad).coerceIn(0, h - 1)
        val botY = (b + pad).coerceIn(0, h - 1)
        val rightX = (r + pad).coerceIn(0, w - 1)
        val leftX = (l - pad).coerceIn(0, w - 1)
        val midX = ((l + r) / 2).coerceIn(0, w - 1)
        val midY = ((t + b) / 2).coerceIn(0, h - 1)

        // 采样外围上下及右外侧边框点（避开紧邻左侧前字和闪烁光标）
        val sampleCoords = arrayOf(
            leftX to topY,
            midX to topY,
            rightX to topY,
            leftX to botY,
            midX to botY,
            rightX to botY,
            rightX to midY,
            ((l + midX) / 2).coerceIn(0, w - 1) to topY,
            ((midX + r) / 2).coerceIn(0, w - 1) to topY,
            ((l + midX) / 2).coerceIn(0, w - 1) to botY,
            ((midX + r) / 2).coerceIn(0, w - 1) to botY,
        )

        val borderColors = IntArray(sampleCoords.size)
        for (i in sampleCoords.indices) {
            val (px, py) = sampleCoords[i]
            borderColors[i] = bitmap.getPixel(px, py)
        }

        val uniformity = evaluateBorderUniformity(borderColors, enableBgMask)
        if (!uniformity.bgColorValid) {
            return uniformity
        }

        // 若采样已落在均匀纯色背景上，在目标字符矩形内部寻找对比色像素作为前景色估算
        val bg = uniformity.bgColor
        val bgR = Color.red(bg)
        val bgG = Color.green(bg)
        val bgB = Color.blue(bg)
        var bestFg = uniformity.fgColor
        var bestDist = 0

        val stepX = max(1, (r - l) / 6)
        val stepY = max(1, (b - t) / 6)
        var y = t
        while (y < b) {
            var x = l
            while (x < r) {
                val px = bitmap.getPixel(x, y)
                val dist = abs(Color.red(px) - bgR) +
                    abs(Color.green(px) - bgG) +
                    abs(Color.blue(px) - bgB)
                if (dist > bestDist && dist >= 72) {
                    bestDist = dist
                    bestFg = px or (0xFF shl 24)
                }
                x += stepX
            }
            y += stepY
        }

        return SampledColors(
            bgColor = bg,
            fgColor = bestFg,
            bgColorValid = true,
        )
    }

    private fun calibrateFromBitmapRegion(
        bitmap: Bitmap,
        nodeBounds: Rect,
        bgColor: Int,
        density: Float,
        nowMs: Long,
    ): LayoutCalibration? {
        val w = bitmap.width
        val h = bitmap.height
        if (w <= 8 || h <= 8) return null

        val boxW = nodeBounds.width()
        val boxH = nodeBounds.height()
        val minBoxW = (48f * density).roundToInt()
        val minBoxH = (20f * density).roundToInt()
        val maxBoxH = (220f * density).roundToInt()
        if (boxW < minBoxW || boxH < minBoxH || boxH > maxBoxH) {
            return null
        }

        val l = nodeBounds.left.coerceIn(0, w - 1)
        val t = nodeBounds.top.coerceIn(0, h - 1)
        val r = nodeBounds.right.coerceIn(l + 1, w)
        val b = nodeBounds.bottom.coerceIn(t + 1, h)

        val insetY = max(3, (boxH * 0.14f).roundToInt())
        val innerTop = (t + insetY).coerceIn(0, h - 1)
        val innerBot = (b - insetY).coerceIn(innerTop + 1, h)
        val stripW = min(r - l, ceil(120f * density).toInt()).coerceAtLeast(1)
        val stripH = (innerBot - innerTop).coerceAtLeast(1)
        if (stripW < ceil(MIN_HORIZONTAL_MARGIN_DP * density).toInt()) {
            return null
        }

        val pixels = IntArray(stripW * stripH)
        bitmap.getPixels(pixels, 0, stripW, l, innerTop, stripW, stripH)
        return calibrateMarginsFromPixels(
            pixels = pixels,
            width = stripW,
            height = stripH,
            bgColor = bgColor,
            density = density,
            nowMs = nowMs,
        )
    }

    companion object {
        const val THROTTLE_MS = 1200L
        private const val CACHE_TTL_MS = 4000L
        private const val CALIBRATION_TTL_MS = 8000L
        private const val BUCKET_SIZE_PX = 160f
        const val MAX_UNIFORM_CHANNEL_SPREAD = 18
        const val MIN_HORIZONTAL_MARGIN_DP = 6f
        const val MAX_HORIZONTAL_MARGIN_DP = 24f
        private const val INK_DISTANCE_THRESHOLD = 68

        /**
         * 构建锁死纯白兜底背景色 (`#FFFFFF`) 与深墨文字色 (`#111827`) 的安全采样结果。
         */
        fun fallbackColors(enableBgMask: Boolean): SampledColors {
            return if (enableBgMask) {
                SampledColors(
                    bgColor = LetterDanceConfig.DEFAULT_PRIMARY_COLOR_INT,
                    fgColor = LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT,
                    bgColorValid = true,
                )
            } else {
                SampledColors(
                    bgColor = 0,
                    fgColor = LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT,
                    bgColorValid = false,
                )
            }
        }

        /**
         * 纯色差一致性判断（无 Bitmap 依赖，可供 JVM 单元测试直接调用）。
         * - 边框色差 `<= 18` 时保留真实背景色与高对比度前景色（深色界面准确适配）。
         * - 边框色差 `> 18` 或为空时，统一回退至纯白 `#FFFFFF`（若启用遮罩）与 `#111827` 深墨字色。
         */
        internal fun evaluateBorderUniformity(
            borderColors: IntArray,
            enableBgMask: Boolean = true,
        ): SampledColors {
            if (borderColors.isEmpty()) {
                return fallbackColors(enableBgMask)
            }
            var minR = 255
            var maxR = 0
            var minG = 255
            var maxG = 0
            var minB = 255
            var maxB = 0
            var sumR = 0L
            var sumG = 0L
            var sumB = 0L

            for (c in borderColors) {
                val r = (c ushr 16) and 0xFF
                val g = (c ushr 8) and 0xFF
                val b = c and 0xFF
                minR = min(minR, r)
                maxR = max(maxR, r)
                minG = min(minG, g)
                maxG = max(maxG, g)
                minB = min(minB, b)
                maxB = max(maxB, b)
                sumR += r
                sumG += g
                sumB += b
            }

            val spread = maxOf(maxR - minR, maxG - minG, maxB - minB)
            if (spread > MAX_UNIFORM_CHANNEL_SPREAD) {
                return fallbackColors(enableBgMask)
            }

            val n = borderColors.size
            val avgR = (sumR / n).toInt().coerceIn(0, 255)
            val avgG = (sumG / n).toInt().coerceIn(0, 255)
            val avgB = (sumB / n).toInt().coerceIn(0, 255)
            val bgColor = (0xFF shl 24) or (avgR shl 16) or (avgG shl 8) or avgB

            val luminance = 0.299f * avgR + 0.587f * avgG + 0.114f * avgB
            val contrastFg = if (luminance >= 128f) {
                LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT
            } else {
                0xFFF9FAFB.toInt()
            }

            return SampledColors(
                bgColor = bgColor,
                fgColor = contrastFg,
                bgColorValid = true,
            )
        }

        internal fun clampHorizontalMarginPx(rawPadPx: Float, density: Float): Float {
            val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
            return rawPadPx.coerceIn(
                MIN_HORIZONTAL_MARGIN_DP * safeDensity,
                MAX_HORIZONTAL_MARGIN_DP * safeDensity,
            )
        }

        /**
         * 纯像素数组排版边距与行高轻量化校准（无 Android 运行时依赖，支持 JVM 单元测试）。
         */
        internal fun calibrateMarginsFromPixels(
            pixels: IntArray,
            width: Int,
            height: Int,
            bgColor: Int,
            density: Float,
            nowMs: Long = 0L,
        ): LayoutCalibration? {
            if (width <= 0 || height <= 0 || pixels.size < width * height) return null
            val safeDensity = if (density.isFinite()) density.coerceAtLeast(0.75f) else 1.0f
            val bgR = (bgColor ushr 16) and 0xFF
            val bgG = (bgColor ushr 8) and 0xFF
            val bgB = bgColor and 0xFF

            val minScanX = floor(MIN_HORIZONTAL_MARGIN_DP * safeDensity).toInt().coerceIn(0, width - 1)
            val maxScanX = min(width - 1, ceil(MAX_HORIZONTAL_MARGIN_DP * safeDensity).toInt())
            val minInkRowsPerCol = if (height >= 12) 2 else 1

            var firstInkX = -1
            for (x in minScanX..maxScanX) {
                var inkRows = 0
                for (y in 0 until height) {
                    val px = pixels[y * width + x]
                    val dist = abs(((px ushr 16) and 0xFF) - bgR) +
                        abs(((px ushr 8) and 0xFF) - bgG) +
                        abs((px and 0xFF) - bgB)
                    if (dist >= INK_DISTANCE_THRESHOLD) {
                        inkRows++
                        if (inkRows >= minInkRowsPerCol) {
                            firstInkX = x
                            break
                        }
                    }
                }
                if (firstInkX >= 0) break
            }

            if (firstInkX < 0) return null

            val scanEndX = min(width - 1, firstInkX + ceil(96f * safeDensity).toInt())
            val maxGap = max(2, (3f * safeDensity).roundToInt())
            var bandTop = -1
            var bandBottom = -1
            var gapCount = 0

            for (y in 0 until height) {
                var rowHasInk = false
                for (x in firstInkX..scanEndX) {
                    val px = pixels[y * width + x]
                    val dist = abs(((px ushr 16) and 0xFF) - bgR) +
                        abs(((px ushr 8) and 0xFF) - bgG) +
                        abs((px and 0xFF) - bgB)
                    if (dist >= INK_DISTANCE_THRESHOLD) {
                        rowHasInk = true
                        break
                    }
                }
                if (rowHasInk) {
                    if (bandTop < 0) bandTop = y
                    bandBottom = y
                    gapCount = 0
                } else if (bandTop >= 0) {
                    gapCount++
                    if (gapCount > maxGap) break
                }
            }

            val lineHeightPx = if (bandTop >= 0 && bandBottom >= bandTop) {
                val inkH = (bandBottom - bandTop + 1).toFloat()
                if (inkH in (8f * safeDensity)..(64f * safeDensity)) {
                    (inkH * 1.26f).coerceIn(14f * safeDensity, 72f * safeDensity)
                } else {
                    null
                }
            } else {
                null
            }

            return LayoutCalibration(
                padLeftPx = clampHorizontalMarginPx(firstInkX.toFloat(), safeDensity),
                lineHeightPx = lineHeightPx,
                timestampMs = nowMs,
            )
        }
    }
}
