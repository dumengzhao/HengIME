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

    private val recentClips = ArrayDeque<String>()
    private val clipExecutor = Executors.newSingleThreadExecutor()
    @Volatile
    private var cloudClips: List<CloudClipboardItem> = emptyList()
    @Volatile
    private var lastPushedClipText: String? = null
    @Volatile
    private var lastCloudPullMs: Long = 0L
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

    private val isT9Schema: Boolean get() = schemaId == "t9"

    override fun onCreate() {
        super.onCreate()
        if (HengEngine.ensureInitialized(this)) {
            sessionId = HengEngine.startSession(packageName)
            refreshEngineFlags()
        }
        HengEngine.addSchemaChangeListener(schemaChangeListener)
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
        shiftState = ShiftState.OFF
        isComposing = false
        captureCurrentClipboard(pushToCloud = true)
        rootView?.apply {
            hapticEnabled = HengEngine.isHapticEnabled(this@HengImeService)
            setShiftState(ShiftState.OFF)
            updateCandidates(CandidateState())
        }
        syncToolbarUi()
        rootView?.setMode(if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA)
        refreshCloudClipboardAsync(force = false)
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        super.onFinishInputView(finishingInput)
        if (sessionId != 0L) {
            HengEngine.clear(sessionId)
            HengEngine.flushUserData()
        }
        isComposing = false
        rootView?.updateCandidates(CandidateState())
    }

    override fun onWindowShown() {
        super.onWindowShown()
        if (sessionId != 0L) {
            val prevSchema = schemaId
            refreshEngineFlags()
            if (prevSchema != schemaId) {
                syncToolbarUi()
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
        runCatching { clipboardManager?.removePrimaryClipChangedListener(clipListener) }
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
        commitPendingIfAny()
        ic.commitText(text, 1)
    }

    override fun onCandidateSelected(index: Int) {
        if (sessionId == 0L) return
        val commit = HengEngine.selectCandidateGlobal(sessionId, index)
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
        if (isComposing) refreshComposition()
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
        refreshCloudClipboardAsync(force = true)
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

    private fun refreshCloudClipboardAsync(force: Boolean) {
        val nowMs = SystemClock.uptimeMillis()
        if (!force && nowMs - lastCloudPullMs < 2500L) return
        lastCloudPullMs = nowMs
        clipExecutor.execute {
            refreshCloudClipboardSync()
        }
    }

    private fun refreshCloudClipboardSync() {
        val cfg = HengEngine.clipboardConfig()
        if (!cfg.enabled || !cfg.hasPassphrase || !cfg.syncReady) {
            cloudClips = emptyList()
            mainHandler.post {
                rootView?.setPendingPasteSuggestion(null)
                rootView?.refreshClipboardPanelIfOpen()
            }
            return
        }
        val items = HengEngine.clipboardList(30)
        cloudClips = items
        val nowSec = System.currentTimeMillis() / 1000L
        val freshestRemote = items
            .filter { !it.isSelf && it.decryptOk && it.text.isNotEmpty() }
            .maxByOrNull { it.createdAt }

        val suggestion = if (
            freshestRemote != null &&
            freshestRemote.id != dismissedRemoteClipId &&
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
            rootView?.setPendingPasteSuggestion(suggestion)
            rootView?.refreshClipboardPanelIfOpen()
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
        val selected = ic.getSelectedText(0)
        if (!selected.isNullOrEmpty()) {
            ic.commitText("", 1)
            return
        }
        val before = ic.getTextBeforeCursor(2, 0)
        if (before != null && before.length == 2 && Character.isSurrogatePair(before[0], before[1])) {
            ic.deleteSurroundingText(2, 0)
        } else {
            ic.deleteSurroundingText(1, 0)
        }
    }

    private fun handleSpace() {
        val ic = currentInputConnection ?: return
        if (isComposing && sessionId != 0L) {
            val res = HengEngine.processKey(sessionId, Keysym.SPACE, 0)
            if (!res.commitText.isNullOrEmpty()) {
                ic.commitText(res.commitText, 1)
            }
            refreshComposition()
        } else {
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
        if (!isComposing || sessionId == 0L) return
        val commit = HengEngine.commitComposition(sessionId)
        if (!commit.isNullOrEmpty()) {
            currentInputConnection?.commitText(commit, 1)
        }
        HengEngine.clear(sessionId)
        isComposing = false
        rootView?.updateCandidates(CandidateState())
    }

    private fun refreshComposition() {
        if (sessionId == 0L) return
        val state = HengEngine.getCandidates(sessionId, 60)
        isComposing = state.isComposing
        // Keep pinyin preedit exclusively inside the keyboard candidate bar;
        // do NOT push composing pinyin into the host app's text box.
        rootView?.updateCandidates(state)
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
        tradMode = HengEngine.getOption(sessionId, HengOptions.TRADITIONALIZATION)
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
