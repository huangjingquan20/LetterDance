package com.letterdance.android.engine

import java.util.Locale

/**
 * 针对主流中文/AI/跨平台应用的输入框排版与无障碍能力画像。
 *
 * 用于在 `EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY` 不可用、坐标局部偏移或容器过大时，
 * 为 `CaretLocator` 提供准确的边距、默认字号、多行推断及零延迟快进提示。
 */
data class AppInputProfile(
    val id: String,
    val padHDp: Float,
    val padVDp: Float,
    val defaultFontSp: Float,
    val prefersMultiLine: Boolean,
    val supportsExtraDataCharLocation: Boolean,
    val looksLikeCustomCanvasOrWeb: Boolean,
) {
    companion object {
        val WECHAT = AppInputProfile(
            id = "wechat",
            padHDp = 12f,
            padVDp = 8f,
            defaultFontSp = 17f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val DOUYIN = AppInputProfile(
            id = "douyin",
            padHDp = 12f,
            padVDp = 8f,
            defaultFontSp = 15f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val LYNX = AppInputProfile(
            id = "lynx",
            padHDp = 12f,
            padVDp = 8f,
            defaultFontSp = 15f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = false,
            looksLikeCustomCanvasOrWeb = true,
        )

        val DEEPSEEK_FLUTTER = AppInputProfile(
            id = "deepseek_flutter",
            padHDp = 14f,
            padVDp = 10f,
            defaultFontSp = 16f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = false,
            looksLikeCustomCanvasOrWeb = true,
        )

        val QQ = AppInputProfile(
            id = "qq",
            padHDp = 12f,
            padVDp = 8f,
            defaultFontSp = 16f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val XIAOHONGSHU = AppInputProfile(
            id = "xiaohongshu",
            padHDp = 12f,
            padVDp = 8f,
            defaultFontSp = 15f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val DOUBAO = AppInputProfile(
            id = "doubao",
            padHDp = 14f,
            padVDp = 10f,
            defaultFontSp = 16f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val KIMI = AppInputProfile(
            id = "kimi",
            padHDp = 14f,
            padVDp = 10f,
            defaultFontSp = 16f,
            prefersMultiLine = true,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val COMPOSE = AppInputProfile(
            id = "compose",
            padHDp = 12f,
            padVDp = 10f,
            defaultFontSp = 16f,
            prefersMultiLine = false,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        val WEBVIEW_XWEB = AppInputProfile(
            id = "webview_xweb",
            padHDp = 10f,
            padVDp = 8f,
            defaultFontSp = 16f,
            prefersMultiLine = false,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = true,
        )

        val GENERIC = AppInputProfile(
            id = "generic",
            padHDp = 12f,
            padVDp = 10f,
            defaultFontSp = 18f,
            prefersMultiLine = false,
            supportsExtraDataCharLocation = true,
            looksLikeCustomCanvasOrWeb = false,
        )

        private const val PKG_WECHAT = "com.tencent.mm"
        private const val PKG_DOUYIN = "com.ss.android.ugc.aweme"
        private const val PKG_DOUYIN_LITE = "com.ss.android.ugc.aweme.lite"
        private const val PKG_DEEPSEEK = "com.deepseek.chat"
        private const val PKG_QQ = "com.tencent.mobileqq"
        private const val PKG_XIAOHONGSHU = "com.xingin.xhs"
        private const val PKG_DOUBAO = "com.larus.nova"
        private const val PKG_KIMI = "com.moonshot.kimichat"

        /**
         * 依据应用包名、控件类名及可选父容器类名解析最优 `AppInputProfile`。
         * 跨平台自绘引擎（Flutter / Lynx / WebView-XWeb / Compose）优先于宿主页包名识别，
         * 确保小程序/内嵌页也能命中准确的渲染特征。
         */
        fun resolve(
            packageName: String?,
            className: String?,
            parentClassName: String? = null,
        ): AppInputProfile {
            val pkg = packageName?.trim()?.lowercase(Locale.US).orEmpty()
            val cls = className?.trim()?.lowercase(Locale.US).orEmpty()
            val parentCls = parentClassName?.trim()?.lowercase(Locale.US).orEmpty()

            if (cls.contains("flutter") || parentCls.contains("flutter")) {
                return DEEPSEEK_FLUTTER
            }
            if (cls.contains("lynx") || parentCls.contains("lynx")) {
                return LYNX
            }
            if (isWebOrXWebClass(cls) || isWebOrXWebClass(parentCls)) {
                return WEBVIEW_XWEB
            }
            if (cls.contains("androidcomposeview") || cls.contains("compose") || parentCls.contains("compose")) {
                return COMPOSE
            }
            if (cls.contains("mmedittext")) {
                return WECHAT
            }
            if (cls.contains("dmtedittext")) {
                return DOUYIN
            }

            return when (pkg) {
                PKG_DEEPSEEK -> DEEPSEEK_FLUTTER
                PKG_WECHAT -> WECHAT
                PKG_DOUYIN, PKG_DOUYIN_LITE -> DOUYIN
                PKG_QQ -> QQ
                PKG_XIAOHONGSHU -> XIAOHONGSHU
                PKG_DOUBAO -> DOUBAO
                PKG_KIMI -> KIMI
                else -> GENERIC
            }
        }

        private fun isWebOrXWebClass(lowerCls: String): Boolean {
            if (lowerCls.isEmpty()) return false
            return lowerCls.contains("webview") ||
                lowerCls.contains("xweb") ||
                lowerCls.contains("com.tencent.tbs") ||
                lowerCls.contains("com.tencent.smtt") ||
                lowerCls.contains("x5") ||
                lowerCls.contains("xwalk")
        }
    }
}
