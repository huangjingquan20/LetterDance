package com.letterdance.android.service

import android.accessibilityservice.AccessibilityService
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Rect
import android.graphics.RectF
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.text.InputType
import android.text.Spanned
import android.util.LruCache
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import android.view.inputmethod.InputMethodManager
import com.letterdance.android.config.ConfigRepository
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.engine.AppInputProfile
import com.letterdance.android.engine.CaretLocator
import com.letterdance.android.engine.EditableNodeResolver
import com.letterdance.android.engine.FullscreenDetector
import com.letterdance.android.engine.KineticAnimator
import com.letterdance.android.engine.ScreenColorSampler
import com.letterdance.android.engine.SpawnGlyphEvent
import com.letterdance.android.engine.TextChangeAnalyzer
import com.letterdance.android.engine.TextChangeResult
import com.letterdance.android.overlay.OverlayWindowController
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import java.io.FileDescriptor
import java.io.PrintWriter
import java.util.Locale
import java.util.concurrent.atomic.AtomicLong

/**
 * LetterDance 全局无障碍服务：
 * - 严格纯本地运行，绝不记录、存储或上传任何明文按键或密码内容。
 * - 检测到密码框时立即清空动效并直接返回，绝不读取任何文本、绝不触发上浮粒子或 Tier 4 兜底。
 * - 通过 `OverlayWindowController` 在屏幕最顶层渲染透明穿透粒子，空闲时自动隐藏保持 0% CPU。
 */
class LetterDanceAccessibilityService : AccessibilityService() {

    private lateinit var configRepo: ConfigRepository
    private lateinit var overlayController: OverlayWindowController
    private lateinit var caretLocator: CaretLocator
    private lateinit var colorSampler: ScreenColorSampler
    private lateinit var fullscreenDetector: FullscreenDetector
    private lateinit var editableNodeResolver: EditableNodeResolver

    private val mainHandler = Handler(Looper.getMainLooper())
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var configJob: Job? = null

    @Volatile
    private var currentConfig: LetterDanceConfig = LetterDanceConfig()

    // 仅缓存非密码字段的最近已知文本，用于精确滑动窗口 Diff
    private val lastKnownTextCache = LruCache<String, String>(TEXT_CACHE_MAX_ENTRIES)

    private data class ServiceGeometry(
        val orientation: Int,
        val screenWidthDp: Int,
        val screenHeightDp: Int,
        val densityDpi: Int,
    ) {
        companion object {
            fun from(cfg: Configuration): ServiceGeometry = ServiceGeometry(
                orientation = cfg.orientation,
                screenWidthDp = cfg.screenWidthDp,
                screenHeightDp = cfg.screenHeightDp,
                densityDpi = cfg.densityDpi,
            )
        }
    }

    private val eventGeneration = AtomicLong(0L)
    private var activePackage: String = ""
    private var activeWindowId: Int = -1
    private var activeNodeKey: String = ""
    private var isFocusedPasswordField: Boolean = false
    private var lastTextChangeTimeMs: Long = 0L
    private var lastSelectionStart: Int = -1
    private var lastSelectionEnd: Int = -1
    private var expectedNextCursorPos: Int = -1
    private var lastServiceGeometry: ServiceGeometry? = null

    override fun onServiceConnected() {
        super.onServiceConnected()
        lastServiceGeometry = resources.configuration?.let { ServiceGeometry.from(it) }
        runCatching {
            serviceInfo = serviceInfo?.apply {
                notificationTimeout = 0L
            }
        }
        configRepo = ConfigRepository.getInstance(this)
        currentConfig = configRepo.current()

        overlayController = OverlayWindowController(this)
        overlayController.attach()
        overlayController.updateConfig(currentConfig)

        caretLocator = CaretLocator(this)
        colorSampler = ScreenColorSampler(this)
        fullscreenDetector = FullscreenDetector(this)
        editableNodeResolver = EditableNodeResolver(this)
        seedFocusedInputBaseline("")

        ServiceStateBridge.setServiceConnected(true)
        ServiceStateBridge.updateDiagnostics {
            it.copy(
                connected = true,
                globallyActive = currentConfig.enabled,
                overlayVisible = false,
                activeParticleCount = 0,
                lastError = null,
            )
        }
        ServiceStateBridge.registerServiceCallbacks(
            onCancelAll = { mainHandler.post { cancelAllAndClear() } },
            onToggleEnabled = { mainHandler.post { toggleServiceEnabled() } },
            onOpenSettings = { mainHandler.post { openMainSettings() } },
        )

        configJob?.cancel()
        configJob = serviceScope.launch {
            configRepo.configFlow.collect { cfg ->
                currentConfig = cfg
                if (::overlayController.isInitialized) {
                    overlayController.updateConfig(cfg)
                }
                if (!cfg.enabled) {
                    cancelAllAndClear()
                }
                ServiceStateBridge.updateDiagnostics { diag ->
                    diag.copy(globallyActive = ServiceStateBridge.isGloballyActive(cfg.enabled))
                }
                KeepAliveNotificationHelper.sync(this@LetterDanceAccessibilityService, cfg)
                LetterDanceTileService.requestTileSync(this@LetterDanceAccessibilityService)
            }
        }
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        if (event == null || !::overlayController.isInitialized) return
        val cfg = currentConfig
        if (!cfg.enabled) return

        val pkg = event.packageName?.toString().orEmpty()
        if (pkg.isNotEmpty() && cfg.isPackageBlacklisted(pkg)) {
            if (event.eventType == AccessibilityEvent.TYPE_VIEW_TEXT_CHANGED) {
                ServiceStateBridge.updateDiagnostics {
                    it.copy(
                        blacklistedSkips = it.blacklistedSkips + 1L,
                        lastPackage = pkg,
                    )
                }
            }
            cancelAllAndClear()
            return
        }

        when (event.eventType) {
            AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED -> handleWindowStateChanged(event, pkg)
            AccessibilityEvent.TYPE_WINDOWS_CHANGED -> handleWindowsChanged(cfg, pkg)
            AccessibilityEvent.TYPE_VIEW_FOCUSED -> handleViewFocused(event, pkg)
            AccessibilityEvent.TYPE_VIEW_TEXT_SELECTION_CHANGED -> handleSelectionChanged(event)
            AccessibilityEvent.TYPE_VIEW_TEXT_CHANGED -> handleTextChanged(event, pkg, cfg)
            else -> Unit
        }
    }

    override fun onInterrupt() {
        cancelAllAndClear()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        val next = ServiceGeometry.from(newConfig)
        val prev = lastServiceGeometry
        lastServiceGeometry = next
        if (prev != null && next != prev) {
            cancelAllAndClear()
            if (::colorSampler.isInitialized) {
                colorSampler.clear()
            }
        }
    }

    override fun onUnbind(intent: Intent?): Boolean {
        teardownService()
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        teardownService()
        super.onDestroy()
    }

    override fun dump(fd: FileDescriptor?, writer: PrintWriter?, args: Array<out String>?) {
        super.dump(fd, writer, args)
        val diag = ServiceStateBridge.diagnostics.value
        val cfg = if (::configRepo.isInitialized) configRepo.current() else currentConfig
        writer?.apply {
            println("LetterDanceAccessibilityService Diagnostics (no plaintext):")
            println("  connected=${diag.connected}")
            println("  globallyActive=${diag.globallyActive}")
            println("  overlayVisible=${diag.overlayVisible}")
            println("  activeParticleCount=${diag.activeParticleCount}")
            println("  totalSpawns=${diag.totalSpawns}")
            println("  imeCommitCount=${diag.imeCommitCount}")
            println("  passwordBulletCount=${diag.passwordBulletCount}")
            println("  blacklistedSkips=${diag.blacklistedSkips}")
            println("  fullscreenSkips=${diag.fullscreenSkips}")
            println("  lastStrategy=${diag.lastStrategy}")
            println("  lastPackage=${diag.lastPackage}")
            println("  lastError=${diag.lastError ?: "none"}")
            println(
                "  config=enabled:${cfg.enabled},tier:${cfg.performanceTier.wireValue}," +
                    "passwordMode:${cfg.passwordMaskMode.wireValue},imeShowPinyin:${cfg.imeShowPinyin}," +
                    "autoDisableFullscreen:${cfg.autoDisableFullscreen}",
            )
            flush()
        }
    }

    private fun handleWindowStateChanged(event: AccessibilityEvent, pkg: String) {
        val source = event.source
        try {
            val activeImePkg = resolveCurrentImePackage()
            if (pkg.isNotEmpty() && activeImePkg.isNotEmpty() && pkg.equals(activeImePkg, ignoreCase = true)) {
                return
            }

            val winType = resolveWindowType(source, event.windowId)
            if (winType == AccessibilityWindowInfo.TYPE_INPUT_METHOD ||
                winType == AccessibilityWindowInfo.TYPE_SYSTEM ||
                winType == AccessibilityWindowInfo.TYPE_ACCESSIBILITY_OVERLAY
            ) {
                return
            }

            if (pkg == packageName && winType != AccessibilityWindowInfo.TYPE_APPLICATION) {
                return
            }

            // source?.window 与 windows 列表中均无法确认是 TYPE_APPLICATION 时（例如悬浮弹窗/IME 候选条），
            // 绝不当作应用切换，以免误清空正在上浮的粒子或污染 lastPackage。
            if (winType != AccessibilityWindowInfo.TYPE_APPLICATION) {
                return
            }

            val eventWinId = event.windowId
            // 若该窗口在 windows 列表中明确处于非激活/非聚焦状态且当前另有活跃应用窗口
            // （例如 SettingsHomepageActivity 在 SearchActivity 打开 21ms 后迟发窗口切换），直接忽略。
            if (isBackgroundInactiveWindow(eventWinId, source?.window)) {
                return
            }

            val windowChanged = (eventWinId != -1 && eventWinId != activeWindowId) ||
                (pkg.isNotEmpty() && pkg != activePackage)

            if (windowChanged) {
                val hadWindow = activeWindowId != -1 || activePackage.isNotEmpty()
                if (hadWindow) {
                    cancelAllAndClear()
                    activeNodeKey = ""
                    isFocusedPasswordField = false
                    resetSelectionTracking()
                }
                if (pkg.isNotEmpty()) activePackage = pkg
                if (eventWinId != -1) activeWindowId = eventWinId
                ServiceStateBridge.updateDiagnostics { it.copy(lastPackage = activePackage) }
                seedFocusedInputBaseline(pkg)
            }
        } finally {
            recycleIfLegacy(source)
        }
    }

    private fun isBackgroundInactiveWindow(
        windowId: Int,
        sourceWindow: AccessibilityWindowInfo?,
    ): Boolean {
        val winList = runCatching { windows }.getOrNull().orEmpty()
        if (winList.isEmpty()) return false
        val matchedWin = sourceWindow ?: if (windowId != -1) {
            winList.firstOrNull { it.id == windowId }
        } else {
            null
        }
        if (matchedWin != null && !matchedWin.isActive && !matchedWin.isFocused) {
            val hasActiveApp = winList.any {
                it.type == AccessibilityWindowInfo.TYPE_APPLICATION && (it.isActive || it.isFocused)
            }
            if (hasActiveApp) return true
        }
        return false
    }

    private fun resolveWindowType(source: AccessibilityNodeInfo?, windowId: Int): Int? {
        source?.window?.type?.let { return it }
        if (windowId != -1) {
            val matched = runCatching {
                windows.firstOrNull { it.id == windowId }?.type
            }.getOrNull()
            if (matched != null) return matched
        }
        return null
    }

    private fun handleWindowsChanged(cfg: LetterDanceConfig, pkg: String) {
        val appWindow = runCatching {
            windows.firstOrNull { win ->
                win.type == AccessibilityWindowInfo.TYPE_APPLICATION && (win.isActive || win.isFocused)
            }
        }.getOrNull()

        if (appWindow != null && appWindow.id != activeWindowId) {
            val hadWindow = activeWindowId != -1
            activeWindowId = appWindow.id
            val winPkg = runCatching { appWindow.root?.packageName?.toString() }.getOrNull().orEmpty()
            if (winPkg.isNotEmpty()) {
                activePackage = winPkg
                ServiceStateBridge.updateDiagnostics { it.copy(lastPackage = activePackage) }
            }
            if (hadWindow) {
                cancelAllAndClear()
                activeNodeKey = ""
                isFocusedPasswordField = false
                resetSelectionTracking()
            }
            seedFocusedInputBaseline(activePackage)
        }

        if (cfg.autoDisableFullscreen && fullscreenDetector.isAppFullscreen(pkg.ifEmpty { activePackage })) {
            cancelAllAndClear()
        }
    }

    private fun handleViewFocused(event: AccessibilityEvent, pkg: String) {
        val rawSource = event.source
        if (isPasswordField(event, rawSource)) {
            try {
                if (rawSource == null || !isBackgroundInactiveWindow(event.windowId, rawSource.window)) {
                    markPasswordFieldFocused(rawSource, event.windowId, pkg)
                }
                cancelAllAndClear()
            } finally {
                recycleIfLegacy(rawSource)
            }
            return
        }
        if (rawSource == null) return

        val tighter = if (::editableNodeResolver.isInitialized) {
            editableNodeResolver.findTightestEditableDescendant(
                root = rawSource,
                isPassword = false,
            )
        } else {
            null
        }
        val source = tighter ?: rawSource
        if (tighter != null && tighter !== rawSource) {
            recycleIfLegacy(rawSource)
        }
        try {
            if (isPasswordField(event, source)) {
                if (!isBackgroundInactiveWindow(event.windowId, source.window)) {
                    markPasswordFieldFocused(source, event.windowId, pkg)
                }
                cancelAllAndClear()
                return
            }
            if (isBackgroundInactiveWindow(event.windowId, source.window)) {
                return
            }
            isFocusedPasswordField = false
            val newKey = buildNodeKey(source, pkg)
            if (newKey != activeNodeKey) {
                cancelAllAndClear()
                activeNodeKey = newKey
                if (event.windowId != -1) {
                    activeWindowId = event.windowId
                }
                if (pkg.isNotEmpty()) {
                    activePackage = pkg
                }
                resetSelectionTracking()
                lastKnownTextCache.put(newKey, readSafeNodeText(source))
            }
        } finally {
            recycleIfLegacy(source)
        }
    }

    private fun seedFocusedInputBaseline(fallbackPkg: String) {
        val rawFocused = runCatching {
            rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        }.getOrNull() ?: return
        if (isPasswordField(null, rawFocused)) {
            try {
                val pkg = rawFocused.packageName?.toString().orEmpty().ifEmpty { fallbackPkg }
                markPasswordFieldFocused(rawFocused, rawFocused.windowId, pkg)
                cancelAllAndClear()
            } finally {
                recycleIfLegacy(rawFocused)
            }
            return
        }
        val tighter = if (::editableNodeResolver.isInitialized) {
            editableNodeResolver.findTightestEditableDescendant(
                root = rawFocused,
                isPassword = false,
            )
        } else {
            null
        }
        val focused = tighter ?: rawFocused
        if (tighter != null && tighter !== rawFocused) {
            recycleIfLegacy(rawFocused)
        }
        try {
            if (isPasswordField(null, focused)) {
                val pkg = focused.packageName?.toString().orEmpty().ifEmpty { fallbackPkg }
                markPasswordFieldFocused(focused, focused.windowId, pkg)
                cancelAllAndClear()
                return
            }
            val looksEditable = focused.isEditable ||
                focused.className?.toString()?.contains("Edit", ignoreCase = true) == true
            if (!looksEditable) return

            val pkg = focused.packageName?.toString().orEmpty().ifEmpty { fallbackPkg }
            if (pkg.isNotEmpty() && currentConfig.isPackageBlacklisted(pkg)) return

            isFocusedPasswordField = false
            val key = buildNodeKey(focused, pkg)
            activeNodeKey = key
            if (focused.windowId != -1) activeWindowId = focused.windowId
            if (pkg.isNotEmpty()) activePackage = pkg
            if (lastKnownTextCache.get(key) == null) {
                lastKnownTextCache.put(key, readSafeNodeText(focused))
            }
        } finally {
            recycleIfLegacy(focused)
        }
    }

    private fun handleSelectionChanged(event: AccessibilityEvent) {
        if (event.isPassword || isFocusedPasswordField) {
            cancelAllAndClear()
            return
        }
        val selStart = event.fromIndex
        val selEnd = event.toIndex
        val nowMs = KineticAnimator.monotonicNowMs()

        if (selStart < 0 || selEnd < 0) return

        // Android 在 TYPE_VIEW_TEXT_CHANGED 后常立即伴随一次 SELECTION_CHANGED；
        // 60ms 内或单步 +1 光标推进绝不误杀刚生成的粒子。
        val withinGraceWindow = (nowMs - lastTextChangeTimeMs) < SELECTION_GRACE_WINDOW_MS
        val isSingleAdvance = selStart == selEnd &&
            lastSelectionEnd >= 0 &&
            (selStart == lastSelectionEnd || selStart == lastSelectionEnd + 1 || selStart == expectedNextCursorPos)

        if (!withinGraceWindow && !isSingleAdvance) {
            val isSelectionRange = selStart != selEnd
            val isBackwardJump = lastSelectionEnd >= 0 && selStart < lastSelectionEnd
            val isForwardJump = lastSelectionEnd >= 0 && selStart > lastSelectionEnd + 1
            if (isSelectionRange || isBackwardJump || isForwardJump) {
                cancelAllAndClear()
            }
        }

        lastSelectionStart = selStart
        lastSelectionEnd = selEnd
    }

    private fun handleTextChanged(
        event: AccessibilityEvent,
        pkg: String,
        cfg: LetterDanceConfig,
    ) {
        val rawSource = runCatching { event.source }.getOrNull()
        val rawIsPassword = isPasswordField(event, rawSource)
        if (rawIsPassword) {
            try {
                markPasswordFieldFocused(rawSource, event.windowId, pkg)
                cancelAllAndClear()
            } finally {
                recycleIfLegacy(rawSource)
            }
            return
        }
        recycleIfLegacy(rawSource)

        val resolved = editableNodeResolver.resolve(event)
        val source = resolved.node
        val imeTopPx = resolved.imeTopPx
        val displayWidthPx = resolved.displayWidthPx
        val displayHeightPx = resolved.displayHeightPx

        try {
            if (isPasswordField(event, source) || (source == null && isFocusedPasswordField)) {
                markPasswordFieldFocused(source, event.windowId, pkg)
                cancelAllAndClear()
                return
            }
            if (source != null) {
                isFocusedPasswordField = false
            }

            val isBottomSheetDialog = displayHeightPx > 0 &&
                resolved.resolvedWindowHeightPx in 1 until (displayHeightPx * FullscreenDetector.BOTTOM_SHEET_HEIGHT_RATIO).toInt()
            if (cfg.autoDisableFullscreen &&
                imeTopPx <= 0 &&
                !isBottomSheetDialog &&
                fullscreenDetector.isAppFullscreen(pkg)
            ) {
                ServiceStateBridge.updateDiagnostics {
                    it.copy(
                        fullscreenSkips = it.fullscreenSkips + 1L,
                        lastPackage = pkg,
                    )
                }
                cancelAllAndClear()
                return
            }

            val nowMs = KineticAnimator.monotonicNowMs()
            val nodePkg = source?.packageName?.toString().orEmpty().ifEmpty { pkg }
            val profile = AppInputProfile.resolve(
                packageName = nodePkg,
                className = source?.className?.toString(),
                parentClassName = resolved.parentClassName,
            )
            val fallbackSelectionEnd = if (event.fromIndex >= 0 && event.addedCount >= 0) {
                event.fromIndex + event.addedCount
            } else {
                -1
            }
            val nodeBoundsCopy = source?.let { node ->
                Rect().also { node.getBoundsInScreen(it) }.takeIf { !it.isEmpty }
            }

            // 非密码框路径
            val nodeKey = buildNodeKey(source, pkg)
            if (nodeKey != activeNodeKey) {
                activeNodeKey = nodeKey
            }
            if (event.windowId != -1) {
                activeWindowId = event.windowId
            }
            if (pkg.isNotEmpty()) {
                activePackage = pkg
            }

            val cachedBefore = lastKnownTextCache.get(nodeKey)
            val afterText = readSafeAfterText(source, event, cachedBefore)
            val beforeText = resolveBeforeText(cachedBefore, event, afterText)
            lastKnownTextCache.put(nodeKey, afterText)

            val isPinyinComposing = detectPinyinComposing(source, event, afterText)
            val result = TextChangeAnalyzer.analyze(
                beforeText = beforeText,
                afterText = afterText,
                config = cfg,
                isPassword = false,
                isPinyinComposing = isPinyinComposing,
            )

            lastTextChangeTimeMs = nowMs
            val nodeSel = source?.textSelectionEnd?.takeIf { it >= 0 }
            val selEnd = if (nodeSel != null && nodeSel <= afterText.length) {
                nodeSel
            } else {
                fallbackSelectionEnd.takeIf { it >= 0 } ?: nodeSel ?: 0
            }
            expectedNextCursorPos = selEnd
            lastSelectionStart = selEnd
            lastSelectionEnd = selEnd

            when (result) {
                is TextChangeResult.NoOp -> return
                is TextChangeResult.CancelAll -> {
                    cancelAllAndClear()
                    return
                }
                is TextChangeResult.SpawnBatch -> {
                    val gen = eventGeneration.get()
                    val winId = source?.windowId ?: event.windowId
                    val calibration = nodeBoundsCopy?.let {
                        colorSampler.getCachedCalibration(winId, it)
                    }
                    caretLocator.locateGlyphs(
                        sourceNode = source,
                        afterText = afterText,
                        glyphs = result.glyphs,
                        config = cfg,
                        isPassword = false,
                        profile = profile,
                        imeTopPx = imeTopPx,
                        displayWidthPx = displayWidthPx,
                        fallbackSelectionEnd = fallbackSelectionEnd,
                        calibration = calibration,
                    ) { located ->
                        if (gen != eventGeneration.get() || !currentConfig.enabled) return@locateGlyphs
                        if (located.glyphs.isEmpty()) return@locateGlyphs

                        val density = resources.displayMetrics.density
                        val spawnEvents = located.glyphs.map { item ->
                            val colors = colorSampler.sampleOrFallback(
                                windowId = winId,
                                targetRect = item.screenRect,
                                config = cfg,
                                nodeBounds = nodeBoundsCopy,
                                density = density,
                            )
                            SpawnGlyphEvent(
                                screenRect = RectF(item.screenRect),
                                density = density,
                                fontSizePx = item.fontSizePx,
                                bgColor = colors.bgColor,
                                useBgMask = cfg.enableBgMask,
                                bgColorValid = colors.bgColorValid,
                                fgColor = colors.fgColor,
                                charText = item.glyph.text,
                                delayMs = item.glyph.delayMs,
                            )
                        }
                        overlayController.spawnBatch(
                            events = spawnEvents,
                            isImeCommit = result.isImeCommit,
                            config = cfg,
                        )
                        ServiceStateBridge.updateDiagnostics { diag ->
                            diag.copy(
                                globallyActive = true,
                                totalSpawns = diag.totalSpawns + spawnEvents.size,
                                imeCommitCount = diag.imeCommitCount + if (result.isImeCommit) 1L else 0L,
                                lastStrategy = located.strategy,
                                lastPackage = pkg,
                                lastError = null,
                            )
                        }
                    }
                }
            }
        } finally {
            recycleIfLegacy(source)
        }
    }

    private fun markPasswordFieldFocused(
        node: AccessibilityNodeInfo?,
        windowId: Int,
        pkg: String,
    ) {
        isFocusedPasswordField = true
        val key = buildNodeKey(node, pkg)
        activeNodeKey = key
        lastKnownTextCache.remove(key)
        if (windowId != -1) {
            activeWindowId = windowId
        }
        if (pkg.isNotEmpty()) {
            activePackage = pkg
        }
        resetSelectionTracking()
    }

    private fun readSafeNodeText(node: AccessibilityNodeInfo?): String {
        if (node == null || isPasswordField(null, node)) return ""
        if (node.isShowingHintText) return ""
        return node.text?.toString().orEmpty()
    }

    private fun readSafeAfterText(
        node: AccessibilityNodeInfo?,
        event: AccessibilityEvent,
        cachedBefore: String?,
    ): String {
        if (isPasswordField(event, node)) return ""
        val eventText = event.text.joinToString("")
        val nodeText = if (node != null && !node.isShowingHintText) {
            node.text?.toString()
        } else {
            null
        }
        return selectSafeAfterText(
            eventText = eventText,
            nodeText = nodeText,
            eventBeforeText = event.beforeText?.toString(),
            cachedBeforeText = cachedBefore,
            fromIndex = event.fromIndex,
            addedCount = event.addedCount,
            removedCount = event.removedCount,
            isPassword = false,
        )
    }

    private fun resolveBeforeText(
        cachedBefore: String?,
        event: AccessibilityEvent,
        afterText: String,
    ): String {
        if (cachedBefore != null) return cachedBefore
        val eventBefore = event.beforeText?.toString()
        if (!eventBefore.isNullOrEmpty()) return eventBefore

        // 若首次落键前未收到 FOCUS 事件但系统提供了合法插入范围，从 afterText 反推基准文本
        val from = event.fromIndex
        val added = event.addedCount
        if (event.removedCount == 0 &&
            added in 1..LetterDanceConfig.MAX_BULK_INSERT_CHARS &&
            from >= 0 &&
            from + added <= afterText.length
        ) {
            return afterText.removeRange(from, from + added)
        }
        return ""
    }

    private fun resolveCurrentImePackage(): String {
        val imeId = runCatching {
            Settings.Secure.getString(contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
        }.getOrNull().orEmpty()
        return imeId.substringBefore('/').trim().lowercase(Locale.US)
    }

    private fun detectPinyinComposing(
        source: AccessibilityNodeInfo?,
        event: AccessibilityEvent,
        afterText: String,
    ): Boolean {
        val imm = getSystemService(InputMethodManager::class.java)
        val subtype = runCatching { imm?.currentInputMethodSubtype }.getOrNull()
        val langTag = subtype?.languageTag?.takeIf { it.isNotEmpty() }
            ?: @Suppress("DEPRECATION") subtype?.locale.orEmpty()
        val imePkg = resolveCurrentImePackage()
        val hasZhImePackage = imePkg.contains("sogou") ||
            imePkg.contains("baidu") ||
            imePkg.contains("iflytek") ||
            imePkg.contains("qqpinyin") ||
            imePkg.contains("pinyin") ||
            imePkg.contains("chinese")
        val isZhIme = langTag.startsWith("zh", ignoreCase = true) || hasZhImePackage

        val candidates = buildList<CharSequence> {
            source?.text?.let { add(it) }
            event.text.forEach { if (it != null) add(it) }
        }
        for (cs in candidates) {
            if (cs is Spanned) {
                val spans = cs.getSpans(0, cs.length, Any::class.java)
                for (span in spans) {
                    if ((cs.getSpanFlags(span) and Spanned.SPAN_COMPOSING) != 0) {
                        val start = cs.getSpanStart(span).coerceAtLeast(0)
                        val end = cs.getSpanEnd(span).coerceAtMost(cs.length)
                        val composing = if (start < end) cs.subSequence(start, end).toString() else ""
                        if (isZhIme || composing.indexOf('\'') >= 0) {
                            return true
                        }
                    }
                }
            }
        }

        // 部分第三方输入法不跨 Binder 保留 SPAN_COMPOSING，若当前明确为中文输入法且输入段含撇号则视作拼音预编辑
        return isZhIme && afterText.indexOf('\'') >= 0
    }

    private fun buildNodeKey(node: AccessibilityNodeInfo?, pkg: String): String {
        if (node == null) return "$pkg|no_node"
        val id = node.viewIdResourceName ?: node.className?.toString().orEmpty()
        return "$pkg|${node.windowId}|$id|${node.hashCode()}"
    }

    private fun cancelAllAndClear() {
        eventGeneration.incrementAndGet()
        if (::caretLocator.isInitialized) {
            caretLocator.cancelPending()
        }
        if (::overlayController.isInitialized) {
            overlayController.cancelAll()
        }
    }

    private fun resetSelectionTracking() {
        lastSelectionStart = -1
        lastSelectionEnd = -1
        expectedNextCursorPos = -1
    }

    private fun toggleServiceEnabled() {
        if (!::configRepo.isInitialized) return
        configRepo.update { it.copy(enabled = !it.enabled) }
    }

    private fun openMainSettings() {
        val launchIntent = Intent().apply {
            setClassName(packageName, "com.letterdance.android.ui.MainActivity")
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        runCatching { startActivity(launchIntent) }
    }

    private fun teardownService() {
        configJob?.cancel()
        configJob = null
        serviceScope.cancel()
        eventGeneration.incrementAndGet()
        if (::caretLocator.isInitialized) {
            caretLocator.cancelPending()
        }
        if (::overlayController.isInitialized) {
            overlayController.detach()
        }
        if (::colorSampler.isInitialized) {
            colorSampler.shutdown()
        }
        lastKnownTextCache.evictAll()
        isFocusedPasswordField = false
        ServiceStateBridge.clearServiceCallbacks()
        ServiceStateBridge.setServiceConnected(false)
        KeepAliveNotificationHelper.cancel(this)
        LetterDanceTileService.requestTileSync(this)
    }

    @Suppress("DEPRECATION")
    private fun recycleIfLegacy(node: AccessibilityNodeInfo?) {
        if (node != null && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            runCatching { node.recycle() }
        }
    }

    companion object {
        private const val TEXT_CACHE_MAX_ENTRIES = 16
        private const val SELECTION_GRACE_WINDOW_MS = 60L

        /**
         * 判断给定的 Android `EditorInfo.inputType` / `AccessibilityNodeInfo.inputType` 是否属于密码输入框。
         */
        internal fun isPasswordInputType(inputType: Int): Boolean {
            val inputClass = inputType and InputType.TYPE_MASK_CLASS
            val variation = inputType and InputType.TYPE_MASK_VARIATION
            return when (inputClass) {
                InputType.TYPE_CLASS_TEXT ->
                    variation == InputType.TYPE_TEXT_VARIATION_PASSWORD ||
                        variation == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD ||
                        variation == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD
                InputType.TYPE_CLASS_NUMBER ->
                    variation == InputType.TYPE_NUMBER_VARIATION_PASSWORD
                else -> false
            }
        }

        /**
         * 综合检查无障碍事件标记、节点 `isPassword` 以及 `inputType` 变体，识别所有密码输入框。
         */
        internal fun isPasswordField(
            event: AccessibilityEvent?,
            node: AccessibilityNodeInfo?,
        ): Boolean {
            if (event?.isPassword == true) return true
            if (node == null) return false
            return node.isPassword || isPasswordInputType(node.inputType)
        }

        /**
         * 防止快速连打突发（如 10-20ms 内连续输入 14 个字符）时实时 `node.text` 抢跑超越
         * `AccessibilityEvent` 队列快照而误触发批量粘贴保护 (`> 12` 字符跳过)；
         * 同时兼容 WebView/Flutter 中 `event.text` 为空或仅含增量片段时回退至 `node.text`。
         */
        internal fun selectSafeAfterText(
            eventText: String,
            nodeText: String?,
            eventBeforeText: String?,
            cachedBeforeText: String?,
            fromIndex: Int,
            addedCount: Int,
            removedCount: Int,
            isPassword: Boolean,
        ): String {
            if (isPassword) return ""
            if (eventText.isEmpty()) {
                return nodeText.orEmpty()
            }
            if (nodeText.isNullOrEmpty() || nodeText == eventText) {
                return eventText
            }

            val baseline = eventBeforeText ?: cachedBeforeText
            val expectedLen = if (baseline != null && addedCount >= 0 && removedCount >= 0) {
                baseline.length - removedCount + addedCount
            } else {
                -1
            }
            val matchesExpectedLength = expectedLen >= 0 &&
                eventText.length == expectedLen &&
                (fromIndex < 0 || eventText.length >= fromIndex + addedCount)

            val incrementalSnapshotBehindLiveNode = expectedLen < 0 &&
                addedCount in 1..LetterDanceConfig.MAX_BULK_INSERT_CHARS &&
                fromIndex >= 0 &&
                eventText.length >= fromIndex + addedCount &&
                nodeText.length > eventText.length

            return if (matchesExpectedLength || incrementalSnapshotBehindLiveNode) {
                eventText
            } else {
                nodeText
            }
        }
    }
}
