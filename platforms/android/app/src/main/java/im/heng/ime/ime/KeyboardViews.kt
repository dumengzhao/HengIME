package im.heng.ime.ime

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Outline
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.LayerDrawable
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.TextUtils
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.VelocityTracker
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.ViewOutlineProvider
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.OverScroller
import android.widget.ScrollView
import android.widget.TextView
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import im.heng.ime.R
import im.heng.ime.engine.CandidateState
import im.heng.ime.engine.DisplayClipboardItem
import im.heng.ime.engine.HengEngine
import im.heng.ime.engine.SchemaItem
import kotlin.math.abs

data class QuickMenuSnapshot(
    val schemaId: String = "rime_ice",
    val schemaName: String = "雾凇拼音",
    val tradMode: Boolean = false,
    val asciiMode: Boolean = false,
    val typoEnabled: Boolean = false,
    val englishPriorityEnabled: Boolean = true,
    val emojiEnabled: Boolean = true,
    val hapticEnabled: Boolean = true,
    val heightLevel: Int = 1,
    val syncConfigured: Boolean = false
)

interface KeyboardListener {
    fun onKey(spec: KeySpec)
    fun onDirectCommit(text: String)
    fun onCandidateSelected(index: Int)
    fun onPinT9Syllable(syllable: String)
    fun onMoveCursor(delta: Int): Boolean
    fun onSelectSchema(schemaId: String)
    fun onToggleT9Layout()
    fun onToggleLang()
    fun onToggleTrad()
    fun onToggleTypoCorrection()
    fun onToggleEnglishPriority()
    fun onToggleEmojiCandidates()
    fun onToggleHaptic()
    fun onCycleKeyboardHeight(): Int
    fun onTriggerSync(): String
    fun onUpdateToolbarItems(items: List<String>)
    fun onRequestClipboardItems(): List<DisplayClipboardItem>
    fun onRefreshCloudClipboard()
    fun onTogglePinCloudClip(cloudId: Long, pinned: Boolean)
    fun onDeleteCloudClip(cloudId: Long)
    fun onAcceptPasteSuggestion(item: DisplayClipboardItem)
    fun onDismissPasteSuggestion(item: DisplayClipboardItem)
    fun onRequestQuickPhrases(): List<String>
    fun onAddQuickPhraseFromClipboard(): List<String>
    fun onRemoveQuickPhrase(phrase: String): List<String>
    fun onRequestRecentEmojis(): List<String>
    fun onRecordRecentEmoji(emoji: String)
    fun onClearRecentEmojis()
    fun onOpenSettings()
    fun onHideKeyboard()
}

/**
 * WeType (微信输入法) faithful mobile keyboard UI matching Screenshots 1–5:
 * - Seamless #E5E7EC canvas with white circular top-bar controls
 * - Screenshot 1: Exact 9-key T9 layout (4-row left punct/pinyin card, clean white 3×3 tiles,
 *   4 equal-height right action keys [⌫ / 重输 / ☺ / 换行], bottom [符号 / 123 / 空格 / 中英 / 换行])
 * - Screenshots 2 & 3: 2-page 4×2 rounded-square feature menu with ⌃ + 云同步 pill + settings slider
 * - Screenshot 4: Full Emoji panel with dense 5×8 grid + bottom bar (green ← pill, 7 category icons, ⌫)
 * - Screenshot 5: WYSIWYG 定制工具栏 editor (green ✓ + pinned circles with `-` badges + white sheet)
 * - In-keyboard Keyboard Picker, Quick Phrases, Clipboard, Categorized Symbols, and 3×4 Numpad
 */
@SuppressLint("ViewConstructor")
class HengKeyboardRootView(
    context: Context,
    private val listener: KeyboardListener
) : LinearLayout(context) {

    var hapticEnabled: Boolean = true

    private val handler = Handler(Looper.getMainLooper())
    private var backspaceRepeating = false
    private val backspaceRunnable = object : Runnable {
        override fun run() {
            if (!backspaceRepeating) return
            performKeyHaptic()
            listener.onKey(KeySpec("⌫", KeyAction.BACKSPACE, isFunction = true))
            handler.postDelayed(this, 65L)
        }
    }

    private var mode: KeyboardMode = KeyboardMode.ALPHA
    private var shiftState: ShiftState = ShiftState.OFF
    private var isT9Schema: Boolean = false
    private var asciiMode: Boolean = false
    private var tradMode: Boolean = false
    private var enterLabel: String = "换行"
    private var enterIsAccent: Boolean = false
    private var candidateState: CandidateState = CandidateState()
    private var expandedCandidates: Boolean = false
    private var menuSnapshot: QuickMenuSnapshot = QuickMenuSnapshot()
    private var toolbarItemIds: List<String> = ToolbarTool.defaultIds
    private var heightLevel: Int = 1

    private var emojiCategoryIndex: Int = 0
    private var symbolCategoryIndex: Int = 0
    private var menuPageIndex: Int = 0
    private var customizePageIndex: Int = 0
    private var syncBannerText: String = "云同步"
    private var pendingPasteSuggestion: DisplayClipboardItem? = null

    // Layout nodes
    private val preeditText: TextView
    private val contentStack: FrameLayout
    private val keyboardLayer: LinearLayout
    private val topBar: FrameLayout
    private val toolbarRow: LinearLayout
    private val candidateBar: LinearLayout
    private val candidateScroll: HorizontalScrollView
    private val candidateStrip: LinearLayout
    private val expandButton: ImageView
    private val bodySlot: FrameLayout
    private val keysContainer: CursorTrackpadContainer
    private val cursorTrackpadOverlay: FrameLayout
    private val cursorLeftArrow: TextView
    private val cursorRightArrow: TextView
    private val cursorHintLabel: TextView
    private val candidateOverlay: LinearLayout
    private val candidateExpandBody: LinearLayout
    private val panelOverlay: FrameLayout

    // Live T9 / spacebar dynamic references
    private var t9LeftCard: FrameLayout? = null
    private var t9SplitTitleView: TextView? = null
    private var spaceKeyView: View? = null

    // In-view floating key preview bubble (no PopupWindow sub-window -> zero OEM ACTION_CANCEL risk)
    private val keyPreviewOverlay: FrameLayout
    private val keyPreviewText: TextView

    private val touchSlop = ViewConfiguration.get(context).scaledTouchSlop
    private val density = resources.displayMetrics.density

    init {
        orientation = VERTICAL
        setBackgroundColor(col(R.color.kb_bg))
        // Comfortable bottom breathing space & landscape display-cutout clearance
        setPadding(0, 0, 0, dp(16))
        ViewCompat.setOnApplyWindowInsetsListener(this) { v, insets ->
            val nav = insets.getInsets(WindowInsetsCompat.Type.navigationBars())
            val cutout = insets.getInsets(WindowInsetsCompat.Type.displayCutout())
            v.setPadding(
                cutout.left,
                0,
                cutout.right,
                maxOf(dp(16), nav.bottom + dp(8))
            )
            insets
        }
        layoutParams = LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT)

        // 1. Preedit strip (shown seamlessly on #E5E7EC only while composing)
        preeditText = TextView(context).apply {
            applyImeTextStyle(12.5f, HengFonts.Weight.MEDIUM)
            setTextColor(col(R.color.kb_cand_hl_text))
            setPadding(dp(16), dp(3), dp(16), dp(1))
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.START
            setBackgroundColor(col(R.color.kb_bar_bg))
            visibility = GONE
        }
        addView(preeditText, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))

        // 2. Fixed-height content stack so switching between keyboard / menu / emoji / customize never flickers
        contentStack = FrameLayout(context).apply {
            setBackgroundColor(col(R.color.kb_bg))
        }
        addView(contentStack, LayoutParams(LayoutParams.MATCH_PARENT, totalContentHeightPx()))

        // Layer 0: Main keyboard (Top bar + Key grid / Expanded candidates)
        keyboardLayer = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }
        contentStack.addView(
            keyboardLayer,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        topBar = FrameLayout(context).apply {
            setBackgroundColor(col(R.color.kb_bar_bg))
        }
        keyboardLayer.addView(topBar, LayoutParams(LayoutParams.MATCH_PARENT, dp(52)))

        toolbarRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(6), dp(12), dp(6))
        }
        topBar.addView(
            toolbarRow,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        candidateBar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(8), dp(4), dp(8), dp(4))
            visibility = GONE
        }
        candidateScroll = HorizontalScrollView(context).apply {
            isHorizontalScrollBarEnabled = false
            overScrollMode = OVER_SCROLL_NEVER
        }
        candidateStrip = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        candidateScroll.addView(
            candidateStrip,
            FrameLayout.LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT)
        )
        candidateBar.addView(candidateScroll, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))

        expandButton = ImageView(context).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            background = makeCircleDrawable(col(R.color.kb_circle_bg), pressed = false)
            setImageDrawable(WeIconDrawable(WeIcon.CHEVRON_DOWN, col(R.color.kb_icon_tint), 2.0f, density, dp(18)))
            setPadding(dp(8), dp(8), dp(8), dp(8))
            setOnClickListener {
                performKeyHaptic()
                if (candidateState.isComposing) {
                    expandedCandidates = !expandedCandidates
                    renderCandidates()
                } else {
                    listener.onKey(KeySpec("收起联想", KeyAction.CLEAR_INPUT, isFunction = true))
                }
            }
        }
        candidateBar.addView(
            expandButton,
            LayoutParams(dp(34), dp(34)).apply { marginStart = dp(6) }
        )
        topBar.addView(
            candidateBar,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        bodySlot = FrameLayout(context).apply {
            setBackgroundColor(col(R.color.kb_bg))
        }
        keyboardLayer.addView(bodySlot, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        keysContainer = CursorTrackpadContainer(context).apply {
            orientation = VERTICAL
            setPadding(dp(6), dp(2), dp(6), dp(8))
        }
        bodySlot.addView(
            keysContainer,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        // Non-interactive cursor trackpad indicator shown while dragging horizontally across the keyboard
        cursorLeftArrow = TextView(context).apply {
            text = "◀"
            applyImeTextStyle(14f, HengFonts.Weight.BOLD)
            setTextColor(col(R.color.kb_icon_tint))
            setPadding(0, 0, dp(12), 0)
        }
        cursorHintLabel = TextView(context).apply {
            text = "滑动移动光标"
            applyImeTextStyle(14f, HengFonts.Weight.MEDIUM)
            setTextColor(col(R.color.kb_key_text))
        }
        cursorRightArrow = TextView(context).apply {
            text = "▶"
            applyImeTextStyle(14f, HengFonts.Weight.BOLD)
            setTextColor(col(R.color.kb_icon_tint))
            setPadding(dp(12), 0, 0, 0)
        }
        val cursorPill = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_popup_bg))
                cornerRadius = dp(22).toFloat()
                setStroke(dp(1), col(R.color.kb_key_shadow))
            }
            elevation = dp(4).toFloat()
            setPadding(dp(20), dp(10), dp(20), dp(10))
            addView(cursorLeftArrow)
            addView(cursorHintLabel)
            addView(cursorRightArrow)
        }
        cursorTrackpadOverlay = FrameLayout(context).apply {
            isClickable = false
            isFocusable = false
            visibility = GONE
            addView(
                cursorPill,
                FrameLayout.LayoutParams(
                    LayoutParams.WRAP_CONTENT,
                    LayoutParams.WRAP_CONTENT,
                    Gravity.CENTER
                )
            )
        }
        bodySlot.addView(
            cursorTrackpadOverlay,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        candidateOverlay = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
            setPadding(dp(8), dp(2), dp(8), dp(8))
            visibility = GONE
        }
        candidateExpandBody = LinearLayout(context).apply {
            orientation = HORIZONTAL
        }
        candidateOverlay.addView(candidateExpandBody, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        candidateOverlay.addView(
            buildSimpleBottomBar(
                onBack = {
                    expandedCandidates = false
                    renderCandidates()
                },
                showBackspace = true
            ),
            LayoutParams(LayoutParams.MATCH_PARENT, dp(46)).apply { topMargin = dp(4) }
        )
        bodySlot.addView(
            candidateOverlay,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        // Layer 1: Full-height panels (Screenshots 2, 3, 4, 5, Keyboard Picker, Symbols, Clipboard, Phrases)
        panelOverlay = FrameLayout(context).apply {
            setBackgroundColor(col(R.color.kb_bg))
            visibility = GONE
        }
        contentStack.addView(
            panelOverlay,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        // Layer 2: Non-interactive in-view floating key preview bubble
        keyPreviewText = TextView(context).apply {
            gravity = Gravity.CENTER
            applyImeTextStyle(24f, HengFonts.Weight.MEDIUM)
            elevation = dp(6).toFloat()
            visibility = GONE
        }
        keyPreviewOverlay = FrameLayout(context).apply {
            isClickable = false
            isFocusable = false
            clipChildren = false
            clipToPadding = false
            addView(
                keyPreviewText,
                FrameLayout.LayoutParams(dp(50), dp(54), Gravity.TOP or Gravity.START)
            )
        }
        contentStack.addView(
            keyPreviewOverlay,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )

        rebuildToolbarRow()
        rebuildMainBody()
    }

    fun getMode(): KeyboardMode = mode

    fun setMode(newMode: KeyboardMode) {
        if (mode == newMode && isKeyGridMode(newMode) && keysContainer.childCount > 0 && panelOverlay.visibility == GONE) {
            return
        }
        mode = newMode
        expandedCandidates = false
        candidateOverlay.visibility = GONE
        hideCursorTrackpadOverlay()
        dismissPreview()
        stopBackspaceRepeat()

        when (newMode) {
            KeyboardMode.ALPHA, KeyboardMode.T9, KeyboardMode.NUMPAD -> {
                panelOverlay.visibility = GONE
                keyboardLayer.visibility = VISIBLE
                rebuildMainBody()
                rebuildToolbarRow()
                renderCandidates()
            }
            KeyboardMode.MENU -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderMenuPanel()
            }
            KeyboardMode.EMOJI -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderEmojiPanel()
            }
            KeyboardMode.CUSTOMIZE_TOOLBAR -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderCustomizeToolbarPanel()
            }
            KeyboardMode.KEYBOARD_PICKER -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderKeyboardPickerPanel()
            }
            KeyboardMode.SYMBOLS -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderSymbolsPanel()
            }
            KeyboardMode.CLIPBOARD -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderClipboardPanel()
                listener.onRefreshCloudClipboard()
            }
            KeyboardMode.PHRASES -> {
                keyboardLayer.visibility = GONE
                panelOverlay.visibility = VISIBLE
                renderPhrasesPanel()
            }
        }
    }

    fun setShiftState(state: ShiftState) {
        if (shiftState == state) return
        shiftState = state
        if (mode == KeyboardMode.ALPHA) {
            rebuildMainBody()
        }
    }

    fun updateToolbarState(
        isT9: Boolean,
        ascii: Boolean,
        trad: Boolean,
        enterLabel: String,
        enterIsAccent: Boolean,
        toolbarItems: List<String>,
        heightLevel: Int,
        snapshot: QuickMenuSnapshot
    ) {
        val heightChanged = this.heightLevel != heightLevel
        val gridChanged = this.isT9Schema != isT9 ||
            this.asciiMode != ascii ||
            this.enterLabel != enterLabel ||
            this.enterIsAccent != enterIsAccent

        this.isT9Schema = isT9
        this.asciiMode = ascii
        this.tradMode = trad
        this.enterLabel = enterLabel
        this.enterIsAccent = enterIsAccent
        this.toolbarItemIds = toolbarItems
        this.heightLevel = heightLevel
        this.menuSnapshot = snapshot

        if (heightChanged) {
            contentStack.layoutParams = contentStack.layoutParams.apply {
                height = totalContentHeightPx()
            }
            requestLayout()
        }

        rebuildToolbarRow()
        if (gridChanged && isKeyGridMode(mode)) {
            rebuildMainBody()
        }
        when (mode) {
            KeyboardMode.MENU -> renderMenuPanel()
            KeyboardMode.KEYBOARD_PICKER -> renderKeyboardPickerPanel()
            KeyboardMode.CUSTOMIZE_TOOLBAR -> renderCustomizeToolbarPanel()
            else -> Unit
        }
    }

    fun updateCandidates(state: CandidateState) {
        candidateState = state
        renderCandidates()
        if (mode == KeyboardMode.T9) {
            refreshT9DynamicChrome()
        }
    }

    fun setPendingPasteSuggestion(item: DisplayClipboardItem?) {
        val prevId = pendingPasteSuggestion?.cloudId
        val prevText = pendingPasteSuggestion?.text
        if (prevId == item?.cloudId && prevText == item?.text) return
        pendingPasteSuggestion = item
        rebuildToolbarRow()
    }

    fun refreshClipboardPanelIfOpen() {
        if (mode == KeyboardMode.CLIPBOARD && panelOverlay.visibility == VISIBLE) {
            renderClipboardPanel()
        }
    }

    private fun isKeyGridMode(m: KeyboardMode): Boolean =
        m == KeyboardMode.ALPHA || m == KeyboardMode.T9 || m == KeyboardMode.NUMPAD

    private fun bodyHeightDp(): Int = when (heightLevel) {
        0 -> 234
        2 -> 286
        else -> 260
    }

    private fun totalContentHeightPx(): Int = dp(52 + bodyHeightDp())

    private fun mainKeyboardMode(): KeyboardMode =
        if (isT9Schema && !asciiMode) KeyboardMode.T9 else KeyboardMode.ALPHA

    // =========================================================================
    // Screenshot 1: Seamless Top Bar with White Circular Controls
    // =========================================================================

    private fun rebuildToolbarRow() {
        toolbarRow.removeAllViews()

        // Left: White/themed circular button (38dp) with reduced T1 Ocean-Teal brand emblem -> Feature Menu
        val shadowBase = col(R.color.kb_key_shadow)
        val circleShadow = Color.argb(110, Color.red(shadowBase), Color.green(shadowBase), Color.blue(shadowBase))
        val logoCircle = ImageView(context).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            setImageDrawable(
                HengBrandLogoDrawable(
                    circleFillColor = col(R.color.kb_circle_bg),
                    shadowColor = circleShadow,
                    density = density,
                    sizePx = dp(38)
                )
            )
            setOnTouchListener { v, ev ->
                when (ev.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        v.alpha = 0.80f
                    }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        v.alpha = 1.0f
                    }
                }
                false
            }
            setOnClickListener {
                performKeyHaptic()
                setMode(KeyboardMode.MENU)
            }
        }
        toolbarRow.addView(logoCircle, LayoutParams(dp(38), dp(38)))

        // Fresh remote clipboard arrival -> sleek one-tap paste capsule in the top toolbar
        val pasteSuggestion = pendingPasteSuggestion
        if (pasteSuggestion != null && pasteSuggestion.decryptOk && pasteSuggestion.text.isNotEmpty()) {
            val singleLine = pasteSuggestion.text.replace('\n', ' ').trim()
            val pill = LinearLayout(context).apply {
                orientation = HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                background = GradientDrawable().apply {
                    setColor(col(R.color.kb_cand_hl_bg))
                    cornerRadius = dp(19).toFloat()
                    setStroke(dp(1), col(R.color.kb_cand_hl_text))
                }
                setPadding(dp(12), 0, dp(6), 0)
            }
            val labelTv = TextView(context).apply {
                text = "粘贴自 ${pasteSuggestion.sourceLabel}：$singleLine"
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
                applyImeTextStyle(13.5f, HengFonts.Weight.MEDIUM)
                setTextColor(col(R.color.kb_cand_hl_text))
                setOnClickListener {
                    performKeyHaptic()
                    listener.onAcceptPasteSuggestion(pasteSuggestion)
                }
            }
            val closeBtn = TextView(context).apply {
                text = "×"
                gravity = Gravity.CENTER
                applyImeTextStyle(16f, HengFonts.Weight.BOLD)
                setTextColor(col(R.color.kb_icon_tint))
                setOnClickListener {
                    performKeyHaptic()
                    listener.onDismissPasteSuggestion(pasteSuggestion)
                }
            }
            pill.addView(labelTv, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
            pill.addView(closeBtn, LayoutParams(dp(28), dp(28)))
            toolbarRow.addView(
                pill,
                LayoutParams(0, dp(36), 1f).apply {
                    marginStart = dp(10)
                    marginEnd = dp(8)
                }
            )
            toolbarRow.addView(
                makeCircleIconButton(WeIcon.CHEVRON_DOWN, col(R.color.kb_icon_tint), iconDp = 20) {
                    performKeyHaptic()
                    listener.onHideKeyboard()
                },
                LayoutParams(dp(38), dp(38))
            )
            return
        }

        // Open breathing space in the middle (Screenshot 1 signature look)
        toolbarRow.addView(View(context), LayoutParams(0, 1, 1f))

        // Right: User-customized white circular shortcut buttons (default: layout, trad, emoji, hide)
        val tools = toolbarItemIds.mapNotNull { ToolbarTool.fromId(it) }.take(ToolbarTool.MAX_PINNED)
        tools.forEachIndexed { idx, tool ->
            val btn = buildToolbarCircleButton(tool)
            toolbarRow.addView(
                btn,
                LayoutParams(dp(38), dp(38)).apply {
                    if (idx > 0) marginStart = dp(10)
                }
            )
        }
    }

    private fun buildToolbarCircleButton(tool: ToolbarTool): View {
        val iconTint = col(R.color.kb_icon_tint)
        val activeTint = col(R.color.brand_primary)
        return when (tool) {
            ToolbarTool.LAYOUT -> {
                if (isT9Schema && !asciiMode) {
                    makeCircleTextButton("26", iconTint, 13.5f, bold = true) {
                        performKeyHaptic()
                        listener.onToggleT9Layout()
                    }
                } else {
                    makeCircleIconButton(WeIcon.GRID_9, iconTint, iconDp = 19) {
                        performKeyHaptic()
                        listener.onToggleT9Layout()
                    }
                }
            }
            ToolbarTool.TRAD -> makeCircleTextButton(
                text = "繁",
                textColor = if (tradMode) activeTint else iconTint,
                textSp = 17f,
                bold = tradMode
            ) {
                performKeyHaptic()
                listener.onToggleTrad()
            }
            ToolbarTool.EMOJI -> makeCircleIconButton(WeIcon.EMOJI_SPARK, iconTint, iconDp = 21) {
                performKeyHaptic()
                setMode(KeyboardMode.EMOJI)
            }
            ToolbarTool.HIDE -> makeCircleIconButton(WeIcon.CHEVRON_DOWN, iconTint, iconDp = 20) {
                performKeyHaptic()
                listener.onHideKeyboard()
            }
            ToolbarTool.CLIPBOARD -> makeCircleIconButton(WeIcon.CLIPBOARD, iconTint, iconDp = 19) {
                performKeyHaptic()
                setMode(KeyboardMode.CLIPBOARD)
            }
            ToolbarTool.PHRASES -> makeCircleIconButton(WeIcon.PHRASES, iconTint, iconDp = 19) {
                performKeyHaptic()
                setMode(KeyboardMode.PHRASES)
            }
            ToolbarTool.SYMBOLS -> makeCircleIconButton(WeIcon.SYMBOLS, iconTint, iconDp = 18) {
                performKeyHaptic()
                setMode(KeyboardMode.SYMBOLS)
            }
            ToolbarTool.NUMPAD -> makeCircleTextButton("123", iconTint, 12.5f, bold = true) {
                performKeyHaptic()
                setMode(KeyboardMode.NUMPAD)
            }
            ToolbarTool.HEIGHT -> makeCircleIconButton(WeIcon.HEIGHT_ADJUST, iconTint, iconDp = 19) {
                performKeyHaptic()
                listener.onCycleKeyboardHeight()
            }
            ToolbarTool.SETTINGS -> makeCircleIconButton(WeIcon.SLIDERS, iconTint, iconDp = 19) {
                performKeyHaptic()
                listener.onOpenSettings()
            }
        }
    }

    // =========================================================================
    // Screenshot 1: Main Key Grids (9-Key T9, 26-Key Alpha, 3×4 Numpad)
    // =========================================================================

    private fun rebuildMainBody() {
        keysContainer.removeAllViews()
        t9LeftCard = null
        t9SplitTitleView = null
        spaceKeyView = null
        when (mode) {
            KeyboardMode.T9 -> buildT9Body()
            KeyboardMode.NUMPAD -> buildNumpadBody()
            else -> build26KeyBody()
        }
    }

    /**
     * Screenshot 1 exact 9-key layout:
     * - Left Col (1.0): Rows 1–3 unified #BEC3CD rounded card with 4 equal stacked puncts (，。？！),
     *   switching to scrollable T9 pinyin syllable filter pills while composing; Row 4 gray `符号`
     * - Center 3×3 (3.0): Pure white clean cards (`@#`/`分词`, `ABC`, `DEF` ... `WXYZ`),
     *   swipe-up or long-press inputs 1–9 with floating preview bubble;
     *   Row 4: white `123` (1.0), white wide `空格` (1.0+1.0 -> matches Col 2-4 nicely: `123` 0.9, `空格` 1.85, `中/英` 1.05)
     * - Right Col (1.0): 4 EQUAL-HEIGHT ROWS: [⌫], [重输], [☺], [换行/发送]
     */
    private fun buildT9Body() {
        val gap = dp(6)
        val rootRow = LinearLayout(context).apply { orientation = HORIZONTAL }

        // Left + Center block (Cols 1–4, weight 4.08)
        val leftCenter = LinearLayout(context).apply { orientation = VERTICAL }
        val upper3Rows = LinearLayout(context).apply { orientation = HORIZONTAL }

        // Col 1 Rows 1–3: unified gray card
        val leftCard = FrameLayout(context).apply {
            background = makeKeyDrawable(isFunction = true, isAccent = false, pressed = false)
            clipToOutline = true
            outlineProvider = RoundedOutlineProvider(dp(9).toFloat())
        }
        t9LeftCard = leftCard
        upper3Rows.addView(leftCard, LayoutParams(0, LayoutParams.MATCH_PARENT, 0.98f))

        // Cols 2–4 Rows 1–3: 3×3 pure white T9 grid
        val grid = LinearLayout(context).apply { orientation = VERTICAL }
        val t9Rows = KeyboardLayout.t9GridRows(candidateState.isComposing)
        t9Rows.forEachIndexed { rIdx, rowSpecs ->
            val rView = LinearLayout(context).apply { orientation = HORIZONTAL }
            rowSpecs.forEachIndexed { cIdx, spec ->
                val tile = buildT9CleanTile(spec)
                if (rIdx == 0 && cIdx == 0) {
                    t9SplitTitleView = tile.findViewWithTag("t9_main_label") as? TextView
                }
                rView.addView(
                    tile,
                    LayoutParams(0, LayoutParams.MATCH_PARENT, 1f).apply {
                        if (cIdx > 0) marginStart = gap
                    }
                )
            }
            grid.addView(
                rView,
                LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                    if (rIdx > 0) topMargin = gap
                }
            )
        }
        upper3Rows.addView(
            grid,
            LayoutParams(0, LayoutParams.MATCH_PARENT, 3.10f).apply { marginStart = gap }
        )

        leftCenter.addView(upper3Rows, LayoutParams(LayoutParams.MATCH_PARENT, 0, 3f))

        // Row 4 (Cols 1–4): [符号 (gray)] [123 (white)] [空格 (white wide)] [中/英 (white two-tone)]
        val bottomRow = LinearLayout(context).apply { orientation = HORIZONTAL }
        bottomRow.addView(
            buildActionKey(KeySpec("符号", KeyAction.MODE_SYMBOLS, isFunction = true)),
            LayoutParams(0, LayoutParams.MATCH_PARENT, 0.98f)
        )
        bottomRow.addView(
            buildActionKey(KeySpec("123", KeyAction.MODE_NUMPAD, isFunction = false)),
            LayoutParams(0, LayoutParams.MATCH_PARENT, 0.85f).apply { marginStart = gap }
        )
        bottomRow.addView(
            buildActionKey(KeySpec("空格", KeyAction.SPACE, isFunction = false)),
            LayoutParams(0, LayoutParams.MATCH_PARENT, 1.40f).apply { marginStart = gap }
        )
        bottomRow.addView(
            buildLangToggleKey(ascii = false),
            LayoutParams(0, LayoutParams.MATCH_PARENT, 0.85f).apply { marginStart = gap }
        )
        leftCenter.addView(
            bottomRow,
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )

        // Right Col (Col 5, weight 1.00): 4 EQUAL-HEIGHT ROWS [⌫] [重输] [☺] [换行/发送]
        val rightCol = LinearLayout(context).apply { orientation = VERTICAL }
        rightCol.addView(
            buildIconActionKey(WeIcon.BACKSPACE, KeyAction.BACKSPACE, isFunction = true),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f)
        )
        rightCol.addView(
            buildActionKey(KeySpec("重输", KeyAction.CLEAR_INPUT, isFunction = true)),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        rightCol.addView(
            buildIconActionKey(WeIcon.SMILEY, KeyAction.MODE_EMOJI, isFunction = true),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        rightCol.addView(
            buildActionKey(
                KeySpec(
                    label = enterLabel,
                    action = KeyAction.RETURN,
                    isFunction = !enterIsAccent,
                    isAccent = enterIsAccent
                )
            ),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )

        rootRow.addView(leftCenter, LayoutParams(0, LayoutParams.MATCH_PARENT, 4.08f))
        rootRow.addView(
            rightCol,
            LayoutParams(0, LayoutParams.MATCH_PARENT, 1.00f).apply { marginStart = gap }
        )
        keysContainer.addView(rootRow, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))

        refreshT9DynamicChrome()
    }

    private fun refreshT9DynamicChrome() {
        val composing = candidateState.isComposing
        t9SplitTitleView?.text = if (composing) "分词" else "@#"

        val card = t9LeftCard ?: return
        card.removeAllViews()

        if (composing && candidateState.t9Syllables.isNotEmpty()) {
            val scroll = ScrollView(context).apply {
                isVerticalScrollBarEnabled = false
                overScrollMode = OVER_SCROLL_NEVER
            }
            val list = LinearLayout(context).apply {
                orientation = VERTICAL
            }
            candidateState.t9Syllables.forEachIndexed { idx, syl ->
                if (idx > 0) {
                    list.addView(
                        View(context).apply { setBackgroundColor(col(R.color.kb_key_func_shadow)) },
                        LayoutParams(LayoutParams.MATCH_PARENT, 1)
                    )
                }
                val cell = TextView(context).apply {
                    text = syl
                    gravity = Gravity.CENTER
                    applyImeTextStyle(16.5f)
                    setTextColor(col(R.color.kb_key_text))
                    setOnClickListener {
                        performKeyHaptic()
                        listener.onPinT9Syllable(syl)
                    }
                }
                list.addView(cell, LayoutParams(LayoutParams.MATCH_PARENT, dp(44)))
            }
            scroll.addView(list, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
            card.addView(scroll, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        } else {
            // Screenshot 1 exact 4 equal stacked punctuation rows (， / 。 / ？ / ！) with hairlines
            val colStack = LinearLayout(context).apply { orientation = VERTICAL }
            val primary4 = KeyboardLayout.t9IdlePuncts.take(4)
            primary4.forEachIndexed { idx, punct ->
                if (idx > 0) {
                    colStack.addView(
                        View(context).apply { setBackgroundColor(col(R.color.kb_key_func_shadow)) },
                        LayoutParams(LayoutParams.MATCH_PARENT, 1)
                    )
                }
                val cell = TextView(context).apply {
                    text = punct
                    gravity = Gravity.CENTER
                    applyImeTextStyle(19f)
                    setTextColor(col(R.color.kb_key_text))
                    setOnClickListener {
                        performKeyHaptic()
                        listener.onDirectCommit(punct)
                    }
                }
                colStack.addView(cell, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
            }
            card.addView(colStack, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        }
    }

    /**
     * Screenshot 1 matching 26-key layout:
     * Seamless #E5E7EC background, white rounded letter keys with subtle top swipe-up hints,
     * crisp vector Shift / Backspace icons, bottom row matching Screenshot 1 ([符号] [123] [空格] [中/英] [换行]).
     */
    private fun build26KeyBody() {
        val gapX = dp(4)
        val gapY = dp(7)
        val spaceLabel = if (asciiMode) "Space" else "空格"
        val rows = KeyboardLayout.alphaRows(
            shift = shiftState,
            asciiMode = asciiMode,
            spaceLabel = spaceLabel,
            returnLabel = enterLabel,
            returnAccent = enterIsAccent
        )

        rows.forEachIndexed { rowIdx, rowSpecs ->
            val rowView = LinearLayout(context).apply {
                orientation = HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            if (rowIdx == 1) {
                rowView.addView(View(context), LayoutParams(0, LayoutParams.MATCH_PARENT, 0.5f))
            }
            rowSpecs.forEachIndexed { colIdx, spec ->
                val v: View = when (spec.action) {
                    KeyAction.SHIFT -> {
                        val icon = if (shiftState == ShiftState.CAPS_LOCK) WeIcon.SHIFT_LOCK else WeIcon.SHIFT
                        buildIconActionKey(
                            icon = icon,
                            action = KeyAction.SHIFT,
                            isFunction = shiftState == ShiftState.OFF,
                            isAccent = shiftState != ShiftState.OFF
                        )
                    }
                    KeyAction.BACKSPACE -> buildIconActionKey(WeIcon.BACKSPACE, KeyAction.BACKSPACE, isFunction = true)
                    KeyAction.TOGGLE_LANG -> buildLangToggleKey(ascii = asciiMode)
                    KeyAction.CHAR -> buildDualHint26Key(spec)
                    else -> buildActionKey(spec)
                }
                rowView.addView(
                    v,
                    LayoutParams(0, LayoutParams.MATCH_PARENT, spec.weight).apply {
                        if (colIdx > 0 || rowIdx == 1) marginStart = gapX
                    }
                )
            }
            if (rowIdx == 1) {
                rowView.addView(View(context), LayoutParams(0, LayoutParams.MATCH_PARENT, 0.5f))
            }
            keysContainer.addView(
                rowView,
                LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                    if (rowIdx > 0) topMargin = gapY
                }
            )
        }
    }

    private fun buildNumpadBody() {
        val gap = dp(6)
        val outer = LinearLayout(context).apply { orientation = HORIZONTAL }

        // Left column: Rows 1–3 math symbols card + Row 4 prominent "返回" key (WeType standard bottom-left slot)
        val leftCol = LinearLayout(context).apply { orientation = VERTICAL }
        val leftCard = FrameLayout(context).apply {
            background = makeKeyDrawable(isFunction = true, isAccent = false, pressed = false)
            clipToOutline = true
            outlineProvider = RoundedOutlineProvider(dp(9).toFloat())
        }
        val leftScroll = ScrollView(context).apply {
            isVerticalScrollBarEnabled = false
            overScrollMode = OVER_SCROLL_NEVER
        }
        val leftList = LinearLayout(context).apply { orientation = VERTICAL }
        KeyboardLayout.numpadLeftSymbols.forEachIndexed { idx, sym ->
            if (idx > 0) {
                leftList.addView(
                    View(context).apply { setBackgroundColor(col(R.color.kb_key_func_shadow)) },
                    LayoutParams(LayoutParams.MATCH_PARENT, 1)
                )
            }
            val tv = TextView(context).apply {
                text = sym
                gravity = Gravity.CENTER
                applyImeTextStyle(18f)
                setTextColor(col(R.color.kb_key_text))
                setOnClickListener {
                    performKeyHaptic()
                    listener.onDirectCommit(sym)
                }
            }
            leftList.addView(tv, LayoutParams(LayoutParams.MATCH_PARENT, dp(42)))
        }
        leftScroll.addView(leftList, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        leftCard.addView(leftScroll, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        leftCol.addView(leftCard, LayoutParams(LayoutParams.MATCH_PARENT, 0, 3f))
        leftCol.addView(
            buildActionKey(KeySpec("返回", KeyAction.MODE_MAIN, isFunction = true)),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        outer.addView(leftCol, LayoutParams(0, LayoutParams.MATCH_PARENT, 0.98f))

        // Center 3×4 digit grid
        val grid = LinearLayout(context).apply { orientation = VERTICAL }
        KeyboardLayout.numpadGridRows().forEachIndexed { rIdx, rowSpecs ->
            val rView = LinearLayout(context).apply { orientation = HORIZONTAL }
            rowSpecs.forEachIndexed { cIdx, spec ->
                val v = buildActionKey(spec, forceTextSp = if (spec.action == KeyAction.DIRECT_TEXT) 22f else 15.5f)
                rView.addView(
                    v,
                    LayoutParams(0, LayoutParams.MATCH_PARENT, 1f).apply {
                        if (cIdx > 0) marginStart = gap
                    }
                )
            }
            grid.addView(
                rView,
                LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                    if (rIdx > 0) topMargin = gap
                }
            )
        }
        outer.addView(grid, LayoutParams(0, LayoutParams.MATCH_PARENT, 3.10f).apply { marginStart = gap })

        // Right col: 4 equal rows matching Screenshot 1 ([⌫], [符号], [@], [换行])
        val rightCol = LinearLayout(context).apply { orientation = VERTICAL }
        rightCol.addView(
            buildIconActionKey(WeIcon.BACKSPACE, KeyAction.BACKSPACE, isFunction = true),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f)
        )
        rightCol.addView(
            buildActionKey(KeySpec("符号", KeyAction.MODE_SYMBOLS, isFunction = true)),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        rightCol.addView(
            buildActionKey(KeySpec("@", KeyAction.DIRECT_TEXT, directText = "@", isFunction = true)),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        rightCol.addView(
            buildActionKey(
                KeySpec(
                    label = enterLabel,
                    action = KeyAction.RETURN,
                    isFunction = !enterIsAccent,
                    isAccent = enterIsAccent
                )
            ),
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply { topMargin = gap }
        )
        outer.addView(rightCol, LayoutParams(0, LayoutParams.MATCH_PARENT, 1.00f).apply { marginStart = gap })

        keysContainer.addView(outer, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
    }

    // =========================================================================
    // Key Views & Gestures (Swipe-Up, Long-Press, Space Cursor, Backspace Clear)
    // =========================================================================

    /** Screenshot 1 pure white clean T9 tile — centered label, swipe-up/long-press inputs 1–9. */
    @SuppressLint("ClickableViewAccessibility")
    private fun buildT9CleanTile(spec: KeySpec): View {
        val box = FrameLayout(context).apply {
            background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
        }
        val mainTv = TextView(context).apply {
            tag = "t9_main_label"
            text = spec.label
            gravity = Gravity.CENTER
            applyImeTextStyle(20f)
            setTextColor(col(R.color.kb_key_text))
            maxLines = 1
        }
        box.addView(
            mainTv,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
        attachSwipeUpTouch(
            target = box,
            spec = spec,
            isFunction = false,
            isT9SplitKey = spec.swipeUpText == "1",
            primaryPreview = null
        )
        return box
    }

    /** 26-key white letter tile with subtle top swipe-up hint. */
    @SuppressLint("ClickableViewAccessibility")
    private fun buildDualHint26Key(spec: KeySpec): View {
        val box = LinearLayout(context).apply {
            orientation = VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
            setPadding(0, dp(2), 0, dp(3))
        }
        val hintTv = TextView(context).apply {
            text = spec.swipeUpText
            gravity = Gravity.CENTER
            applyImeTextStyle(9.5f)
            setTextColor(col(R.color.kb_key_hint))
            includeFontPadding = false
            maxLines = 1
        }
        val mainTv = TextView(context).apply {
            text = spec.label
            gravity = Gravity.CENTER
            applyImeTextStyle(20.5f)
            setTextColor(col(R.color.kb_key_text))
            includeFontPadding = false
            maxLines = 1
        }
        box.addView(hintTv, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        box.addView(mainTv, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        attachSwipeUpTouch(
            target = box,
            spec = spec,
            isFunction = false,
            isT9SplitKey = false,
            primaryPreview = spec.label
        )
        return box
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun attachSwipeUpTouch(
        target: View,
        spec: KeySpec,
        isFunction: Boolean,
        isT9SplitKey: Boolean,
        primaryPreview: String?
    ) {
        var downY = 0f
        var swipedUp = false
        var longPressFired = false
        val longPressRunnable = Runnable {
            if (spec.swipeUpText.isNotEmpty()) {
                longPressFired = true
                performKeyHaptic()
                showPreview(target, spec.swipeUpText, accent = true)
            }
        }
        target.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    downY = event.y
                    swipedUp = false
                    longPressFired = false
                    v.background = makeKeyDrawable(isFunction, isAccent = false, pressed = true)
                    if (!primaryPreview.isNullOrEmpty()) {
                        showPreview(v, primaryPreview, accent = false)
                    }
                    if (spec.swipeUpText.isNotEmpty()) {
                        handler.postDelayed(longPressRunnable, 360L)
                    }
                    true
                }
                MotionEvent.ACTION_MOVE -> {
                    if (spec.swipeUpText.isNotEmpty() && !longPressFired) {
                        val dy = downY - event.y
                        if (dy >= dp(22) && !swipedUp) {
                            swipedUp = true
                            handler.removeCallbacks(longPressRunnable)
                            showPreview(v, spec.swipeUpText, accent = true)
                        } else if (dy < dp(12) && swipedUp) {
                            swipedUp = false
                            if (!primaryPreview.isNullOrEmpty()) {
                                showPreview(v, primaryPreview, accent = false)
                            } else {
                                dismissPreview()
                            }
                        }
                    }
                    true
                }
                MotionEvent.ACTION_UP -> {
                    handler.removeCallbacks(longPressRunnable)
                    v.background = makeKeyDrawable(isFunction, isAccent = false, pressed = false)
                    dismissPreview()
                    performKeyHaptic()
                    if ((swipedUp || longPressFired) && spec.swipeUpText.isNotEmpty()) {
                        listener.onDirectCommit(spec.swipeUpText)
                    } else if (isT9SplitKey) {
                        if (candidateState.isComposing) {
                            listener.onKey(KeySpec("分词", KeyAction.T9_SPLIT))
                        } else {
                            listener.onDirectCommit("@")
                        }
                    } else {
                        listener.onKey(spec)
                    }
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    handler.removeCallbacks(longPressRunnable)
                    v.background = makeKeyDrawable(isFunction, isAccent = false, pressed = false)
                    dismissPreview()
                    true
                }
                else -> false
            }
        }
    }

    /** Screenshot 1 two-tone stacked 中/英 white key. */
    @SuppressLint("ClickableViewAccessibility")
    private fun buildLangToggleKey(ascii: Boolean): View {
        val box = FrameLayout(context).apply {
            background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
        }
        val primaryChar = if (ascii) "英" else "中"
        val secondaryChar = if (ascii) "中" else "英"

        val primaryTv = TextView(context).apply {
            text = primaryChar
            applyImeTextStyle(16f, HengFonts.Weight.MEDIUM)
            setTextColor(col(R.color.kb_key_text))
            includeFontPadding = false
        }
        val secondaryTv = TextView(context).apply {
            text = secondaryChar
            applyImeTextStyle(11.5f)
            setTextColor(col(R.color.kb_key_hint))
            includeFontPadding = false
        }
        val inner = FrameLayout(context)
        inner.addView(
            primaryTv,
            FrameLayout.LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.START)
        )
        inner.addView(
            secondaryTv,
            FrameLayout.LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, Gravity.BOTTOM or Gravity.END)
        )
        box.addView(inner, FrameLayout.LayoutParams(dp(30), dp(28), Gravity.CENTER))

        box.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = true)
                    true
                }
                MotionEvent.ACTION_UP -> {
                    v.background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
                    performKeyHaptic()
                    listener.onToggleLang()
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    v.background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
                    true
                }
                else -> false
            }
        }
        return box
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildIconActionKey(
        icon: WeIcon,
        action: KeyAction,
        isFunction: Boolean,
        isAccent: Boolean = false
    ): View {
        val tint = if (isAccent) Color.WHITE else col(R.color.kb_key_text)
        val box = FrameLayout(context).apply {
            background = makeKeyDrawable(isFunction, isAccent, pressed = false)
        }
        val iv = ImageView(context).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            setImageDrawable(WeIconDrawable(icon, tint, 2.0f, density, dp(23)))
        }
        box.addView(iv, FrameLayout.LayoutParams(dp(23), dp(23), Gravity.CENTER))

        if (action == KeyAction.BACKSPACE) {
            var downX = 0f
            var swipeCleared = false
            box.setOnTouchListener { v, event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        // Keep Backspace hold-repeat and swipe-left-to-clear independent of cursor trackpad
                        v.parent?.requestDisallowInterceptTouchEvent(true)
                        downX = event.x
                        swipeCleared = false
                        v.background = makeKeyDrawable(isFunction, isAccent, pressed = true)
                        performKeyHaptic()
                        listener.onKey(KeySpec("⌫", KeyAction.BACKSPACE, isFunction = true))
                        startBackspaceRepeat()
                        true
                    }
                    MotionEvent.ACTION_MOVE -> {
                        if (!swipeCleared && downX - event.x >= dp(44)) {
                            swipeCleared = true
                            stopBackspaceRepeat()
                            performKeyHaptic()
                            listener.onKey(KeySpec("重输", KeyAction.CLEAR_INPUT, isFunction = true))
                        }
                        true
                    }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        v.background = makeKeyDrawable(isFunction, isAccent, pressed = false)
                        stopBackspaceRepeat()
                        true
                    }
                    else -> false
                }
            }
        } else {
            box.setOnTouchListener { v, event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        v.background = makeKeyDrawable(isFunction, isAccent, pressed = true)
                        true
                    }
                    MotionEvent.ACTION_UP -> {
                        v.background = makeKeyDrawable(isFunction, isAccent, pressed = false)
                        performKeyHaptic()
                        if (action == KeyAction.MODE_EMOJI) {
                            setMode(KeyboardMode.EMOJI)
                        } else {
                            listener.onKey(KeySpec("", action, isFunction = isFunction, isAccent = isAccent))
                        }
                        true
                    }
                    MotionEvent.ACTION_CANCEL -> {
                        v.background = makeKeyDrawable(isFunction, isAccent, pressed = false)
                        true
                    }
                    else -> false
                }
            }
        }
        return box
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildActionKey(spec: KeySpec, forceTextSp: Float? = null): View {
        val tv = TextView(context).apply {
            text = spec.label
            gravity = Gravity.CENTER
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            background = makeKeyDrawable(spec.isFunction, spec.isAccent, pressed = false)
            setTextColor(if (spec.isAccent) Color.WHITE else col(R.color.kb_key_text))
            val textDp = forceTextSp ?: when (spec.action) {
                KeyAction.RETURN -> 16f
                KeyAction.SPACE -> 15f
                KeyAction.MODE_NUMPAD -> 17f
                else -> 16f
            }
            applyImeTextStyle(
                textDp,
                if (spec.isAccent) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR
            )
        }

        if (spec.action == KeyAction.SPACE) {
            spaceKeyView = tv
        }
        tv.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = makeKeyDrawable(spec.isFunction, spec.isAccent, pressed = true)
                    true
                }
                MotionEvent.ACTION_UP -> {
                    v.background = makeKeyDrawable(spec.isFunction, spec.isAccent, pressed = false)
                    performKeyHaptic()
                    listener.onKey(spec)
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    v.background = makeKeyDrawable(spec.isFunction, spec.isAccent, pressed = false)
                    true
                }
                else -> false
            }
        }
        return tv
    }

    // =========================================================================
    // Candidate Bar & Expanded Candidate Overlay
    // =========================================================================

    private fun renderCandidates() {
        val composing = candidateState.isComposing
        val preedit = candidateState.preedit.ifEmpty { candidateState.input }
        if (composing && preedit.isNotEmpty()) {
            preeditText.text = preedit
            preeditText.visibility = VISIBLE
        } else {
            preeditText.visibility = GONE
        }

        if (!composing) expandedCandidates = false
        if (!composing && candidateState.candidates.isEmpty()) {
            candidateBar.visibility = GONE
            toolbarRow.visibility = VISIBLE
            candidateOverlay.visibility = GONE
            return
        }

        toolbarRow.visibility = GONE
        candidateBar.visibility = VISIBLE
        candidateStrip.removeAllViews()

        val cands = candidateState.candidates
        cands.forEachIndexed { idx, cand ->
            if (idx > 0) {
                candidateStrip.addView(
                    View(context).apply { setBackgroundColor(col(R.color.brand_divider)) },
                    LayoutParams(dp(1), dp(18))
                )
            }
            val isHl = composing && idx == candidateState.highlighted
            val tv = TextView(context).apply {
                text = cand
                gravity = Gravity.CENTER
                setPadding(dp(14), dp(6), dp(14), dp(6))
                applyImeTextStyle(
                    if (isHl) 18.5f else 17.5f,
                    if (isHl) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR
                )
                setTextColor(if (isHl) col(R.color.kb_cand_hl_text) else col(R.color.kb_key_text))
                setOnClickListener {
                    performKeyHaptic()
                    listener.onCandidateSelected(idx)
                }
            }
            candidateStrip.addView(tv, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT))
        }
        candidateScroll.scrollTo(0, 0)

        expandButton.visibility = if (!composing || cands.size > 3) VISIBLE else GONE
        expandButton.setImageDrawable(
            WeIconDrawable(
                if (!composing) WeIcon.BACK_ARROW else if (expandedCandidates) WeIcon.CHEVRON_UP else WeIcon.CHEVRON_DOWN,
                col(R.color.kb_icon_tint),
                2.0f,
                density
            )
        )

        if (expandedCandidates && cands.isNotEmpty()) {
            rebuildExpandedCandidates(cands)
            candidateOverlay.visibility = VISIBLE
        } else {
            candidateOverlay.visibility = GONE
        }
    }

    private fun rebuildExpandedCandidates(cands: List<String>) {
        candidateExpandBody.removeAllViews()

        if (isT9Schema && candidateState.t9Syllables.isNotEmpty()) {
            val sCard = FrameLayout(context).apply {
                background = makeKeyDrawable(isFunction = true, isAccent = false, pressed = false)
                clipToOutline = true
                outlineProvider = RoundedOutlineProvider(dp(9).toFloat())
            }
            val sScroll = ScrollView(context).apply {
                isVerticalScrollBarEnabled = false
                overScrollMode = OVER_SCROLL_NEVER
            }
            val sList = LinearLayout(context).apply { orientation = VERTICAL }
            candidateState.t9Syllables.forEachIndexed { idx, syl ->
                if (idx > 0) {
                    sList.addView(
                        View(context).apply { setBackgroundColor(col(R.color.kb_key_func_shadow)) },
                        LayoutParams(LayoutParams.MATCH_PARENT, 1)
                    )
                }
                val tv = TextView(context).apply {
                    text = syl
                    gravity = Gravity.CENTER
                    applyImeTextStyle(16.5f)
                    setTextColor(col(R.color.kb_key_text))
                    setOnClickListener {
                        performKeyHaptic()
                        listener.onPinT9Syllable(syl)
                    }
                }
                sList.addView(tv, LayoutParams(LayoutParams.MATCH_PARENT, dp(42)))
            }
            sScroll.addView(sList, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
            sCard.addView(sScroll, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
            candidateExpandBody.addView(
                sCard,
                LayoutParams(dp(64), LayoutParams.MATCH_PARENT).apply { marginEnd = dp(6) }
            )
        }

        val gridScroll = ScrollView(context).apply { isVerticalScrollBarEnabled = false }
        val grid = LinearLayout(context).apply { orientation = VERTICAL }
        val cols = 4
        var i = 0
        while (i < cands.size) {
            val row = LinearLayout(context).apply { orientation = HORIZONTAL }
            for (c in 0 until cols) {
                val idx = i + c
                if (idx < cands.size) {
                    val isHl = idx == candidateState.highlighted
                    val tv = TextView(context).apply {
                        text = cands[idx]
                        gravity = Gravity.CENTER
                        maxLines = 1
                        ellipsize = TextUtils.TruncateAt.END
                        applyImeTextStyle(
                            17f,
                            if (isHl) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR
                        )
                        setTextColor(if (isHl) col(R.color.kb_cand_hl_text) else col(R.color.kb_key_text))
                        background = if (isHl) {
                            GradientDrawable().apply {
                                setColor(col(R.color.kb_cand_hl_bg))
                                cornerRadius = dp(8).toFloat()
                            }
                        } else {
                            makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
                        }
                        setOnClickListener {
                            performKeyHaptic()
                            expandedCandidates = false
                            listener.onCandidateSelected(idx)
                        }
                    }
                    row.addView(
                        tv,
                        LayoutParams(0, dp(42), 1f).apply {
                            if (c > 0) marginStart = dp(6)
                        }
                    )
                } else {
                    row.addView(
                        View(context),
                        LayoutParams(0, dp(42), 1f).apply {
                            if (c > 0) marginStart = dp(6)
                        }
                    )
                }
            }
            grid.addView(
                row,
                LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                    bottomMargin = dp(6)
                }
            )
            i += cols
        }
        gridScroll.addView(grid, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        candidateExpandBody.addView(gridScroll, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
    }

    // =========================================================================
    // Screenshots 2 & 3: Feature Menu Panel (⌃ + 云同步 pill + sliders + 2-page 4×2 cards)
    // =========================================================================

    private data class FeatureCardSpec(
        val title: String,
        val icon: WeIcon? = null,
        val glyph: String? = null,
        val isActive: Boolean = false,
        val onClick: () -> Unit
    )

    @SuppressLint("ClickableViewAccessibility")
    private fun renderMenuPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        // Top Bar (52dp): Left white circle `⌃`, Right white pill `云同步` + white circle sliders
        val bar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(6), dp(14), dp(6))
        }
        bar.addView(
            makeCircleIconButton(WeIcon.CHEVRON_UP, col(R.color.kb_key_text), iconDp = 20) {
                performKeyHaptic()
                setMode(mainKeyboardMode())
            },
            LayoutParams(dp(38), dp(38))
        )
        bar.addView(View(context), LayoutParams(0, 1, 1f))

        // White pill button: 云同步 (styled after Screenshot 2's 隔空传送 pill)
        val syncPill = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_circle_bg))
                cornerRadius = dp(19).toFloat()
            }
            setPadding(dp(16), 0, dp(16), 0)
        }
        val syncIcon = ImageView(context).apply {
            setImageDrawable(WeIconDrawable(WeIcon.SYNC_SEND, col(R.color.kb_icon_tint), 1.8f, density))
        }
        val syncTv = TextView(context).apply {
            text = syncBannerText
            applyImeTextStyle(14f)
            setTextColor(col(R.color.kb_icon_tint))
            maxLines = 1
        }
        syncPill.addView(syncIcon, LayoutParams(dp(17), dp(17)))
        syncPill.addView(syncTv, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT).apply {
            marginStart = dp(6)
        })
        syncPill.setOnClickListener {
            performKeyHaptic()
            syncBannerText = listener.onTriggerSync()
            syncTv.text = syncBannerText
            handler.postDelayed({
                syncBannerText = "云同步"
                if (mode == KeyboardMode.MENU) syncTv.text = syncBannerText
            }, 2200L)
        }
        bar.addView(syncPill, LayoutParams(LayoutParams.WRAP_CONTENT, dp(38)))

        bar.addView(
            makeCircleIconButton(WeIcon.SLIDERS, col(R.color.kb_icon_tint), iconDp = 19) {
                performKeyHaptic()
                listener.onOpenSettings()
            },
            LayoutParams(dp(38), dp(38)).apply { marginStart = dp(10) }
        )
        root.addView(bar, LayoutParams(LayoutParams.MATCH_PARENT, dp(52)))

        // 2 pages of 8 real HengIME feature cards
        val heightLabel = when (menuSnapshot.heightLevel) {
            0 -> "高度·紧凑"
            2 -> "高度·宽大"
            else -> "键盘调节"
        }
        val page1 = listOf(
            FeatureCardSpec("表情", icon = WeIcon.SMILEY) { setMode(KeyboardMode.EMOJI) },
            FeatureCardSpec("键盘选择", icon = WeIcon.GRID_9) { setMode(KeyboardMode.KEYBOARD_PICKER) },
            FeatureCardSpec("定制工具栏", icon = WeIcon.CUSTOMIZE) {
                customizePageIndex = 0
                setMode(KeyboardMode.CUSTOMIZE_TOOLBAR)
            },
            FeatureCardSpec("剪贴板", icon = WeIcon.CLIPBOARD) { setMode(KeyboardMode.CLIPBOARD) },
            FeatureCardSpec("常用语", icon = WeIcon.PHRASES) { setMode(KeyboardMode.PHRASES) },
            FeatureCardSpec("繁体输入", glyph = "繁", isActive = menuSnapshot.tradMode) {
                listener.onToggleTrad()
            },
            FeatureCardSpec(heightLabel, icon = WeIcon.HEIGHT_ADJUST) {
                listener.onCycleKeyboardHeight()
            },
            FeatureCardSpec("快打纠错", icon = WeIcon.SPARKLE, isActive = menuSnapshot.typoEnabled) {
                listener.onToggleTypoCorrection()
            }
        )
        val page2 = listOf(
            FeatureCardSpec("英文优先", glyph = "En", isActive = menuSnapshot.englishPriorityEnabled) {
                listener.onToggleEnglishPriority()
            },
            FeatureCardSpec("表情候选", icon = WeIcon.EMOJI_SPARK, isActive = menuSnapshot.emojiEnabled) {
                listener.onToggleEmojiCandidates()
            },
            FeatureCardSpec("按键震动", icon = WeIcon.HAPTIC, isActive = menuSnapshot.hapticEnabled) {
                listener.onToggleHaptic()
            },
            FeatureCardSpec("符号大全", icon = WeIcon.SYMBOLS) { setMode(KeyboardMode.SYMBOLS) },
            FeatureCardSpec("数字键盘", glyph = "123") { setMode(KeyboardMode.NUMPAD) },
            FeatureCardSpec(
                if (menuSnapshot.asciiMode) "切回中文" else "英文输入",
                glyph = if (menuSnapshot.asciiMode) "中" else "英",
                isActive = menuSnapshot.asciiMode
            ) {
                listener.onToggleLang()
                setMode(mainKeyboardMode())
            },
            FeatureCardSpec("全部设置", icon = WeIcon.SLIDERS) { listener.onOpenSettings() },
            FeatureCardSpec("收起键盘", icon = WeIcon.CHEVRON_DOWN) { listener.onHideKeyboard() }
        )

        val pages = listOf(page1, page2)
        val safePage = menuPageIndex.coerceIn(0, pages.lastIndex)
        menuPageIndex = safePage

        var updateDots: ((Int) -> Unit)? = null
        val pager = SmoothHorizontalPager(context, initialPage = safePage) { settled ->
            menuPageIndex = settled
            updateDots?.invoke(settled)
        }
        pages.forEach { items ->
            val pageGrid = LinearLayout(context).apply {
                orientation = VERTICAL
                gravity = Gravity.CENTER
                setPadding(dp(18), dp(12), dp(18), dp(6))
            }
            for (r in 0..1) {
                val row = LinearLayout(context).apply { orientation = HORIZONTAL }
                for (c in 0..3) {
                    val spec = items[r * 4 + c]
                    val card = buildFeatureCard(spec)
                    row.addView(
                        card,
                        LayoutParams(0, LayoutParams.MATCH_PARENT, 1f).apply {
                            if (c > 0) marginStart = dp(12)
                        }
                    )
                }
                pageGrid.addView(
                    row,
                    LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                        if (r > 0) topMargin = dp(12)
                    }
                )
            }
            pager.addView(pageGrid)
        }
        root.addView(pager, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        // Bottom page dots (Screenshot 2 & 3 style, synchronized smoothly with pager)
        val dots = createPageDots(count = pages.size, initialActive = safePage) { target ->
            pager.smoothScrollToPage(target)
        }
        updateDots = dots.second
        root.addView(dots.first, LayoutParams(LayoutParams.MATCH_PARENT, dp(34)))

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    private fun buildFeatureCard(spec: FeatureCardSpec): View {
        val cardBgColor = if (spec.isActive) col(R.color.kb_cand_hl_bg) else col(R.color.kb_panel_card)
        val iconColor = if (spec.isActive) col(R.color.kb_cand_hl_text) else col(R.color.kb_key_text)
        val labelColor = if (spec.isActive) col(R.color.kb_cand_hl_text) else col(R.color.brand_text_secondary)

        val card = LinearLayout(context).apply {
            orientation = VERTICAL
            gravity = Gravity.CENTER
            background = GradientDrawable().apply {
                setColor(cardBgColor)
                cornerRadius = dp(16).toFloat()
            }
            setPadding(dp(4), dp(8), dp(4), dp(8))
            setOnClickListener {
                performKeyHaptic()
                spec.onClick()
            }
        }
        if (spec.icon != null) {
            val iv = ImageView(context).apply {
                setImageDrawable(WeIconDrawable(spec.icon, iconColor, 2.0f, density))
            }
            card.addView(iv, LayoutParams(dp(26), dp(26)))
        } else {
            val tv = TextView(context).apply {
                text = spec.glyph ?: ""
                gravity = Gravity.CENTER
                applyImeTextStyle(20f, HengFonts.Weight.BOLD)
                setTextColor(iconColor)
            }
            card.addView(tv, LayoutParams(LayoutParams.WRAP_CONTENT, dp(26)))
        }
        val label = TextView(context).apply {
            text = spec.title
            gravity = Gravity.CENTER
            applyImeTextStyle(11.5f)
            setTextColor(labelColor)
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
        }
        card.addView(
            label,
            LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(6)
            }
        )
        return card
    }

    // =========================================================================
    // Screenshot 4: Emoji Panel (Header + 5×8 Grid + Green ← Pill + 7 Icons + ⌫)
    // =========================================================================

    private fun renderEmojiPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        val cats = KeyboardLayout.emojiCategories
        val safeCat = emojiCategoryIndex.coerceIn(0, cats.lastIndex)
        emojiCategoryIndex = safeCat
        val cat = cats[safeCat]

        val recent = if (safeCat == 0) listener.onRequestRecentEmojis() else emptyList()
        val displayEmojis = if (safeCat == 0 && recent.isNotEmpty()) {
            (recent + cat.items.filterNot { it in recent }).take(40)
        } else {
            cat.items
        }

        // Top subtle header (Screenshot 4: left "常用", right subtle action)
        val header = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(6), dp(16), dp(2))
        }
        header.addView(
            TextView(context).apply {
                text = cat.title
                applyImeTextStyle(13.5f)
                setTextColor(col(R.color.brand_text_secondary))
            },
            LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f)
        )
        if (safeCat == 0 && recent.isNotEmpty()) {
            header.addView(
                TextView(context).apply {
                    text = "清空最近"
                    applyImeTextStyle(12.5f)
                    setTextColor(col(R.color.brand_text_secondary))
                    setPadding(dp(8), dp(2), dp(4), dp(2))
                    setOnClickListener {
                        performKeyHaptic()
                        listener.onClearRecentEmojis()
                        renderEmojiPanel()
                    }
                },
                LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)
            )
        }
        root.addView(header, LayoutParams(LayoutParams.MATCH_PARENT, dp(32)))

        // Dense 8-column scrollable emoji grid (5 visible rows, matching Screenshot 4 density)
        val scroll = ScrollView(context).apply {
            isVerticalScrollBarEnabled = false
            overScrollMode = OVER_SCROLL_NEVER
        }
        val grid = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(dp(8), dp(2), dp(8), dp(4))
        }
        val cols = 8
        var i = 0
        while (i < displayEmojis.size) {
            val row = LinearLayout(context).apply { orientation = HORIZONTAL }
            for (c in 0 until cols) {
                val idx = i + c
                if (idx < displayEmojis.size) {
                    val em = displayEmojis[idx]
                    val tv = TextView(context).apply {
                        text = em
                        gravity = Gravity.CENTER
                        applyImeTextStyle(25f)
                        setOnClickListener {
                            performKeyHaptic()
                            listener.onRecordRecentEmoji(em)
                            listener.onDirectCommit(em)
                        }
                    }
                    row.addView(tv, LayoutParams(0, dp(45), 1f))
                } else {
                    row.addView(View(context), LayoutParams(0, dp(45), 1f))
                }
            }
            grid.addView(row, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
            i += cols
        }
        scroll.addView(grid, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        root.addView(scroll, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        // Bottom bar (Screenshot 4 exact layout): Green ← pill | 7 category icons | ⌫
        val bottomBar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(4), dp(10), dp(8))
        }
        bottomBar.addView(
            makeGreenBackPill {
                performKeyHaptic()
                setMode(mainKeyboardMode())
            },
            LayoutParams(dp(54), dp(36))
        )

        val tabsRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
        }
        cats.forEachIndexed { idx, ec ->
            val selected = idx == safeCat
            val tabBox = FrameLayout(context).apply {
                background = if (selected) {
                    GradientDrawable().apply {
                        shape = GradientDrawable.OVAL
                        setColor(col(R.color.kb_key_func_bg))
                        alpha = 150
                    }
                } else {
                    null
                }
                setOnClickListener {
                    performKeyHaptic()
                    emojiCategoryIndex = idx
                    renderEmojiPanel()
                }
            }
            val iv = ImageView(context).apply {
                setImageDrawable(
                    WeIconDrawable(
                        ec.icon,
                        if (selected) col(R.color.kb_key_text) else col(R.color.kb_icon_tint),
                        1.85f,
                        density
                    )
                )
            }
            tabBox.addView(iv, FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER))
            val slot = FrameLayout(context)
            slot.addView(tabBox, FrameLayout.LayoutParams(dp(34), dp(34), Gravity.CENTER))
            tabsRow.addView(slot, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
        }
        bottomBar.addView(
            tabsRow,
            LayoutParams(0, dp(38), 1f).apply {
                marginStart = dp(4)
                marginEnd = dp(4)
            }
        )

        // Right outlined backspace button with long-press repeat
        val bsView = buildPanelBackspaceIcon()
        bottomBar.addView(bsView, LayoutParams(dp(38), dp(36)))

        root.addView(bottomBar, LayoutParams(LayoutParams.MATCH_PARENT, dp(48)))
        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    // =========================================================================
    // Screenshot 5: 定制工具栏 (Green ✓ + Pinned Circles w/ `-` Badges + White Sheet)
    // =========================================================================

    @SuppressLint("ClickableViewAccessibility")
    private fun renderCustomizeToolbarPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        val pinned = toolbarItemIds.mapNotNull { ToolbarTool.fromId(it) }.take(ToolbarTool.MAX_PINNED)

        // Top bar (52dp): Left solid green ✓ circle, Right pinned white circles with `-` top-right badge
        val top = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(4), dp(12), dp(4))
        }
        val doneCircle = FrameLayout(context).apply {
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(col(R.color.brand_primary))
            }
            setOnClickListener {
                performKeyHaptic()
                setMode(mainKeyboardMode())
            }
        }
        doneCircle.addView(
            ImageView(context).apply {
                setImageDrawable(WeIconDrawable(WeIcon.CHECK, Color.WHITE, 2.3f, density))
            },
            FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER)
        )
        top.addView(doneCircle, LayoutParams(dp(38), dp(38)))
        top.addView(View(context), LayoutParams(0, 1, 1f))

        pinned.forEachIndexed { idx, tool ->
            val slot = FrameLayout(context).apply {
                setOnClickListener {
                    performKeyHaptic()
                    val next = toolbarItemIds.filterNot { it == tool.id }
                    toolbarItemIds = next
                    listener.onUpdateToolbarItems(next)
                    renderCustomizeToolbarPanel()
                }
            }
            val circle = FrameLayout(context).apply {
                background = makeCircleDrawable(col(R.color.kb_circle_bg), pressed = false)
            }
            val topGlyph = makeToolGlyphView(tool, col(R.color.kb_icon_tint), iconDp = 19, textSp = 15f)
            circle.addView(
                topGlyph,
                toolGlyphLayoutParams(tool, iconDp = 19)
            )
            slot.addView(circle, FrameLayout.LayoutParams(dp(36), dp(36), Gravity.CENTER))

            // Small gray circular `-` badge at top-right (exact Screenshot 5 look)
            val minusBadge = TextView(context).apply {
                text = "−"
                gravity = Gravity.CENTER
                includeFontPadding = false
                applyImeTextStyle(11f, HengFonts.Weight.BOLD)
                setTextColor(Color.WHITE)
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(col(R.color.kb_badge_minus))
                }
            }
            slot.addView(
                minusBadge,
                FrameLayout.LayoutParams(dp(15), dp(15), Gravity.TOP or Gravity.END)
            )
            top.addView(
                slot,
                LayoutParams(dp(44), dp(44)).apply {
                    if (idx > 0) marginStart = dp(4)
                }
            )
        }
        root.addView(top, LayoutParams(LayoutParams.MATCH_PARENT, dp(52)))

        // Center large white rounded sheet (18dp radius, Screenshot 5 style) with smooth horizontal paging
        val allTools = ToolbarTool.entries
        val pageSize = 8
        val pageCount = ((allTools.size + pageSize - 1) / pageSize).coerceAtLeast(1)
        val safePage = customizePageIndex.coerceIn(0, pageCount - 1)
        customizePageIndex = safePage

        val sheetFrame = FrameLayout(context).apply {
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_panel_sheet))
                cornerRadius = dp(18).toFloat()
            }
            clipToOutline = true
            outlineProvider = RoundedOutlineProvider(dp(18).toFloat())
        }
        var updateCustomizeDots: ((Int) -> Unit)? = null
        val pager = SmoothHorizontalPager(context, initialPage = safePage) { settled ->
            customizePageIndex = settled
            updateCustomizeDots?.invoke(settled)
        }

        for (p in 0 until pageCount) {
            val pageItems = allTools.subList(p * pageSize, minOf((p + 1) * pageSize, allTools.size))
            val pageCol = LinearLayout(context).apply {
                orientation = VERTICAL
                gravity = Gravity.CENTER
                setPadding(dp(12), dp(14), dp(12), dp(14))
            }
            for (r in 0..1) {
                val row = LinearLayout(context).apply { orientation = HORIZONTAL }
                for (c in 0..3) {
                    val idx = r * 4 + c
                    if (idx < pageItems.size) {
                        val tool = pageItems[idx]
                        val isPinned = tool.id in toolbarItemIds
                        val itemCol = LinearLayout(context).apply {
                            orientation = VERTICAL
                            gravity = Gravity.CENTER
                            setOnClickListener {
                                performKeyHaptic()
                                val next = if (isPinned) {
                                    toolbarItemIds.filterNot { it == tool.id }
                                } else {
                                    if (toolbarItemIds.size >= ToolbarTool.MAX_PINNED) {
                                        toolbarItemIds.drop(1) + tool.id
                                    } else {
                                        toolbarItemIds + tool.id
                                    }
                                }
                                toolbarItemIds = next
                                listener.onUpdateToolbarItems(next)
                                renderCustomizeToolbarPanel()
                            }
                        }
                        val circleBg = if (isPinned) col(R.color.kb_cand_hl_bg) else col(R.color.kb_panel_card)
                        val tint = if (isPinned) col(R.color.kb_cand_hl_text) else col(R.color.kb_icon_tint)
                        val circle = FrameLayout(context).apply {
                            background = GradientDrawable().apply {
                                shape = GradientDrawable.OVAL
                                setColor(circleBg)
                            }
                        }
                        circle.addView(
                            makeToolGlyphView(tool, tint, iconDp = 23, textSp = 17f),
                            toolGlyphLayoutParams(tool, iconDp = 23)
                        )
                        itemCol.addView(circle, LayoutParams(dp(50), dp(50)))
                        itemCol.addView(
                            TextView(context).apply {
                                text = tool.label
                                gravity = Gravity.CENTER
                                applyImeTextStyle(11.5f)
                                setTextColor(if (isPinned) col(R.color.kb_cand_hl_text) else col(R.color.brand_text_secondary))
                                maxLines = 1
                            },
                            LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                                topMargin = dp(6)
                            }
                        )
                        row.addView(itemCol, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
                    } else {
                        row.addView(View(context), LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
                    }
                }
                pageCol.addView(
                    row,
                    LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                        if (r > 0) topMargin = dp(8)
                    }
                )
            }
            pager.addView(pageCol)
        }

        sheetFrame.addView(
            pager,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
        root.addView(
            sheetFrame,
            LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f).apply {
                marginStart = dp(12)
                marginEnd = dp(12)
                topMargin = dp(6)
                bottomMargin = dp(4)
            }
        )

        val dots = createPageDots(count = pageCount, initialActive = safePage) { target ->
            pager.smoothScrollToPage(target)
        }
        updateCustomizeDots = dots.second
        root.addView(dots.first, LayoutParams(LayoutParams.MATCH_PARENT, dp(32)))

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    // =========================================================================
    // In-Keyboard Picker: 键盘选择 (中文九键 / 雾凇26键全拼 / 7种双拼)
    // =========================================================================

    private fun renderKeyboardPickerPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        root.addView(
            buildSubPanelTopBar(title = "键盘选择", onClose = { setMode(mainKeyboardMode()) }),
            LayoutParams(LayoutParams.MATCH_PARENT, dp(50))
        )

        val schemas: List<SchemaItem> = HengEngine.getSchemas()
        val scroll = ScrollView(context).apply { isVerticalScrollBarEnabled = false }
        val list = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(dp(12), dp(4), dp(12), dp(10))
        }

        val cols = 2
        var i = 0
        while (i < schemas.size) {
            val row = LinearLayout(context).apply { orientation = HORIZONTAL }
            for (c in 0 until cols) {
                val idx = i + c
                if (idx < schemas.size) {
                    val schema = schemas[idx]
                    val active = schema.id == menuSnapshot.schemaId
                    val card = LinearLayout(context).apply {
                        orientation = HORIZONTAL
                        gravity = Gravity.CENTER_VERTICAL
                        background = GradientDrawable().apply {
                            setColor(if (active) col(R.color.kb_cand_hl_bg) else col(R.color.kb_panel_sheet))
                            cornerRadius = dp(12).toFloat()
                        }
                        setPadding(dp(14), dp(12), dp(12), dp(12))
                        setOnClickListener {
                            performKeyHaptic()
                            listener.onSelectSchema(schema.id)
                        }
                    }
                    card.addView(
                        TextView(context).apply {
                            text = schema.name
                            applyImeTextStyle(
                                14.5f,
                                if (active) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR
                            )
                            setTextColor(if (active) col(R.color.kb_cand_hl_text) else col(R.color.kb_key_text))
                            maxLines = 1
                            ellipsize = TextUtils.TruncateAt.END
                        },
                        LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f)
                    )
                    if (active) {
                        card.addView(
                            ImageView(context).apply {
                                setImageDrawable(WeIconDrawable(WeIcon.CHECK, col(R.color.kb_cand_hl_text), 2.2f, density))
                            },
                            LayoutParams(dp(18), dp(18))
                        )
                    }
                    row.addView(
                        card,
                        LayoutParams(0, dp(48), 1f).apply {
                            if (c > 0) marginStart = dp(8)
                        }
                    )
                } else {
                    row.addView(
                        View(context),
                        LayoutParams(0, dp(48), 1f).apply {
                            if (c > 0) marginStart = dp(8)
                        }
                    )
                }
            }
            list.addView(
                row,
                LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                    bottomMargin = dp(8)
                }
            )
            i += cols
        }
        scroll.addView(list, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        root.addView(scroll, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    // =========================================================================
    // Categorized Symbols Panel
    // =========================================================================

    private fun renderSymbolsPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        val cats = KeyboardLayout.symbolCategories
        val safeCat = symbolCategoryIndex.coerceIn(0, cats.lastIndex)
        symbolCategoryIndex = safeCat

        // Category tab bar
        val tabBar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(8), dp(10), dp(4))
        }
        cats.forEachIndexed { idx, cat ->
            val selected = idx == safeCat
            val tab = TextView(context).apply {
                text = cat.title
                gravity = Gravity.CENTER
                applyImeTextStyle(
                    14f,
                    if (selected) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR
                )
                setTextColor(if (selected) col(R.color.kb_cand_hl_text) else col(R.color.kb_icon_tint))
                background = GradientDrawable().apply {
                    setColor(if (selected) col(R.color.kb_cand_hl_bg) else col(R.color.kb_circle_bg))
                    cornerRadius = dp(16).toFloat()
                }
                setOnClickListener {
                    performKeyHaptic()
                    symbolCategoryIndex = idx
                    renderSymbolsPanel()
                }
            }
            tabBar.addView(
                tab,
                LayoutParams(0, dp(34), 1f).apply {
                    if (idx > 0) marginStart = dp(6)
                }
            )
        }
        root.addView(tabBar, LayoutParams(LayoutParams.MATCH_PARENT, dp(48)))

        // 5-col grid of crisp white symbol keys
        val scroll = ScrollView(context).apply { isVerticalScrollBarEnabled = false }
        val grid = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(dp(8), dp(4), dp(8), dp(4))
        }
        val items = cats[safeCat].items
        val cols = 5
        var i = 0
        while (i < items.size) {
            val row = LinearLayout(context).apply { orientation = HORIZONTAL }
            for (c in 0 until cols) {
                val idx = i + c
                if (idx < items.size) {
                    val sym = items[idx]
                    val tv = TextView(context).apply {
                        text = sym
                        gravity = Gravity.CENTER
                        applyImeTextStyle(18.5f)
                        setTextColor(col(R.color.kb_key_text))
                        background = makeKeyDrawable(isFunction = false, isAccent = false, pressed = false)
                        setOnClickListener {
                            performKeyHaptic()
                            listener.onDirectCommit(sym)
                        }
                    }
                    row.addView(
                        tv,
                        LayoutParams(0, dp(42), 1f).apply {
                            if (c > 0) marginStart = dp(5)
                        }
                    )
                } else {
                    row.addView(
                        View(context),
                        LayoutParams(0, dp(42), 1f).apply {
                            if (c > 0) marginStart = dp(5)
                        }
                    )
                }
            }
            grid.addView(
                row,
                LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                    bottomMargin = dp(5)
                }
            )
            i += cols
        }
        scroll.addView(grid, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        root.addView(scroll, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        root.addView(
            buildSimpleBottomBar(
                onBack = { setMode(mainKeyboardMode()) },
                showBackspace = true
            ),
            LayoutParams(LayoutParams.MATCH_PARENT, dp(48))
        )

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    // =========================================================================
    // Clipboard & Quick Phrases Panels
    // =========================================================================

    private fun renderClipboardPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }
        val refreshPill = TextView(context).apply {
            text = "刷新云端"
            gravity = Gravity.CENTER
            applyImeTextStyle(12.5f, HengFonts.Weight.MEDIUM)
            setTextColor(col(R.color.kb_cand_hl_text))
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_cand_hl_bg))
                cornerRadius = dp(16).toFloat()
            }
            setPadding(dp(12), 0, dp(12), 0)
            setOnClickListener {
                performKeyHaptic()
                listener.onRefreshCloudClipboard()
            }
        }
        root.addView(
            buildSubPanelTopBar(title = "云剪贴板", trailing = refreshPill, onClose = { setMode(mainKeyboardMode()) }),
            LayoutParams(LayoutParams.MATCH_PARENT, dp(50))
        )

        val clips = listener.onRequestClipboardItems()
        val scroll = ScrollView(context).apply { isVerticalScrollBarEnabled = false }
        val list = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(dp(12), dp(2), dp(12), dp(8))
        }
        if (clips.isEmpty()) {
            list.addView(
                TextView(context).apply {
                    text = "暂无剪贴板记录\n本机复制或在其他设备复制后会自动出现在这里"
                    gravity = Gravity.CENTER
                    applyImeTextStyle(14f)
                    setTextColor(col(R.color.brand_text_secondary))
                    setPadding(dp(16), dp(52), dp(16), dp(24))
                },
                LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT)
            )
        } else {
            clips.forEach { item ->
                val card = LinearLayout(context).apply {
                    orientation = VERTICAL
                    background = GradientDrawable().apply {
                        setColor(if (item.pinned) col(R.color.kb_cand_hl_bg) else col(R.color.kb_panel_sheet))
                        cornerRadius = dp(12).toFloat()
                    }
                    setPadding(dp(13), dp(10), dp(13), dp(10))
                    if (item.decryptOk && item.text.isNotEmpty()) {
                        setOnClickListener {
                            performKeyHaptic()
                            listener.onDirectCommit(item.text)
                            setMode(mainKeyboardMode())
                        }
                    }
                }

                // Meta row: source device + time + cloud actions (Pin / Delete)
                val metaRow = LinearLayout(context).apply {
                    orientation = HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                }
                val timePart = formatRelativeTimeSec(item.createdAt)
                val badgeText = buildString {
                    if (item.pinned) append("置顶 · ")
                    append(item.sourceLabel)
                    if (timePart.isNotEmpty()) append(" · ").append(timePart)
                }
                metaRow.addView(
                    TextView(context).apply {
                        text = badgeText
                        applyImeTextStyle(11.5f, if (item.pinned) HengFonts.Weight.MEDIUM else HengFonts.Weight.REGULAR)
                        setTextColor(if (item.pinned || item.isRemote) col(R.color.kb_cand_hl_text) else col(R.color.brand_text_secondary))
                        maxLines = 1
                        ellipsize = TextUtils.TruncateAt.END
                    },
                    LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f)
                )
                val cid = item.cloudId
                if (cid != null) {
                    metaRow.addView(
                        TextView(context).apply {
                            text = if (item.pinned) "取消置顶" else "置顶"
                            applyImeTextStyle(11.5f, HengFonts.Weight.MEDIUM)
                            setTextColor(col(R.color.kb_cand_hl_text))
                            setPadding(dp(8), dp(2), dp(8), dp(2))
                            setOnClickListener {
                                performKeyHaptic()
                                listener.onTogglePinCloudClip(cid, !item.pinned)
                            }
                        },
                        LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)
                    )
                    metaRow.addView(
                        TextView(context).apply {
                            text = "删除"
                            applyImeTextStyle(11.5f)
                            setTextColor(col(R.color.brand_text_secondary))
                            setPadding(dp(6), dp(2), dp(2), dp(2))
                            setOnClickListener {
                                performKeyHaptic()
                                listener.onDeleteCloudClip(cid)
                            }
                        },
                        LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)
                    )
                }
                card.addView(metaRow, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))

                val contentView = TextView(context).apply {
                    text = if (item.decryptOk) item.text else "🔒 口令不匹配，请在衡输入法设置中核对剪贴板加密口令"
                    maxLines = 3
                    ellipsize = TextUtils.TruncateAt.END
                    applyImeTextStyle(14.5f)
                    setTextColor(if (item.decryptOk) col(R.color.kb_key_text) else col(R.color.brand_text_secondary))
                    setPadding(0, dp(4), 0, 0)
                }
                card.addView(contentView, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))

                list.addView(
                    card,
                    LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                        bottomMargin = dp(8)
                    }
                )
            }
        }
        scroll.addView(list, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        root.addView(scroll, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    private fun formatRelativeTimeSec(createdAtSec: Long): String {
        if (createdAtSec <= 0L) return ""
        val diff = (System.currentTimeMillis() / 1000L) - createdAtSec
        return when {
            diff < 60L -> "刚刚"
            diff < 3600L -> "${diff / 60L}分钟前"
            diff < 86400L -> "${diff / 3600L}小时前"
            else -> "${diff / 86400L}天前"
        }
    }

    private fun renderPhrasesPanel() {
        panelOverlay.removeAllViews()
        val root = LinearLayout(context).apply {
            orientation = VERTICAL
            setBackgroundColor(col(R.color.kb_bg))
        }

        val addPill = TextView(context).apply {
            text = "+ 存剪贴板"
            gravity = Gravity.CENTER
            applyImeTextStyle(12.5f, HengFonts.Weight.MEDIUM)
            setTextColor(col(R.color.kb_cand_hl_text))
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_cand_hl_bg))
                cornerRadius = dp(16).toFloat()
            }
            setPadding(dp(12), 0, dp(12), 0)
            setOnClickListener {
                performKeyHaptic()
                listener.onAddQuickPhraseFromClipboard()
                renderPhrasesPanel()
            }
        }
        root.addView(
            buildSubPanelTopBar(title = "常用语", trailing = addPill, onClose = { setMode(mainKeyboardMode()) }),
            LayoutParams(LayoutParams.MATCH_PARENT, dp(50))
        )

        val phrases = listener.onRequestQuickPhrases()
        val scroll = ScrollView(context).apply { isVerticalScrollBarEnabled = false }
        val list = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(dp(12), dp(2), dp(12), dp(8))
        }
        if (phrases.isEmpty()) {
            list.addView(
                TextView(context).apply {
                    text = "暂无常用语\n可复制一句话后点击右上角“+ 存剪贴板”添加"
                    gravity = Gravity.CENTER
                    applyImeTextStyle(14f)
                    setTextColor(col(R.color.brand_text_secondary))
                    setPadding(dp(16), dp(48), dp(16), dp(24))
                },
                LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT)
            )
        } else {
            phrases.forEach { phrase ->
                val card = TextView(context).apply {
                    text = phrase
                    maxLines = 2
                    ellipsize = TextUtils.TruncateAt.END
                    applyImeTextStyle(14.5f)
                    setTextColor(col(R.color.kb_key_text))
                    background = GradientDrawable().apply {
                        setColor(col(R.color.kb_panel_sheet))
                        cornerRadius = dp(12).toFloat()
                    }
                    setPadding(dp(14), dp(12), dp(14), dp(12))
                    setOnClickListener {
                        performKeyHaptic()
                        listener.onDirectCommit(phrase)
                        setMode(mainKeyboardMode())
                    }
                    setOnLongClickListener {
                        performKeyHaptic()
                        listener.onRemoveQuickPhrase(phrase)
                        renderPhrasesPanel()
                        true
                    }
                }
                list.addView(
                    card,
                    LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                        bottomMargin = dp(8)
                    }
                )
            }
        }
        scroll.addView(list, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        root.addView(scroll, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        panelOverlay.addView(
            root,
            FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
        )
    }

    // =========================================================================
    // Reusable UI Primitives
    // =========================================================================

    private fun buildSubPanelTopBar(title: String, trailing: View? = null, onClose: () -> Unit): View {
        val bar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(6), dp(12), dp(4))
        }
        bar.addView(
            makeCircleIconButton(WeIcon.CHEVRON_UP, col(R.color.kb_key_text), iconDp = 20) {
                performKeyHaptic()
                onClose()
            },
            LayoutParams(dp(38), dp(38))
        )
        bar.addView(
            TextView(context).apply {
                text = title
                applyImeTextStyle(15.5f, HengFonts.Weight.MEDIUM)
                setTextColor(col(R.color.kb_key_text))
                setPadding(dp(12), 0, dp(8), 0)
            },
            LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f)
        )
        if (trailing != null) {
            bar.addView(trailing, LayoutParams(LayoutParams.WRAP_CONTENT, dp(32)))
        }
        return bar
    }

    private fun buildSimpleBottomBar(onBack: () -> Unit, showBackspace: Boolean): View {
        val bar = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(4), dp(10), dp(8))
        }
        bar.addView(makeGreenBackPill {
            performKeyHaptic()
            onBack()
        }, LayoutParams(dp(54), dp(36)))
        bar.addView(View(context), LayoutParams(0, 1, 1f))
        if (showBackspace) {
            bar.addView(buildPanelBackspaceIcon(), LayoutParams(dp(42), dp(36)))
        }
        return bar
    }

    private fun makeGreenBackPill(onClick: () -> Unit): View {
        val box = FrameLayout(context).apply {
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_key_accent_bg))
                cornerRadius = dp(9).toFloat()
            }
            setOnClickListener { onClick() }
        }
        box.addView(
            ImageView(context).apply {
                setImageDrawable(WeIconDrawable(WeIcon.BACK_ARROW, Color.WHITE, 2.2f, density))
            },
            FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER)
        )
        return box
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildPanelBackspaceIcon(): View {
        val box = FrameLayout(context)
        box.addView(
            ImageView(context).apply {
                setImageDrawable(WeIconDrawable(WeIcon.BACKSPACE, col(R.color.kb_key_text), 2.0f, density))
            },
            FrameLayout.LayoutParams(dp(23), dp(23), Gravity.CENTER)
        )
        box.setOnTouchListener { _, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    performKeyHaptic()
                    listener.onKey(KeySpec("⌫", KeyAction.BACKSPACE, isFunction = true))
                    startBackspaceRepeat()
                    true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    stopBackspaceRepeat()
                    true
                }
                else -> false
            }
        }
        return box
    }

    private fun makeCircleIconButton(
        icon: WeIcon,
        tintColor: Int,
        iconDp: Int = 20,
        onClick: () -> Unit
    ): View {
        val box = FrameLayout(context).apply {
            background = makeCircleDrawable(col(R.color.kb_circle_bg), pressed = false)
            setOnClickListener { onClick() }
        }
        box.addView(
            ImageView(context).apply {
                setImageDrawable(WeIconDrawable(icon, tintColor, 2.0f, density))
            },
            FrameLayout.LayoutParams(dp(iconDp), dp(iconDp), Gravity.CENTER)
        )
        return box
    }

    private fun makeCircleTextButton(
        text: String,
        textColor: Int,
        textSp: Float,
        bold: Boolean = false,
        onClick: () -> Unit
    ): View {
        return TextView(context).apply {
            this.text = text
            gravity = Gravity.CENTER
            includeFontPadding = false
            applyImeTextStyle(
                textSp,
                if (bold) HengFonts.Weight.BOLD else HengFonts.Weight.MEDIUM
            )
            setTextColor(textColor)
            background = makeCircleDrawable(col(R.color.kb_circle_bg), pressed = false)
            setOnClickListener { onClick() }
        }
    }

    private fun toolGlyphLayoutParams(tool: ToolbarTool, iconDp: Int): FrameLayout.LayoutParams =
        if (tool.icon != null) {
            FrameLayout.LayoutParams(dp(iconDp), dp(iconDp), Gravity.CENTER)
        } else {
            FrameLayout.LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, Gravity.CENTER)
        }

    private fun makeToolGlyphView(tool: ToolbarTool, tint: Int, iconDp: Int, textSp: Float): View {
        return when {
            tool == ToolbarTool.TRAD -> TextView(context).apply {
                text = "繁"
                gravity = Gravity.CENTER
                includeFontPadding = false
                applyImeTextStyle(textSp, HengFonts.Weight.MEDIUM)
                setTextColor(tint)
            }
            tool == ToolbarTool.NUMPAD -> TextView(context).apply {
                text = "123"
                gravity = Gravity.CENTER
                includeFontPadding = false
                applyImeTextStyle(textSp - 2.5f, HengFonts.Weight.BOLD)
                setTextColor(tint)
            }
            tool.icon != null -> ImageView(context).apply {
                scaleType = ImageView.ScaleType.FIT_CENTER
                setImageDrawable(WeIconDrawable(tool.icon, tint, 2.0f, density, dp(iconDp)))
            }
            else -> View(context)
        }
    }

    /**
     * WeType-style keyboard cursor trackpad container:
     * Pressing anywhere in the keyboard key area (center grid OR spacebar) and dragging
     * horizontally left/right intercepts the touch (cancelling the underlying key so nothing
     * stray is typed) and glides the text cursor smoothly character by character.
     */
    private inner class CursorTrackpadContainer(context: Context) : LinearLayout(context) {
        private var activePointerId: Int = MotionEvent.INVALID_POINTER_ID
        private var downX: Float = 0f
        private var downY: Float = 0f
        private var lastStepX: Float = 0f
        private var startedOnSpace: Boolean = false
        private var trackingPotentialDrag: Boolean = false
        private var draggingCursor: Boolean = false
        private var multiTouchAborted: Boolean = false

        private val centerTriggerPx: Float get() = maxOf(touchSlop * 1.5f, dp(20).toFloat())
        private val spaceTriggerPx: Float get() = maxOf(touchSlop * 1.1f, dp(14).toFloat())
        private val verticalAbortPx: Float get() = dp(20).toFloat()
        private val stepPx: Float get() = dp(14).toFloat()

        private fun isPointInSpaceKey(containerX: Float, containerY: Float): Boolean {
            val sp = spaceKeyView ?: return false
            if (!sp.isAttachedToWindow || sp.width <= 0 || sp.height <= 0) return false
            val cLoc = IntArray(2)
            val sLoc = IntArray(2)
            getLocationInWindow(cLoc)
            sp.getLocationInWindow(sLoc)
            val rx = cLoc[0] + containerX - sLoc[0]
            val ry = cLoc[1] + containerY - sLoc[1]
            return rx >= 0f && rx <= sp.width && ry >= 0f && ry <= sp.height
        }

        override fun onInterceptTouchEvent(ev: MotionEvent): Boolean {
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    draggingCursor = false
                    multiTouchAborted = false
                    val canTrack = !candidateState.isComposing && isKeyGridMode(mode)
                    trackingPotentialDrag = canTrack
                    if (canTrack) {
                        activePointerId = ev.getPointerId(0)
                        downX = ev.x
                        downY = ev.y
                        lastStepX = ev.x
                        startedOnSpace = isPointInSpaceKey(ev.x, ev.y)
                    } else {
                        activePointerId = MotionEvent.INVALID_POINTER_ID
                    }
                    return false
                }
                MotionEvent.ACTION_POINTER_DOWN -> {
                    if (!draggingCursor) {
                        multiTouchAborted = true
                        trackingPotentialDrag = false
                    }
                    return false
                }
                MotionEvent.ACTION_MOVE -> {
                    if (!trackingPotentialDrag || multiTouchAborted || candidateState.isComposing) {
                        return false
                    }
                    val pIdx = ev.findPointerIndex(activePointerId)
                    if (pIdx < 0) return false
                    val curX = ev.getX(pIdx)
                    val curY = ev.getY(pIdx)
                    val dx = curX - downX
                    val dy = curY - downY

                    // Yield to vertical swipe-up (digits/symbols) or vertical scroll in left column
                    if (abs(dy) >= verticalAbortPx && abs(dy) > abs(dx) * 1.2f) {
                        trackingPotentialDrag = false
                        return false
                    }

                    val trigger = if (startedOnSpace) spaceTriggerPx else centerTriggerPx
                    if (abs(dx) >= trigger && abs(dx) > abs(dy) * 1.35f) {
                        draggingCursor = true
                        lastStepX = curX
                        dismissPreview()
                        val initialStep = if (dx < 0f) -1 else 1
                        showCursorTrackpadOverlay(initialStep)
                        if (listener.onMoveCursor(initialStep)) {
                            performCursorTickHaptic()
                        }
                        return true
                    }
                    return false
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    trackingPotentialDrag = false
                    draggingCursor = false
                    activePointerId = MotionEvent.INVALID_POINTER_ID
                    return false
                }
                else -> return false
            }
        }

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouchEvent(ev: MotionEvent): Boolean {
            if (!draggingCursor) return super.onTouchEvent(ev)
            when (ev.actionMasked) {
                MotionEvent.ACTION_MOVE -> {
                    val pIdx = ev.findPointerIndex(activePointerId)
                    if (pIdx >= 0) {
                        val curX = ev.getX(pIdx)
                        val deltaX = curX - lastStepX
                        val steps = (deltaX / stepPx).toInt()
                        if (steps != 0) {
                            lastStepX += steps * stepPx
                            showCursorTrackpadOverlay(if (steps < 0) -1 else 1)
                            if (listener.onMoveCursor(steps)) {
                                performCursorTickHaptic()
                            }
                        }
                    }
                    return true
                }
                MotionEvent.ACTION_POINTER_UP -> {
                    val idx = ev.actionIndex
                    if (ev.getPointerId(idx) == activePointerId) {
                        finishDrag()
                    }
                    return true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    finishDrag()
                    return true
                }
            }
            return true
        }

        private fun finishDrag() {
            draggingCursor = false
            trackingPotentialDrag = false
            activePointerId = MotionEvent.INVALID_POINTER_ID
            hideCursorTrackpadOverlay()
        }
    }

    /**
     * Smooth gesture-following horizontal pager laying all pages side-by-side with 1:1 finger tracking,
     * edge rubber-banding, fling velocity detection, and OverScroller spring/snap transitions.
     */
    private inner class SmoothHorizontalPager(
        context: Context,
        initialPage: Int,
        private val onPageSettled: (Int) -> Unit
    ) : ViewGroup(context) {
        private val scroller = OverScroller(context)
        private val maxFlingVelocity = ViewConfiguration.get(context).scaledMaximumFlingVelocity
        private val minFlingVelocity = dp(300)
        private var velocityTracker: VelocityTracker? = null
        private var currentPage = initialPage
        private var initialLayoutDone = false
        private var downX = 0f
        private var downY = 0f
        private var lastX = 0f

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val w = MeasureSpec.getSize(widthMeasureSpec)
            val h = MeasureSpec.getSize(heightMeasureSpec)
            val childW = MeasureSpec.makeMeasureSpec(w, MeasureSpec.EXACTLY)
            val childH = MeasureSpec.makeMeasureSpec(h, MeasureSpec.EXACTLY)
            for (i in 0 until childCount) {
                getChildAt(i).measure(childW, childH)
            }
            setMeasuredDimension(w, h)
        }

        override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
            val w = r - l
            val h = b - t
            for (i in 0 until childCount) {
                getChildAt(i).layout(i * w, 0, (i + 1) * w, h)
            }
            if (w > 0 && (!initialLayoutDone || changed)) {
                initialLayoutDone = true
                val clamped = currentPage.coerceIn(0, (childCount - 1).coerceAtLeast(0))
                currentPage = clamped
                scrollTo(clamped * w, 0)
            }
        }

        fun smoothScrollToPage(page: Int) {
            val maxPage = (childCount - 1).coerceAtLeast(0)
            val target = page.coerceIn(0, maxPage)
            currentPage = target
            val w = width
            if (w > 0) {
                val targetX = target * w
                val dx = targetX - scrollX
                if (dx != 0) {
                    scroller.forceFinished(true)
                    scroller.startScroll(scrollX, 0, dx, 0, 260)
                    postInvalidateOnAnimation()
                }
            }
            onPageSettled(target)
        }

        override fun computeScroll() {
            if (scroller.computeScrollOffset()) {
                scrollTo(scroller.currX, 0)
                postInvalidateOnAnimation()
            }
        }

        override fun onInterceptTouchEvent(ev: MotionEvent): Boolean {
            if (childCount <= 1) return false
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    if (!scroller.isFinished) {
                        scroller.abortAnimation()
                    }
                    downX = ev.x
                    downY = ev.y
                    lastX = ev.x
                    recycleVelocityTracker()
                    velocityTracker = VelocityTracker.obtain().apply { addMovement(ev) }
                }
                MotionEvent.ACTION_MOVE -> {
                    velocityTracker?.addMovement(ev)
                    val dx = ev.x - downX
                    val dy = ev.y - downY
                    if (abs(dx) > touchSlop && abs(dx) > abs(dy) * 1.1f) {
                        lastX = ev.x
                        parent?.requestDisallowInterceptTouchEvent(true)
                        return true
                    }
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    recycleVelocityTracker()
                }
            }
            return false
        }

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouchEvent(ev: MotionEvent): Boolean {
            if (childCount <= 1 || width <= 0) return super.onTouchEvent(ev)
            if (velocityTracker == null) {
                velocityTracker = VelocityTracker.obtain()
            }
            velocityTracker?.addMovement(ev)

            val w = width
            val maxScroll = (childCount - 1) * w

            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    if (!scroller.isFinished) scroller.abortAnimation()
                    downX = ev.x
                    lastX = ev.x
                    return true
                }
                MotionEvent.ACTION_MOVE -> {
                    val deltaX = lastX - ev.x
                    lastX = ev.x
                    val next = scrollX + deltaX
                    val applied = when {
                        next < 0f || next > maxScroll.toFloat() -> (deltaX * 0.30f).toInt()
                        else -> deltaX.toInt()
                    }
                    scrollTo((scrollX + applied).coerceIn(-w / 4, maxScroll + w / 4), 0)
                    return true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    val vt = velocityTracker
                    vt?.computeCurrentVelocity(1000, maxFlingVelocity.toFloat())
                    val vx = vt?.xVelocity ?: 0f
                    recycleVelocityTracker()

                    val targetPage = when {
                        vx < -minFlingVelocity -> (currentPage + 1).coerceAtMost(childCount - 1)
                        vx > minFlingVelocity -> (currentPage - 1).coerceAtLeast(0)
                        else -> ((scrollX.coerceIn(0, maxScroll) + w / 2) / w).coerceIn(0, childCount - 1)
                    }
                    val changed = targetPage != currentPage
                    currentPage = targetPage
                    val targetX = targetPage * w
                    val dx = targetX - scrollX
                    val duration = (abs(dx).toFloat() / w * 260f).toInt().coerceIn(140, 280)
                    scroller.startScroll(scrollX, 0, dx, 0, duration)
                    postInvalidateOnAnimation()
                    if (changed) performKeyHaptic()
                    onPageSettled(targetPage)
                    return true
                }
            }
            return true
        }

        private fun recycleVelocityTracker() {
            velocityTracker?.recycle()
            velocityTracker = null
        }

        override fun onDetachedFromWindow() {
            recycleVelocityTracker()
            super.onDetachedFromWindow()
        }
    }

    private fun createPageDots(count: Int, initialActive: Int, onSelect: (Int) -> Unit): Pair<View, (Int) -> Unit> {
        val row = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
        }
        val dotDrawables = mutableListOf<GradientDrawable>()
        for (i in 0 until count) {
            val dotWrap = FrameLayout(context).apply {
                setPadding(dp(6), dp(6), dp(6), dp(6))
                setOnClickListener {
                    performKeyHaptic()
                    onSelect(i)
                }
            }
            val drawable = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(if (i == initialActive) col(R.color.kb_dot_active) else col(R.color.kb_dot_inactive))
            }
            dotDrawables.add(drawable)
            val dot = View(context).apply { background = drawable }
            dotWrap.addView(dot, FrameLayout.LayoutParams(dp(7), dp(7), Gravity.CENTER))
            row.addView(dotWrap, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
        }
        val updateActive: (Int) -> Unit = { activeIdx ->
            dotDrawables.forEachIndexed { idx, gd ->
                gd.setColor(if (idx == activeIdx) col(R.color.kb_dot_active) else col(R.color.kb_dot_inactive))
            }
        }
        return row to updateActive
    }

    private fun makeCircleDrawable(fillColor: Int, pressed: Boolean): Drawable {
        val shadow = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(col(R.color.kb_key_shadow))
            alpha = 110
        }
        val face = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(if (pressed) col(R.color.kb_circle_pressed) else fillColor)
        }
        return LayerDrawable(arrayOf(shadow, face)).apply {
            setLayerInset(0, 0, dp(1), 0, 0)
            setLayerInset(1, 0, 0, 0, dp(1))
        }
    }

    private fun makeKeyDrawable(isFunction: Boolean, isAccent: Boolean, pressed: Boolean): Drawable {
        val radius = dp(9).toFloat()
        val faceColor = when {
            isAccent -> col(if (pressed) R.color.kb_key_accent_pressed else R.color.kb_key_accent_bg)
            isFunction -> col(if (pressed) R.color.kb_key_func_pressed else R.color.kb_key_func_bg)
            else -> col(if (pressed) R.color.kb_key_pressed else R.color.kb_key_bg)
        }
        val shadowColor = when {
            isAccent -> col(R.color.kb_key_accent_pressed)
            isFunction -> col(R.color.kb_key_func_shadow)
            else -> col(R.color.kb_key_shadow)
        }
        val shadow = GradientDrawable().apply {
            setColor(shadowColor)
            cornerRadius = radius
        }
        val face = GradientDrawable().apply {
            setColor(faceColor)
            cornerRadius = radius
        }
        return LayerDrawable(arrayOf(shadow, face)).apply {
            setLayerInset(0, 0, dp(1), 0, 0)
            setLayerInset(1, 0, 0, 0, dp(1))
        }
    }

    private class RoundedOutlineProvider(private val radius: Float) : ViewOutlineProvider() {
        override fun getOutline(view: View, outline: Outline) {
            outline.setRoundRect(0, 0, view.width, view.height, radius)
        }
    }

    // =========================================================================
    // Preview Popup & Utilities
    // =========================================================================

    private fun showPreview(anchor: View, text: String, accent: Boolean) {
        if (!isAttachedToWindow || contentStack.width <= 0 || contentStack.height <= 0) return
        val bubbleW = dp(50)
        val bubbleH = dp(54)
        keyPreviewText.apply {
            this.text = text
            setTextColor(if (accent) col(R.color.brand_primary) else col(R.color.kb_key_text))
            background = GradientDrawable().apply {
                setColor(col(R.color.kb_popup_bg))
                cornerRadius = dp(11).toFloat()
                setStroke(dp(1), col(R.color.kb_key_shadow))
            }
        }
        val stackLoc = IntArray(2)
        val anchorLoc = IntArray(2)
        contentStack.getLocationInWindow(stackLoc)
        anchor.getLocationInWindow(anchorLoc)
        val relX = (anchorLoc[0] - stackLoc[0]) + (anchor.width - bubbleW) / 2f
        val relY = (anchorLoc[1] - stackLoc[1]) - bubbleH - dp(6).toFloat()
        val clampedX = relX.coerceIn(dp(4).toFloat(), (contentStack.width - bubbleW - dp(4)).coerceAtLeast(dp(4)).toFloat())
        val clampedY = relY.coerceIn(dp(2).toFloat(), (contentStack.height - bubbleH - dp(2)).coerceAtLeast(dp(2)).toFloat())
        keyPreviewText.translationX = clampedX
        keyPreviewText.translationY = clampedY
        keyPreviewText.visibility = VISIBLE
    }

    private fun dismissPreview() {
        keyPreviewText.visibility = GONE
    }

    private fun startBackspaceRepeat() {
        backspaceRepeating = true
        handler.removeCallbacks(backspaceRunnable)
        handler.postDelayed(backspaceRunnable, 360L)
    }

    private fun stopBackspaceRepeat() {
        backspaceRepeating = false
        handler.removeCallbacks(backspaceRunnable)
    }

    private fun showCursorTrackpadOverlay(direction: Int) {
        keysContainer.alpha = 0.28f
        cursorLeftArrow.setTextColor(
            if (direction < 0) col(R.color.brand_primary) else col(R.color.kb_icon_tint)
        )
        cursorRightArrow.setTextColor(
            if (direction > 0) col(R.color.brand_primary) else col(R.color.kb_icon_tint)
        )
        cursorHintLabel.text = when {
            direction < 0 -> "左移光标"
            direction > 0 -> "右移光标"
            else -> "滑动移动光标"
        }
        cursorTrackpadOverlay.visibility = VISIBLE
    }

    private fun hideCursorTrackpadOverlay() {
        keysContainer.alpha = 1f
        cursorTrackpadOverlay.visibility = GONE
    }

    private fun performKeyHaptic() {
        if (!hapticEnabled) return
        performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
    }

    private fun performCursorTickHaptic() {
        if (!hapticEnabled) return
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
            HapticFeedbackConstants.TEXT_HANDLE_MOVE
        } else {
            HapticFeedbackConstants.CLOCK_TICK
        }
        performHapticFeedback(constant)
    }

    override fun onDetachedFromWindow() {
        stopBackspaceRepeat()
        hideCursorTrackpadOverlay()
        dismissPreview()
        super.onDetachedFromWindow()
    }

    private fun col(resId: Int): Int = ContextCompat.getColor(context, resId)

    private fun dp(value: Int): Int = (value * density + 0.5f).toInt()
}
