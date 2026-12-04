package com.letterdance.android.engine

import android.accessibilityservice.AccessibilityService
import android.graphics.Point
import android.graphics.Rect
import android.os.Build
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import com.letterdance.android.service.LetterDanceAccessibilityService
import java.util.ArrayDeque

/**
 * 候选可编辑节点几何与状态描述（纯 Kotlin，便于 JVM 单元测试覆盖紧凑度与优先级排序）。
 */
internal data class EditableCandidateInfo(
    val id: Int,
    val isEditable: Boolean,
    val isFocused: Boolean,
    val hasSetTextAction: Boolean,
    val looksEditableClass: Boolean,
    val matchesEventText: Boolean,
    val left: Int,
    val top: Int,
    val right: Int,
    val bottom: Int,
    val depth: Int,
) {
    val width: Int get() = (right - left).coerceAtLeast(0)
    val height: Int get() = (bottom - top).coerceAtLeast(0)
    val area: Long get() = width.toLong() * height.toLong()
    val isValidBounds: Boolean get() = width >= 4 && height >= 4
}

/**
 * 节点解析输出结果（调用方负责在不再使用时回收 `node`）。
 */
data class ResolvedEditableNode(
    val node: AccessibilityNodeInfo?,
    val imeTopPx: Int,
    val displayWidthPx: Int,
    val displayHeightPx: Int,
    val parentClassName: String? = null,
    val resolvedWindowHeightPx: Int = 0,
)

/**
 * 跨应用紧凑输入节点解析器（兼容微信/抖音评论弹窗/DeepSeek Flutter/WebView/Compose/Lynx）：
 * 1. 当 `event.source` 为全屏容器（如 `ViewGroup` / `WebView` / `FlutterView`）时，通过有界 BFS（`depth <= 8`）
 *    下钻寻找最紧凑的聚焦可编辑子节点。
 * 2. 若 `event.source` 为空或未命中可编辑子节点，依次探测 `source?.findFocus(FOCUS_INPUT)`、
 *    `rootInActiveWindow?.findFocus(FOCUS_INPUT)`，并按活跃优先级扫描 `service.windows` 中的
 *    `TYPE_APPLICATION` 窗口（有界 BFS `depth <= 12`, `maxNodes <= 120`）。
 * 3. 同时计算可见 `TYPE_INPUT_METHOD` 软键盘顶部坐标 `imeTopPx`，防止 `adjustPan`/`adjustNothing`/Flutter
 *    高容器导致粒子掉入软键盘后方。
 */
class EditableNodeResolver(private val service: AccessibilityService) {

    fun resolve(event: AccessibilityEvent): ResolvedEditableNode {
        val rawWindows = runCatching { service.windows }.getOrNull().orEmpty()
        val imeTopPx = computeImeTopPxFromRawWindows(rawWindows)
        val (displayW, displayH) = queryDisplaySize()

        val source = runCatching { event.source }.getOrNull()
        val isPassword = LetterDanceAccessibilityService.isPasswordField(event, source)
        val eventTextHint = if (!isPassword) {
            event.text.joinToString("").trim()
        } else {
            ""
        }
        val eventPkg = event.packageName?.toString().orEmpty()
        val eventWindowId = event.windowId
        val chosen = resolveNodeInternal(
            source = source,
            rawWindows = rawWindows,
            eventPkg = eventPkg,
            eventWindowId = eventWindowId,
            eventTextHint = eventTextHint,
            isPassword = isPassword,
        )

        if (source != null && source !== chosen) {
            recycleIfLegacy(source)
        }

        val parentClass = chosen?.let { readAncestorWebOrFrameworkClass(it) }
        val resolvedWinHeight = chosen?.let { readNodeWindowHeight(it) } ?: 0

        return ResolvedEditableNode(
            node = chosen,
            imeTopPx = imeTopPx,
            displayWidthPx = displayW,
            displayHeightPx = displayH,
            parentClassName = parentClass,
            resolvedWindowHeightPx = resolvedWinHeight,
        )
    }

    /**
     * 对给定节点（例如 `TYPE_VIEW_FOCUSED` 或 `rootInActiveWindow`）下钻解析最紧凑的可编辑节点。
     * 若未找到更紧凑的子节点且 `root` 本身满足条件则返回 `null`（调用方保留 `root`）。
     */
    fun findTightestEditableDescendant(
        root: AccessibilityNodeInfo,
        eventTextHint: String = "",
        isPassword: Boolean = false,
        maxDepth: Int = SOURCE_BFS_MAX_DEPTH,
        maxNodes: Int = SOURCE_BFS_MAX_NODES,
    ): AccessibilityNodeInfo? {
        return findBestEditableInSubtree(
            root = root,
            includeRoot = false,
            eventTextHint = eventTextHint,
            isPassword = isPassword,
            maxDepth = maxDepth,
            maxNodes = maxNodes,
        )
    }

    fun computeImeTopPx(): Int {
        val rawWindows = runCatching { service.windows }.getOrNull().orEmpty()
        if (rawWindows.isEmpty()) return 0
        return computeImeTopPxFromRawWindows(rawWindows)
    }

    private fun computeImeTopPxFromRawWindows(rawWindows: List<AccessibilityWindowInfo>): Int {
        if (rawWindows.isEmpty()) return 0
        val rect = Rect()
        var bestTop = Int.MAX_VALUE
        for (win in rawWindows) {
            if (win.type != AccessibilityWindowInfo.TYPE_INPUT_METHOD) continue
            win.getBoundsInScreen(rect)
            if (!rect.isEmpty &&
                rect.height() > FullscreenDetector.MIN_IME_HEIGHT_PX &&
                rect.top > 0 &&
                rect.top < bestTop
            ) {
                bestTop = rect.top
            }
        }
        return if (bestTop == Int.MAX_VALUE) 0 else bestTop
    }

    private fun resolveNodeInternal(
        source: AccessibilityNodeInfo?,
        rawWindows: List<AccessibilityWindowInfo>,
        eventPkg: String,
        eventWindowId: Int,
        eventTextHint: String,
        isPassword: Boolean,
    ): AccessibilityNodeInfo? {
        val rect = Rect()

        // 1. 优先检查 event.source 及其子树下钻
        if (source != null) {
            val descendant = findTightestEditableDescendant(
                root = source,
                eventTextHint = eventTextHint,
                isPassword = isPassword,
                maxDepth = SOURCE_BFS_MAX_DEPTH,
                maxNodes = SOURCE_BFS_MAX_NODES,
            )
            if (descendant != null) {
                source.getBoundsInScreen(rect)
                val sourceArea = if (!rect.isEmpty) rect.width().toLong() * rect.height().toLong() else Long.MAX_VALUE
                val descRect = Rect().also { descendant.getBoundsInScreen(it) }
                val descArea = if (!descRect.isEmpty) descRect.width().toLong() * descRect.height().toLong() else Long.MAX_VALUE
                val preferDescendant = !isEditableNode(source) ||
                    descArea < (sourceArea * 0.95).toLong() ||
                    (!source.isFocused && descendant.isFocused)
                if (preferDescendant) {
                    return descendant
                }
                recycleIfLegacy(descendant)
            }

            if (isEditableNode(source)) {
                source.getBoundsInScreen(rect)
                if (!rect.isEmpty) {
                    return source
                }
            }
        }

        // 2. 查询 source.findFocus(FOCUS_INPUT)
        val sourceFocus = source?.let {
            runCatching { it.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) }.getOrNull()
        }
        if (sourceFocus != null) {
            val resolvedFocus = unwrapFocusedEditable(sourceFocus, eventTextHint, isPassword)
            if (resolvedFocus != null) {
                if (resolvedFocus !== sourceFocus) recycleIfLegacy(sourceFocus)
                return resolvedFocus
            }
            recycleIfLegacy(sourceFocus)
        }

        // 3. 查询 rootInActiveWindow.findFocus(FOCUS_INPUT)
        val activeRoot = runCatching { service.rootInActiveWindow }.getOrNull()
        if (activeRoot != null) {
            try {
                val rootFocus = runCatching { activeRoot.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) }.getOrNull()
                if (rootFocus != null) {
                    val resolvedFocus = unwrapFocusedEditable(rootFocus, eventTextHint, isPassword)
                    if (resolvedFocus != null) {
                        if (resolvedFocus !== rootFocus) recycleIfLegacy(rootFocus)
                        return resolvedFocus
                    }
                    recycleIfLegacy(rootFocus)
                }
            } finally {
                recycleIfLegacy(activeRoot)
            }
        }

        // 4. 按活跃优先级扫描 TYPE_APPLICATION 窗口（兼容抖音评论半屏 Dialog 等独立窗口）
        val orderedAppWindows = rawWindows
            .filter { it.type == AccessibilityWindowInfo.TYPE_APPLICATION }
            .sortedWith(
                compareByDescending<AccessibilityWindowInfo> { it.id == eventWindowId }
                    .thenByDescending { it.isActive || it.isFocused }
                    .thenByDescending { win ->
                        if (eventPkg.isNotEmpty()) {
                            runCatching { win.root?.packageName?.toString() == eventPkg }.getOrDefault(false)
                        } else {
                            false
                        }
                    },
            )

        for (win in orderedAppWindows) {
            val winRoot = runCatching { win.root }.getOrNull() ?: continue
            var keepWinRoot = false
            try {
                val winFocus = runCatching { winRoot.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) }.getOrNull()
                if (winFocus != null) {
                    val resolvedFocus = unwrapFocusedEditable(winFocus, eventTextHint, isPassword)
                    if (resolvedFocus != null) {
                        if (resolvedFocus !== winFocus) recycleIfLegacy(winFocus)
                        keepWinRoot = (resolvedFocus === winRoot)
                        return resolvedFocus
                    }
                    recycleIfLegacy(winFocus)
                }

                val scanned = findBestEditableInSubtree(
                    root = winRoot,
                    includeRoot = true,
                    eventTextHint = eventTextHint,
                    isPassword = isPassword,
                    maxDepth = WINDOW_BFS_MAX_DEPTH,
                    maxNodes = WINDOW_BFS_MAX_NODES,
                )
                if (scanned != null) {
                    keepWinRoot = (scanned === winRoot)
                    return scanned
                }
            } finally {
                if (!keepWinRoot) {
                    recycleIfLegacy(winRoot)
                }
            }
        }

        // 5. 若仍未找到标准可编辑子节点，但原 source 拥有有效矩形（例如无语义子树的自定义渲染 View），保留 source
        if (source != null) {
            source.getBoundsInScreen(rect)
            if (!rect.isEmpty) {
                return source
            }
        }
        return null
    }

    private fun unwrapFocusedEditable(
        focusedNode: AccessibilityNodeInfo,
        eventTextHint: String,
        isPassword: Boolean,
    ): AccessibilityNodeInfo? {
        val tighter = findTightestEditableDescendant(
            root = focusedNode,
            eventTextHint = eventTextHint,
            isPassword = isPassword,
            maxDepth = SOURCE_BFS_MAX_DEPTH,
            maxNodes = SOURCE_BFS_MAX_NODES,
        )
        if (tighter != null) {
            return tighter
        }
        val rect = Rect()
        focusedNode.getBoundsInScreen(rect)
        if (!rect.isEmpty && isEditableNode(focusedNode)) {
            return focusedNode
        }
        return null
    }

    private fun findBestEditableInSubtree(
        root: AccessibilityNodeInfo,
        includeRoot: Boolean,
        eventTextHint: String,
        isPassword: Boolean,
        maxDepth: Int,
        maxNodes: Int,
    ): AccessibilityNodeInfo? {
        data class QueueItem(val node: AccessibilityNodeInfo, val depth: Int, val ownedByBfs: Boolean)
        data class TrackedCandidate(val info: EditableCandidateInfo, val node: AccessibilityNodeInfo, val ownedByBfs: Boolean)

        val queue = ArrayDeque<QueueItem>()
        val ownedToCleanup = ArrayList<AccessibilityNodeInfo>()
        val candidates = ArrayList<TrackedCandidate>()
        val rect = Rect()

        queue.addLast(QueueItem(root, 0, ownedByBfs = false))
        var visited = 0
        var nextId = 1

        try {
            while (queue.isNotEmpty() && visited < maxNodes) {
                val item = queue.removeFirst()
                val node = item.node
                val depth = item.depth
                visited++

                if (includeRoot || depth > 0) {
                    val editable = node.isEditable
                    val hasSetText = hasSetTextAction(node)
                    val looksLikeEditable = looksEditableClassName(node.className?.toString())
                    if (editable || hasSetText || looksLikeEditable) {
                        node.getBoundsInScreen(rect)
                        if (!rect.isEmpty && rect.width() >= 4 && rect.height() >= 4) {
                            val matchesText = if (
                                !isPassword &&
                                !LetterDanceAccessibilityService.isPasswordField(null, node) &&
                                eventTextHint.isNotEmpty()
                            ) {
                                val nodeTxt = runCatching { node.text?.toString() }.getOrNull().orEmpty().trim()
                                nodeTxt.isNotEmpty() && (
                                    nodeTxt == eventTextHint ||
                                        nodeTxt.contains(eventTextHint) ||
                                        eventTextHint.contains(nodeTxt)
                                    )
                            } else {
                                false
                            }
                            candidates.add(
                                TrackedCandidate(
                                    info = EditableCandidateInfo(
                                        id = nextId++,
                                        isEditable = editable,
                                        isFocused = node.isFocused,
                                        hasSetTextAction = hasSetText,
                                        looksEditableClass = looksLikeEditable,
                                        matchesEventText = matchesText,
                                        left = rect.left,
                                        top = rect.top,
                                        right = rect.right,
                                        bottom = rect.bottom,
                                        depth = depth,
                                    ),
                                    node = node,
                                    ownedByBfs = item.ownedByBfs,
                                ),
                            )
                        }
                    }
                }

                if (depth < maxDepth && visited < maxNodes) {
                    val childCount = runCatching { node.childCount }.getOrDefault(0)
                    for (i in 0 until childCount) {
                        if (visited + queue.size >= maxNodes) break
                        val child = runCatching { node.getChild(i) }.getOrNull() ?: continue
                        ownedToCleanup.add(child)
                        queue.addLast(QueueItem(child, depth + 1, ownedByBfs = true))
                    }
                }
            }

            val bestInfo = selectBestCandidate(candidates.map { it.info }) ?: return null
            val winner = candidates.firstOrNull { it.info.id == bestInfo.id }?.node ?: return null
            for (owned in ownedToCleanup) {
                if (owned !== winner) {
                    recycleIfLegacy(owned)
                }
            }
            return winner
        } catch (t: Throwable) {
            for (owned in ownedToCleanup) {
                recycleIfLegacy(owned)
            }
            throw t
        }
    }

    private fun readAncestorWebOrFrameworkClass(node: AccessibilityNodeInfo): String? {
        var current: AccessibilityNodeInfo? = runCatching { node.parent }.getOrNull() ?: return null
        var depth = 0
        try {
            while (current != null && depth < 3) {
                val cls = current.className?.toString().orEmpty()
                if (cls.contains("WebView", ignoreCase = true) ||
                    cls.contains("tbs", ignoreCase = true) ||
                    cls.contains("smtt", ignoreCase = true) ||
                    cls.contains("xweb", ignoreCase = true) ||
                    cls.contains("Flutter", ignoreCase = true) ||
                    cls.contains("Lynx", ignoreCase = true) ||
                    cls.contains("Compose", ignoreCase = true)
                ) {
                    return cls
                }
                val next = runCatching { current.parent }.getOrNull()
                recycleIfLegacy(current)
                current = next
                depth++
            }
        } finally {
            recycleIfLegacy(current)
        }
        return null
    }

    private fun readNodeWindowHeight(node: AccessibilityNodeInfo): Int {
        val win = runCatching { node.window }.getOrNull() ?: return 0
        val rect = Rect()
        win.getBoundsInScreen(rect)
        return rect.height().coerceAtLeast(0)
    }

    private fun queryDisplaySize(): Pair<Int, Int> {
        val wm = service.getSystemService(WindowManager::class.java) ?: return 0 to 0
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.maximumWindowMetrics.bounds
            bounds.width() to bounds.height()
        } else {
            @Suppress("DEPRECATION")
            val point = Point()
            @Suppress("DEPRECATION")
            wm.defaultDisplay?.getRealSize(point)
            point.x to point.y
        }
    }

    private fun isEditableNode(node: AccessibilityNodeInfo): Boolean {
        return node.isEditable ||
            hasSetTextAction(node) ||
            looksEditableClassName(node.className?.toString())
    }

    private fun hasSetTextAction(node: AccessibilityNodeInfo): Boolean {
        return runCatching {
            node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_SET_TEXT }
        }.getOrDefault(false)
    }

    private fun looksEditableClassName(className: String?): Boolean {
        if (className.isNullOrEmpty()) return false
        return className.contains("EditText", ignoreCase = true) ||
            className.contains("TextInputEditText", ignoreCase = true) ||
            className.contains("AutoCompleteTextView", ignoreCase = true)
    }

    @Suppress("DEPRECATION")
    private fun recycleIfLegacy(node: AccessibilityNodeInfo?) {
        if (node != null && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            runCatching { node.recycle() }
        }
    }

    companion object {
        const val SOURCE_BFS_MAX_DEPTH = 8
        const val SOURCE_BFS_MAX_NODES = 80
        const val WINDOW_BFS_MAX_DEPTH = 12
        const val WINDOW_BFS_MAX_NODES = 120

        /**
         * 从窗口快照列表计算当前可见软键盘的顶部 Y 坐标（px）；若无可见 IME 则返回 0。
         */
        fun computeImeTopPxFromWindows(windows: List<WindowSnapshot>): Int {
            var bestTop = Int.MAX_VALUE
            for (win in windows) {
                if (win.type == AccessibilityWindowInfo.TYPE_INPUT_METHOD &&
                    !win.isEmpty &&
                    win.height > FullscreenDetector.MIN_IME_HEIGHT_PX &&
                    win.top > 0
                ) {
                    if (win.top < bestTop) {
                        bestTop = win.top
                    }
                }
            }
            return if (bestTop == Int.MAX_VALUE) 0 else bestTop
        }

        /**
         * 将高容器矩形底边夹紧到软键盘上方 `imeTopPx`，防止 `adjustPan`/`adjustNothing`/Flutter
         * 场景下粒子落到键盘遮挡区之后。
         */
        fun clampBoundsAboveIme(
            left: Int,
            top: Int,
            right: Int,
            bottom: Int,
            imeTopPx: Int,
            minVisibleHeightPx: Int = 24,
        ): GlyphRect {
            val safeRight = maxOf(right, left + 1)
            val safeBottom = if (imeTopPx > 0 && bottom > imeTopPx && top < imeTopPx - minVisibleHeightPx) {
                imeTopPx
            } else {
                maxOf(bottom, top + 1)
            }
            return GlyphRect(
                left = left.toFloat(),
                top = top.toFloat(),
                right = safeRight.toFloat(),
                bottom = safeBottom.toFloat(),
            )
        }

        /**
         * 纯 Kotlin 最优紧凑输入节点挑选器：
         * `isEditable && isFocused` 优先，其次 `isEditable` / 文本匹配，同档位下面积最小（最紧凑）者胜出。
         */
        internal fun selectBestCandidate(candidates: List<EditableCandidateInfo>): EditableCandidateInfo? {
            if (candidates.isEmpty()) return null
            return candidates
                .asSequence()
                .filter { it.isValidBounds }
                .sortedWith(
                    compareByDescending<EditableCandidateInfo> { candidateRank(it) }
                        .thenByDescending { it.matchesEventText }
                        .thenBy { it.area }
                        .thenByDescending { it.depth },
                )
                .firstOrNull()
        }

        private fun candidateRank(c: EditableCandidateInfo): Int = when {
            c.isEditable && c.isFocused -> 4
            c.isEditable -> 3
            (c.hasSetTextAction || c.looksEditableClass) && c.isFocused -> 2
            c.hasSetTextAction || c.looksEditableClass -> 1
            else -> 0
        }
    }
}
