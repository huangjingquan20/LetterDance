package com.letterdance.android.engine

import com.letterdance.android.config.LetterDanceConfig
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class KineticAnimatorTest {

    private fun eventAt(
        left: Float,
        top: Float,
        delayMs: Int = 0,
        ch: String = "a",
        density: Float = 1.0f,
        width: Float = 14f,
        height: Float = 20f,
        bgColorValid: Boolean = true,
    ): SpawnGlyphEvent {
        return SpawnGlyphEvent.fromBounds(
            left = left,
            top = top,
            right = left + width,
            bottom = top + height,
            density = density,
            fontSizePx = 18f * density,
            bgColor = 0xFFFFFFFF.toInt(),
            useBgMask = true,
            bgColorValid = bgColorValid,
            fgColor = 0xFF111827.toInt(),
            charText = ch,
            delayMs = delayMs,
        )
    }

    @Test
    fun `cubicBezierKinetic matches endpoints and ease-out curve`() {
        assertEquals(0.0f, KineticAnimator.cubicBezierKinetic(0.0f), 1e-5f)
        assertEquals(1.0f, KineticAnimator.cubicBezierKinetic(1.0f), 1e-5f)
        val mid = KineticAnimator.cubicBezierKinetic(0.5f)
        assertTrue("Expected ease-out midpoint > 0.85, got $mid", mid > 0.85f && mid < 1.0f)
    }

    @Test
    fun `pool limits normal typing to 3 glyphs and applies fill-mode both during delay`() {
        val animator = KineticAnimator()
        val cfg = LetterDanceConfig()
        val t0 = 10_000L

        val batch = listOf('a', 'b', 'c', 'd', 'e', 'f').mapIndexed { idx, ch ->
            eventAt(left = 100f + idx * 16f, top = 200f, delayMs = idx * 26, ch = ch.toString())
        }
        animator.spawnBatch(batch, isImeCommit = false, config = cfg, nowMs = t0)
        assertEquals(3, animator.activeCount())

        val snaps = animator.snapshots(t0 + 10L)
        assertEquals(listOf("d", "e", "f"), snaps.map { it.charText })
        // 截断后首个保留字 ('d') 的延迟归零并立即起飞
        assertTrue(snaps[0].alpha > 0.0f)
        // 第二个字 ('e') 在 10ms 时处于 26ms 等待期：遮罩已激活、透明且位于初始 risePx
        assertTrue(snaps[1].maskActive)
        assertEquals(0.0f, snaps[1].alpha, 1e-5f)
        assertEquals(7.0f, snaps[1].dy, 1e-3f)

        // 连续单字连打 10 次，池内始终仅保留最后 3 个
        for (i in 0 until 10) {
            animator.spawnBatch(
                listOf(eventAt(left = 300f + i * 16f, top = 200f, delayMs = 0, ch = i.toString())),
                isImeCommit = false,
                config = cfg,
                nowMs = t0,
            )
        }
        assertEquals(3, animator.activeCount())
        val finalChars = animator.snapshots(t0 + 10L).map { it.charText }
        assertEquals(listOf("7", "8", "9"), finalChars)
    }

    @Test
    fun `density scales dp rise and jitter amplitude and settles cleanly to zero`() {
        val animator = KineticAnimator()
        val cfg = LetterDanceConfig(
            durationMs = 220,
            floatDistanceDp = 8.0f,
            jitterAmplitudeDp = 5.0f,
            jitterRotationDeg = 9.0f,
        )
        val t0 = 50_000L

        animator.spawnBatch(
            listOf(eventAt(left = 200f, top = 300f, delayMs = 0, ch = "K", density = 3.0f)),
            isImeCommit = false,
            config = cfg,
            nowMs = t0,
        )

        val start = animator.snapshots(t0)
        assertEquals(1, start.size)
        // 8dp * 3.0 density = 24px
        assertEquals(24.0f, start[0].dy, 0.05f)

        val mid = animator.snapshots(t0 + 25L)
        assertEquals(1, mid.size)
        assertTrue(abs(mid[0].dx) > 0.1f || abs(mid[0].rotationDeg) > 0.1f)

        // u > 0.96 阶段亚像素吸附归零
        val end = animator.snapshots(t0 + 215L)
        assertEquals(1, end.size)
        assertEquals(0.0f, end[0].dx, 1e-5f)
        assertEquals(0.0f, end[0].dy, 1e-5f)
        assertEquals(0.0f, end[0].rotationDeg, 1e-5f)
    }

    @Test
    fun `duplicate or overlapping rect never retriggers within 30s cooldown and cancelAll resets`() {
        val animator = KineticAnimator()
        val cfg = LetterDanceConfig()
        val t0 = 100_000L

        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "h")), false, cfg, t0)
        assertEquals(1, animator.activeCount())

        // 100ms 后重传重叠的 'h'(101) 与新字 'e'(116)，'h' 绝不能重播
        val t1 = t0 + 100L
        animator.spawnBatch(
            listOf(eventAt(101f, 200f, 0, "h"), eventAt(116f, 200f, 26, "e")),
            false,
            cfg,
            t1,
        )
        val snaps = animator.snapshots(t1 + 5L)
        assertEquals(2, snaps.size)
        assertTrue(snaps[0].alpha > 0.8f && snaps[0].dy < 1.5f)

        // 30s 冷却期内重传 'h' 不再生效
        val t2 = t0 + 10_000L
        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "h")), false, cfg, t2)
        assertTrue(animator.snapshots(t2 + 5L).isEmpty())

        // 30s 冷却过期后可重新触发
        val tExpired = t0 + LetterDanceConfig.RECENT_RECT_COOLDOWN_MS + 100L
        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "h")), false, cfg, tExpired)
        assertEquals(1, animator.activeCount())

        // cancelAll 立即解除冷却，允许原位重打
        animator.cancelAll()
        assertTrue(animator.isEmpty())
        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "x")), false, cfg, tExpired + 10L)
        assertEquals(1, animator.activeCount())
    }

    @Test
    fun `ime commit clears same-row pinyin to right while keeping left neighbor and previous line`() {
        val animator = KineticAnimator()
        val cfg = LetterDanceConfig(jitterAmplitudeDp = 2.0f)
        val t0 = 200_000L

        // 上一行旧字 (density=2.0 -> height=40)
        animator.spawnBatch(
            listOf(eventAt(100f, 120f, 0, "上", density = 2.0f, width = 36f, height = 40f)),
            isImeCommit = false,
            config = cfg,
            nowMs = t0,
        )
        // 同行紧邻左侧旧字 '好' at [86..100] (centerX = 93 < commitMinLeft = 100)
        animator.spawnBatch(
            listOf(eventAt(86f, 200f, 0, "好", density = 2.0f, width = 14f, height = 40f)),
            isImeCommit = false,
            config = cfg,
            nowMs = t0 + 5L,
        )
        // 同行拼音残留 'n' at [100..118]（共 3 个活跃粒子：上、好、n，未触及普通上限 3）
        animator.spawnBatch(
            listOf(eventAt(100f, 200f, 0, "n", density = 2.0f, width = 18f, height = 40f)),
            isImeCommit = false,
            config = cfg,
            nowMs = t0 + 10L,
        )

        // 中文整词提交（即便汉字 top=182 与拼音 top=200 相差 18px，rowTol = round(40*0.85)=34 仍能清掉同行拼音且保留上一行 '上'）
        val tCommit = t0 + 40L
        val commitBatch = listOf("心", "理", "咨", "询").mapIndexed { idx, ch ->
            eventAt(100f + idx * 36f, 182f, idx * 26, ch, density = 2.0f, width = 36f, height = 40f)
        }
        animator.spawnBatch(commitBatch, isImeCommit = true, config = cfg, nowMs = tCommit)

        val snaps = animator.snapshots(tCommit + 20L)
        val rendered = snaps.map { it.charText }
        assertEquals(listOf("上", "好", "心", "理", "咨", "询"), rendered)

        // 新提交的 4 个汉字必须 delay == 0 且 dx/dy/alpha 同步一致
        val committedSnaps = snaps.subList(2, 6)
        assertTrue(committedSnaps.all {
            abs(it.dy - committedSnaps[0].dy) < 1e-4f &&
                abs(it.dx - committedSnaps[0].dx) < 1e-4f &&
                abs(it.alpha - committedSnaps[0].alpha) < 1e-4f &&
                it.alpha > 0f
        })

        // 左侧紧邻旧字 '好' 仍处于 30s 冷却保护期内
        animator.spawnBatch(
            listOf(eventAt(86f, 200f, 0, "好", density = 2.0f, width = 14f, height = 40f)),
            isImeCommit = false,
            config = cfg,
            nowMs = tCommit + 300L,
        )
        assertTrue(animator.snapshots(tCommit + 305L).isEmpty())

        // 一次提交 8 字长词（MAX_IME_COMMIT_GLYPHS = 8）全部同步起飞并在 225ms 后落定清空
        val tLong = t0 + 2_000L
        val longBatch = listOf("今", "天", "天", "气", "真", "的", "很", "好").mapIndexed { idx, ch ->
            eventAt(200f + idx * 36f, 400f, idx * 26, ch, density = 2.0f, width = 36f, height = 40f)
        }
        animator.spawnBatch(longBatch, isImeCommit = true, config = cfg, nowMs = tLong)
        assertEquals(8, animator.activeCount())
        assertTrue(animator.snapshots(tLong + 225L).isEmpty())
    }

    @Test
    fun `far jump clears previous particles and cooldown and nan opacity is sanitized`() {
        val animator = KineticAnimator()
        val dirtyCfg = LetterDanceConfig(opacity = Float.NaN, floatDistanceDp = Float.POSITIVE_INFINITY)
        val t0 = 300_000L

        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "a")), false, dirtyCfg, t0)
        val snaps = animator.snapshots(t0 + 150L)
        assertEquals(1, snaps.size)
        assertTrue(snaps[0].alpha > 0.005f)

        // 远距离跳变 (>1400 x) 自动清空池与冷却
        animator.spawnBatch(listOf(eventAt(1600f, 200f, 0, "b")), false, dirtyCfg, t0 + 160L)
        assertEquals(1, animator.activeCount())
        assertEquals("b", animator.snapshots(t0 + 165L)[0].charText)

        // 先分段移至 800（跳距 800 <= 1400，不触发远跳），再回到原位 (100, 200)（跳距 700 <= 1400）
        // 因先前 100 -> 1600 远跳已清理 (100, 200) 的 30s 冷却，原位可立即重新触发
        animator.spawnBatch(listOf(eventAt(800f, 200f, 0, "c")), false, dirtyCfg, t0 + 170L)
        animator.spawnBatch(listOf(eventAt(100f, 200f, 0, "a")), false, dirtyCfg, t0 + 175L)
        assertEquals(3, animator.activeCount())
    }

    @Test
    fun `bgColorValid flag and computeBoundingBox work accurately`() {
        val animator = KineticAnimator()
        val cfg = LetterDanceConfig(jitterAmplitudeDp = 3.0f, jitterRotationDeg = 6.0f)
        val t0 = 400_000L

        animator.spawnBatch(
            listOf(eventAt(100f, 200f, 0, "g", bgColorValid = false)),
            isImeCommit = false,
            config = cfg,
            nowMs = t0,
        )
        val snaps = animator.snapshots(t0 + 20L)
        assertEquals(1, snaps.size)
        assertTrue(snaps[0].maskActive)
        assertFalse(snaps[0].bgColorValid)

        val bbox = animator.computeBoundingBox(snaps)
        assertNotNull(bbox)
        assertTrue(bbox!!.left < 100f)
        assertTrue(bbox.top < 200f)
        assertTrue(bbox.right > 114f)
        assertTrue(bbox.bottom > 220f)
    }
}
