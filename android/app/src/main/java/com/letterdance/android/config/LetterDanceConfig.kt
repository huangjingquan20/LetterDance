package com.letterdance.android.config

import kotlin.math.abs

/**
 * 渲染性能档位（控制动画刷新帧率）。
 */
enum class PerformanceTier(
    val frameIntervalMs: Long,
    val targetFps: Int,
    val wireValue: String,
) {
    /** 高刷新率：目标 120 FPS（8 ms 间隔）。 */
    HIGH(frameIntervalMs = 8L, targetFps = 120, wireValue = "high"),

    /** 均衡模式：目标 60 FPS（16 ms 间隔）。 */
    BALANCED(frameIntervalMs = 16L, targetFps = 60, wireValue = "balanced"),

    /** 省电模式：目标 30 FPS（33 ms 间隔）。 */
    ECO(frameIntervalMs = 33L, targetFps = 30, wireValue = "eco");

    companion object {
        fun fromWireValue(raw: String?): PerformanceTier {
            val trimmed = raw?.trim().orEmpty()
            return entries.firstOrNull {
                it.wireValue.equals(trimmed, ignoreCase = true) ||
                    it.name.equals(trimmed, ignoreCase = true)
            } ?: BALANCED
        }
    }
}

/**
 * 密码框隐私保护模式。
 *
 * 当前版本已全面禁用密码框动效；保留 `BULLET` 枚举及 `fromWireValue` 仅用于兼容旧版 JSON 导入。
 */
enum class PasswordMaskMode(val wireValue: String) {
    /** 历史兼容枚举值：归一化后一律转为 [DISABLE]。 */
    BULLET("bullet"),

    /** 在密码框内完全禁用一切动效。 */
    DISABLE("disable");

    companion object {
        fun fromWireValue(raw: String?): PasswordMaskMode {
            return when (raw?.trim()?.lowercase()) {
                "disable", "pulse_only" -> DISABLE
                "bullet" -> BULLET
                else -> DISABLE
            }
        }
    }
}

/**
 * 预设动效方案（与桌面端默认参数及调优曲线保持一致）。
 */
enum class AnimationPreset(
    val id: String,
    val displayName: String,
    val durationMs: Int,
    val floatDistanceDp: Float,
    val jitterAmplitudeDp: Float,
    val jitterRotationDeg: Float,
    val staggerMs: Int,
    val enableBgMask: Boolean,
    val opacity: Float,
) {
    PURE_FLOAT(
        id = "pure_float",
        displayName = "纯净上浮",
        durationMs = 220,
        floatDistanceDp = 7.0f,
        jitterAmplitudeDp = 0.0f,
        jitterRotationDeg = 0.0f,
        staggerMs = 26,
        enableBgMask = true,
        opacity = 1.0f,
    ),
    LIVELY_JITTER(
        id = "lively_jitter",
        displayName = "灵动微抖",
        durationMs = 250,
        floatDistanceDp = 9.0f,
        jitterAmplitudeDp = 2.5f,
        jitterRotationDeg = 5.0f,
        staggerMs = 24,
        enableBgMask = true,
        opacity = 1.0f,
    ),
    BOUNCY_JOY(
        id = "bouncy_joy",
        displayName = "弹跳欢快",
        durationMs = 320,
        floatDistanceDp = 15.0f,
        jitterAmplitudeDp = 4.0f,
        jitterRotationDeg = 8.5f,
        staggerMs = 35,
        enableBgMask = true,
        opacity = 1.0f,
    ),
    SOFT_BREATHE(
        id = "soft_breathe",
        displayName = "柔和呼吸",
        durationMs = 400,
        floatDistanceDp = 5.0f,
        jitterAmplitudeDp = 0.8f,
        jitterRotationDeg = 1.5f,
        staggerMs = 40,
        enableBgMask = true,
        opacity = 0.88f,
    );

    /**
     * 将本预设的动效参数应用到给定配置上并裁剪安全边界。
     */
    fun applyTo(config: LetterDanceConfig): LetterDanceConfig {
        return config.copy(
            durationMs = durationMs,
            floatDistanceDp = floatDistanceDp,
            jitterAmplitudeDp = jitterAmplitudeDp,
            jitterRotationDeg = jitterRotationDeg,
            staggerMs = staggerMs,
            enableBgMask = enableBgMask,
            opacity = opacity,
        ).sanitized()
    }

    /**
     * 检查给定配置当前的动效参数是否与本预设一致。
     */
    fun matches(config: LetterDanceConfig): Boolean {
        val clean = config.sanitized()
        return clean.durationMs == durationMs &&
            abs(clean.floatDistanceDp - floatDistanceDp) < 0.01f &&
            abs(clean.jitterAmplitudeDp - jitterAmplitudeDp) < 0.01f &&
            abs(clean.jitterRotationDeg - jitterRotationDeg) < 0.01f &&
            clean.staggerMs == staggerMs &&
            clean.enableBgMask == enableBgMask &&
            abs(clean.opacity - opacity) < 0.01f
    }

    companion object {
        val ALL: List<AnimationPreset> = entries

        fun matchingOrNull(config: LetterDanceConfig): AnimationPreset? {
            return entries.firstOrNull { it.matches(config) }
        }
    }
}

/**
 * Android 端全局配置，字段默认值与边界裁剪规则与桌面端 `src/config.rs` 保持对齐。
 */
data class LetterDanceConfig(
    val configVersion: Int = CURRENT_CONFIG_VERSION,
    val enabled: Boolean = true,
    val performanceTier: PerformanceTier = PerformanceTier.BALANCED,
    val durationMs: Int = DEFAULT_DURATION_MS,
    val floatDistanceDp: Float = DEFAULT_FLOAT_DISTANCE_DP,
    val jitterAmplitudeDp: Float = DEFAULT_JITTER_AMPLITUDE_DP,
    val jitterRotationDeg: Float = DEFAULT_JITTER_ROTATION_DEG,
    val staggerMs: Int = DEFAULT_STAGGER_MS,
    val enableBgMask: Boolean = true,
    val fontSizeSp: Float = DEFAULT_FONT_SIZE_SP,
    val primaryColorHex: String = DEFAULT_PRIMARY_COLOR_HEX,
    val opacity: Float = DEFAULT_OPACITY,
    val passwordMaskMode: PasswordMaskMode = PasswordMaskMode.DISABLE,
    val imeShowPinyin: Boolean = true,
    val autoDisableFullscreen: Boolean = true,
    val keepAliveNotification: Boolean = true,
    val bootAutoStart: Boolean = false,
    val blacklistPackages: Set<String> = DEFAULT_BLACKLIST_PACKAGES,
) {
    /**
     * 夹紧关键数值范围（安全处理 `NaN`/`Infinity`）并规范化颜色、密码策略与黑名单包名。
     *
     * - 兜底色调统一锁死为纯白 `#FFFFFF`，确保导入旧版配置（如 `#3B82F6`）也能平滑归一化。
     * - 密码框隐私模式统一归一化为 [PasswordMaskMode.DISABLE]，彻底禁用密码框动效。
     */
    fun sanitized(): LetterDanceConfig {
        val cleanBlacklist = blacklistPackages
            .asSequence()
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .toSet()

        return copy(
            configVersion = maxOf(configVersion, CURRENT_CONFIG_VERSION),
            durationMs = durationMs.coerceIn(MIN_DURATION_MS, MAX_DURATION_MS),
            floatDistanceDp = boundedFloat(
                floatDistanceDp,
                MIN_FLOAT_DISTANCE_DP,
                MAX_FLOAT_DISTANCE_DP,
                DEFAULT_FLOAT_DISTANCE_DP,
            ),
            jitterAmplitudeDp = boundedFloat(
                jitterAmplitudeDp,
                MIN_JITTER_AMPLITUDE_DP,
                MAX_JITTER_AMPLITUDE_DP,
                DEFAULT_JITTER_AMPLITUDE_DP,
            ),
            jitterRotationDeg = boundedFloat(
                jitterRotationDeg,
                MIN_JITTER_ROTATION_DEG,
                MAX_JITTER_ROTATION_DEG,
                DEFAULT_JITTER_ROTATION_DEG,
            ),
            staggerMs = staggerMs.coerceIn(MIN_STAGGER_MS, MAX_STAGGER_MS),
            fontSizeSp = boundedFloat(
                fontSizeSp,
                MIN_FONT_SIZE_SP,
                MAX_FONT_SIZE_SP,
                DEFAULT_FONT_SIZE_SP,
            ),
            primaryColorHex = DEFAULT_PRIMARY_COLOR_HEX,
            opacity = boundedFloat(
                opacity,
                MIN_OPACITY,
                MAX_OPACITY,
                DEFAULT_OPACITY,
            ),
            passwordMaskMode = PasswordMaskMode.DISABLE,
            blacklistPackages = cleanBlacklist,
        )
    }

    /**
     * 检查给定应用包名（不区分大小写）是否位于黑名单中。
     */
    fun isPackageBlacklisted(pkg: String): Boolean {
        val target = pkg.trim()
        if (target.isEmpty()) return false
        return blacklistPackages.any { it.trim().equals(target, ignoreCase = true) }
    }

    /**
     * 解析 `#RRGGBB` 主色调为 `(r, g, b)`（每通道 `0..255`）；格式非法时回退 `#FFFFFF`。
     */
    fun parsePrimaryColorRgb(): Triple<Int, Int, Int> {
        val argb = parseHexColorInt(primaryColorHex) ?: DEFAULT_PRIMARY_COLOR_INT
        return Triple(
            (argb ushr 16) and 0xFF,
            (argb ushr 8) and 0xFF,
            argb and 0xFF,
        )
    }

    /**
     * 解析 `#RRGGBB` 主色调为 ARGB 整型颜色值；格式非法时回退 `0xFFFFFFFF`。
     */
    fun parsePrimaryColorInt(): Int {
        return parseHexColorInt(primaryColorHex) ?: DEFAULT_PRIMARY_COLOR_INT
    }

    companion object {
        const val CURRENT_CONFIG_VERSION = 5

        /** 常规英文/拼音逐字输入时严格限制同时渲染的最多字符数。 */
        const val MAX_CONCURRENT_GLYPHS = 3

        /** 中文输入法一次性整词上屏同步上浮允许的最大字符数。 */
        const val MAX_IME_COMMIT_GLYPHS = 8

        /** 单次批量粘贴/插入视作大段编辑的字符阈值，超过则跳过动效防卡顿。 */
        const val MAX_BULK_INSERT_CHARS = 12

        /** 最近坐标缓存冷却时间（毫秒）。 */
        const val RECENT_RECT_COOLDOWN_MS = 30_000L

        const val DEFAULT_DURATION_MS = 220
        const val MIN_DURATION_MS = 100
        const val MAX_DURATION_MS = 600

        const val DEFAULT_FLOAT_DISTANCE_DP = 7.0f
        const val MIN_FLOAT_DISTANCE_DP = 0.0f
        const val MAX_FLOAT_DISTANCE_DP = 24.0f

        const val DEFAULT_JITTER_AMPLITUDE_DP = 0.0f
        const val MIN_JITTER_AMPLITUDE_DP = 0.0f
        const val MAX_JITTER_AMPLITUDE_DP = 10.0f

        const val DEFAULT_JITTER_ROTATION_DEG = 0.0f
        const val MIN_JITTER_ROTATION_DEG = 0.0f
        const val MAX_JITTER_ROTATION_DEG = 15.0f

        const val DEFAULT_STAGGER_MS = 26
        const val MIN_STAGGER_MS = 0
        const val MAX_STAGGER_MS = 80

        const val DEFAULT_FONT_SIZE_SP = 18.0f
        const val MIN_FONT_SIZE_SP = 10.0f
        const val MAX_FONT_SIZE_SP = 48.0f

        const val DEFAULT_OPACITY = 1.0f
        const val MIN_OPACITY = 0.1f
        const val MAX_OPACITY = 1.0f

        const val DEFAULT_PRIMARY_COLOR_HEX = "#FFFFFF"
        const val DEFAULT_PRIMARY_COLOR_INT = 0xFFFFFFFF.toInt()
        const val DEFAULT_FALLBACK_TEXT_COLOR_INT = 0xFF111827.toInt()

        val DEFAULT_BLACKLIST_PACKAGES: Set<String> = linkedSetOf(
            "com.agilebits.onepassword",
            "com.x8bit.bitwarden",
            "com.kunzisoft.keepass.free",
            "keepass2android.keepass2android",
            "com.miHoYo.Yuanshen",
            "com.miHoYo.GenshinImpact",
            "com.tencent.tmgp.sgame",
            "com.tencent.tmgp.pubgmhd",
            "com.riotgames.league.wildrift",
        )

        /**
         * 严格解析 `#RRGGBB` 或 `RRGGBB` 为 ARGB 整型颜色值（`0xFFRRGGBB`）。
         * 仅接受 6 位 ASCII 十六进制字符，遇到多字节 Unicode、`+` 号或长度不符时安全返回 `null`。
         */
        @JvmStatic
        fun parseHexColorInt(raw: String): Int? {
            val trimmed = raw.trim()
            val hex = if (trimmed.startsWith('#')) trimmed.substring(1) else trimmed
            if (hex.length != 6) return null
            for (i in 0 until 6) {
                val ch = hex[i]
                val isAsciiHex = (ch in '0'..'9') || (ch in 'a'..'f') || (ch in 'A'..'F')
                if (!isAsciiHex) return null
            }
            val r = hex.substring(0, 2).toInt(16)
            val g = hex.substring(2, 4).toInt(16)
            val b = hex.substring(4, 6).toInt(16)
            return (0xFF shl 24) or (r shl 16) or (g shl 8) or b
        }

        private fun boundedFloat(value: Float, min: Float, max: Float, fallback: Float): Float {
            return if (value.isFinite()) value.coerceIn(min, max) else fallback
        }
    }
}
