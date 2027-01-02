package im.heng.ime

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.Editable
import android.text.InputType
import android.text.TextUtils
import android.text.TextWatcher
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.appcompat.widget.SwitchCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import im.heng.ime.engine.CustomPhraseEntry
import im.heng.ime.engine.CustomPhraseStore
import im.heng.ime.engine.HengEngine
import im.heng.ime.engine.HengFeatures
import im.heng.ime.engine.HengOptions
import im.heng.ime.engine.PersonalBook
import im.heng.ime.engine.PersonalEntry
import im.heng.ime.engine.PersonalInfoStore
import im.heng.ime.engine.PersonalKind
import im.heng.ime.engine.PersonalValidationException
import im.heng.ime.engine.SchemaItem
import im.heng.ime.ime.HengFonts
import im.heng.ime.ime.KeyFeedback
import java.util.concurrent.Executors

class MainActivity : AppCompatActivity() {

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var previewSession: Long = 0L
    private var schemas: List<SchemaItem> = emptyList()

    private lateinit var statusEnableBadge: TextView
    private lateinit var statusSelectBadge: TextView
    private lateinit var schemaValueView: TextView
    private lateinit var engineInfoView: TextView
    private lateinit var englishPrioritySwitch: SwitchCompat
    private lateinit var emojiCandidatesSwitch: SwitchCompat
    private lateinit var typoCorrectionSwitch: SwitchCompat
    private lateinit var traditionalSwitch: SwitchCompat
    private var engineUiUpdating = false
    private lateinit var deviceIdView: TextView
    private lateinit var syncStatusView: TextView
    private lateinit var accountSummary: TextView
    private lateinit var loginButton: Button
    private lateinit var changeAccount: Button
    private lateinit var syncButton: Button
    private var switchingAccount = false
    private lateinit var serverInput: EditText
    private lateinit var userInput: EditText
    private lateinit var passInput: EditText
    private lateinit var clipSwitch: SwitchCompat
    private lateinit var clipPassInput: EditText
    private lateinit var clipStatusView: TextView
    private var clipSyncUpdatingUi = false

    private val fuzzySwitches = LinkedHashMap<String, SwitchCompat>()
    private var fuzzyUpdatingUi = false

    private lateinit var hapticSwitch: SwitchCompat
    private lateinit var hapticLevelsGroup: RadioGroup
    private val hapticLevelButtons = ArrayList<RadioButton>()
    private lateinit var hapticTestButton: Button
    private var hapticUpdatingUi = false

    private lateinit var personalSwitch: SwitchCompat
    private lateinit var personalDescView: TextView
    private lateinit var personalFilterRow: LinearLayout
    private lateinit var personalListContainer: LinearLayout
    private lateinit var personalPreviewInput: EditText
    private lateinit var personalPreviewList: LinearLayout
    private var personalFilter: PersonalKind? = null
    private var personalUpdatingUi = false

    private lateinit var phraseSummaryView: TextView
    private lateinit var phraseSearchInput: EditText
    private lateinit var phraseListContainer: LinearLayout
    private var phraseEntries: List<CustomPhraseEntry> = emptyList()

    private enum class Page { HOME, PERSONAL, PHRASES, CLOUD, FUZZY, HAPTICS, UPDATES }
    private var page = Page.HOME
    private val pages = mutableMapOf<Page, View>()
    private val pageScrolls = mutableMapOf<Page, ScrollView>()
    private var observer: android.os.FileObserver? = null
    private val handler = android.os.Handler(android.os.Looper.getMainLooper())
    private val reloadList = Runnable {
        when (page) {
            Page.PERSONAL -> refreshPersonalSection()
            Page.PHRASES -> refreshPhraseSection()
            else -> Unit
        }
    }
    private val refreshSettingsRunnable = Runnable {
        if (!isFinishing && !isDestroyed) {
            refreshEngineSettingsUi()
        }
    }
    private val delayedSyncRefresh = Runnable {
        if (!isFinishing && !isDestroyed) {
            if (::syncStatusView.isInitialized) refreshSyncViews()
            reloadList.run()
        }
    }
    private val settingsChangeListener: (String) -> Unit = { key ->
        handler.removeCallbacks(refreshSettingsRunnable)
        handler.post(refreshSettingsRunnable)
        if (key == HengEngine.EVENT_SYNC) {
            handler.post {
                if (!isFinishing && !isDestroyed && ::syncStatusView.isInitialized) {
                    refreshSyncViews()
                }
            }
            handler.removeCallbacks(delayedSyncRefresh)
            handler.postDelayed(delayedSyncRefresh, 1500L)
        }
    }
    private val back = object : androidx.activity.OnBackPressedCallback(false) {
        override fun handleOnBackPressed() = showPage(Page.HOME)
    }

    private fun showPage(next: Page) {
        currentFocus?.let {
            getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(it.windowToken, 0)
            it.clearFocus()
        }
        val changed = page != next
        page = next
        back.isEnabled = next != Page.HOME
        pages.forEach { (key, view) -> view.visibility = if (key == next) View.VISIBLE else View.GONE }
        if (changed && next != Page.HOME) {
            pageScrolls[next]?.scrollTo(0, 0)
        }
        refreshEngineSettingsUi()
        watchList()
        if (next == Page.CLOUD) refreshSyncViews()
    }

    @Suppress("DEPRECATION")
    private fun watchList() {
        stopWatching()
        val file = when (page) {
            Page.PERSONAL -> PersonalInfoStore.storageFile(this)
            Page.PHRASES -> CustomPhraseStore.file(this)
            else -> return
        }
        // 同步通过临时文件原子替换，监听父目录才能持续收到后续更新。
        val mask = android.os.FileObserver.CLOSE_WRITE or android.os.FileObserver.MOVED_TO or
            android.os.FileObserver.DELETE or android.os.FileObserver.MOVED_FROM
        observer = object : android.os.FileObserver(file.parentFile!!.absolutePath, mask) {
            override fun onEvent(event: Int, path: String?) {
                if (path != file.name) return
                handler.post {
                    if (observer === this) {
                        handler.removeCallbacks(reloadList)
                        handler.postDelayed(reloadList, 150)
                    }
                }
            }
        }.also { it.startWatching() }
        reloadList.run()
    }

    private fun stopWatching() {
        observer?.stopWatching()
        observer = null
        handler.removeCallbacks(reloadList)
    }

    override fun onPause() {
        stopWatching()
        super.onPause()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("settingsPage", page.name)
        super.onSaveInstanceState(outState)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        configureEdgeToEdge()

        val engineOk = HengEngine.ensureInitialized(this)
        if (engineOk) {
            previewSession = HengEngine.startSession("$packageName.settings")
            schemas = HengEngine.getSchemas()
        }

        val content = buildContentView(engineOk)
        setContentView(content)
        HengEngine.addSettingsChangeListener(settingsChangeListener)
        onBackPressedDispatcher.addCallback(this, back)
        showPage(Page.entries.firstOrNull { it.name == savedInstanceState?.getString("settingsPage") } ?: Page.HOME)
        ViewCompat.requestApplyInsets(content)
        refreshStatusBadges()
        refreshEngineSettingsUi()
        refreshSyncViews()
        if (updatePrefs.getBoolean("auto", false) &&
            System.currentTimeMillis() - updatePrefs.getLong("checked", 0L) >= 86_400_000L) checkUpdates()
    }

    @Suppress("DEPRECATION")
    private fun configureEdgeToEdge() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        window.statusBarColor = Color.TRANSPARENT
        window.navigationBarColor = Color.TRANSPARENT
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isNavigationBarContrastEnforced = false
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                } else {
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                }
            }
        }
        val isNight = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES
        WindowInsetsControllerCompat(window, window.decorView).apply {
            isAppearanceLightStatusBars = !isNight
            isAppearanceLightNavigationBars = !isNight
        }
    }

    override fun onResume() {
        super.onResume()
        refreshStatusBadges()
        refreshEngineSettingsUi()
        watchList()
        if (::syncStatusView.isInitialized) refreshSyncViews()
    }

    override fun onDestroy() {
        HengEngine.removeSettingsChangeListener(settingsChangeListener)
        handler.removeCallbacks(refreshSettingsRunnable)
        handler.removeCallbacks(delayedSyncRefresh)
        stopWatching()
        if (previewSession != 0L) {
            HengEngine.endSession(previewSession)
            previewSession = 0L
        }
        updateWorker.shutdownNow()
        ioExecutor.shutdown()
        super.onDestroy()
    }

    private fun buildContentView(engineOk: Boolean): View {
        // Outer container reserves safe-area insets (status bar, punch-hole cutout, nav bar, IME)
        // with solid surface background so scrolled content never collides with camera cutouts or bars.
        val container = FrameLayout(this).apply {
            setBackgroundColor(color(R.color.brand_surface))
        }
        ViewCompat.setOnApplyWindowInsetsListener(container) { v, insets ->
            val safe = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout()
            )
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
            v.setPadding(
                safe.left,
                safe.top,
                safe.right,
                maxOf(safe.bottom, ime.bottom)
            )
            insets
        }

        val scroll = ScrollView(this).apply {
            setBackgroundColor(color(R.color.brand_surface))
            clipToPadding = false
        }
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(24))
        }
        scroll.addView(
            root,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT
            )
        )
        container.addView(
            scroll,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        )

        // Header
        root.addView(TextView(this).apply {
            text = "衡输入法 · HengIME"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 23f)
            typeface = HengFonts.bold()
            setTextColor(color(R.color.brand_text_primary))
        })
        engineInfoView = TextView(this).apply {
            text = if (engineOk) {
                "纯 Rust 引擎就绪 · ${HengEngine.version()}"
            } else {
                "引擎初始化失败：${HengEngine.lastError() ?: "未知错误"}"
            }
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_secondary))
            setPadding(0, dp(4), 0, dp(14))
        }
        root.addView(engineInfoView)
        updateNotice = makeSecondaryButton("查看更新") { showPage(Page.UPDATES) }
        updateNotice.visibility = View.GONE
        root.addView(updateNotice, buttonMarginParams())

        // Card 1: Setup & Onboarding
        val setupCard = makeCard("快速启用")
        statusEnableBadge = makeStatusLine("步骤 1：未启用衡输入法")
        statusSelectBadge = makeStatusLine("步骤 2：当前未切换为衡输入法")
        setupCard.addView(statusEnableBadge)
        setupCard.addView(statusSelectBadge)

        val btnEnable = makeActionButton("① 打开系统输入法设置并启用") {
            startActivity(Intent(Settings.ACTION_INPUT_METHOD_SETTINGS))
        }
        val btnSwitch = makeActionButton("② 选择衡输入法为当前键盘") {
            val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
            imm.showInputMethodPicker()
        }
        setupCard.addView(btnEnable, buttonMarginParams())
        setupCard.addView(btnSwitch, buttonMarginParams())
        root.addView(setupCard, cardMarginParams())

        // Card 2: Live test input box
        val testCard = makeCard("实时打字测试")
        val testEdit = EditText(this).apply {
            hint = "点这里测试全拼 / 双拼 / 中英混输 / lunar / v模式符号 / 计算器…"
            minLines = 3
            gravity = Gravity.TOP or Gravity.START
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14.5f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
            setHintTextColor(color(R.color.brand_text_secondary))
            setPadding(dp(12), dp(10), dp(12), dp(10))
            background = cardBorderDrawable()
        }
        testCard.addView(testEdit, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { topMargin = dp(8) })
        root.addView(testCard, cardMarginParams())

        // Card 3: Engine & Schema settings
        val settingsCard = makeCard("输入方案与核心设置")
        val schemaRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(10), 0, dp(10))
            setOnClickListener { showSchemaPicker() }
        }
        schemaRow.addView(TextView(this).apply {
            text = "当前输入方案（全拼 / 九键 / 7 种双拼）"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
        }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        schemaValueView = TextView(this).apply {
            text = "雾凇拼音 ›"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_primary))
        }
        schemaRow.addView(schemaValueView)
        settingsCard.addView(schemaRow)

        val (engRow, engSw) = makeTrackedSwitchRow(
            "英文词优先",
            "中英混输时优先匹配高频英文词",
            HengEngine.getFeature(HengFeatures.ENGLISH_PRIORITY)
        ) { checked ->
            if (!engineUiUpdating) {
                HengEngine.setFeature(HengFeatures.ENGLISH_PRIORITY, checked)
            }
        }
        englishPrioritySwitch = engSw
        settingsCard.addView(engRow)

        val (emojiRow, emojiSw) = makeTrackedSwitchRow(
            "表情候选",
            "输入中文热词时自动附带对应 Emoji 候选",
            HengEngine.getFeature(HengFeatures.EMOJI_CANDIDATES)
        ) { checked ->
            if (!engineUiUpdating) {
                HengEngine.setFeature(HengFeatures.EMOJI_CANDIDATES, checked)
            }
        }
        emojiCandidatesSwitch = emojiSw
        settingsCard.addView(emojiRow)

        val (typoRow, typoSw) = makeTrackedSwitchRow(
            "快打拼写纠错",
            "自动纠正相邻按键顺序手误（如 wozneme → 我怎么）",
            HengEngine.getFeature(HengFeatures.TYPO_CORRECTION)
        ) { checked ->
            if (!engineUiUpdating) {
                HengEngine.setFeature(HengFeatures.TYPO_CORRECTION, checked)
            }
        }
        typoCorrectionSwitch = typoSw
        settingsCard.addView(typoRow)

        val (tradRow, tradSw) = makeTrackedSwitchRow(
            "默认繁体输出",
            "通过内置纯 Rust OpenCC 实时简繁转换",
            previewSession != 0L && HengEngine.syncAndGetOption(previewSession, HengOptions.TRADITIONALIZATION)
        ) { checked ->
            if (!engineUiUpdating && previewSession != 0L) {
                HengEngine.setOption(previewSession, HengOptions.TRADITIONALIZATION, checked)
            }
        }
        traditionalSwitch = tradSw
        settingsCard.addView(tradRow)

        root.addView(settingsCard, cardMarginParams())

        // Secondary settings pages
        pages[Page.HOME] = scroll
        pageScrolls[Page.HOME] = scroll
        val more = makeCard("更多设置")
        root.addView(more, cardMarginParams())
        var moreItemCount = 0
        fun addPage(id: Page, label: String, hint: String, vararg bodies: View) {
            if (moreItemCount > 0) {
                more.addView(View(this).apply {
                    setBackgroundColor(color(R.color.brand_divider))
                    alpha = 0.5f
                }, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(1)))
            }
            moreItemCount++
            val row = LinearLayout(this).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(0, dp(12), 0, dp(12))
                isFocusable = true
                setOnClickListener { showPage(id) }
                val style = TypedValue()
                theme.resolveAttribute(android.R.attr.selectableItemBackground, style, true)
                setBackgroundResource(style.resourceId)
            }
            val labels = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(TextView(this@MainActivity).apply {
                    text = label
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15.5f)
                    typeface = HengFonts.regular()
                    setTextColor(color(R.color.brand_text_primary))
                })
                addView(makeStatusLine(hint))
            }
            row.addView(labels, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            row.addView(TextView(this).apply {
                text = "›"
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 22f)
                typeface = HengFonts.regular()
                setTextColor(color(R.color.brand_text_secondary))
                setPadding(dp(8), 0, 0, 0)
            })
            more.addView(row)

            val detail = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(16), dp(12), dp(16), dp(24))
            }
            for (body in bodies) {
                detail.addView(body, cardMarginParams())
            }
            val subScroll = ScrollView(this).apply {
                clipToPadding = false
                addView(
                    detail,
                    FrameLayout.LayoutParams(
                        FrameLayout.LayoutParams.MATCH_PARENT,
                        FrameLayout.LayoutParams.WRAP_CONTENT
                    )
                )
            }
            val pageRoot = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setBackgroundColor(color(R.color.brand_surface))
                visibility = View.GONE
                addView(
                    makeSubpageTopBar(label),
                    LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        LinearLayout.LayoutParams.WRAP_CONTENT
                    )
                )
                addView(
                    subScroll,
                    LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        0,
                        1f
                    )
                )
            }
            pages[id] = pageRoot
            pageScrolls[id] = subScroll
            container.addView(
                pageRoot,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT
                )
            )
        }
        addPage(
            Page.PERSONAL,
            "个人信息补全",
            "手机号、邮箱、尾号匹配与隐私",
            buildPersonalCard(),
            buildPersonalPreviewCard(),
            makeSyncFooterCard("保存在 rime-user/.heng/personal.json，密码框自动停用；沿用词库同步周期跨设备同步，设置剪贴板加密口令后自动端到端加密。")
        )
        addPage(
            Page.PHRASES,
            "自定义短语",
            "管理编码和常用语",
            buildPhraseCard(),
            makeSyncFooterCard("保存在 custom_phrase.txt，修改后自动重新部署生效；沿用词库同步周期跨设备同步。")
        )
        addPage(Page.HAPTICS, "按键震动", "震动开关、强度与试按", buildHapticCard())
        addPage(Page.FUZZY, "模糊音", "设置易混淆的声母和韵母", buildFuzzyCard())

        val syncCard = makeCard("账号与词库同步")
        val devIdRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(8), dp(10), dp(8))
            background = GradientDrawable().apply {
                setColor(color(R.color.brand_surface))
                cornerRadius = dp(8).toFloat()
            }
        }
        devIdRow.addView(TextView(this).apply {
            text = "本机设备 ID"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_text_secondary))
        })
        deviceIdView = TextView(this).apply {
            text = "—"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = Typeface.MONOSPACE
            setTextColor(color(R.color.brand_text_primary))
            gravity = Gravity.END
            setPadding(dp(8), 0, dp(8), 0)
        }
        devIdRow.addView(deviceIdView, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        devIdRow.addView(TextView(this).apply {
            text = "复制"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_primary))
        })
        devIdRow.setOnClickListener {
            val id = deviceIdView.text?.toString().orEmpty()
            if (id.isNotEmpty() && id != "—") {
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("device_id", id))
                Toast.makeText(this, "已复制设备 ID", Toast.LENGTH_SHORT).show()
            }
        }
        syncCard.addView(devIdRow, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(10) })

        serverInput = makeField("中继服务器地址（如 http://192.168.1.10:8787）", InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI)
        userInput = makeField("用户名", InputType.TYPE_CLASS_TEXT)
        passInput = makeField("密码", InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD)
        accountSummary = makeStatusLine("").apply {
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_text_primary))
        }
        syncCard.addView(accountSummary)
        syncCard.addView(serverInput, fieldMarginParams())
        syncCard.addView(userInput, fieldMarginParams())
        syncCard.addView(passInput, fieldMarginParams())

        syncStatusView = makeStatusLine("同步状态：未配置")
        syncCard.addView(syncStatusView)

        val syncBtnRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        loginButton = makeActionButton("登录并启用同步") { performSyncLogin() }
        syncButton = makeActionButton("立即同步") { performSyncNow() }
        changeAccount = makeSecondaryButton("切换账号") {
            switchingAccount = !switchingAccount
            passInput.text.clear()
            serverInput.text.clear()
            userInput.text.clear()
            refreshSyncViews()
        }
        syncBtnRow.addView(changeAccount, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        syncBtnRow.addView(loginButton, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        syncBtnRow.addView(syncButton, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginStart = dp(8) })
        syncCard.addView(syncBtnRow, buttonMarginParams())

        // Separate card for Cross-Device E2EE Clipboard Sync
        val clipCard = makeCard("跨设备剪贴板同步")
        val clipRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(4), 0, dp(4))
        }
        val clipTitleCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        clipTitleCol.addView(TextView(this).apply {
            text = "启用端到端加密剪贴板"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
        })
        clipTitleCol.addView(TextView(this).apply {
            text = "AES-256-GCM 本地加解密 · 24h 自动过期 · 最多保留 50 条"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_secondary))
        })
        clipSwitch = SwitchCompat(this).apply {
            setOnCheckedChangeListener { _, checked ->
                if (!clipSyncUpdatingUi) {
                    onClipSwitchChanged(checked)
                }
            }
        }
        clipRow.addView(clipTitleCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        clipRow.addView(clipSwitch)
        clipCard.addView(clipRow)

        clipPassInput = makeField(
            "本地加密口令（与 Mac / Web 控制台保持一致，绝不上传服务端）",
            InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        )
        clipCard.addView(clipPassInput, fieldMarginParams())

        clipStatusView = makeStatusLine("剪贴板同步：未开启")
        clipCard.addView(clipStatusView)

        val btnSaveClip = makeActionButton("保存剪贴板加密设置") { saveClipboardConfig() }
        clipCard.addView(btnSaveClip, buttonMarginParams())

        addPage(Page.CLOUD, "账号与云同步", "服务端登录、词库和剪贴板同步", syncCard, clipCard)
        addPage(Page.UPDATES, "版本更新", "当前版本 ${installed.versionName} · GitHub", buildUpdates())

        refreshEngineSettingsUi()
        return container
    }

    private fun makeSubpageTopBar(title: String): LinearLayout =
        LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(color(R.color.brand_surface))
            val bar = LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(4), 0, dp(16), 0)
            }
            val backBtn = object : View(this@MainActivity) {
                private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
                    style = Paint.Style.STROKE
                    strokeWidth = dpF(2.1f)
                    strokeCap = Paint.Cap.ROUND
                    strokeJoin = Paint.Join.ROUND
                    color = color(R.color.brand_text_primary)
                }
                private val arrowPath = Path()
                override fun onDraw(canvas: Canvas) {
                    super.onDraw(canvas)
                    val cx = width / 2f
                    val cy = height / 2f
                    val halfLen = dpF(7.5f)
                    val head = dpF(6.5f)
                    arrowPath.reset()
                    arrowPath.moveTo(cx + halfLen, cy)
                    arrowPath.lineTo(cx - halfLen, cy)
                    arrowPath.moveTo(cx - halfLen + head, cy - head)
                    arrowPath.lineTo(cx - halfLen, cy)
                    arrowPath.lineTo(cx - halfLen + head, cy + head)
                    canvas.drawPath(arrowPath, strokePaint)
                }
            }.apply {
                contentDescription = "返回"
                isClickable = true
                isFocusable = true
                val ripple = TypedValue()
                theme.resolveAttribute(android.R.attr.selectableItemBackgroundBorderless, ripple, true)
                setBackgroundResource(ripple.resourceId)
                setOnClickListener { showPage(Page.HOME) }
            }
            bar.addView(backBtn, LinearLayout.LayoutParams(dp(48), dp(48)))
            bar.addView(TextView(this@MainActivity).apply {
                text = title
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 18f)
                typeface = HengFonts.bold()
                setTextColor(color(R.color.brand_text_primary))
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
            }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginStart = dp(4)
            })
            addView(bar, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(52)))
            addView(View(this@MainActivity).apply {
                setBackgroundColor(color(R.color.brand_divider))
                alpha = 0.6f
            }, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(1)))
        }

    private fun makeSyncFooterCard(description: String): LinearLayout {
        val card = makeCard("数据与同步")
        card.addView(makeStatusLine(description))
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        row.addView(
            makeSecondaryButton("刷新列表") {
                reloadList.run()
                Toast.makeText(this, "已刷新本机列表", Toast.LENGTH_SHORT).show()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) }
        )
        row.addView(
            makeActionButton("立即同步") { performSyncNow() },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        card.addView(row, buttonMarginParams())
        return card
    }

    private val updateWorker = Executors.newSingleThreadExecutor()
    private lateinit var updateStatus: TextView
    private lateinit var updateNotice: Button
    private lateinit var checkButton: Button
    private lateinit var downloadButton: Button
    private var availableRelease: AndroidRelease? = null
    private var verifiedApk: java.io.File? = null
    private val updatePrefs by lazy { getSharedPreferences("updates", MODE_PRIVATE) }
    private val installed by lazy { packageManager.getPackageInfo(packageName, 0) }
    private val official get() = packageName == "im.heng.ime.release"

    private fun buildUpdates(): View {
        val card = makeCard(null)
        card.addView(makeStatusLine("当前版本  ${installed.versionName} · ${if (official) "正式版" else "调试版"} · arm64"))
        card.addView(makeSwitchRow("自动检查更新", "打开设置时每天最多检查一次，只访问 GitHub。",
            updatePrefs.getBoolean("auto", false)) { enabled ->
            updatePrefs.edit().putBoolean("auto", enabled).apply()
            if (enabled && checkButton.isEnabled) checkUpdates()
        })
        updateStatus = makeStatusLine("仅检查安卓正式版，不会自动安装。")
        card.addView(updateStatus)
        checkButton = makeActionButton("检查更新") { checkUpdates() }
        card.addView(checkButton, buttonMarginParams())
        downloadButton = makeActionButton("下载更新") {
            val release = availableRelease ?: return@makeActionButton
            when {
                !official -> openRelease(release.page)
                verifiedApk?.isFile == true -> installVerified()
                else -> downloadUpdate(release)
            }
        }
        downloadButton.visibility = View.GONE
        card.addView(downloadButton, buttonMarginParams())
        card.addView(makeSecondaryButton("查看 GitHub 发布记录") {
            openRelease(availableRelease?.page ?: "${GitHubUpdate.REPO}/releases")
        }, buttonMarginParams())
        return card
    }

    private fun openRelease(url: String) {
        runCatching { startActivity(Intent(Intent.ACTION_VIEW, android.net.Uri.parse(url))) }
            .onFailure { updateStatus.text = "无法打开浏览器，请访问 $url" }
    }

    private fun checkUpdates() {
        checkButton.isEnabled = false
        downloadButton.visibility = View.GONE
        updateStatus.text = "正在检查 GitHub…"
        updateWorker.execute {
            val result = runCatching { GitHubUpdate.check() }
            runOnUiThread {
                if (isDestroyed || isFinishing) return@runOnUiThread
                checkButton.isEnabled = true
                if (result.isFailure) {
                    updateStatus.text = "暂时无法检查更新，请稍后重试。\n${result.exceptionOrNull()?.message.orEmpty()}"
                    if (availableRelease != null) downloadButton.visibility = View.VISIBLE
                    return@runOnUiThread
                }
                updatePrefs.edit().putLong("checked", System.currentTimeMillis()).apply()
                val latest = result.getOrNull()
                val next = latest?.takeIf { it.code > androidx.core.content.pm.PackageInfoCompat.getLongVersionCode(installed) }
                if (availableRelease?.digest != next?.digest) verifiedApk = null
                availableRelease = next
                updateNotice.visibility = if (next == null) View.GONE else View.VISIBLE
                if (next == null) {
                    updateStatus.text = if (latest == null) "暂无安卓正式版发布。" else "已是最新版本。"
                    return@runOnUiThread
                }
                updateNotice.text = "发现新版本 ${next.version}  ·  查看更新"
                updateStatus.text = buildString {
                    append("新版本 ${next.version} · ${next.size / 1048576} MB")
                    if (!official) append("\n正式版与调试版独立安装，本地数据不会自动迁移。")
                    if (next.notes.isNotBlank()) append("\n\n${next.notes}")
                }
                downloadButton.text = when {
                    !official -> "前往 GitHub 安装正式版"
                    verifiedApk != null -> "安装更新"
                    else -> "下载更新"
                }
                downloadButton.visibility = View.VISIBLE
            }
        }
    }

    private fun downloadUpdate(release: AndroidRelease) {
        checkButton.isEnabled = false
        downloadButton.isEnabled = false
        downloadButton.text = "开始下载…"
        updateWorker.execute {
            val result = runCatching {
                GitHubUpdate.download(applicationContext, release) { percent ->
                    runOnUiThread { downloadButton.text = if (percent < 100) "下载中 $percent%" else "正在校验…" }
                }
            }
            runOnUiThread {
                if (isDestroyed || isFinishing) return@runOnUiThread
                checkButton.isEnabled = true
                downloadButton.isEnabled = true
                verifiedApk = result.getOrNull()
                if (verifiedApk == null) {
                    updateStatus.text = "下载失败，当前版本不受影响。\n${result.exceptionOrNull()?.message.orEmpty()}"
                    downloadButton.text = "重试下载"
                } else {
                    updateStatus.text = "版本 ${release.version} 已通过文件和应用签名校验。"
                    downloadButton.text = "安装更新"
                }
            }
        }
    }

    private fun installVerified() {
        val file = verifiedApk ?: return
        runCatching {
            if (Build.VERSION.SDK_INT >= 26 && !packageManager.canRequestPackageInstalls()) {
                updateStatus.text = "请允许衡输入法安装应用，返回后再点「安装更新」。"
                startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, android.net.Uri.parse("package:$packageName")))
            } else {
                val uri = androidx.core.content.FileProvider.getUriForFile(this, "$packageName.updates", file)
                startActivity(Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, "application/vnd.android.package-archive")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
            }
        }.onFailure { updateStatus.text = "系统无法启动安装，请从 GitHub 发布页下载。" }
    }



    private fun buildHapticCard(): View {
        val card = makeCard(null)
        hapticLevelButtons.clear()
        val initialEnabled = HengEngine.isHapticEnabled(this)
        val initialLevel = HengEngine.hapticLevel(this)
        hapticTestButton = makeActionButton("试按一下") {
            KeyFeedback.play(window.decorView, HengEngine.hapticLevel(this))
        }
        val (hapticRow, sw) = makeTrackedSwitchRow(
            "启用按键震动",
            "开启后按键提供触觉反馈，关闭后保留当前档位",
            initialEnabled
        ) { enabled ->
            if (!hapticUpdatingUi) {
                HengEngine.setHapticEnabled(this@MainActivity, enabled)
            }
            hapticTestButton.isEnabled = enabled
            hapticTestButton.alpha = if (enabled) 1f else 0.45f
        }
        hapticSwitch = sw
        card.addView(hapticRow)

        card.addView(View(this).apply {
            setBackgroundColor(color(R.color.brand_divider))
            alpha = 0.5f
        }, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(1)).apply {
            topMargin = dp(6)
            bottomMargin = dp(8)
        })

        card.addView(TextView(this).apply {
            text = "震动强度"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_text_secondary))
            setPadding(0, 0, 0, dp(4))
        })
        hapticLevelsGroup = RadioGroup(this)
        KeyFeedback.levels.forEachIndexed { i, label ->
            val rb = RadioButton(this).apply {
                id = View.generateViewId()
                text = "${i + 1} 档    $label"
                minHeight = dp(46)
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14.5f)
                typeface = HengFonts.regular()
                setTextColor(color(R.color.brand_text_primary))
                setOnClickListener {
                    HengEngine.setHapticLevel(context, i + 1)
                    if (hapticSwitch.isChecked) KeyFeedback.play(this, i + 1)
                }
            }
            hapticLevelButtons.add(rb)
            hapticLevelsGroup.addView(rb)
        }
        hapticLevelButtons.getOrNull(initialLevel - 1)?.let { hapticLevelsGroup.check(it.id) }
        card.addView(hapticLevelsGroup)

        hapticTestButton.isEnabled = initialEnabled
        hapticTestButton.alpha = if (initialEnabled) 1f else 0.45f
        card.addView(hapticTestButton, buttonMarginParams())
        card.addView(makeStatusLine("实际效果取决于系统触感设置和手机马达。"))
        return card
    }

    private fun buildFuzzyCard(): LinearLayout {
        val card = makeCard(null)
        fuzzySwitches.clear()
        card.addView(makeStatusLine("开启易混淆的声母或韵母组合，修改后即时生效"))

        val specs = HengFeatures.FUZZY_SPECS
        for (i in specs.indices step 2) {
            val pairRow = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(0, dp(3), 0, dp(3))
            }
            for (col in 0..1) {
                val spec = specs.getOrNull(i + col) ?: continue
                val cell = LinearLayout(this).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(dp(10), dp(7), dp(8), dp(7))
                    background = GradientDrawable().apply {
                        setColor(color(R.color.brand_surface))
                        cornerRadius = dp(9).toFloat()
                    }
                }
                val txtCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
                txtCol.addView(TextView(this).apply {
                    text = spec.pair
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
                    typeface = HengFonts.medium()
                    setTextColor(color(R.color.brand_text_primary))
                })
                txtCol.addView(TextView(this).apply {
                    text = spec.desc
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 11f)
                    typeface = HengFonts.regular()
                    setTextColor(color(R.color.brand_text_secondary))
                })
                val sw = SwitchCompat(this).apply {
                    isChecked = HengEngine.getFeature(spec.key)
                    setOnCheckedChangeListener { _, checked ->
                        if (!fuzzyUpdatingUi) {
                            HengEngine.setFeature(spec.key, checked)
                        }
                    }
                }
                fuzzySwitches[spec.key] = sw
                cell.addView(txtCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                cell.addView(sw)
                pairRow.addView(cell, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    if (col == 0) marginEnd = dp(8)
                })
            }
            card.addView(pairRow)
        }

        val quickRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, dp(10), 0, 0)
        }
        val applyAll: (String, (HengFeatures.FuzzySpec) -> Boolean) -> Unit = { label, pred ->
            fuzzyUpdatingUi = true
            for (spec in HengFeatures.FUZZY_SPECS) {
                val on = pred(spec)
                HengEngine.setFeature(spec.key, on)
                fuzzySwitches[spec.key]?.isChecked = on
            }
            fuzzyUpdatingUi = false
            Toast.makeText(this, label, Toast.LENGTH_SHORT).show()
        }
        quickRow.addView(
            makeSecondaryButton("全部开启") { applyAll("已开启全部模糊音") { true } },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) }
        )
        quickRow.addView(
            makeSecondaryButton("恢复默认") { applyAll("已恢复默认模糊音") { it.defaultOn } },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) }
        )
        quickRow.addView(
            makeSecondaryButton("全部关闭") { applyAll("已关闭全部模糊音") { false } },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        card.addView(quickRow)
        return card
    }

    // ---------- 个人信息补全（跨设备同步，复用词库同步定时任务） ----------

    private fun buildPersonalCard(): LinearLayout {
        val card = makeCard(null)

        val headRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(2), 0, dp(6))
        }
        val titleCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        titleCol.addView(TextView(this).apply {
            text = "启用个人信息补全"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
        })
        personalDescView = TextView(this).apply {
            text = "跨设备同步（沿用词库同步周期，设剪贴板口令自动加密）"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_secondary))
        }
        titleCol.addView(personalDescView)
        personalSwitch = SwitchCompat(this).apply {
            setOnCheckedChangeListener { _, checked ->
                if (!personalUpdatingUi) {
                    PersonalInfoStore.update(this@MainActivity) {
                        it.updateOptions { o -> o.copy(enabled = checked) }
                    }
                    refreshPersonalSection()
                }
            }
        }
        headRow.addView(titleCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        headRow.addView(personalSwitch)
        card.addView(headRow)

        val filterScroll = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
        }
        personalFilterRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, dp(4), 0, dp(8))
        }
        filterScroll.addView(personalFilterRow)
        card.addView(filterScroll)

        personalListContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
        }
        card.addView(personalListContainer)

        val btnRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, dp(8), 0, 0)
        }
        btnRow.addView(makeActionButton("+ 添加信息") { showPersonalEditorDialog(null) },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) })
        btnRow.addView(makeSecondaryButton("批量添加") { showPersonalBatchDialog() },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) })
        btnRow.addView(makeSecondaryButton("匹配与隐私") { showPersonalOptionsDialog() },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        card.addView(btnRow)
        return card
    }

    private fun buildPersonalPreviewCard(): LinearLayout {
        val card = makeCard("实时匹配预览")
        personalPreviewInput = makeField("试一试：输入前缀或数字尾号预览匹配结果", InputType.TYPE_CLASS_TEXT)
        personalPreviewInput.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) {
                refreshPersonalPreview(s?.toString().orEmpty())
            }
        })
        card.addView(personalPreviewInput, fieldMarginParams())

        personalPreviewList = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, dp(6), 0, 0)
        }
        card.addView(personalPreviewList)
        return card
    }

    private fun refreshPersonalSection() {
        val book = PersonalInfoStore.get(this, forceCheck = true)
        val opts = book.options
        val active = book.activeEntries
        personalUpdatingUi = true
        personalSwitch.isChecked = opts.enabled
        personalUpdatingUi = false

        personalDescView.text = if (!opts.enabled) {
            "补全已关闭，已保存 ${active.size} 条信息"
        } else {
            val triggers = ArrayList<String>(2)
            if (opts.prefix) triggers.add("至少 ${opts.minimum} 位前缀")
            if (opts.suffix) triggers.add("${opts.tailLength} 位数字尾号")
            if (triggers.isEmpty()) "请在「匹配与隐私」中开启前缀或尾号匹配"
            else "输入${triggers.joinToString("或")}触发补全 · 共 ${active.size} 条"
        }

        personalFilterRow.removeAllViews()
        val filters: List<Pair<PersonalKind?, String>> = listOf(null to "全部") +
            PersonalKind.entries.map { it to it.title }
        for ((idx, pair) in filters.withIndex()) {
            val selected = personalFilter == pair.first
            val chip = makeMiniChip(pair.second, active = selected) {
                personalFilter = pair.first
                refreshPersonalSection()
            }
            val lp = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { if (idx > 0) marginStart = dp(6) }
            personalFilterRow.addView(chip, lp)
        }

        personalListContainer.removeAllViews()
        val visible = active.filter { personalFilter == null || it.kind == personalFilter }
        if (visible.isEmpty()) {
            personalListContainer.addView(makeStatusLine(
                personalFilter?.let { "还没有保存${it.title}" } ?: "还没有保存个人信息，点下方「+ 添加信息」开始"
            ))
        } else {
            for (entry in visible) {
                val itemRow = LinearLayout(this).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(dp(10), dp(8), dp(8), dp(8))
                    background = GradientDrawable().apply {
                        setColor(color(R.color.brand_surface))
                        cornerRadius = dp(8).toFloat()
                    }
                    setOnClickListener { showPersonalEditorDialog(entry) }
                }
                itemRow.addView(TextView(this).apply {
                    text = entry.kind.title
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 11f)
                    typeface = HengFonts.medium()
                    setTextColor(color(R.color.brand_primary))
                    setPadding(dp(6), dp(2), dp(6), dp(2))
                    background = GradientDrawable().apply {
                        setColor(Color.parseColor("#E8EEFA"))
                        cornerRadius = dp(5).toFloat()
                    }
                })
                val bodyCol = LinearLayout(this).apply {
                    orientation = LinearLayout.VERTICAL
                    setPadding(dp(8), 0, dp(6), 0)
                }
                bodyCol.addView(TextView(this).apply {
                    text = entry.display(opts.mask)
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
                    typeface = Typeface.MONOSPACE
                    setTextColor(color(R.color.brand_text_primary))
                    maxLines = 1
                })
                if (entry.note.isNotEmpty()) {
                    bodyCol.addView(TextView(this).apply {
                        text = entry.note
                        setTextSize(TypedValue.COMPLEX_UNIT_DIP, 11.5f)
                        typeface = HengFonts.regular()
                        setTextColor(color(R.color.brand_text_secondary))
                        maxLines = 1
                    })
                }
                itemRow.addView(bodyCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                itemRow.addView(makeMiniChip("删除") {
                    AlertDialog.Builder(this)
                        .setTitle("删除这条信息？")
                        .setMessage("同时清除这条信息的使用记录。")
                        .setPositiveButton("删除") { _, _ ->
                            PersonalInfoStore.update(this) { it.delete(entry.id) }
                            refreshPersonalSection()
                        }
                        .setNegativeButton("取消", null)
                        .show()
                })
                personalListContainer.addView(itemRow, LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = dp(6) })
            }
        }
        refreshPersonalPreview(personalPreviewInput.text?.toString().orEmpty())
    }

    private fun refreshPersonalPreview(query: String) {
        personalPreviewList.removeAllViews()
        if (query.isEmpty()) return
        val book = PersonalInfoStore.get(this)
        val matches = book.matches(query)
        if (matches.isEmpty()) {
            personalPreviewList.addView(makeStatusLine("没有匹配的信息"))
            return
        }
        for (m in matches.take(4)) {
            personalPreviewList.addView(TextView(this).apply {
                text = "[${if (m.suffix) "尾号" else "前缀"}] ${m.entry.display(book.options.mask)}" +
                    if (m.entry.note.isNotEmpty()) " · ${m.entry.note}" else ""
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13f)
                typeface = HengFonts.regular()
                setTextColor(color(R.color.brand_text_primary))
                setPadding(dp(2), dp(2), dp(2), dp(2))
            })
        }
    }

    private fun showPersonalEditorDialog(editing: PersonalEntry?) {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(4))
        }
        val kindGroup = RadioGroup(this).apply {
            orientation = RadioGroup.HORIZONTAL
        }
        val autoId = View.generateViewId()
        val kindIds = LinkedHashMap<PersonalKind, Int>()
        if (editing == null) {
            kindGroup.addView(RadioButton(this).apply {
                id = autoId
                text = "自动"
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12.5f)
            })
        }
        for (k in PersonalKind.entries) {
            val rid = View.generateViewId()
            kindIds[k] = rid
            kindGroup.addView(RadioButton(this).apply {
                id = rid
                text = k.title
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12.5f)
            })
        }
        kindGroup.check(if (editing == null) autoId else (kindIds[editing.kind] ?: autoId))
        box.addView(kindGroup)

        val valueInput = makeField("手机号、邮箱、QQ 号或自定义内容", InputType.TYPE_CLASS_TEXT).apply {
            setText(editing?.value.orEmpty())
        }
        val detectView = makeStatusLine("")
        val noteInput = makeField("备注（选填），例如工作号", InputType.TYPE_CLASS_TEXT).apply {
            setText(editing?.note.orEmpty())
        }
        val allowSuffixBox = CheckBox(this).apply {
            text = "允许通过末尾数字匹配"
            isChecked = editing?.allowSuffix == true
        }
        box.addView(valueInput, fieldMarginParams())
        box.addView(detectView)
        box.addView(noteInput, fieldMarginParams())
        box.addView(allowSuffixBox, fieldMarginParams())

        fun selectedKind(): PersonalKind {
            val checked = kindGroup.checkedRadioButtonId
            if (editing == null && checked == autoId) {
                return PersonalBook.detect(valueInput.text.toString())
            }
            return kindIds.entries.firstOrNull { it.value == checked }?.key ?: PersonalKind.CUSTOM
        }

        fun updateHints() {
            val k = selectedKind()
            val v = valueInput.text.toString().trim()
            detectView.text = if (editing == null && kindGroup.checkedRadioButtonId == autoId && v.isNotEmpty()) {
                "将自动识别为：${k.title}"
            } else {
                ""
            }
            allowSuffixBox.visibility = if (k == PersonalKind.CUSTOM) View.VISIBLE else View.GONE
        }
        kindGroup.setOnCheckedChangeListener { _, _ -> updateHints() }
        valueInput.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) { updateHints() }
        })
        updateHints()

        val dialog = AlertDialog.Builder(this)
            .setTitle(if (editing == null) "添加个人信息" else "编辑个人信息")
            .setView(box)
            .setPositiveButton("保存", null)
            .setNegativeButton("取消", null)
            .create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                try {
                    val kind = selectedKind()
                    val entry = (editing ?: PersonalEntry(kind = kind, value = "")).copy(
                        kind = kind,
                        value = valueInput.text.toString(),
                        note = noteInput.text.toString(),
                        allowSuffix = kind == PersonalKind.CUSTOM && allowSuffixBox.isChecked
                    )
                    PersonalInfoStore.update(this) { it.save(entry) }
                    refreshPersonalSection()
                    Toast.makeText(this, if (editing == null) "已添加信息" else "已更新信息", Toast.LENGTH_SHORT).show()
                    dialog.dismiss()
                } catch (e: PersonalValidationException) {
                    Toast.makeText(this, e.message ?: "输入不合法", Toast.LENGTH_SHORT).show()
                }
            }
        }
        dialog.show()
    }

    private fun showPersonalBatchDialog() {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(4))
        }
        box.addView(makeStatusLine("每行一条，自动识别类型；可用 Tab 分隔备注。"))
        val input = EditText(this).apply {
            hint = "13800138000\t工作号\nname@example.com\t个人邮箱"
            minLines = 5
            gravity = Gravity.TOP or Gravity.START
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
            setHintTextColor(color(R.color.brand_text_secondary))
            setPadding(dp(10), dp(8), dp(10), dp(8))
            background = cardBorderDrawable()
        }
        box.addView(input, fieldMarginParams())

        val dialog = AlertDialog.Builder(this)
            .setTitle("批量添加个人信息")
            .setView(box)
            .setPositiveButton("保存", null)
            .setNegativeButton("取消", null)
            .create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                try {
                    var added = 0
                    PersonalInfoStore.update(this) { book ->
                        val (count, next) = book.saveBatch(input.text.toString())
                        added = count
                        next
                    }
                    refreshPersonalSection()
                    Toast.makeText(this, "已添加 $added 条信息", Toast.LENGTH_SHORT).show()
                    dialog.dismiss()
                } catch (e: PersonalValidationException) {
                    Toast.makeText(this, e.message ?: "部分内容不合法", Toast.LENGTH_LONG).show()
                }
            }
        }
        dialog.show()
    }

    private fun showPersonalOptionsDialog() {
        var opts = PersonalInfoStore.get(this).options
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(4))
        }
        val minInput = makeField("前缀最少位数（2-8）", InputType.TYPE_CLASS_NUMBER).apply {
            setText(opts.minimum.toString())
        }
        val tailInput = makeField("数字尾号位数（2-8）", InputType.TYPE_CLASS_NUMBER).apply {
            setText(opts.tailLength.toString())
        }
        box.addView(makeSwitchRow("前缀匹配", "输入开头字符触发补全", opts.prefix) { opts = opts.copy(prefix = it) })
        box.addView(minInput, fieldMarginParams())
        box.addView(makeSwitchRow("数字尾号匹配", "输入手机号/QQ 末尾数字触发", opts.suffix) { opts = opts.copy(suffix = it) })
        box.addView(tailInput, fieldMarginParams())
        box.addView(makeSwitchRow("忽略英文大小写", "匹配邮箱或英文内容时不区分大小写", opts.ignoreCase) { opts = opts.copy(ignoreCase = it) })
        box.addView(makeSwitchRow("脱敏显示", "在候选条和设置列表中隐藏部分字符", opts.mask) { opts = opts.copy(mask = it) })

        AlertDialog.Builder(this)
            .setTitle("匹配与隐私设置")
            .setView(box)
            .setPositiveButton("保存") { _, _ ->
                val minLen = (minInput.text.toString().toIntOrNull() ?: opts.minimum).coerceIn(2, 8)
                val tailLen = (tailInput.text.toString().toIntOrNull() ?: opts.tailLength).coerceIn(2, 8)
                val finalOpts = opts.copy(minimum = minLen, tailLength = tailLen)
                PersonalInfoStore.update(this) { it.updateOptions { finalOpts } }
                refreshPersonalSection()
                Toast.makeText(this, "匹配设置已保存", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("取消", null)
            .show()
    }

    // ---------- 自定义短语（编码 -> 短语，custom_phrase.txt） ----------

    private fun buildPhraseCard(): LinearLayout {
        val card = makeCard(null)
        phraseSummaryView = makeStatusLine("已配置 0 条 · 输入快捷编码直接出词")
        card.addView(phraseSummaryView)

        phraseSearchInput = makeField("搜索编码或内容…", InputType.TYPE_CLASS_TEXT)
        phraseSearchInput.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) { renderPhraseList() }
        })
        card.addView(phraseSearchInput, fieldMarginParams().apply { bottomMargin = dp(8) })

        phraseListContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
        }
        card.addView(phraseListContainer)

        card.addView(makeActionButton("+ 添加自定义短语") { showPhraseEditorDialog(null) }, buttonMarginParams())
        return card
    }

    private fun refreshPhraseSection() {
        phraseEntries = CustomPhraseStore.list(this)
        phraseSummaryView.text = "已配置 ${phraseEntries.size} 条 · 保存在 custom_phrase.txt，沿用词库同步周期跨设备同步"
        renderPhraseList()
    }

    private fun renderPhraseList() {
        phraseListContainer.removeAllViews()
        val q = phraseSearchInput.text?.toString()?.trim()?.lowercase().orEmpty()
        val filtered = if (q.isEmpty()) phraseEntries else phraseEntries.filter {
            it.code.lowercase().contains(q) || it.text.lowercase().contains(q)
        }
        if (filtered.isEmpty()) {
            phraseListContainer.addView(makeStatusLine(
                if (q.isEmpty()) "还没有自定义短语（例如设置编码 mail → 你的邮箱）" else "没有匹配的短语"
            ))
            return
        }
        val shown = filtered.take(30)
        for (entry in shown) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(10), dp(8), dp(8), dp(8))
                background = GradientDrawable().apply {
                    setColor(color(R.color.brand_surface))
                    cornerRadius = dp(8).toFloat()
                }
                setOnClickListener { showPhraseEditorDialog(entry) }
            }
            row.addView(TextView(this).apply {
                text = entry.code
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
                typeface = Typeface.MONOSPACE
                setTextColor(color(R.color.brand_primary))
                setPadding(dp(6), dp(2), dp(6), dp(2))
                background = GradientDrawable().apply {
                    setColor(Color.parseColor("#E8EEFA"))
                    cornerRadius = dp(5).toFloat()
                }
            })
            row.addView(TextView(this).apply {
                text = entry.text
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
                typeface = HengFonts.regular()
                setTextColor(color(R.color.brand_text_primary))
                setPadding(dp(8), 0, dp(6), 0)
                maxLines = 1
            }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            row.addView(makeMiniChip("删除") {
                AlertDialog.Builder(this)
                    .setTitle("删除短语")
                    .setMessage("确认删除「${entry.code} → ${entry.text}」？")
                    .setPositiveButton("删除") { _, _ ->
                        if (entry !in CustomPhraseStore.list(this)) {
                            Toast.makeText(this, "短语已同步更新，请重新选择", Toast.LENGTH_SHORT).show()
                            refreshPhraseSection()
                            return@setPositiveButton
                        }
                        phraseEntries = CustomPhraseStore.delete(this, entry.lineIndex)
                        redeployPhrasesAsync("已删除短语")
                        refreshPhraseSection()
                    }
                    .setNegativeButton("取消", null)
                    .show()
            })
            phraseListContainer.addView(row, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(6) })
        }
        if (filtered.size > shown.size) {
            phraseListContainer.addView(makeStatusLine("仅展示前 ${shown.size} 条，可输入关键字筛选（共 ${filtered.size} 条）"))
        }
    }

    private fun showPhraseEditorDialog(editing: CustomPhraseEntry?) {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(4))
        }
        val codeInput = makeField("快捷编码（如 dz、yx）", InputType.TYPE_CLASS_TEXT).apply {
            setText(editing?.code.orEmpty())
        }
        val textInput = makeField("上屏内容", InputType.TYPE_CLASS_TEXT).apply {
            setText(editing?.text.orEmpty())
        }
        val weightInput = makeField("权重（默认 100，越大越靠前）", InputType.TYPE_CLASS_NUMBER).apply {
            setText((editing?.weight ?: 100).toString())
        }
        box.addView(codeInput, fieldMarginParams())
        box.addView(textInput, fieldMarginParams())
        box.addView(weightInput, fieldMarginParams())

        val dialog = AlertDialog.Builder(this)
            .setTitle(if (editing == null) "添加自定义短语" else "编辑自定义短语")
            .setView(box)
            .setPositiveButton("保存", null)
            .setNegativeButton("取消", null)
            .create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                try {
                    require(editing == null || editing in CustomPhraseStore.list(this)) {
                        "短语已同步更新，请重新选择"
                    }
                    val weight = weightInput.text.toString().toIntOrNull() ?: 100
                    phraseEntries = CustomPhraseStore.save(
                        this,
                        editing?.lineIndex,
                        codeInput.text.toString(),
                        textInput.text.toString(),
                        weight
                    )
                    redeployPhrasesAsync(if (editing == null) "短语已添加并生效" else "短语已更新并生效")
                    refreshPhraseSection()
                    dialog.dismiss()
                } catch (e: IllegalArgumentException) {
                    Toast.makeText(this, e.message ?: "输入不合法", Toast.LENGTH_SHORT).show()
                }
            }
        }
        dialog.show()
    }

    private fun redeployPhrasesAsync(toastMsg: String) {
        ioExecutor.execute {
            HengEngine.redeploy()
            runOnUiThread {
                Toast.makeText(this, toastMsg, Toast.LENGTH_SHORT).show()
            }
        }
    }

    private fun makeMiniChip(label: String, active: Boolean = false, onClick: () -> Unit): TextView =
        TextView(this).apply {
            text = label
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.medium()
            setTextColor(if (active) color(R.color.brand_on_primary) else color(R.color.brand_text_primary))
            setPadding(dp(10), dp(5), dp(10), dp(5))
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(7).toFloat()
                setColor(if (active) color(R.color.brand_primary) else color(R.color.brand_surface))
            }
            setOnClickListener { onClick() }
        }

    private fun makeSecondaryButton(label: String, onClick: () -> Unit): Button =
        Button(this).apply {
            text = label
            isAllCaps = false
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            minWidth = 0
            minimumWidth = 0
            minHeight = dp(42)
            minimumHeight = dp(42)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_text_primary))
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(10).toFloat()
                setColor(color(R.color.brand_surface))
            }
            setOnClickListener { onClick() }
        }

    private fun showSchemaPicker() {
        val list = if (schemas.isNotEmpty()) schemas else HengEngine.getSchemas()
        val names = list.map { it.name }.toTypedArray()
        val currentId = if (previewSession != 0L) HengEngine.getStatus(previewSession).schemaId else "rime_ice"
        val checkedIdx = list.indexOfFirst { it.id == currentId }.coerceAtLeast(0)

        AlertDialog.Builder(this)
            .setTitle("选择输入方案")
            .setSingleChoiceItems(names, checkedIdx) { dialog, which ->
                val chosen = list[which]
                if (chosen.id != "t9") {
                    HengEngine.setLast26KeySchema(this, chosen.id)
                }
                HengEngine.selectSchema(0L, chosen.id)
                if (previewSession != 0L) {
                    HengEngine.selectSchema(previewSession, chosen.id)
                }
                refreshSchemaLabel()
                Toast.makeText(this, "已切换为 ${chosen.name}", Toast.LENGTH_SHORT).show()
                dialog.dismiss()
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun performSyncLogin() {
        val url = serverInput.text.toString().trim()
        val user = userInput.text.toString().trim()
        val pass = passInput.text.toString()
        if (url.isEmpty() || user.isEmpty() || pass.isEmpty()) {
            Toast.makeText(this, "请填写服务器地址、用户名和密码", Toast.LENGTH_SHORT).show()
            return
        }
        syncStatusView.text = "同步状态：正在登录…"
        ioExecutor.execute {
            val ok = HengEngine.syncConfigure(url, user, pass)
            val err = if (ok) null else HengEngine.lastError()
            runOnUiThread {
                if (ok) {
                    switchingAccount = false
                    passInput.text.clear()
                    Toast.makeText(this, "登录成功，已启动云词库同步", Toast.LENGTH_SHORT).show()
                } else {
                    Toast.makeText(this, "登录失败：${err ?: "请检查网络与地址"}", Toast.LENGTH_LONG).show()
                }
                refreshSyncViews()
            }
        }
    }

    private fun performSyncNow() {
        ioExecutor.execute {
            val ok = HengEngine.syncNow()
            runOnUiThread {
                Toast.makeText(
                    this,
                    if (ok) "已触发立即同步（含词库、短语与个人信息）" else "请先登录并启用同步",
                    Toast.LENGTH_SHORT
                ).show()
                refreshSyncViews()
                if (ok) {
                    val refreshAll = Runnable {
                        if (!isFinishing && !isDestroyed) {
                            refreshSyncViews()
                            reloadList.run()
                        }
                    }
                    window.decorView.postDelayed(refreshAll, 1500L)
                    window.decorView.postDelayed(refreshAll, 3500L)
                }
            }
        }
    }

    private fun refreshSyncViews() {
        val cfg = HengEngine.syncConfig()
        val loggedIn = cfg.configured
        if (!loggedIn) switchingAccount = false
        val showForm = !loggedIn || switchingAccount
        accountSummary.text = if (loggedIn) "已登录 · ${cfg.username}\n${cfg.serverUrl}" else "未登录"
        listOf(serverInput, userInput, passInput, loginButton).forEach {
            it.visibility = if (showForm) View.VISIBLE else View.GONE
        }
        changeAccount.visibility = if (loggedIn) View.VISIBLE else View.GONE
        changeAccount.text = if (switchingAccount) "取消切换" else "切换账号"
        (loginButton.layoutParams as? LinearLayout.LayoutParams)?.let { lp ->
            val targetMargin = if (loggedIn) dp(8) else 0
            if (lp.marginStart != targetMargin) {
                lp.marginStart = targetMargin
                loginButton.requestLayout()
            }
        }
        syncButton.visibility = if (showForm) View.GONE else View.VISIBLE
        if (cfg.serverUrl.isNotEmpty() && serverInput.text.isEmpty()) {
            serverInput.setText(cfg.serverUrl)
        }
        if (cfg.username.isNotEmpty() && userInput.text.isEmpty()) {
            userInput.setText(cfg.username)
        }
        val st = HengEngine.syncStatus()
        deviceIdView.text = st.installationId.ifEmpty { "—" }
        syncStatusView.text = buildString {
            append("同步状态：")
            append(when {
                !loggedIn -> "未登录"
                !st.enabled -> "已停用"
                st.state == "error" -> "同步失败，稍后重试"
                st.state == "running" -> "同步中"
                st.state == "deferred" -> "等待空闲"
                st.state == "ok" -> "同步成功"
                else -> "已启用"
            })
            if (st.lastError.isNotEmpty()) {
                append("\n最近错误：").append(st.lastError)
            }
        }
        refreshClipboardViews()
    }

    private fun refreshClipboardViews() {
        val cc = HengEngine.clipboardConfig()
        clipSyncUpdatingUi = true
        clipSwitch.isChecked = cc.enabled
        clipSyncUpdatingUi = false
        clipPassInput.hint = if (cc.hasPassphrase) {
            "已保存本地加密口令（留空保持不变，输入新口令可更换）"
        } else {
            "请输入本地加密口令（与 Mac / Web 控制台保持一致）"
        }
        clipStatusView.text = when {
            !cc.syncReady -> "剪贴板同步：请先登录上方云同步账号"
            !cc.enabled -> if (cc.hasPassphrase) "剪贴板同步：已关闭（已存加密口令）" else "剪贴板同步：未开启"
            !cc.hasPassphrase -> "剪贴板同步：已开启，但尚未设置加密口令"
            else -> "剪贴板同步：已就绪（端到端加密 · 账号 ${cc.username}）"
        }
    }

    private fun onClipSwitchChanged(enabled: Boolean) {
        val cc = HengEngine.clipboardConfig()
        val typedPass = clipPassInput.text.toString()
        if (enabled && typedPass.isEmpty() && !cc.hasPassphrase) {
            Toast.makeText(this, "请先在下方输入端到端加密口令再开启", Toast.LENGTH_SHORT).show()
            clipSyncUpdatingUi = true
            clipSwitch.isChecked = false
            clipSyncUpdatingUi = false
            return
        }
        val passArg = typedPass.takeIf { it.isNotEmpty() }
        val ok = HengEngine.clipboardSetConfig(enabled, passArg)
        if (ok) {
            if (typedPass.isNotEmpty()) clipPassInput.setText("")
            Toast.makeText(
                this,
                if (enabled) "已开启跨设备剪贴板同步" else "已关闭跨设备剪贴板同步",
                Toast.LENGTH_SHORT
            ).show()
        } else {
            Toast.makeText(this, "保存失败：${HengEngine.lastError() ?: "未知错误"}", Toast.LENGTH_SHORT).show()
        }
        refreshClipboardViews()
    }

    private fun saveClipboardConfig() {
        val cc = HengEngine.clipboardConfig()
        val typedPass = clipPassInput.text.toString()
        val wantEnable = if (typedPass.isNotEmpty()) true else clipSwitch.isChecked
        if (wantEnable && typedPass.isEmpty() && !cc.hasPassphrase) {
            Toast.makeText(this, "请输入本地加密口令（至少 1 个字符）", Toast.LENGTH_SHORT).show()
            return
        }
        val passArg = typedPass.takeIf { it.isNotEmpty() }
        val ok = HengEngine.clipboardSetConfig(wantEnable, passArg)
        if (ok) {
            clipPassInput.setText("")
            Toast.makeText(this, "剪贴板加密设置已保存到本地", Toast.LENGTH_SHORT).show()
        } else {
            Toast.makeText(this, "保存失败：${HengEngine.lastError() ?: "未知错误"}", Toast.LENGTH_SHORT).show()
        }
        refreshClipboardViews()
    }

    private fun refreshEngineSettingsUi() {
        refreshSchemaLabel()
        if (::englishPrioritySwitch.isInitialized) {
            engineUiUpdating = true
            englishPrioritySwitch.isChecked = HengEngine.getFeature(HengFeatures.ENGLISH_PRIORITY)
            emojiCandidatesSwitch.isChecked = HengEngine.getFeature(HengFeatures.EMOJI_CANDIDATES)
            typoCorrectionSwitch.isChecked = HengEngine.getFeature(HengFeatures.TYPO_CORRECTION)
            if (previewSession != 0L) {
                traditionalSwitch.isChecked =
                    HengEngine.syncAndGetOption(previewSession, HengOptions.TRADITIONALIZATION)
            }
            engineUiUpdating = false
        }
        if (fuzzySwitches.isNotEmpty()) {
            fuzzyUpdatingUi = true
            for ((key, sw) in fuzzySwitches) {
                sw.isChecked = HengEngine.getFeature(key)
            }
            fuzzyUpdatingUi = false
        }
        refreshHapticUi()
    }

    private fun refreshHapticUi() {
        if (!::hapticSwitch.isInitialized) return
        val enabled = HengEngine.isHapticEnabled(this)
        val level = HengEngine.hapticLevel(this)
        hapticUpdatingUi = true
        hapticSwitch.isChecked = enabled
        hapticTestButton.isEnabled = enabled
        hapticTestButton.alpha = if (enabled) 1f else 0.45f
        hapticLevelButtons.getOrNull(level - 1)?.let { btn ->
            if (hapticLevelsGroup.checkedRadioButtonId != btn.id) {
                hapticLevelsGroup.check(btn.id)
            }
        }
        hapticUpdatingUi = false
    }

    private fun refreshSchemaLabel() {
        if (!::schemaValueView.isInitialized) return
        val name = if (previewSession != 0L) {
            HengEngine.getStatus(previewSession).schemaName
        } else {
            "雾凇拼音"
        }
        schemaValueView.text = "$name ›"
    }

    private fun refreshStatusBadges() {
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        val enabled = imm.enabledInputMethodList.any { it.packageName == packageName }
        val defaultIme = Settings.Secure.getString(contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD) ?: ""
        val selected = defaultIme.startsWith("$packageName/")

        statusEnableBadge.text = if (enabled) "✓ 步骤 1：已在系统设置中启用衡输入法" else "○ 步骤 1：尚未在系统设置中启用衡输入法"
        statusSelectBadge.text = if (selected) "✓ 步骤 2：衡输入法已设为当前键盘" else "○ 步骤 2：点击下方按钮切换为衡输入法"
    }

    private fun makeCard(title: String?): LinearLayout =
        LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(14))
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(14).toFloat()
                setColor(color(R.color.brand_card))
            }
            if (!title.isNullOrEmpty()) {
                addView(TextView(this@MainActivity).apply {
                    text = title
                    setTextSize(TypedValue.COMPLEX_UNIT_DIP, 16f)
                    typeface = HengFonts.bold()
                    setTextColor(color(R.color.brand_text_primary))
                    setPadding(0, 0, 0, dp(6))
                })
            }
        }

    private fun makeTrackedSwitchRow(
        title: String,
        subtitle: String,
        initial: Boolean,
        onToggle: (Boolean) -> Unit
    ): Pair<View, SwitchCompat> {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(8), 0, dp(8))
        }
        val textCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        textCol.addView(TextView(this).apply {
            text = title
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
        })
        textCol.addView(TextView(this).apply {
            text = subtitle
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_secondary))
        })
        val sw = SwitchCompat(this).apply {
            isChecked = initial
            setOnCheckedChangeListener { _, checked -> onToggle(checked) }
        }
        row.addView(textCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        row.addView(sw)
        return row to sw
    }

    private fun makeSwitchRow(
        title: String,
        subtitle: String,
        initial: Boolean,
        onToggle: (Boolean) -> Unit
    ): View = makeTrackedSwitchRow(title, subtitle, initial, onToggle).first

    private fun makeActionButton(label: String, onClick: () -> Unit): Button =
        Button(this).apply {
            text = label
            isAllCaps = false
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            minWidth = 0
            minimumWidth = 0
            minHeight = dp(42)
            minimumHeight = dp(42)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            typeface = HengFonts.medium()
            setTextColor(color(R.color.brand_on_primary))
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(10).toFloat()
                setColor(color(R.color.brand_primary))
            }
            setOnClickListener { onClick() }
        }

    private fun makeField(hintText: String, inputTypeFlag: Int): EditText =
        EditText(this).apply {
            hint = hintText
            inputType = inputTypeFlag
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14.5f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_primary))
            setHintTextColor(color(R.color.brand_text_secondary))
            setPadding(dp(12), dp(10), dp(12), dp(10))
            background = cardBorderDrawable()
        }

    private fun makeStatusLine(initial: String): TextView =
        TextView(this).apply {
            text = initial
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13f)
            typeface = HengFonts.regular()
            setTextColor(color(R.color.brand_text_secondary))
            setPadding(0, dp(4), 0, dp(4))
        }

    private fun cardBorderDrawable(): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(8).toFloat()
            setStroke(dp(1), color(R.color.brand_divider))
            setColor(color(R.color.brand_surface))
        }

    private fun cardMarginParams() = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT
    ).apply { bottomMargin = dp(14) }

    private fun buttonMarginParams() = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT
    ).apply { topMargin = dp(8) }

    private fun fieldMarginParams() = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT
    ).apply { topMargin = dp(8) }

    private fun color(resId: Int): Int = ContextCompat.getColor(this, resId)

    private fun dp(value: Int): Int =
        TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            value.toFloat(),
            resources.displayMetrics
        ).toInt()

    private fun dpF(value: Float): Float =
        TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            value,
            resources.displayMetrics
        )
}
