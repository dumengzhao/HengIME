package im.heng.ime.ime

import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.inputmethodservice.InputMethodService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.ExtractedTextRequest
import android.view.inputmethod.InputMethodSubtype
import java.text.BreakIterator
import java.util.concurrent.Executors
import im.heng.ime.MainActivity
import im.heng.ime.engine.CandidateState
import im.heng.ime.engine.CloudClipboardItem
import im.heng.ime.engine.DisplayClipboardItem
import im.heng.ime.engine.HengEngine
import im.heng.ime.engine.HengFeatures
import im.heng.ime.engine.HengOptions
import im.heng.ime.engine.Keysym
import im.heng.ime.engine.PersonalBook
import im.heng.ime.engine.PersonalInfoStore
import im.heng.ime.engine.PersonalMatch

class HengImeService : InputMethodService(), KeyboardListener {

    private var sessionId: Long = 0L
    private var rootView: HengKeyboardRootView? = null
    private val mainHandler = Handler(Looper.getMainLooper())

    private var shiftState: ShiftState = ShiftState.OFF
    private var lastShiftTapMs: Long = 0L
    private var asciiMode: Boolean = false
    private var tradMode: Boolean = false
    private var schemaId: String = "rime_ice"
    private var schemaName: String = "26键全拼（雾凇）"
    private var currentImeAction: Int = EditorInfo.IME_ACTION_NONE
    private var isComposing: Boolean = false
    private var allowPersonalInfo: Boolean = true
    private var activePersonalMatches: List<PersonalMatch> = emptyList()
    private var activePersonalQuery: String = ""
    private var activePersonalIsDirect: Boolean = false
    private var activeOrdinaryIndices: List<Int> = emptyList()
    private val directPersonalBuf = StringBuilder()

    private val recentClips = ArrayDeque<String>()
    private val clipExecutor = Executors.newSingleThreadExecutor()
    @Volatile
    private var cloudClips: List<CloudClipboardItem> = emptyList()
    @Volatile
    private var lastPushedClipText: String? = null
    private var pullPending = false
    @Volatile private var polling = false
    private var nextRefresh = 0L
    private val pollClipboard = object : Runnable {
        override fun run() {
            if (!polling) return
            // 只检查本地变更标记。请求进行中保留标记，避免漏掉后到的内容。
            if (!pullPending && (HengEngine.takeClipboardChange() || SystemClock.uptimeMillis() >= nextRefresh)) {
                refreshCloudClipboardAsync()
            }
            mainHandler.postDelayed(this, 500L)
        }
    }

    private fun startPolling() {
        if (polling) return
        polling = true
        nextRefresh = 0L
        HengEngine.watchClipboard(true)
        pollClipboard.run()
    }

    private fun stopPolling() {
        if (!polling) return
        polling = false
        HengEngine.watchClipboard(false)
        mainHandler.removeCallbacks(pollClipboard)
    }

    override fun onWindowHidden() {
        stopPolling()
        super.onWindowHidden()
    }

    private var dismissedRemoteClipId: Long = -1L
    private var clipboardManager: ClipboardManager? = null
    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        captureCurrentClipboard(pushToCloud = true)
    }
    private val schemaChangeListener: (String) -> Unit = { newSchemaId ->
        mainHandler.post {
            onExternalSchemaChanged(newSchemaId)
        }
    }
    private val settingsChangeListener: (String) -> Unit = { key ->
        mainHandler.post {
            onExternalSettingChanged(key)
        }
    }

    private val isT9Schema: Boolean get() = schemaId == "t9"

    override fun onCreate() {
        super.onCreate()
        if (HengEngine.ensureInitialized(this)) {
            sessionId = HengEngine.startSession(packageName)
            refreshEngineFlags()
        }
        HengEngine.addSchemaChangeListener(schemaChangeListener)
        HengEngine.addSettingsChangeListener(settingsChangeListener)
        clipboardManager = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        runCatching {
            clipboardManager?.addPrimaryClipChangedListener(clipListener)
            captureCurrentClipboard()
        }
    }

    override fun onCreateInputView(): View {
        val view = HengKeyboardRootView(this, this)
        view.hapticEnabled = HengEngine.isHapticEnabled(this)
        rootView = view
        syncToolbarUi()
        view.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        return view
    }

    override fun onStartInputView(info: EditorInfo?, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        if (sessionId == 0L && HengEngine.ensureInitialized(this)) {
            sessionId = HengEngine.startSession(info?.packageName ?: packageName)
        }
        if (sessionId != 0L) {
            HengEngine.redeploy()
            HengEngine.setSessionOwner(sessionId, info?.packageName ?: packageName)
            HengEngine.clear(sessionId)
            refreshEngineFlags()
        }
        currentImeAction = (info?.imeOptions ?: 0) and EditorInfo.IME_MASK_ACTION
        allowPersonalInfo = !isPasswordEditor(info)
        shiftState = ShiftState.OFF
        isComposing = false
        resetPersonalState()
        captureCurrentClipboard(pushToCloud = true)
        rootView?.apply {
            hapticEnabled = HengEngine.isHapticEnabled(this@HengImeService)
            setShiftState(ShiftState.OFF)
            updateCandidates(CandidateState())
        }
        syncToolbarUi()
        rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        startPolling()
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        stopPolling()
        super.onFinishInputView(finishingInput)
        if (sessionId != 0L) {
            HengEngine.clear(sessionId)
            HengEngine.flushUserData()
        }
        isComposing = false
        resetPersonalState()
        rootView?.updateCandidates(CandidateState())
    }

    override fun onWindowShown() {
        super.onWindowShown()
        startPolling()
        rootView?.hapticEnabled = HengEngine.isHapticEnabled(this)
        if (sessionId != 0L) {
            val prevSchema = schemaId
            refreshEngineFlags()
            syncToolbarUi()
            if (prevSchema != schemaId) {
                rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
            }
        }
    }

    override fun onCurrentInputMethodSubtypeChanged(newSubtype: InputMethodSubtype?) {
        super.onCurrentInputMethodSubtypeChanged(newSubtype)
        val tag = newSubtype?.languageTag?.takeIf { it.isNotEmpty() } ?: return
        val wantAscii = tag.startsWith("en", ignoreCase = true)
        if (asciiMode != wantAscii) {
            commitPendingIfAny()
            asciiMode = wantAscii
            if (sessionId != 0L) {
                HengEngine.setOption(sessionId, HengOptions.ASCII_MODE, asciiMode)
            }
            syncToolbarUi()
            rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        }
    }

    override fun onDestroy() {
        HengEngine.removeSchemaChangeListener(schemaChangeListener)
        HengEngine.removeSettingsChangeListener(settingsChangeListener)
        runCatching { clipboardManager?.removePrimaryClipChangedListener(clipListener) }
        stopPolling()
        clipExecutor.shutdownNow()
        if (sessionId != 0L) {
            HengEngine.endSession(sessionId)
            sessionId = 0L
        }
        HengEngine.flushUserData()
        super.onDestroy()
    }

    override fun onKey(spec: KeySpec) {
        when (spec.action) {
            KeyAction.CHAR -> handleCharKey(spec.charValue)
            KeyAction.T9_DIGIT -> handleT9Digit(spec.charValue)
            KeyAction.T9_SPLIT -> handleT9Split()
            KeyAction.CLEAR_INPUT -> handleClearInput()
            KeyAction.DIRECT_TEXT -> onDirectCommit(spec.directText)
            KeyAction.SHIFT -> handleShiftKey()
            KeyAction.BACKSPACE -> handleBackspace()
            KeyAction.MODE_NUMPAD -> rootView?.setMode(KeyboardMode.NUMPAD)
            KeyAction.MODE_SYMBOLS -> rootView?.setMode(KeyboardMode.SYMBOLS)
            KeyAction.MODE_EMOJI -> rootView?.setMode(KeyboardMode.EMOJI)
            KeyAction.MODE_MAIN -> rootView?.setMode(
                if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA
            )
            KeyAction.TOGGLE_LANG -> onToggleLang()
            KeyAction.SPACE -> handleSpace()
            KeyAction.RETURN -> handleReturn()
        }
    }

    override fun onDirectCommit(text: String) {
        val ic = currentInputConnection ?: return
        val wasComposing = isComposing
        if (wasComposing) {
            commitPendingIfAny()
        } else if (sessionId != 0L && !activePersonalIsDirect) {
            HengEngine.clear(sessionId)
            rootView?.updateCandidates(CandidateState())
        }
        ic.commitText(text, 1)
        if (!wasComposing && text.length == 1 && PersonalBook.isTokenChar(text[0])) {
            onDirectTokenCommitted(text[0])
        } else {
            resetPersonalState()
        }
    }

    override fun onCandidateSelected(index: Int) {
        if (index in activePersonalMatches.indices) {
            commitPersonalMatch(activePersonalMatches[index])
            return
        }
        if (sessionId == 0L) return
        val engineIndex = if (activePersonalMatches.isNotEmpty()) {
            activeOrdinaryIndices.getOrNull(index - activePersonalMatches.size) ?: return
        } else {
            index
        }
        resetPersonalState()
        val commit = HengEngine.selectCandidateGlobal(sessionId, engineIndex)
        if (!commit.isNullOrEmpty()) {
            currentInputConnection?.commitText(commit, 1)
        }
        refreshComposition()
    }

    override fun onPinT9Syllable(syllable: String) {
        if (sessionId == 0L) return
        if (HengEngine.pinT9Syllable(sessionId, syllable)) {
            refreshComposition()
        }
    }

    override fun onMoveCursor(delta: Int): Boolean {
        if (isComposing || delta == 0) return false
        val ic = currentInputConnection ?: return false
        handleClearInput()
        val clampedSteps = delta.coerceIn(-12, 12)

        // Path 1: Focus-safe grapheme-aware setSelection via ExtractedText
        val extracted = runCatching { ic.getExtractedText(ExtractedTextRequest(), 0) }.getOrNull()
        val extractedText = extracted?.text?.toString()
        val startOffset = extracted?.startOffset ?: 0
        val extractedLooksValid = extracted != null &&
            extractedText != null &&
            startOffset >= 0 &&
            extracted.selectionStart >= startOffset &&
            extracted.selectionEnd >= startOffset &&
            extracted.selectionStart <= startOffset + extractedText.length &&
            extracted.selectionEnd <= startOffset + extractedText.length &&
            (extractedText.isNotEmpty() ||
                (ic.getTextBeforeCursor(1, 0).isNullOrEmpty() && ic.getTextAfterCursor(1, 0).isNullOrEmpty()))

        if (extractedLooksValid) {
            val selStart = extracted.selectionStart - startOffset
            val selEnd = extracted.selectionEnd - startOffset
            val newLocal = computeCursorTargetOffset(extractedText, selStart, selEnd, clampedSteps)
            val targetAbs = startOffset + newLocal
            if (selStart == selEnd && targetAbs == extracted.selectionStart) {
                return false
            }
            if (ic.setSelection(targetAbs, targetAbs)) {
                return true
            }
        }

        // Path 2: Fallback DPAD key events for WebViews / custom editors, with boundary guards
        val keyCode = if (clampedSteps < 0) KeyEvent.KEYCODE_DPAD_LEFT else KeyEvent.KEYCODE_DPAD_RIGHT
        var moved = false
        repeat(kotlin.math.abs(clampedSteps)) {
            if (clampedSteps < 0) {
                val before = ic.getTextBeforeCursor(1, 0)
                if (before != null && before.isEmpty()) return moved
            } else {
                val after = ic.getTextAfterCursor(1, 0)
                if (after != null && after.isEmpty()) return moved
            }
            sendDownUpKeyEvents(keyCode)
            moved = true
        }
        return moved
    }

    private fun onExternalSettingChanged(key: String) {
        when {
            key == HengEngine.EVENT_OPTION_PREFIX + HengOptions.TRADITIONALIZATION -> {
                if (sessionId != 0L) {
                    val latest = HengEngine.syncAndGetOption(sessionId, HengOptions.TRADITIONALIZATION)
                    if (tradMode != latest) {
                        tradMode = latest
                        syncToolbarUi()
                        if (isComposing) refreshComposition()
                    }
                }
            }
            key == HengEngine.EVENT_HAPTIC -> {
                val enabled = HengEngine.isHapticEnabled(this)
                rootView?.hapticEnabled = enabled
                syncToolbarUi()
            }
            key.startsWith(HengEngine.EVENT_FEATURE_PREFIX) || key == HengEngine.EVENT_SYNC -> {
                syncToolbarUi()
            }
        }
    }

    private fun onExternalSchemaChanged(newSchemaId: String) {
        val curMode = rootView?.getMode()
        val wantMode = if (newSchemaId == "t9" && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA
        if (schemaId == newSchemaId && curMode == wantMode) {
            return
        }
        if (sessionId != 0L) {
            HengEngine.clear(sessionId)
            refreshEngineFlags()
        } else {
            schemaId = newSchemaId
        }
        isComposing = false
        rootView?.updateCandidates(CandidateState())
        syncToolbarUi()
        if (curMode == KeyboardMode.ALPHA || curMode == KeyboardMode.T9 || curMode == KeyboardMode.KEYBOARD_PICKER) {
            rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        }
    }

    override fun onSelectSchema(targetSchema: String) {
        commitPendingIfAny()
        if (targetSchema != "t9") {
            HengEngine.setLast26KeySchema(this, targetSchema)
        }
        if (sessionId != 0L) {
            HengEngine.selectSchema(0L, targetSchema)
            HengEngine.selectSchema(sessionId, targetSchema)
            if (asciiMode) {
                asciiMode = false
                HengEngine.setOption(sessionId, HengOptions.ASCII_MODE, false)
            }
            refreshEngineFlags()
        } else {
            schemaId = targetSchema
            asciiMode = false
        }
        rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        syncToolbarUi()
    }

    override fun onToggleT9Layout() {
        val targetSchema = if (isT9Schema) {
            HengEngine.getLast26KeySchema(this)
        } else {
            HengEngine.setLast26KeySchema(this, schemaId)
            "t9"
        }
        onSelectSchema(targetSchema)
        rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
    }

    override fun onToggleLang() {
        commitPendingIfAny()
        asciiMode = !asciiMode
        if (sessionId != 0L) {
            HengEngine.setOption(sessionId, HengOptions.ASCII_MODE, asciiMode)
        }
        syncToolbarUi()
        val cur = rootView?.getMode()
        if (cur == KeyboardMode.ALPHA || cur == KeyboardMode.T9) {
            rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        }
    }

    override fun onToggleTrad() {
        tradMode = !tradMode
        if (sessionId != 0L) {
            HengEngine.setOption(sessionId, HengOptions.TRADITIONALIZATION, tradMode)
        }
        syncToolbarUi()
        refreshComposition()
    }

    override fun onToggleTypoCorrection() {
        val cur = HengEngine.getFeature(HengFeatures.TYPO_CORRECTION)
        HengEngine.setFeature(HengFeatures.TYPO_CORRECTION, !cur)
        syncToolbarUi()
    }

    override fun onToggleEnglishPriority() {
        val cur = HengEngine.getFeature(HengFeatures.ENGLISH_PRIORITY)
        HengEngine.setFeature(HengFeatures.ENGLISH_PRIORITY, !cur)
        syncToolbarUi()
    }

    override fun onToggleEmojiCandidates() {
        val cur = HengEngine.getFeature(HengFeatures.EMOJI_CANDIDATES)
        HengEngine.setFeature(HengFeatures.EMOJI_CANDIDATES, !cur)
        syncToolbarUi()
    }

    override fun onToggleHaptic() {
        val next = !HengEngine.isHapticEnabled(this)
        HengEngine.setHapticEnabled(this, next)
        rootView?.hapticEnabled = next
        syncToolbarUi()
    }

    override fun onCycleKeyboardHeight(): Int {
        val next = (HengEngine.getKeyboardHeightLevel(this) + 1) % 3
        HengEngine.setKeyboardHeightLevel(this, next)
        syncToolbarUi()
        return next
    }

    override fun onTriggerSync(): String {
        val cfg = HengEngine.syncConfig()
        if (!cfg.configured) {
            onOpenSettings()
            return "前往配置"
        }
        return if (HengEngine.syncNow()) "已触发同步" else "同步未就绪"
    }

    override fun onUpdateToolbarItems(items: List<String>) {
        HengEngine.setToolbarItems(this, items)
        syncToolbarUi()
    }

    override fun onRequestClipboardItems(): List<DisplayClipboardItem> {
        captureCurrentClipboard(pushToCloud = false)
        return buildMergedClipboardItems()
    }

    override fun onRefreshCloudClipboard() {
        refreshCloudClipboardAsync()
    }

    override fun onTogglePinCloudClip(cloudId: Long, pinned: Boolean) {
        clipExecutor.execute {
            if (HengEngine.clipboardPin(cloudId, pinned)) {
                refreshCloudClipboardSync()
            }
        }
    }

    override fun onDeleteCloudClip(cloudId: Long) {
        clipExecutor.execute {
            if (HengEngine.clipboardDelete(cloudId)) {
                refreshCloudClipboardSync()
            }
        }
    }

    override fun onAcceptPasteSuggestion(item: DisplayClipboardItem) {
        if (item.cloudId != null) {
            dismissedRemoteClipId = item.cloudId
        }
        rootView?.setPendingPasteSuggestion(null)
        if (item.text.isNotEmpty()) {
            onDirectCommit(item.text)
        }
    }

    override fun onDismissPasteSuggestion(item: DisplayClipboardItem) {
        if (item.cloudId != null) {
            dismissedRemoteClipId = item.cloudId
        }
        rootView?.setPendingPasteSuggestion(null)
    }

    override fun onRequestQuickPhrases(): List<String> =
        HengEngine.getQuickPhrases(this)

    override fun onAddQuickPhraseFromClipboard(): List<String> {
        captureCurrentClipboard(pushToCloud = false)
        val latest = buildMergedClipboardItems().firstOrNull { it.decryptOk && it.text.isNotEmpty() }?.text
            ?: return HengEngine.getQuickPhrases(this)
        return HengEngine.addQuickPhrase(this, latest)
    }

    override fun onRemoveQuickPhrase(phrase: String): List<String> =
        HengEngine.removeQuickPhrase(this, phrase)

    override fun onRequestRecentEmojis(): List<String> =
        HengEngine.getRecentEmojis(this)

    override fun onRecordRecentEmoji(emoji: String) {
        HengEngine.recordRecentEmoji(this, emoji)
    }

    override fun onClearRecentEmojis() {
        HengEngine.clearRecentEmojis(this)
    }

    override fun onOpenSettings() {
        val intent = Intent(this, MainActivity::class.java).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        startActivity(intent)
    }

    override fun onHideKeyboard() {
        requestHideSelf(0)
    }

    private fun captureCurrentClipboard(pushToCloud: Boolean = false) {
        val cm = clipboardManager ?: return
        val clip = runCatching { cm.primaryClip }.getOrNull() ?: return
        if (clip.itemCount <= 0) return

        // Android 13+ 敏感剪贴板保护（如密码管理器 / 敏感验证码）：绝不上传云端
        val isSensitive = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            clip.description?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true
        } else {
            false
        }
        if (isSensitive) return

        val text = runCatching { clip.getItemAt(0).coerceToText(this)?.toString() }.getOrNull()
        if (!text.isNullOrBlank()) {
            recentClips.remove(text)
            recentClips.addFirst(text)
            while (recentClips.size > 15) recentClips.removeLast()

            if (pushToCloud && text != lastPushedClipText && text.length <= 65536) {
                lastPushedClipText = text
                clipExecutor.execute {
                    val cfg = HengEngine.clipboardConfig()
                    if (cfg.enabled && cfg.hasPassphrase && cfg.syncReady) {
                        HengEngine.clipboardPush(text)
                    }
                }
            }
        }
    }

    private fun refreshCloudClipboardAsync() {
        if (pullPending || clipExecutor.isShutdown) return
        pullPending = true
        nextRefresh = SystemClock.uptimeMillis() + 15_000L
        clipExecutor.execute {
            try {
                if (polling) refreshCloudClipboardSync()
            } finally {
                mainHandler.post { pullPending = false }
            }
        }
    }

    private fun refreshCloudClipboardSync() {
        val cfg = HengEngine.clipboardConfig()
        if (!cfg.enabled || !cfg.hasPassphrase || !cfg.syncReady) {
            val changed = cloudClips.isNotEmpty()
            cloudClips = emptyList()
            mainHandler.post {
                rootView?.setPendingPasteSuggestion(null)
                if (changed) rootView?.refreshClipboardPanelIfOpen()
            }
            return
        }
        val items = HengEngine.clipboardList(30) ?: return
        val changed = items != cloudClips
        cloudClips = items
        val nowSec = System.currentTimeMillis() / 1000L
        val freshestRemote = items
            .filter { !it.isSelf && it.decryptOk && it.text.isNotEmpty() }
            .maxByOrNull { it.createdAt }

        val suggestion = if (
            freshestRemote != null &&
            (nowSec - freshestRemote.createdAt) in -60L..180L
        ) {
            DisplayClipboardItem(
                cloudId = freshestRemote.id,
                text = freshestRemote.text,
                sourceLabel = friendlyDeviceLabel(freshestRemote.deviceName, freshestRemote.platform, isSelf = false),
                platform = freshestRemote.platform,
                createdAt = freshestRemote.createdAt,
                pinned = freshestRemote.pinned,
                decryptOk = true,
                isRemote = true
            )
        } else {
            null
        }

        mainHandler.post {
            if (!polling) return@post
            rootView?.setPendingPasteSuggestion(suggestion?.takeUnless { it.cloudId == dismissedRemoteClipId })
            if (changed) rootView?.refreshClipboardPanelIfOpen()
        }
    }

    private fun buildMergedClipboardItems(): List<DisplayClipboardItem> {
        val out = ArrayList<DisplayClipboardItem>()
        val seenTexts = HashSet<String>()
        for (c in cloudClips) {
            if (c.decryptOk && c.text.isNotEmpty()) {
                seenTexts.add(c.text)
            }
            out.add(
                DisplayClipboardItem(
                    cloudId = c.id,
                    text = c.text,
                    sourceLabel = friendlyDeviceLabel(c.deviceName, c.platform, c.isSelf),
                    platform = c.platform,
                    createdAt = c.createdAt,
                    pinned = c.pinned,
                    decryptOk = c.decryptOk,
                    isRemote = !c.isSelf
                )
            )
        }
        for (local in recentClips) {
            if (local.isNotEmpty() && seenTexts.add(local)) {
                out.add(
                    DisplayClipboardItem(
                        cloudId = null,
                        text = local,
                        sourceLabel = "本机",
                        platform = "android",
                        createdAt = 0L,
                        pinned = false,
                        decryptOk = true,
                        isRemote = false
                    )
                )
            }
        }
        return out
    }

    private fun friendlyDeviceLabel(deviceName: String, platform: String, isSelf: Boolean): String {
        if (isSelf) return "本机 · 云端"
        val clean = deviceName.trim()
        if (clean.isNotEmpty() && !clean.equals("unknown", ignoreCase = true)) {
            return clean
        }
        return when (platform.lowercase()) {
            "macos", "darwin" -> "Mac"
            "web" -> "Web 控制台"
            "windows" -> "Windows"
            "ios" -> "iPhone"
            "android" -> "其他 Android"
            "linux" -> "Linux"
            else -> "云端设备"
        }
    }

    private fun handleT9Digit(digit: Char) {
        val ic = currentInputConnection ?: return
        if (sessionId == 0L) {
            ic.commitText(digit.toString(), 1)
            return
        }
        // Self-heal if external schema switch moved the engine out of T9
        val curStatus = HengEngine.getStatus(sessionId)
        if (curStatus.schemaId != "t9") {
            refreshEngineFlags()
            syncToolbarUi()
            rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
            return
        }
        val res = HengEngine.processKey(sessionId, Keysym.fromChar(digit), 0)
        if (!res.commitText.isNullOrEmpty()) {
            ic.commitText(res.commitText, 1)
        }
        refreshComposition()
    }

    private fun handleT9Split() {
        if (sessionId == 0L || !isComposing) return
        HengEngine.processKey(sessionId, Keysym.fromChar('1'), 0)
        refreshComposition()
    }

    private fun handleClearInput() {
        resetPersonalState()
        if (sessionId == 0L) return
        HengEngine.clear(sessionId)
        isComposing = false
        rootView?.updateCandidates(CandidateState())
    }

    private fun handleCharKey(ch: Char) {
        val ic = currentInputConnection ?: return
        if (asciiMode || sessionId == 0L) {
            val out = when (shiftState) {
                ShiftState.OFF -> ch
                ShiftState.ONCE, ShiftState.CAPS_LOCK -> ch.uppercaseChar()
            }
            ic.commitText(out.toString(), 1)
            consumeSingleShift()
            if (PersonalBook.isTokenChar(out)) {
                onDirectTokenCommitted(out)
            } else {
                resetPersonalState()
            }
            return
        }

        val mask = when (shiftState) {
            ShiftState.OFF -> 0
            ShiftState.ONCE -> Keysym.SHIFT_MASK
            ShiftState.CAPS_LOCK -> Keysym.LOCK_MASK
        }
        val res = HengEngine.processKey(sessionId, Keysym.fromChar(ch), mask)
        if (!res.commitText.isNullOrEmpty()) {
            ic.commitText(res.commitText, 1)
        } else if (!res.handled) {
            ic.commitText(ch.toString(), 1)
        }
        consumeSingleShift()
        refreshComposition()
    }

    private fun handleShiftKey() {
        val now = SystemClock.uptimeMillis()
        shiftState = when (shiftState) {
            ShiftState.OFF -> ShiftState.ONCE
            ShiftState.ONCE -> if (now - lastShiftTapMs <= 350L) ShiftState.CAPS_LOCK else ShiftState.OFF
            ShiftState.CAPS_LOCK -> ShiftState.OFF
        }
        lastShiftTapMs = now
        rootView?.setShiftState(shiftState)
    }

    private fun consumeSingleShift() {
        if (shiftState == ShiftState.ONCE) {
            shiftState = ShiftState.OFF
            rootView?.setShiftState(ShiftState.OFF)
        }
    }

    private fun handleBackspace() {
        val ic = currentInputConnection ?: return
        if (isComposing && sessionId != 0L) {
            val res = HengEngine.processKey(sessionId, Keysym.BACKSPACE, 0)
            if (!res.commitText.isNullOrEmpty()) {
                ic.commitText(res.commitText, 1)
            }
            refreshComposition()
            return
        }
        val hadDirectPersonal = directPersonalBuf.isNotEmpty()
        if (!hadDirectPersonal) {
            handleClearInput()
        }
        val selected = ic.getSelectedText(0)
        if (!selected.isNullOrEmpty()) {
            ic.commitText("", 1)
            if (hadDirectPersonal) handleClearInput()
            return
        }
        val before = ic.getTextBeforeCursor(2, 0)
        if (before != null && before.length == 2 && Character.isSurrogatePair(before[0], before[1])) {
            ic.deleteSurroundingText(2, 0)
        } else {
            ic.deleteSurroundingText(1, 0)
        }
        if (hadDirectPersonal) {
            directPersonalBuf.deleteCharAt(directPersonalBuf.length - 1)
            updateDirectPersonalCandidates()
        }
    }

    private fun handleSpace() {
        val ic = currentInputConnection ?: return
        if (isComposing && sessionId != 0L) {
            if (activePersonalMatches.isNotEmpty()) {
                onCandidateSelected(0)
                return
            }
            val res = HengEngine.processKey(sessionId, Keysym.SPACE, 0)
            if (!res.commitText.isNullOrEmpty()) {
                ic.commitText(res.commitText, 1)
            }
            refreshComposition()
        } else {
            handleClearInput()
            ic.commitText(" ", 1)
        }
    }

    private fun handleReturn() {
        val ic = currentInputConnection ?: return
        if (isComposing && sessionId != 0L) {
            val res = HengEngine.processKey(sessionId, Keysym.RETURN, 0)
            if (!res.commitText.isNullOrEmpty()) {
                ic.commitText(res.commitText, 1)
            } else {
                val fallback = HengEngine.commitComposition(sessionId)
                if (!fallback.isNullOrEmpty()) ic.commitText(fallback, 1)
            }
            refreshComposition()
            return
        }
        handleClearInput()
        when (currentImeAction) {
            EditorInfo.IME_ACTION_SEARCH,
            EditorInfo.IME_ACTION_SEND,
            EditorInfo.IME_ACTION_GO,
            EditorInfo.IME_ACTION_DONE,
            EditorInfo.IME_ACTION_NEXT -> ic.performEditorAction(currentImeAction)
            else -> ic.commitText("\n", 1)
        }
    }

    private fun commitPendingIfAny() {
        if (sessionId == 0L) return
        if (isComposing) {
            val commit = HengEngine.commitComposition(sessionId)
            if (!commit.isNullOrEmpty()) currentInputConnection?.commitText(commit, 1)
        }
        handleClearInput()
    }

    private fun refreshComposition() {
        if (sessionId == 0L) return
        val state = HengEngine.getCandidates(sessionId, 60)
        isComposing = state.isComposing
        if (isComposing) {
            directPersonalBuf.setLength(0)
            if (allowPersonalInfo && !isT9Schema && state.input.isNotEmpty() && PersonalInfoStore.isActive(this)) {
                val book = PersonalInfoStore.get(this)
                val matches = book.matches(state.input)
                if (matches.isNotEmpty()) {
                    activePersonalMatches = matches
                    activePersonalQuery = state.input
                    activePersonalIsDirect = false
                    val matchedValues = matches.mapTo(HashSet()) { it.entry.value }
                    val merged = ArrayList<String>(matches.size + state.candidates.size)
                    val ordinaryMap = ArrayList<Int>(state.candidates.size)
                    for (m in matches) merged.add(m.candidateLabel(book.options.mask))
                    state.candidates.forEachIndexed { idx, cand ->
                        if (cand !in matchedValues) {
                            merged.add(cand)
                            ordinaryMap.add(idx)
                        }
                    }
                    activeOrdinaryIndices = ordinaryMap
                    rootView?.updateCandidates(state.copy(candidates = merged, highlighted = 0))
                    return
                }
            }
            activePersonalMatches = emptyList()
            activePersonalQuery = ""
            activePersonalIsDirect = false
            activeOrdinaryIndices = emptyList()
            rootView?.updateCandidates(state)
            return
        }
        if (activePersonalIsDirect && activePersonalMatches.isNotEmpty()) {
            return
        }
        activePersonalMatches = emptyList()
        activePersonalQuery = ""
        activePersonalIsDirect = false
        activeOrdinaryIndices = emptyList()
        // Keep pinyin preedit exclusively inside the keyboard candidate bar;
        // do NOT push composing pinyin into the host app's text box.
        rootView?.updateCandidates(state)
    }

    private fun isPasswordEditor(info: EditorInfo?): Boolean {
        val inputType = info?.inputType ?: return false
        val cls = inputType and InputType.TYPE_MASK_CLASS
        val variation = inputType and InputType.TYPE_MASK_VARIATION
        return when (cls) {
            InputType.TYPE_CLASS_TEXT -> variation == InputType.TYPE_TEXT_VARIATION_PASSWORD ||
                variation == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD ||
                variation == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
            InputType.TYPE_CLASS_NUMBER -> variation == InputType.TYPE_NUMBER_VARIATION_PASSWORD
            else -> false
        }
    }

    private fun resetPersonalState() {
        activePersonalMatches = emptyList()
        activePersonalQuery = ""
        activePersonalIsDirect = false
        activeOrdinaryIndices = emptyList()
        directPersonalBuf.setLength(0)
    }

    private fun onDirectTokenCommitted(ch: Char) {
        if (!allowPersonalInfo || isComposing || !PersonalInfoStore.isActive(this)) {
            resetPersonalState()
            return
        }
        val book = PersonalInfoStore.get(this)
        if (directPersonalBuf.isEmpty()) {
            val okStart = (PersonalBook.isAsciiDigit(ch) && book.options.suffix) ||
                book.canContinue(ch.toString())
            if (!okStart) return
            // 不从一串已有数字中间开始触发（如点按光标后继续输入验证码）
            val before = currentInputConnection?.getTextBeforeCursor(2, 0)?.toString()
            if (before != null && before.length >= 2) {
                val prev = before[before.length - 2]
                if (PersonalBook.isAsciiDigit(prev) || (asciiMode && PersonalBook.isAsciiAlphaNum(prev))) {
                    return
                }
            }
        }
        if (directPersonalBuf.length >= 128) {
            resetPersonalState()
            rootView?.updateCandidates(CandidateState())
            return
        }
        directPersonalBuf.append(ch)
        updateDirectPersonalCandidates()
    }

    private fun updateDirectPersonalCandidates() {
        val raw = directPersonalBuf.toString()
        if (!allowPersonalInfo || raw.isEmpty() || !PersonalInfoStore.isActive(this)) {
            val wasDirect = activePersonalIsDirect
            activePersonalMatches = emptyList()
            activePersonalQuery = ""
            activePersonalIsDirect = false
            activeOrdinaryIndices = emptyList()
            if (wasDirect) rootView?.updateCandidates(CandidateState())
            return
        }
        val book = PersonalInfoStore.get(this)
        val matches = book.matches(raw)
        if (matches.isNotEmpty()) {
            activePersonalMatches = matches
            activePersonalQuery = raw
            activePersonalIsDirect = true
            activeOrdinaryIndices = emptyList()
            rootView?.updateCandidates(
                CandidateState(candidates = matches.map { it.candidateLabel(book.options.mask) })
            )
        } else if (activePersonalIsDirect) {
            activePersonalMatches = emptyList()
            activePersonalQuery = ""
            activePersonalIsDirect = false
            activeOrdinaryIndices = emptyList()
            rootView?.updateCandidates(CandidateState())
        }
    }

    private fun commitPersonalMatch(match: PersonalMatch) {
        val ic = currentInputConnection
        val query = activePersonalQuery
        val isDirect = activePersonalIsDirect
        var committed = false
        if (ic != null) {
            if (isDirect) {
                val before = ic.getTextBeforeCursor(query.length, 0)?.toString()
                if (!match.suffix && match.entry.value.startsWith(query)) {
                    if (before == null || before == query) {
                        ic.commitText(match.entry.value.substring(query.length), 1)
                        committed = true
                    }
                } else if (before == query) {
                    ic.beginBatchEdit()
                    ic.deleteSurroundingText(query.length, 0)
                    ic.commitText(match.entry.value, 1)
                    ic.endBatchEdit()
                    committed = true
                }
            } else {
                if (sessionId != 0L) HengEngine.clear(sessionId)
                ic.commitText(match.entry.value, 1)
                committed = true
            }
        }
        resetPersonalState()
        isComposing = false
        rootView?.updateCandidates(CandidateState())
        if (committed && query.isNotEmpty()) {
            val appCtx = applicationContext
            clipExecutor.execute {
                PersonalInfoStore.recordSelected(appCtx, match, query)
            }
        }
    }

    private fun refreshEngineFlags() {
        if (sessionId == 0L) return
        val st = HengEngine.getStatus(sessionId)
        asciiMode = st.isAsciiMode
        schemaId = st.schemaId
        schemaName = st.schemaName
        if (schemaId != "t9") {
            HengEngine.setLast26KeySchema(this, schemaId)
        }
        tradMode = HengEngine.syncAndGetOption(sessionId, HengOptions.TRADITIONALIZATION)
    }

    private fun syncToolbarUi() {
        val level = HengEngine.getKeyboardHeightLevel(this)
        val snap = QuickMenuSnapshot(
            schemaId = schemaId,
            schemaName = schemaName,
            tradMode = tradMode,
            asciiMode = asciiMode,
            typoEnabled = HengEngine.getFeature(HengFeatures.TYPO_CORRECTION),
            englishPriorityEnabled = HengEngine.getFeature(HengFeatures.ENGLISH_PRIORITY),
            emojiEnabled = HengEngine.getFeature(HengFeatures.EMOJI_CANDIDATES),
            hapticEnabled = HengEngine.isHapticEnabled(this),
            heightLevel = level,
            syncConfigured = HengEngine.syncConfig().configured
        )
        rootView?.updateToolbarState(
            isT9 = isT9Schema,
            ascii = asciiMode,
            trad = tradMode,
            enterLabel = actionLabel(currentImeAction),
            enterIsAccent = isAccentAction(currentImeAction),
            toolbarItems = HengEngine.getToolbarItems(this),
            heightLevel = level,
            snapshot = snap
        )
    }

    private fun isAccentAction(action: Int): Boolean = when (action) {
        EditorInfo.IME_ACTION_SEARCH,
        EditorInfo.IME_ACTION_SEND,
        EditorInfo.IME_ACTION_GO,
        EditorInfo.IME_ACTION_DONE -> true
        else -> false
    }

    private fun actionLabel(action: Int): String = when (action) {
        EditorInfo.IME_ACTION_SEARCH -> "搜索"
        EditorInfo.IME_ACTION_SEND -> "发送"
        EditorInfo.IME_ACTION_GO -> "前往"
        EditorInfo.IME_ACTION_DONE -> "完成"
        EditorInfo.IME_ACTION_NEXT -> "下一项"
        else -> "换行"
    }
}

/**
 * Pure grapheme-aware cursor stepping helper (handles CJK, ASCII, surrogate pairs, ZWJ emoji,
 * and active text selections cleanly without splitting characters).
 */
internal fun computeCursorTargetOffset(
    text: String,
    selStart: Int,
    selEnd: Int,
    delta: Int
): Int {
    if (text.isEmpty() || delta == 0) {
        return selStart.coerceIn(0, text.length)
    }
    val lo = minOf(selStart, selEnd).coerceIn(0, text.length)
    val hi = maxOf(selStart, selEnd).coerceIn(0, text.length)
    var pos: Int
    var remaining = delta
    if (lo != hi) {
        if (delta < 0) {
            pos = lo
            remaining += 1
        } else {
            pos = hi
            remaining -= 1
        }
    } else {
        pos = lo
    }
    if (remaining == 0) return pos

    val bi = BreakIterator.getCharacterInstance()
    bi.setText(text)
    while (remaining < 0) {
        if (pos <= 0) break
        val prev = bi.preceding(pos)
        pos = if (prev == BreakIterator.DONE) 0 else prev
        remaining++
    }
    while (remaining > 0) {
        if (pos >= text.length) break
        val next = bi.following(pos)
        pos = if (next == BreakIterator.DONE) text.length else next
        remaining--
    }
    return pos
}
