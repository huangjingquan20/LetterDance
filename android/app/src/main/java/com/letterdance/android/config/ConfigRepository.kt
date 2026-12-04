package com.letterdance.android.config

import android.content.Context
import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject

/**
 * 纯本地配置仓库：使用 `SharedPreferences` + `org.json`（零反射、R8 安全）持久化 `LetterDanceConfig`。
 */
class ConfigRepository private constructor(
    private val prefs: SharedPreferences?,
    initialConfig: LetterDanceConfig,
) {
    private val lock = Any()
    private val _configFlow = MutableStateFlow(initialConfig.sanitized())

    val configFlow: StateFlow<LetterDanceConfig> = _configFlow.asStateFlow()

    fun current(): LetterDanceConfig = _configFlow.value

    fun update(transform: (LetterDanceConfig) -> LetterDanceConfig) {
        synchronized(lock) {
            val next = transform(_configFlow.value).sanitized()
            persist(next)
            _configFlow.value = next
        }
    }

    fun resetToDefaults() {
        synchronized(lock) {
            val defaults = LetterDanceConfig().sanitized()
            persist(defaults)
            _configFlow.value = defaults
        }
    }

    fun exportJson(): String {
        return encodeJson(current())
    }

    fun importJson(raw: String): Result<LetterDanceConfig> {
        val parsed = decodeJson(raw)
        parsed.onSuccess { imported ->
            synchronized(lock) {
                persist(imported)
                _configFlow.value = imported
            }
        }
        return parsed
    }

    private fun persist(config: LetterDanceConfig) {
        prefs?.edit()?.putString(KEY_CONFIG_JSON, encodeJson(config))?.apply()
    }

    companion object {
        private const val PREFS_NAME = "letterdance_config"
        private const val KEY_CONFIG_JSON = "config_json"

        private const val KEY_CONFIG_VERSION = "config_version"
        private const val KEY_ENABLED = "enabled"
        private const val KEY_PERFORMANCE_TIER = "performance_tier"
        private const val KEY_DURATION_MS = "duration_ms"
        private const val KEY_FLOAT_DISTANCE_DP = "float_distance_dp"
        private const val KEY_JITTER_AMPLITUDE_DP = "jitter_amplitude_dp"
        private const val KEY_JITTER_ROTATION_DEG = "jitter_rotation_deg"
        private const val KEY_STAGGER_MS = "stagger_ms"
        private const val KEY_ENABLE_BG_MASK = "enable_bg_mask"
        private const val KEY_FONT_SIZE_SP = "font_size_sp"
        private const val KEY_PRIMARY_COLOR_HEX = "primary_color_hex"
        private const val KEY_OPACITY = "opacity"
        private const val KEY_PASSWORD_MASK_MODE = "password_mask_mode"
        private const val KEY_IME_SHOW_PINYIN = "ime_show_pinyin"
        private const val KEY_AUTO_DISABLE_FULLSCREEN = "auto_disable_fullscreen"
        private const val KEY_KEEP_ALIVE_NOTIFICATION = "keep_alive_notification"
        private const val KEY_BOOT_AUTO_START = "boot_auto_start"
        private const val KEY_BLACKLIST_PACKAGES = "blacklist_packages"

        @Volatile
        private var instance: ConfigRepository? = null

        fun getInstance(context: Context): ConfigRepository {
            return instance ?: synchronized(this) {
                instance ?: createFromContext(context.applicationContext).also { instance = it }
            }
        }

        internal fun createInMemoryForTest(
            initial: LetterDanceConfig = LetterDanceConfig(),
        ): ConfigRepository {
            return ConfigRepository(prefs = null, initialConfig = initial.sanitized())
        }

        private fun createFromContext(appContext: Context): ConfigRepository {
            val prefs = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            val savedRaw = prefs.getString(KEY_CONFIG_JSON, null)
            val initial = if (savedRaw.isNullOrBlank()) {
                LetterDanceConfig().sanitized().also {
                    prefs.edit().putString(KEY_CONFIG_JSON, encodeJson(it)).apply()
                }
            } else {
                decodeJson(savedRaw).getOrElse {
                    LetterDanceConfig().sanitized()
                }
            }
            return ConfigRepository(prefs = prefs, initialConfig = initial)
        }

        fun encodeJson(config: LetterDanceConfig): String {
            val clean = config.sanitized()
            val root = JSONObject().apply {
                put(KEY_CONFIG_VERSION, clean.configVersion)
                put(KEY_ENABLED, clean.enabled)
                put(KEY_PERFORMANCE_TIER, clean.performanceTier.wireValue)
                put(KEY_DURATION_MS, clean.durationMs)
                put(KEY_FLOAT_DISTANCE_DP, clean.floatDistanceDp.toDouble())
                put(KEY_JITTER_AMPLITUDE_DP, clean.jitterAmplitudeDp.toDouble())
                put(KEY_JITTER_ROTATION_DEG, clean.jitterRotationDeg.toDouble())
                put(KEY_STAGGER_MS, clean.staggerMs)
                put(KEY_ENABLE_BG_MASK, clean.enableBgMask)
                put(KEY_FONT_SIZE_SP, clean.fontSizeSp.toDouble())
                put(KEY_PRIMARY_COLOR_HEX, clean.primaryColorHex)
                put(KEY_OPACITY, clean.opacity.toDouble())
                put(KEY_PASSWORD_MASK_MODE, clean.passwordMaskMode.wireValue)
                put(KEY_IME_SHOW_PINYIN, clean.imeShowPinyin)
                put(KEY_AUTO_DISABLE_FULLSCREEN, clean.autoDisableFullscreen)
                put(KEY_KEEP_ALIVE_NOTIFICATION, clean.keepAliveNotification)
                put(KEY_BOOT_AUTO_START, clean.bootAutoStart)
                put(
                    KEY_BLACKLIST_PACKAGES,
                    JSONArray().apply {
                        clean.blacklistPackages.forEach { put(it) }
                    },
                )
            }
            return root.toString(2)
        }

        fun decodeJson(raw: String): Result<LetterDanceConfig> {
            return runCatching {
                val cleaned = raw.trimStart('\uFEFF').trim()
                require(cleaned.isNotEmpty()) { "配置 JSON 内容为空" }
                val obj = JSONObject(cleaned)
                val defaults = LetterDanceConfig()

                val rawVersion = obj.optIntSafe(KEY_CONFIG_VERSION, defaults.configVersion)
                var durationMs = obj.optIntSafe(KEY_DURATION_MS, defaults.durationMs)
                var floatDistanceDp = obj.optFloatSafe(KEY_FLOAT_DISTANCE_DP, defaults.floatDistanceDp)
                var jitterAmplitudeDp = obj.optFloatSafe(KEY_JITTER_AMPLITUDE_DP, defaults.jitterAmplitudeDp)
                var jitterRotationDeg = obj.optFloatSafe(KEY_JITTER_ROTATION_DEG, defaults.jitterRotationDeg)
                var staggerMs = obj.optIntSafe(KEY_STAGGER_MS, defaults.staggerMs)
                var enableBgMask = obj.optBooleanSafe(KEY_ENABLE_BG_MASK, defaults.enableBgMask)
                var opacity = obj.optFloatSafe(KEY_OPACITY, defaults.opacity)
                var imeShowPinyin = obj.optBooleanSafe(KEY_IME_SHOW_PINYIN, defaults.imeShowPinyin)

                if (rawVersion < 4) {
                    durationMs = LetterDanceConfig.DEFAULT_DURATION_MS
                    floatDistanceDp = LetterDanceConfig.DEFAULT_FLOAT_DISTANCE_DP
                    jitterAmplitudeDp = LetterDanceConfig.DEFAULT_JITTER_AMPLITUDE_DP
                    jitterRotationDeg = LetterDanceConfig.DEFAULT_JITTER_ROTATION_DEG
                    staggerMs = LetterDanceConfig.DEFAULT_STAGGER_MS
                    enableBgMask = true
                    opacity = LetterDanceConfig.DEFAULT_OPACITY
                }
                if (rawVersion < 5) {
                    imeShowPinyin = true
                }

                val blacklist = if (obj.has(KEY_BLACKLIST_PACKAGES) && !obj.isNull(KEY_BLACKLIST_PACKAGES)) {
                    val arr = obj.getJSONArray(KEY_BLACKLIST_PACKAGES)
                    buildSet {
                        for (i in 0 until arr.length()) {
                            if (!arr.isNull(i)) {
                                val pkg = arr.optString(i, "").trim()
                                if (pkg.isNotEmpty()) add(pkg)
                            }
                        }
                    }
                } else {
                    defaults.blacklistPackages
                }

                LetterDanceConfig(
                    configVersion = LetterDanceConfig.CURRENT_CONFIG_VERSION,
                    enabled = obj.optBooleanSafe(KEY_ENABLED, defaults.enabled),
                    performanceTier = PerformanceTier.fromWireValue(
                        obj.optStringSafe(KEY_PERFORMANCE_TIER, defaults.performanceTier.wireValue),
                    ),
                    durationMs = durationMs,
                    floatDistanceDp = floatDistanceDp,
                    jitterAmplitudeDp = jitterAmplitudeDp,
                    jitterRotationDeg = jitterRotationDeg,
                    staggerMs = staggerMs,
                    enableBgMask = enableBgMask,
                    fontSizeSp = obj.optFloatSafe(KEY_FONT_SIZE_SP, defaults.fontSizeSp),
                    primaryColorHex = obj.optStringSafe(KEY_PRIMARY_COLOR_HEX, defaults.primaryColorHex),
                    opacity = opacity,
                    passwordMaskMode = PasswordMaskMode.fromWireValue(
                        obj.optStringSafe(KEY_PASSWORD_MASK_MODE, defaults.passwordMaskMode.wireValue),
                    ),
                    imeShowPinyin = imeShowPinyin,
                    autoDisableFullscreen = obj.optBooleanSafe(
                        KEY_AUTO_DISABLE_FULLSCREEN,
                        defaults.autoDisableFullscreen,
                    ),
                    keepAliveNotification = obj.optBooleanSafe(
                        KEY_KEEP_ALIVE_NOTIFICATION,
                        defaults.keepAliveNotification,
                    ),
                    bootAutoStart = obj.optBooleanSafe(KEY_BOOT_AUTO_START, defaults.bootAutoStart),
                    blacklistPackages = blacklist,
                ).sanitized()
            }
        }

        private fun JSONObject.optBooleanSafe(key: String, fallback: Boolean): Boolean {
            if (!has(key) || isNull(key)) return fallback
            return when (val v = opt(key)) {
                is Boolean -> v
                else -> fallback
            }
        }

        private fun JSONObject.optIntSafe(key: String, fallback: Int): Int {
            if (!has(key) || isNull(key)) return fallback
            return when (val v = opt(key)) {
                is Number -> v.toInt()
                else -> fallback
            }
        }

        private fun JSONObject.optFloatSafe(key: String, fallback: Float): Float {
            if (!has(key) || isNull(key)) return fallback
            return when (val v = opt(key)) {
                is Number -> v.toFloat()
                else -> fallback
            }
        }

        private fun JSONObject.optStringSafe(key: String, fallback: String): String {
            if (!has(key) || isNull(key)) return fallback
            return when (val v = opt(key)) {
                is String -> v
                else -> fallback
            }
        }
    }
}
