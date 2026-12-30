package im.heng.ime

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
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
import im.heng.ime.engine.HengEngine
import im.heng.ime.engine.HengFeatures
import im.heng.ime.engine.HengOptions
import im.heng.ime.engine.SchemaItem
import im.heng.ime.ime.HengFonts
import java.util.concurrent.Executors

class MainActivity : AppCompatActivity() {

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var previewSession: Long = 0L
    private var schemas: List<SchemaItem> = emptyList()

    private lateinit var statusEnableBadge: TextView
    private lateinit var statusSelectBadge: TextView
    private lateinit var schemaValueView: TextView
    private lateinit var engineInfoView: TextView
    private lateinit var deviceIdView: TextView
    private lateinit var syncStatusView: TextView
    private lateinit var serverInput: EditText
    private lateinit var userInput: EditText
    private lateinit var passInput: EditText
    private lateinit var clipSwitch: SwitchCompat
    private lateinit var clipPassInput: EditText
    private lateinit var clipStatusView: TextView
    private var clipSyncUpdatingUi = false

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
        ViewCompat.requestApplyInsets(content)
        refreshStatusBadges()
        refreshSyncViews()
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
        refreshSchemaLabel()
    }

    override fun onDestroy() {
        if (previewSession != 0L) {
            HengEngine.endSession(previewSession)
            previewSession = 0L
        }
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

        settingsCard.addView(makeSwitchRow(
            "英文词优先",
            "中英混输时优先匹配高频英文词",
            HengEngine.getFeature(HengFeatures.ENGLISH_PRIORITY)
        ) { checked ->
            HengEngine.setFeature(HengFeatures.ENGLISH_PRIORITY, checked)
        })

        settingsCard.addView(makeSwitchRow(
            "表情候选",
            "输入中文热词时自动附带对应 Emoji 候选",
            HengEngine.getFeature(HengFeatures.EMOJI_CANDIDATES)
        ) { checked ->
            HengEngine.setFeature(HengFeatures.EMOJI_CANDIDATES, checked)
        })

        settingsCard.addView(makeSwitchRow(
            "快打拼写纠错",
            "自动纠正相邻按键顺序手误（如 wozneme → 我怎么）",
            HengEngine.getFeature(HengFeatures.TYPO_CORRECTION)
        ) { checked ->
            HengEngine.setFeature(HengFeatures.TYPO_CORRECTION, checked)
        })

        settingsCard.addView(makeSwitchRow(
            "默认繁体输出",
            "通过内置纯 Rust OpenCC 实时简繁转换",
            previewSession != 0L && HengEngine.getOption(previewSession, HengOptions.TRADITIONALIZATION)
        ) { checked ->
            if (previewSession != 0L) {
                HengEngine.setOption(previewSession, HengOptions.TRADITIONALIZATION, checked)
            }
        })

        settingsCard.addView(makeSwitchRow(
            "按键震动反馈",
            "点击键盘按键时提供轻量触觉反馈",
            HengEngine.isHapticEnabled(this)
        ) { checked ->
            HengEngine.setHapticEnabled(this, checked)
        })
        root.addView(settingsCard, cardMarginParams())

        // Card 4: Cloud Sync & E2EE Clipboard Sync
        val syncCard = makeCard("云同步（词库 & 剪贴板）")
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
        syncCard.addView(serverInput, fieldMarginParams())
        syncCard.addView(userInput, fieldMarginParams())
        syncCard.addView(passInput, fieldMarginParams())

        val syncBtnRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        val btnLogin = makeActionButton("登录并启用同步") { performSyncLogin() }
        val btnSyncNow = makeActionButton("立即同步") { performSyncNow() }
        syncBtnRow.addView(btnLogin, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(8) })
        syncBtnRow.addView(btnSyncNow, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        syncCard.addView(syncBtnRow, buttonMarginParams())

        syncStatusView = makeStatusLine("同步状态：未配置")
        syncCard.addView(syncStatusView)

        // Divider + Cross-Device E2EE Clipboard Sync section
        syncCard.addView(View(this).apply {
            setBackgroundColor(color(R.color.brand_divider))
        }, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(1)).apply {
            topMargin = dp(12)
            bottomMargin = dp(10)
        })

        val clipRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(4), 0, dp(4))
        }
        val clipTitleCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        clipTitleCol.addView(TextView(this).apply {
            text = "跨设备剪贴板同步（端到端加密）"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
            typeface = HengFonts.medium()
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
        syncCard.addView(clipRow)

        clipPassInput = makeField(
            "本地加密口令（与 Mac / Web 控制台保持一致，绝不上传服务端）",
            InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        )
        syncCard.addView(clipPassInput, fieldMarginParams())

        val btnSaveClip = makeActionButton("保存剪贴板加密设置") { saveClipboardConfig() }
        syncCard.addView(btnSaveClip, buttonMarginParams())

        clipStatusView = makeStatusLine("剪贴板同步：未开启")
        syncCard.addView(clipStatusView)

        root.addView(syncCard, cardMarginParams())

        refreshSchemaLabel()
        return container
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
                    if (ok) "已触发立即同步" else "请先登录并启用同步",
                    Toast.LENGTH_SHORT
                ).show()
                refreshSyncViews()
            }
        }
    }

    private fun refreshSyncViews() {
        val cfg = HengEngine.syncConfig()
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
            append(if (!st.configured) "未配置" else if (st.enabled) st.state else "已停用")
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

    private fun refreshSchemaLabel() {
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

    private fun makeCard(title: String): LinearLayout =
        LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(14))
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(14).toFloat()
                setColor(color(R.color.brand_card))
            }
            addView(TextView(this@MainActivity).apply {
                text = title
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 16f)
                typeface = HengFonts.bold()
                setTextColor(color(R.color.brand_text_primary))
                setPadding(0, 0, 0, dp(6))
            })
        }

    private fun makeSwitchRow(
        title: String,
        subtitle: String,
        initial: Boolean,
        onToggle: (Boolean) -> Unit
    ): View {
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
        return row
    }

    private fun makeActionButton(label: String, onClick: () -> Unit): Button =
        Button(this).apply {
            text = label
            isAllCaps = false
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14.5f)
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
}
