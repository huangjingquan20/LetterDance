package com.letterdance.android

import android.graphics.Color
import android.graphics.Rect
import android.os.Bundle
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.EditText
import android.widget.FrameLayout
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.AnalyzedGlyph
import com.letterdance.android.engine.AppInputProfile
import com.letterdance.android.engine.CaretLocateResult
import com.letterdance.android.engine.CaretLocator
import com.letterdance.android.engine.EditableNodeResolver
import com.letterdance.android.engine.FullscreenDetector
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.engine.TextChangeAnalyzer
import com.letterdance.android.engine.TextChangeResult
import com.letterdance.android.engine.WindowSnapshot
import com.letterdance.android.overlay.KineticOverlayView
import com.letterdance.android.service.LetterDanceAccessibilityService
import com.letterdance.android.ui.MainActivity
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

@RunWith(AndroidJUnit4::class)
class CrossAppCaretCompatibilityInstrumentedTest {

    @Test
    fun wechatStyleScrollableMultiLineEditTextStaysInsideVisibleBottomViewport() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var editText: EditText
            lateinit var overlay: KineticOverlayView

            scenario.onActivity { activity ->
                val contentRoot = activity.findViewById<ViewGroup>(android.R.id.content)
                val density = activity.resources.displayMetrics.density
                val boxW = (240f * density).toInt()
                val boxH = (110f * density).toInt()

                editText = EditText(activity).apply {
                    setBackgroundColor(Color.WHITE)
                    setTextColor(0xFF111827.toInt())
                    textSize = 17f
                    isSingleLine = false
                    maxLines = 4
                    gravity = Gravity.TOP or Gravity.START
                    setPadding(
                        (12f * density).toInt(),
                        (8f * density).toInt(),
                        (12f * density).toInt(),
                        (8f * density).toInt(),
                    )
                }
                overlay = KineticOverlayView(activity).apply {
                    reportServiceBridgeState = false
                }

                val container = FrameLayout(activity).apply {
                    addView(editText, FrameLayout.LayoutParams(boxW, boxH, Gravity.TOP or Gravity.START).apply {
                        topMargin = (80f * density).toInt()
                        leftMargin = (24f * density).toInt()
                    })
                    addView(
                        overlay,
                        FrameLayout.LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            ViewGroup.LayoutParams.MATCH_PARENT,
                        ),
                    )
                }
                contentRoot.addView(
                    container,
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    ),
                )
            }
            instrumentation.waitForIdleSync()

            val longChatText = "第一行微信消息\n第二行Hello World\n第三行继续输入中\n第四行😀🎉\n第五行超长自动换行abcdefg\n第六行尾字"
            scenario.onActivity { activity ->
                editText.setText(longChatText)
                editText.setSelection(longChatText.length)
                editText.requestFocus()

                val nodeBounds = Rect()
                editText.getGlobalVisibleRect(nodeBounds)
                val loc = IntArray(2)
                editText.getLocationOnScreen(loc)
                nodeBounds.set(loc[0], loc[1], loc[0] + editText.width, loc[1] + editText.height)

                val locator = CaretLocator(activity)
                val lastIdx = longChatText.length - 1
                val glyphs = listOf(
                    AnalyzedGlyph("字", startIndex = lastIdx, endIndex = longChatText.length, delayMs = 0),
                )
                val density = activity.resources.displayMetrics.density
                val fontPx = editText.textSize

                val located = locator.locateWithBoundsFallback(
                    nodeBounds = nodeBounds,
                    isMultiLine = true,
                    selectionEnd = -1, // 验证 selectionEnd < 0 时自动使用 glyph.endIndex
                    afterText = longChatText,
                    glyphs = glyphs,
                    density = density,
                    fallbackFontPx = fontPx,
                    isPassword = false,
                    profile = AppInputProfile.WECHAT,
                )

                assertEquals(1, located.size)
                val rect = located[0].screenRect
                assertTrue("Expected left >= ${nodeBounds.left}, got ${rect.left}", rect.left >= nodeBounds.left)
                assertTrue("Expected right <= ${nodeBounds.right}, got ${rect.right}", rect.right <= nodeBounds.right)
                assertTrue("Expected top >= ${nodeBounds.top}, got ${rect.top}", rect.top >= nodeBounds.top)
                assertTrue("Expected bottom <= ${nodeBounds.bottom}, got ${rect.bottom}", rect.bottom <= nodeBounds.bottom)
                // 滚到底部第 6 行时，应处于 4 行框下半部分可见区而非溢出或滞留首行
                assertTrue(
                    "Expected scrolled bottom placement (> ${nodeBounds.centerY()}), got ${rect.top}",
                    rect.top >= nodeBounds.centerY(),
                )

                // 同时验证真实 EditText AccessibilityNodeInfo 定位与 Overlay 粒子渲染
                val spawnEvents = located.map {
                    SpawnGlyphEvent(
                        screenRect = it.screenRect,
                        density = density,
                        fontSizePx = it.fontSizePx,
                        bgColor = 0xFFFFFFFF.toInt(),
                        useBgMask = true,
                        bgColorValid = true,
                        fgColor = LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT,
                        charText = it.glyph.text,
                        delayMs = 0,
                    )
                }
                overlay.spawnBatch(spawnEvents, isImeCommit = false, config = LetterDanceConfig())
                assertEquals(View.VISIBLE, overlay.visibility)
                assertTrue(overlay.hasActiveParticles())
                overlay.cancelAll()
            }

            val asyncLatch = CountDownLatch(1)
            var asyncResult: CaretLocateResult? = null
            scenario.onActivity { activity ->
                val loc = IntArray(2)
                editText.getLocationOnScreen(loc)
                val nodeBounds = Rect(loc[0], loc[1], loc[0] + editText.width, loc[1] + editText.height)
                val node = editText.createAccessibilityNodeInfo()
                node.setBoundsInScreen(nodeBounds)
                val locator = CaretLocator(activity)
                val lastIdx = longChatText.length - 1
                val glyphs = listOf(
                    AnalyzedGlyph("字", startIndex = lastIdx, endIndex = longChatText.length, delayMs = 0),
                )
                locator.locateGlyphs(
                    sourceNode = node,
                    afterText = longChatText,
                    glyphs = glyphs,
                    config = LetterDanceConfig(),
                    isPassword = false,
                    profile = AppInputProfile.WECHAT,
                ) { res ->
                    asyncResult = res
                    asyncLatch.countDown()
                }
            }
            assertTrue("Timed out waiting for CaretLocator callback", asyncLatch.await(1, TimeUnit.SECONDS))
            assertNotNull(asyncResult)
            assertTrue(asyncResult!!.glyphs.isNotEmpty())
        }
    }

    @Test
    fun deepseekFlutterStyleCustomViewSkipsExtraDataWithZeroDelayAndClampsAboveIme() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var flutterStubView: View

            scenario.onActivity { activity ->
                val contentRoot = activity.findViewById<ViewGroup>(android.R.id.content)
                flutterStubView = object : View(activity) {
                    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
                        super.onInitializeAccessibilityNodeInfo(info)
                        info.className = "io.flutter.embedding.android.FlutterView"
                        info.packageName = "com.deepseek.chat"
                        info.isEditable = true
                        info.isFocused = true
                        info.isMultiLine = true
                        info.availableExtraData = emptyList()
                    }

                    override fun addExtraDataToAccessibilityNodeInfo(
                        info: AccessibilityNodeInfo,
                        extraDataKey: String,
                        arguments: Bundle?,
                    ) {
                        // 模拟 Flutter Skia/Impeller 画布：不填充字符屏幕坐标
                    }
                }.apply {
                    isFocusable = true
                    isFocusableInTouchMode = true
                }

                contentRoot.addView(
                    flutterStubView,
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    ),
                )
            }
            instrumentation.waitForIdleSync()

            scenario.onActivity { activity ->
                val loc = IntArray(2)
                flutterStubView.getLocationOnScreen(loc)
                val fullBounds = Rect(
                    loc[0],
                    loc[1],
                    loc[0] + flutterStubView.width,
                    loc[1] + flutterStubView.height,
                )
                assertFalse(fullBounds.isEmpty)

                // 模拟 Android 15 adjustNothing / Flutter 容器延伸到软键盘后面
                val simulatedImeTopPx = (fullBounds.top + fullBounds.height() * 0.58f).toInt()
                val node = flutterStubView.createAccessibilityNodeInfo()
                node.setBoundsInScreen(fullBounds)

                val profile = AppInputProfile.resolve("com.deepseek.chat", "io.flutter.embedding.android.FlutterView")
                assertFalse(profile.supportsExtraDataCharLocation)
                assertTrue(profile.looksLikeCustomCanvasOrWeb)

                val locator = CaretLocator(activity)
                val text = "DeepSeek 提问测试\n第二行Prompt"
                val glyphs = listOf(
                    AnalyzedGlyph("t", startIndex = text.length - 1, endIndex = text.length, delayMs = 0),
                )

                var callbackResult: CaretLocateResult? = null
                locator.locateGlyphs(
                    sourceNode = node,
                    afterText = text,
                    glyphs = glyphs,
                    config = LetterDanceConfig(),
                    isPassword = false,
                    profile = profile,
                    imeTopPx = simulatedImeTopPx,
                    displayWidthPx = fullBounds.width(),
                    fallbackSelectionEnd = text.length,
                ) { res ->
                    callbackResult = res
                }

                // 零延迟快进路径：无需等待 16ms 即可同步直接命中 Tier 2/3 static_layout_fallback
                assertNotNull("Expected 0ms synchronous fallback without 16ms delay", callbackResult)
                assertEquals(CaretLocator.STRATEGY_STATIC_LAYOUT_FALLBACK, callbackResult!!.strategy)
                assertEquals(1, callbackResult!!.glyphs.size)
                val rect = callbackResult!!.glyphs[0].screenRect
                assertTrue(
                    "Expected glyph bottom (${rect.bottom}) <= imeTopPx ($simulatedImeTopPx)",
                    rect.bottom <= simulatedImeTopPx.toFloat(),
                )
                assertTrue("Expected glyph top (${rect.top}) >= ${fullBounds.top}", rect.top >= fullBounds.top)
            }
        }
    }

    @Test
    fun douyinImeOverFullscreenDetectionAndTier4ImeAnchorFallbackWorkCleanly() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val dm = context.resources.displayMetrics
        val displayW = dm.widthPixels.coerceAtLeast(1080)
        val displayH = dm.heightPixels.coerceAtLeast(1920)
        val imeTop = (displayH * 0.62f).toInt()

        val douyinWithIme = listOf(
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.ss.android.ugc.aweme",
            ),
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_INPUT_METHOD,
                left = 0,
                top = imeTop,
                right = displayW,
                bottom = displayH,
            ),
        )
        assertFalse(
            FullscreenDetector.isFullscreenFromWindows(
                windows = douyinWithIme,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.ss.android.ugc.aweme",
            ),
        )
        assertEquals(imeTop, EditableNodeResolver.computeImeTopPxFromWindows(douyinWithIme))

        // 无 IME 且无系统栏的真全屏游戏应准确判定为全屏
        val pureGame = listOf(
            WindowSnapshot(
                type = AccessibilityWindowInfo.TYPE_APPLICATION,
                left = 0,
                top = 0,
                right = displayW,
                bottom = displayH,
                isActive = true,
                isFocused = true,
                packageName = "com.tencent.tmgp.sgame",
            ),
        )
        assertTrue(
            FullscreenDetector.isFullscreenFromWindows(
                windows = pureGame,
                displayW = displayW,
                displayH = displayH,
                activePackage = "com.tencent.tmgp.sgame",
            ),
        )

        // Tier 4 ime_anchor_fallback：当 sourceNode 为 null 且软键盘可见时在键盘上方安全锚定
        val locator = CaretLocator(context)
        var tier4Result: CaretLocateResult? = null
        locator.locateGlyphs(
            sourceNode = null,
            afterText = "好看",
            glyphs = listOf(
                AnalyzedGlyph("好", startIndex = 0, endIndex = 1, delayMs = 0),
                AnalyzedGlyph("看", startIndex = 1, endIndex = 2, delayMs = 26),
            ),
            config = LetterDanceConfig(),
            isPassword = false,
            profile = AppInputProfile.DOUYIN,
            imeTopPx = imeTop,
            displayWidthPx = displayW,
            fallbackSelectionEnd = 2,
        ) { res ->
            tier4Result = res
        }
        assertNotNull(tier4Result)
        assertEquals(CaretLocator.STRATEGY_IME_ANCHOR_FALLBACK, tier4Result!!.strategy)
        assertEquals(2, tier4Result!!.glyphs.size)
        assertTrue(tier4Result!!.glyphs.all { it.screenRect.bottom <= imeTop.toFloat() })
    }

    @Test
    fun realWebViewHtmlInputAndTextareaLocateAndRenderParticlesOnDevice() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var webView: WebView
            lateinit var overlay: KineticOverlayView
            val pageFinishedLatch = CountDownLatch(1)

            scenario.onActivity { activity ->
                val contentRoot = activity.findViewById<ViewGroup>(android.R.id.content)
                val density = activity.resources.displayMetrics.density

                webView = WebView(activity).apply {
                    settings.javaScriptEnabled = true
                    webViewClient = object : WebViewClient() {
                        override fun onPageFinished(view: WebView?, url: String?) {
                            pageFinishedLatch.countDown()
                        }
                    }
                    val html = """
                        <!DOCTYPE html>
                        <html>
                        <body style="margin:12px;background:#ffffff;">
                          <input id="txtInput" type="text" value="Hello WebView"
                            style="width:92%;height:42px;font-size:18px;padding:6px;border:1px solid #ccc;" />
                          <br/><br/>
                          <textarea id="txtArea" rows="4"
                            style="width:92%;font-size:17px;padding:8px;border:1px solid #ccc;">第一行Web文本
第二行测试</textarea>
                        </body>
                        </html>
                    """.trimIndent()
                    loadDataWithBaseURL(null, html, "text/html", "utf-8", null)
                }
                overlay = KineticOverlayView(activity).apply {
                    reportServiceBridgeState = false
                }

                val container = FrameLayout(activity).apply {
                    addView(
                        webView,
                        FrameLayout.LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            (340f * density).toInt(),
                            Gravity.TOP,
                        ).apply {
                            topMargin = (48f * density).toInt()
                        },
                    )
                    addView(
                        overlay,
                        FrameLayout.LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            ViewGroup.LayoutParams.MATCH_PARENT,
                        ),
                    )
                }
                contentRoot.addView(
                    container,
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    ),
                )
            }

            assertTrue("WebView page failed to finish loading", pageFinishedLatch.await(10, TimeUnit.SECONDS))
            SystemClock.sleep(150)

            // 通过 JS 聚焦并分别验证单行 <input> 与多行 <textarea> 的真实 WebView 排版与坐标定位
            val jsLatch = CountDownLatch(1)
            var jsReady = false
            scenario.onActivity {
                webView.evaluateJavascript(
                    "(function(){" +
                        "var i=document.getElementById('txtInput');" +
                        "var t=document.getElementById('txtArea');" +
                        "i.focus();" +
                        "return (i.value.length>0 && t.value.length>0) ? 'OK' : 'FAIL';" +
                        "})()",
                ) { value ->
                    jsReady = value?.contains("OK") == true
                    jsLatch.countDown()
                }
            }
            assertTrue("WebView JS eval timed out", jsLatch.await(5, TimeUnit.SECONDS))
            assertTrue("Expected WebView <input> and <textarea> active in DOM", jsReady)

            scenario.onActivity { activity ->
                val loc = IntArray(2)
                webView.getLocationOnScreen(loc)
                val webBounds = Rect(
                    loc[0],
                    loc[1],
                    loc[0] + webView.width,
                    loc[1] + webView.height,
                )
                assertFalse(webBounds.isEmpty)

                val webNode = webView.createAccessibilityNodeInfo()
                webNode.setBoundsInScreen(webBounds)
                val profile = AppInputProfile.resolve(activity.packageName, webView.javaClass.name)
                assertEquals("webview_xweb", profile.id)
                assertTrue(profile.looksLikeCustomCanvasOrWeb)

                val locator = CaretLocator(activity)
                val density = activity.resources.displayMetrics.density

                // 1) HTML <input> 单行定位验证
                var inputResult: CaretLocateResult? = null
                locator.locateGlyphs(
                    sourceNode = webNode,
                    afterText = "Hello WebView!",
                    glyphs = listOf(AnalyzedGlyph("!", startIndex = 13, endIndex = 14, delayMs = 0)),
                    config = LetterDanceConfig(),
                    isPassword = false,
                    profile = profile,
                    fallbackSelectionEnd = 14,
                ) { res ->
                    inputResult = res
                }
                assertNotNull(inputResult)
                assertEquals(1, inputResult!!.glyphs.size)
                val inputRect = inputResult!!.glyphs[0].screenRect
                assertTrue(inputRect.left >= webBounds.left && inputRect.right <= webBounds.right)
                assertTrue(inputRect.top >= webBounds.top && inputRect.bottom <= webBounds.bottom)

                // 2) HTML <textarea> 多行定位 + KineticOverlayView 渲染验证
                val areaText = "第一行Web文本\n第二行测试字"
                val areaLocated = locator.locateWithBoundsFallback(
                    nodeBounds = webBounds,
                    isMultiLine = true,
                    selectionEnd = areaText.length,
                    afterText = areaText,
                    glyphs = listOf(AnalyzedGlyph("字", startIndex = areaText.length - 1, endIndex = areaText.length, delayMs = 0)),
                    density = density,
                    fallbackFontPx = 17f * density,
                    isPassword = false,
                    profile = profile,
                )
                assertEquals(1, areaLocated.size)
                val areaRect = areaLocated[0].screenRect
                assertTrue(areaRect.top > inputRect.top)
                assertTrue(areaRect.bottom <= webBounds.bottom)

                val spawnEvents = areaLocated.map {
                    SpawnGlyphEvent(
                        screenRect = it.screenRect,
                        density = density,
                        fontSizePx = it.fontSizePx,
                        bgColor = 0xFFFFFFFF.toInt(),
                        useBgMask = true,
                        bgColorValid = true,
                        fgColor = LetterDanceConfig.DEFAULT_FALLBACK_TEXT_COLOR_INT,
                        charText = it.glyph.text,
                        delayMs = 0,
                    )
                }
                overlay.spawnBatch(spawnEvents, isImeCommit = false, config = LetterDanceConfig())
                assertEquals(View.VISIBLE, overlay.visibility)
                assertTrue(overlay.hasActiveParticles())
                overlay.cancelAll()
            }
        }
    }

    @Test
    fun rapid14CharBurstOnRealEditTextWithRacedNodeTextSpawnsAll14Glyphs() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var editText: EditText
            scenario.onActivity { activity ->
                editText = activity.findViewById(R.id.etPlaygroundNormal)
                editText.requestFocus()
                editText.setText("dance")
                editText.setSelection(5)
            }
            instrumentation.waitForIdleSync()

            scenario.onActivity { activity ->
                val burst = "abcdefghijklm1"
                val initial = "dance"
                // 模拟 14 字符在 10ms 内全部落入 EditText，导致 live node.text 已领先为 19 字
                editText.setText(initial + burst)
                editText.setSelection((initial + burst).length)
                val liveNode = editText.createAccessibilityNodeInfo()
                val loc = IntArray(2)
                editText.getLocationOnScreen(loc)
                liveNode.setBoundsInScreen(
                    Rect(loc[0], loc[1], loc[0] + editText.width, loc[1] + editText.height),
                )

                val cfg = LetterDanceConfig()
                val locator = CaretLocator(activity)
                var cachedBefore: String? = initial
                var spawnedCount = 0

                for (i in burst.indices) {
                    val prev = initial + burst.substring(0, i)
                    val snap = initial + burst.substring(0, i + 1)
                    val afterText = LetterDanceAccessibilityService.selectSafeAfterText(
                        eventText = snap,
                        nodeText = liveNode.text?.toString(),
                        eventBeforeText = prev,
                        cachedBeforeText = cachedBefore,
                        fromIndex = prev.length,
                        addedCount = 1,
                        removedCount = 0,
                        isPassword = false,
                    )
                    val result = TextChangeAnalyzer.analyze(
                        beforeText = cachedBefore,
                        afterText = afterText,
                        config = cfg,
                    )
                    cachedBefore = afterText
                    assertTrue("Expected SpawnBatch at burst index $i, got $result", result is TextChangeResult.SpawnBatch)
                    val batch = result as TextChangeResult.SpawnBatch
                    val located = locator.locateWithBoundsFallback(
                        nodeBounds = Rect(loc[0], loc[1], loc[0] + editText.width, loc[1] + editText.height),
                        isMultiLine = false,
                        selectionEnd = afterText.length,
                        afterText = afterText,
                        glyphs = batch.glyphs,
                        density = activity.resources.displayMetrics.density,
                        fallbackFontPx = editText.textSize,
                        isPassword = false,
                    )
                    assertEquals(1, located.size)
                    spawnedCount += located.size
                }

                assertEquals(14, spawnedCount)
            }
        }
    }

    @Test
    fun passwordInputsAcrossNativeAndWebViewNeverAnimateOrUseImeFallback() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var locator: CaretLocator
            val dm = instrumentation.targetContext.resources.displayMetrics
            val imeTop = (dm.heightPixels.coerceAtLeast(1920) * 0.62f).toInt()

            scenario.onActivity { activity ->
                locator = CaretLocator(activity)

                // 1) 原生密码框变体：textPassword / visiblePassword / numberPassword
                val nativePasswordTypes = listOf(
                    InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD,
                    InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
                    InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD,
                )
                for (type in nativePasswordTypes) {
                    val et = EditText(activity).apply { inputType = type }
                    val node = et.createAccessibilityNodeInfo()
                    assertTrue(
                        "Expected isPasswordField true for inputType=$type",
                        LetterDanceAccessibilityService.isPasswordField(null, node),
                    )
                    assertEquals(
                        TextChangeResult.CancelAll,
                        TextChangeAnalyzer.analyze(
                            beforeText = "ab",
                            afterText = "abc",
                            config = LetterDanceConfig(),
                            isPassword = true,
                            addedCount = 1,
                            removedCount = 0,
                            fromIndex = 2,
                        ),
                    )

                    var res: CaretLocateResult? = null
                    locator.locateGlyphs(
                        sourceNode = node,
                        afterText = "",
                        glyphs = listOf(AnalyzedGlyph("●", startIndex = 0, endIndex = 1, delayMs = 0)),
                        config = LetterDanceConfig(),
                        isPassword = true,
                        imeTopPx = imeTop,
                        displayWidthPx = dm.widthPixels,
                    ) { located ->
                        res = located
                    }
                    assertEquals(CaretLocator.STRATEGY_NONE, res?.strategy)
                    assertTrue(res?.glyphs?.isEmpty() == true)
                }

                // 2) WebView 密码输入框节点（webPassword / isPassword=true）绝不触发动画或 Tier 4 键盘兜底
                val webViewStub = object : View(activity) {
                    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
                        super.onInitializeAccessibilityNodeInfo(info)
                        info.className = "android.webkit.WebView"
                        info.isEditable = true
                        info.isPassword = true
                        info.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD
                    }
                }
                val webPwdNode = webViewStub.createAccessibilityNodeInfo()
                assertTrue(LetterDanceAccessibilityService.isPasswordField(null, webPwdNode))

                var webRes: CaretLocateResult? = null
                locator.locateGlyphs(
                    sourceNode = webPwdNode,
                    afterText = "",
                    glyphs = listOf(AnalyzedGlyph("●", startIndex = 0, endIndex = 1, delayMs = 0)),
                    config = LetterDanceConfig(),
                    isPassword = true,
                    profile = AppInputProfile.WEBVIEW_XWEB,
                    imeTopPx = imeTop,
                    displayWidthPx = dm.widthPixels,
                ) { located ->
                    webRes = located
                }
                assertEquals(CaretLocator.STRATEGY_NONE, webRes?.strategy)
                assertTrue(webRes?.glyphs?.isEmpty() == true)
            }
        }
    }
}
