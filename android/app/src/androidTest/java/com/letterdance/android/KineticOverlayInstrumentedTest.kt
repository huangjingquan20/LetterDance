package com.letterdance.android

import android.app.UiAutomation
import android.content.res.Configuration
import android.graphics.Rect
import android.graphics.RectF
import android.os.SystemClock
import android.text.Editable
import android.text.InputType
import android.text.Spannable
import android.text.TextWatcher
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.widget.EditText
import android.widget.FrameLayout
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.letterdance.android.config.ConfigRepository
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.config.PasswordMaskMode
import com.letterdance.android.engine.AnalyzedGlyph
import com.letterdance.android.engine.CaretLocateResult
import com.letterdance.android.engine.CaretLocator
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.engine.TextChangeAnalyzer
import com.letterdance.android.engine.TextChangeResult
import com.letterdance.android.overlay.KineticOverlayView
import com.letterdance.android.service.LetterDanceAccessibilityService
import com.letterdance.android.service.ServiceStateBridge
import com.letterdance.android.ui.MainActivity
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class KineticOverlayInstrumentedTest {

    @Test
    fun overlayViewStartsGoneBecomesVisibleOnSpawnAndHidesOnCancel() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        lateinit var overlay: KineticOverlayView

        instrumentation.runOnMainSync {
            overlay = KineticOverlayView(context).apply {
                reportServiceBridgeState = false
            }
            assertEquals(View.GONE, overlay.visibility)
            assertFalse(overlay.hasActiveParticles())

            overlay.spawnBatch(
                events = listOf(
                    SpawnGlyphEvent(
                        screenRect = RectF(100f, 200f, 124f, 236f),
                        density = context.resources.displayMetrics.density,
                        fontSizePx = 42f,
                        bgColor = 0xFFFFFFFF.toInt(),
                        useBgMask = true,
                        bgColorValid = true,
                        fgColor = 0xFF111827.toInt(),
                        charText = "测",
                        delayMs = 0,
                    ),
                ),
                isImeCommit = false,
                config = LetterDanceConfig(),
            )
            assertEquals(View.VISIBLE, overlay.visibility)
            assertTrue(overlay.hasActiveParticles())

            // 未改变屏幕几何参数的 relayout dispatchConfigurationChanged 不应打断首发粒子
            val sameConfig = Configuration(context.resources.configuration)
            overlay.dispatchConfigurationChanged(sameConfig)
            assertEquals(View.VISIBLE, overlay.visibility)
            assertTrue(overlay.hasActiveParticles())

            // 真正的方向/尺寸变更应清空旧坐标下的粒子
            val rotatedConfig = Configuration(sameConfig).apply {
                orientation = if (sameConfig.orientation == Configuration.ORIENTATION_LANDSCAPE) {
                    Configuration.ORIENTATION_PORTRAIT
                } else {
                    Configuration.ORIENTATION_LANDSCAPE
                }
                screenWidthDp = sameConfig.screenHeightDp
                screenHeightDp = sameConfig.screenWidthDp
            }
            overlay.dispatchConfigurationChanged(rotatedConfig)
            assertEquals(View.GONE, overlay.visibility)
            assertFalse(overlay.hasActiveParticles())
        }
    }

    @Test
    fun boundsFallbackStrictlyClampsWithinNodeBounds() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val locator = CaretLocator(context)
        val nodeBounds = Rect(50, 300, 320, 360)

        val located = locator.locateWithBoundsFallback(
            nodeBounds = nodeBounds,
            isMultiLine = false,
            selectionEnd = 50,
            afterText = "a".repeat(50),
            glyphs = listOf(AnalyzedGlyph("a", startIndex = 49, endIndex = 50, delayMs = 0)),
            density = context.resources.displayMetrics.density,
            fallbackFontPx = 42f,
            isPassword = false,
        )

        assertEquals(1, located.size)
        val rect = located[0].screenRect
        assertTrue(rect.left >= nodeBounds.left)
        assertTrue(rect.top >= nodeBounds.top)
        assertTrue(rect.right <= nodeBounds.right)
        assertTrue(rect.bottom <= nodeBounds.bottom)
    }

    @Test
    fun configRepositoryPersistsAndBridgeTracksDiagnostics() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val repo = ConfigRepository.getInstance(context)
        val original = repo.current()
        try {
            repo.update { it.copy(durationMs = 310, imeShowPinyin = false) }
            assertEquals(310, repo.current().durationMs)
            assertFalse(repo.current().imeShowPinyin)
            ServiceStateBridge.setServiceConnected(false)
            assertFalse(ServiceStateBridge.isGloballyActive(true))
        } finally {
            repo.update { original }
        }
    }

    @Test
    fun imeComposingAndCommitThroughInputConnectionTriggersImeCommitBatch() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val instrumentation = InstrumentationRegistry.getInstrumentation()

        instrumentation.runOnMainSync {
            val editText = EditText(context)
            val overlay = KineticOverlayView(context).apply {
                reportServiceBridgeState = false
            }
            val hidePinyinCfg = LetterDanceConfig(imeShowPinyin = false)
            val observedResults = mutableListOf<TextChangeResult>()
            var prevText = ""

            editText.addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {
                    prevText = s?.toString().orEmpty()
                }

                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                    val afterText = s?.toString().orEmpty()
                    val isComposing = (s as? Spannable)?.let {
                        BaseInputConnection.getComposingSpanStart(it) >= 0
                    } == true
                    val result = TextChangeAnalyzer.analyze(
                        beforeText = prevText,
                        afterText = afterText,
                        config = hidePinyinCfg,
                        isPassword = false,
                        isPinyinComposing = isComposing,
                    )
                    observedResults.add(result)
                    prevText = afterText
                }

                override fun afterTextChanged(s: Editable?) = Unit
            })

            val ic = editText.onCreateInputConnection(EditorInfo())!!
            ic.setComposingText("ni'hao", 1)
            ic.commitText("你好", 1)

            assertEquals(2, observedResults.size)
            assertEquals(TextChangeResult.NoOp, observedResults[0])
            val commit = observedResults[1] as TextChangeResult.SpawnBatch
            assertTrue(commit.isImeCommit)
            assertEquals(listOf("你", "好"), commit.glyphs.map { it.text })

            val events = commit.glyphs.mapIndexed { idx, g ->
                SpawnGlyphEvent(
                    screenRect = RectF(100f + idx * 36f, 200f, 136f + idx * 36f, 240f),
                    density = context.resources.displayMetrics.density,
                    fontSizePx = 42f,
                    bgColor = 0xFFFFFFFF.toInt(),
                    useBgMask = true,
                    bgColorValid = true,
                    fgColor = 0xFF111827.toInt(),
                    charText = g.text,
                    delayMs = g.delayMs,
                )
            }
            overlay.spawnBatch(events, isImeCommit = commit.isImeCommit, config = hidePinyinCfg)
            assertEquals(View.VISIBLE, overlay.visibility)
            assertTrue(overlay.hasActiveParticles())
            overlay.cancelAll()
        }
    }

    @Test
    fun mainActivityPlaygroundImeCommitWorksLocallyOrGlobally() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        instrumentation.getUiAutomation(UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES)
        val context = instrumentation.targetContext
        val repo = ConfigRepository.getInstance(context)
        val originalCfg = repo.current()
        repo.update { it.copy(durationMs = maxOf(it.durationMs, 350)) }

        try {
            val prevImeCommits = ServiceStateBridge.diagnostics.value.imeCommitCount
            val prevSpawns = ServiceStateBridge.diagnostics.value.totalSpawns

            ActivityScenario.launch(MainActivity::class.java).use { scenario ->
                lateinit var editText: EditText
                lateinit var overlayLayer: FrameLayout
                lateinit var inputConnection: InputConnection

                scenario.onActivity { activity ->
                    editText = activity.findViewById(R.id.etPlaygroundNormal)
                    overlayLayer = activity.findViewById(R.id.playgroundOverlayLayer)
                    editText.requestFocus()
                    editText.setText("")
                }
                instrumentation.waitForIdleSync()

                scenario.onActivity {
                    inputConnection = editText.onCreateInputConnection(EditorInfo())
                        ?: throw AssertionError("Expected InputConnection on etPlaygroundNormal")
                    inputConnection.setComposingText("ni'hao", 1)
                }
                SystemClock.sleep(40)

                scenario.onActivity {
                    inputConnection.commitText("你好", 1)
                }
                SystemClock.sleep(100)

                scenario.onActivity {
                    assertEquals("你好", editText.text?.toString())
                    val activeGlobal = ServiceStateBridge.isGloballyActive(repo.current().enabled)
                    if (activeGlobal) {
                        val diag = ServiceStateBridge.diagnostics.value
                        assertTrue(
                            "Expected imeCommitCount > $prevImeCommits, got ${diag.imeCommitCount}",
                            diag.imeCommitCount > prevImeCommits,
                        )
                        assertTrue(
                            "Expected totalSpawns >= ${prevSpawns + 2}, got ${diag.totalSpawns}",
                            diag.totalSpawns >= prevSpawns + 2,
                        )
                    } else {
                        val localOverlay = (0 until overlayLayer.childCount)
                            .map { overlayLayer.getChildAt(it) }
                            .filterIsInstance<KineticOverlayView>()
                            .firstOrNull()
                        assertTrue(
                            "Expected local KineticOverlayView visible or active for IME commit",
                            localOverlay != null &&
                                (localOverlay.visibility == View.VISIBLE || localOverlay.hasActiveParticles()),
                        )
                    }
                }
            }
        } finally {
            repo.update { originalCfg }
        }
    }

    @Test
    fun passwordFieldsAreDetectedAndNeverTriggerOverlayOrCaretLocator() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val context = instrumentation.targetContext

        instrumentation.runOnMainSync {
            val passwordTypes = listOf(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD,
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD,
                InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD,
            )
            for (type in passwordTypes) {
                val et = EditText(context).apply { inputType = type }
                val node = et.createAccessibilityNodeInfo()
                assertTrue(
                    "Expected isPasswordField true for inputType=$type",
                    LetterDanceAccessibilityService.isPasswordField(null, node),
                )
            }

            val nonPasswordTypes = listOf(
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_NORMAL,
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS,
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI,
            )
            for (type in nonPasswordTypes) {
                val et = EditText(context).apply { inputType = type }
                val node = et.createAccessibilityNodeInfo()
                assertFalse(
                    "Expected isPasswordField false for inputType=$type",
                    LetterDanceAccessibilityService.isPasswordField(null, node),
                )
            }

            val locator = CaretLocator(context)
            var locateResult: CaretLocateResult? = null
            locator.locateGlyphs(
                sourceNode = null,
                afterText = "secret",
                glyphs = listOf(AnalyzedGlyph("●", startIndex = 0, endIndex = 1, delayMs = 0)),
                config = LetterDanceConfig(passwordMaskMode = PasswordMaskMode.BULLET),
                isPassword = true,
                imeTopPx = 1400,
                displayWidthPx = 1080,
                fallbackSelectionEnd = 1,
            ) { res ->
                locateResult = res
            }
            assertEquals(CaretLocator.STRATEGY_NONE, locateResult?.strategy)
            assertTrue(locateResult?.glyphs?.isEmpty() == true)
        }

        val repo = ConfigRepository.getInstance(context)
        assertEquals(PasswordMaskMode.DISABLE, repo.current().passwordMaskMode)
        val prevSpawns = ServiceStateBridge.diagnostics.value.totalSpawns
        val prevBullets = ServiceStateBridge.diagnostics.value.passwordBulletCount

        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            lateinit var passwordEdit: EditText
            lateinit var overlayLayer: FrameLayout
            lateinit var inputConnection: InputConnection

            scenario.onActivity { activity ->
                activity.findViewById<View>(R.id.btnTogglePasswordPreview).performClick()
                passwordEdit = activity.findViewById(R.id.etPlaygroundPassword)
                overlayLayer = activity.findViewById(R.id.playgroundOverlayLayer)
                passwordEdit.requestFocus()
                passwordEdit.setText("")
            }
            instrumentation.waitForIdleSync()

            scenario.onActivity {
                val node = passwordEdit.createAccessibilityNodeInfo()
                assertTrue(LetterDanceAccessibilityService.isPasswordField(null, node))
                inputConnection = passwordEdit.onCreateInputConnection(EditorInfo())
                    ?: throw AssertionError("Expected InputConnection on etPlaygroundPassword")
                inputConnection.commitText("Secr3t!", 1)
            }
            SystemClock.sleep(80)

            scenario.onActivity {
                val localOverlay = (0 until overlayLayer.childCount)
                    .map { overlayLayer.getChildAt(it) }
                    .filterIsInstance<KineticOverlayView>()
                    .firstOrNull()
                assertTrue(
                    "Expected local overlay hidden with 0 active particles for password box",
                    localOverlay == null || (localOverlay.visibility != View.VISIBLE && !localOverlay.hasActiveParticles()),
                )
                val diag = ServiceStateBridge.diagnostics.value
                assertEquals(0L, diag.passwordBulletCount)
                assertEquals(prevBullets, diag.passwordBulletCount)
                assertEquals(prevSpawns, diag.totalSpawns)
            }
        }
    }
}
