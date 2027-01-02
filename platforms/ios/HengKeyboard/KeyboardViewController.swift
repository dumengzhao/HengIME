import UIKit

/// WeType (微信输入法) faithful iOS custom keyboard matching reference Screenshots 1–5:
/// - Seamless #E5E7EC canvas (light) / #191A1E (dark) with white circular top-bar controls
/// - Screenshot 1: Exact 9-key T9 layout (unified 4-row left punct/pinyin card, clean white 3×3 tiles,
///   4 equal-height right action rows [⌫ / 重输 / ☺ / 换行], white [123 / 空格 / two-tone 中英])
/// - Screenshots 2 & 3: 2-page 4×2 rounded-square feature cards with ⌃ + 云同步 pill + page dots
/// - Paged emoji and symbol grids with a scrollable category strip.
/// - Screenshot 5: WYSIWYG 定制工具栏 (green ✓ + pinned white circles w/ `-` badges + white sheet)
/// - In-keyboard 键盘选择 picker, 常用语 quick phrases, categorized Symbols, and 3×4 Numpad
final class KeyboardViewController: UIInputViewController {

    private var sessionId: UInt64 = 0
    private var currentMode: KeyboardMode = .alpha
    private var shiftState: ShiftState = .off
    private var lastShiftTapTime: TimeInterval = 0

    private var asciiMode: Bool = false
    private var tradMode: Bool = false
    private var schemaId: String = "rime_ice"
    private var schemaName: String = "雾凇拼音"
    private var candidateState: HengCandidateState = .empty
    private var expandedCandidates: Bool = false

    private var emojiCategoryIndex: Int = 0
    private var symbolCategoryIndex: Int = 0
    private var menuPageIndex: Int = 0
    private var syncBannerText: String = "云同步"

    private var isT9Schema: Bool { schemaId == "t9" }
    private var defaultMainMode: KeyboardMode { (isT9Schema && !asciiMode) ? .t9 : .alpha }

    private var backspaceTimer: Timer?

    // Root views
    private let preeditContainer = UIView()
    private let preeditLabel = UILabel()
    private let contentStack = UIView()
    private let keyboardLayer = UIStackView()
    private let topBar = UIView()
    private let toolbarRow = UIStackView()
    private let candidateBar = UIView()
    private let candidateScroll = UIScrollView()
    private let candidateStack = UIStackView()
    private let expandButton = UIButton(type: .system)
    private let bodySlot = UIView()
    private let keysStack = UIStackView()
    private let candidateOverlay = UIView()
    private let candidateExpandBody = UIStackView()
    private let panelOverlay = UIView()

    // Live T9 dynamic references
    private weak var t9LeftCard: UIView?
    private weak var t9SplitLabel: UILabel?

    private var preeditHeightConstraint: NSLayoutConstraint?
    private var contentHeightConstraint: NSLayoutConstraint?

    // Screenshot 1–5 Dynamic Palette
    private static func dynColor(light: UIColor, dark: UIColor) -> UIColor {
        UIColor { $0.userInterfaceStyle == .dark ? dark : light }
    }

    private let bgColor = dynColor(
        light: UIColor(red: 0.898, green: 0.906, blue: 0.925, alpha: 1), // #E5E7EC
        dark: UIColor(red: 0.098, green: 0.102, blue: 0.118, alpha: 1)   // #191A1E
    )
    private let circleBgColor = dynColor(
        light: .white,
        dark: UIColor(red: 0.169, green: 0.176, blue: 0.200, alpha: 1)   // #2B2D33
    )
    private let keyBgColor = dynColor(
        light: .white,
        dark: UIColor(red: 0.196, green: 0.208, blue: 0.235, alpha: 1)   // #32353C
    )
    private let funcKeyBgColor = dynColor(
        light: UIColor(red: 0.745, green: 0.765, blue: 0.804, alpha: 1), // #BEC3CD
        dark: UIColor(red: 0.141, green: 0.149, blue: 0.173, alpha: 1)   // #24262C
    )
    private let funcDividerColor = dynColor(
        light: UIColor(red: 0.655, green: 0.678, blue: 0.722, alpha: 1), // #A7ADB8
        dark: UIColor(red: 0.180, green: 0.192, blue: 0.220, alpha: 1)
    )
    private let brandGreen = UIColor(red: 0.098, green: 0.765, blue: 0.490, alpha: 1)   // #19C37D
    private let accentGreen = UIColor(red: 0.212, green: 0.776, blue: 0.510, alpha: 1)  // #36C682
    private let keyTextColor = dynColor(
        light: UIColor(red: 0.102, green: 0.102, blue: 0.102, alpha: 1), // #1A1A1A
        dark: UIColor(red: 0.949, green: 0.953, blue: 0.961, alpha: 1)
    )
    private let hintTextColor = dynColor(
        light: UIColor(red: 0.490, green: 0.510, blue: 0.541, alpha: 1), // #7D828A
        dark: UIColor(red: 0.557, green: 0.576, blue: 0.612, alpha: 1)
    )
    private let iconTintColor = dynColor(
        light: UIColor(red: 0.290, green: 0.306, blue: 0.333, alpha: 1), // #4A4E55
        dark: UIColor(red: 0.831, green: 0.843, blue: 0.867, alpha: 1)
    )
    private let dividerColor = dynColor(
        light: UIColor(red: 0.827, green: 0.843, blue: 0.875, alpha: 1), // #D3D7DF
        dark: UIColor(red: 0.180, green: 0.192, blue: 0.220, alpha: 1)
    )
    private let candHlBgColor = dynColor(
        light: UIColor(red: 0.847, green: 0.961, blue: 0.902, alpha: 1), // #D8F5E6
        dark: UIColor(red: 0.086, green: 0.224, blue: 0.157, alpha: 1)
    )
    private let candHlTextColor = dynColor(
        light: UIColor(red: 0.071, green: 0.722, blue: 0.420, alpha: 1), // #12B86B
        dark: UIColor(red: 0.157, green: 0.851, blue: 0.537, alpha: 1)
    )
    private let panelCardColor = dynColor(
        light: UIColor(red: 0.973, green: 0.976, blue: 0.980, alpha: 1), // #F8F9FA
        dark: UIColor(red: 0.145, green: 0.157, blue: 0.180, alpha: 1)
    )
    private let panelSheetColor = dynColor(
        light: .white,
        dark: UIColor(red: 0.133, green: 0.141, blue: 0.165, alpha: 1)
    )
    private let minusBadgeColor = dynColor(
        light: UIColor(red: 0.698, green: 0.718, blue: 0.753, alpha: 1), // #B2B7C0
        dark: UIColor(red: 0.361, green: 0.376, blue: 0.416, alpha: 1)
    )
    private let dotInactiveColor = dynColor(
        light: UIColor(red: 0.761, green: 0.776, blue: 0.808, alpha: 1),
        dark: UIColor(red: 0.271, green: 0.282, blue: 0.322, alpha: 1)
    )

    private func bodyHeightPt() -> CGFloat {
        switch HengPaths.keyboardHeightLevel {
        case 0: return 226
        case 2: return 278
        default: return 252
        }
    }

    private func totalContentHeightPt() -> CGFloat { 50 + bodyHeightPt() }

    // MARK: - Lifecycle

    override func viewDidLoad() {
        super.viewDidLoad()
        HengPaths.startObservingSettingsChanges()
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(handleExternalSettingsChanged),
            name: .hengSettingsDidChange,
            object: nil
        )
        if HengBridge.shared.ensureInitialized() {
            sessionId = HengBridge.shared.startSession(appId: "im.heng.ime.keyboard")
            HengBridge.shared.syncSharedSettingsToEngine(session: sessionId)
            refreshEngineFlags()
        }
        currentMode = defaultMainMode
        setupHierarchy()
        rebuildToolbarRow()
        rebuildMainBody()
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        if sessionId == 0 && HengBridge.shared.ensureInitialized() {
            sessionId = HengBridge.shared.startSession(appId: "im.heng.ime.keyboard")
        }
        if sessionId != 0 {
            HengBridge.shared.redeploy()
            HengBridge.shared.clear(session: sessionId)
            HengBridge.shared.syncSharedSettingsToEngine(session: sessionId)
            refreshEngineFlags()
        }
        shiftState = .off
        expandedCandidates = false
        candidateState = .empty
        currentMode = defaultMainMode
        contentHeightConstraint?.constant = totalContentHeightPt()
        rebuildToolbarRow()
        updateCandidateUI()
        setMode(defaultMainMode)
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        stopBackspaceRepeat()
        if sessionId != 0 {
            HengBridge.shared.clear(session: sessionId)
            HengBridge.shared.flushUserData()
        }
    }

    override func didReceiveMemoryWarning() {
        super.didReceiveMemoryWarning()
        HengBridge.shared.flushUserData()
    }

    override func textDidChange(_ textInput: UITextInput?) {
        super.textDidChange(textInput)
        if isKeyGridMode(currentMode) {
            rebuildMainBody()
        }
    }

    deinit {
        NotificationCenter.default.removeObserver(self, name: .hengSettingsDidChange, object: nil)
        stopBackspaceRepeat()
        if sessionId != 0 {
            HengBridge.shared.endSession(sessionId)
            sessionId = 0
        }
    }

    @objc private func handleExternalSettingsChanged() {
        guard sessionId != 0 else { return }
        let prevSchema = schemaId
        let prevTrad = tradMode
        HengBridge.shared.syncSharedSettingsToEngine(session: sessionId)
        refreshEngineFlags()
        rebuildToolbarRow()
        if currentMode == .menu {
            renderMenuPanel()
        } else if prevSchema != schemaId && (currentMode == .alpha || currentMode == .t9 || currentMode == .keyboardPicker) {
            setMode(defaultMainMode)
        }
        if prevTrad != tradMode && candidateState.isComposing {
            refreshComposition()
        }
    }

    // MARK: - View Hierarchy

    private func setupHierarchy() {
        view.backgroundColor = bgColor

        let rootStack = UIStackView()
        rootStack.axis = .vertical
        rootStack.spacing = 0
        rootStack.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(rootStack)
        NSLayoutConstraint.activate([
            rootStack.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            rootStack.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            rootStack.topAnchor.constraint(equalTo: view.topAnchor),
            rootStack.bottomAnchor.constraint(equalTo: view.bottomAnchor)
        ])

        // 1. Preedit strip
        preeditContainer.backgroundColor = bgColor
        preeditContainer.clipsToBounds = true
        preeditContainer.translatesAutoresizingMaskIntoConstraints = false
        preeditLabel.font = UIFont.systemFont(ofSize: 12.5, weight: .semibold)
        preeditLabel.textColor = candHlTextColor
        preeditLabel.lineBreakMode = .byTruncatingHead
        preeditLabel.translatesAutoresizingMaskIntoConstraints = false
        preeditContainer.addSubview(preeditLabel)
        let preeditH = preeditContainer.heightAnchor.constraint(equalToConstant: 0)
        preeditHeightConstraint = preeditH
        NSLayoutConstraint.activate([
            preeditH,
            preeditLabel.leadingAnchor.constraint(equalTo: preeditContainer.leadingAnchor, constant: 16),
            preeditLabel.trailingAnchor.constraint(equalTo: preeditContainer.trailingAnchor, constant: -16),
            preeditLabel.centerYAnchor.constraint(equalTo: preeditContainer.centerYAnchor)
        ])
        rootStack.addArrangedSubview(preeditContainer)

        // 2. Fixed-height stack holding both keyboardLayer and full-height panelOverlay (zero jitter)
        contentStack.backgroundColor = bgColor
        contentStack.translatesAutoresizingMaskIntoConstraints = false
        let cH = contentStack.heightAnchor.constraint(equalToConstant: totalContentHeightPt())
        cH.priority = UILayoutPriority(999)
        cH.isActive = true
        contentHeightConstraint = cH
        rootStack.addArrangedSubview(contentStack)

        keyboardLayer.axis = .vertical
        keyboardLayer.spacing = 0
        keyboardLayer.translatesAutoresizingMaskIntoConstraints = false
        contentStack.addSubview(keyboardLayer)
        NSLayoutConstraint.activate([
            keyboardLayer.leadingAnchor.constraint(equalTo: contentStack.leadingAnchor),
            keyboardLayer.trailingAnchor.constraint(equalTo: contentStack.trailingAnchor),
            keyboardLayer.topAnchor.constraint(equalTo: contentStack.topAnchor),
            keyboardLayer.bottomAnchor.constraint(equalTo: contentStack.bottomAnchor)
        ])

        // Top Bar (50pt seamless #E5E7EC)
        topBar.backgroundColor = bgColor
        topBar.translatesAutoresizingMaskIntoConstraints = false
        topBar.heightAnchor.constraint(equalToConstant: 50).isActive = true
        keyboardLayer.addArrangedSubview(topBar)

        toolbarRow.axis = .horizontal
        toolbarRow.alignment = .center
        toolbarRow.spacing = 10
        toolbarRow.translatesAutoresizingMaskIntoConstraints = false
        topBar.addSubview(toolbarRow)
        NSLayoutConstraint.activate([
            toolbarRow.leadingAnchor.constraint(equalTo: topBar.leadingAnchor, constant: 12),
            toolbarRow.trailingAnchor.constraint(equalTo: topBar.trailingAnchor, constant: -12),
            toolbarRow.topAnchor.constraint(equalTo: topBar.topAnchor, constant: 5),
            toolbarRow.bottomAnchor.constraint(equalTo: topBar.bottomAnchor, constant: -5)
        ])

        candidateBar.isHidden = true
        candidateBar.translatesAutoresizingMaskIntoConstraints = false
        topBar.addSubview(candidateBar)
        NSLayoutConstraint.activate([
            candidateBar.leadingAnchor.constraint(equalTo: topBar.leadingAnchor, constant: 8),
            candidateBar.trailingAnchor.constraint(equalTo: topBar.trailingAnchor, constant: -8),
            candidateBar.topAnchor.constraint(equalTo: topBar.topAnchor, constant: 4),
            candidateBar.bottomAnchor.constraint(equalTo: topBar.bottomAnchor, constant: -4)
        ])

        candidateScroll.showsHorizontalScrollIndicator = false
        candidateScroll.translatesAutoresizingMaskIntoConstraints = false
        candidateStack.axis = .horizontal
        candidateStack.spacing = 0
        candidateStack.alignment = .center
        candidateStack.translatesAutoresizingMaskIntoConstraints = false
        candidateScroll.addSubview(candidateStack)

        expandButton.setImage(sfImage("chevron.down", pointSize: 14, weight: .semibold), for: .normal)
        expandButton.tintColor = iconTintColor
        expandButton.backgroundColor = circleBgColor
        expandButton.layer.cornerRadius = 17
        expandButton.translatesAutoresizingMaskIntoConstraints = false
        expandButton.addTarget(self, action: #selector(handleToggleExpand), for: .touchUpInside)

        candidateBar.addSubview(candidateScroll)
        candidateBar.addSubview(expandButton)
        NSLayoutConstraint.activate([
            candidateScroll.leadingAnchor.constraint(equalTo: candidateBar.leadingAnchor),
            candidateScroll.topAnchor.constraint(equalTo: candidateBar.topAnchor),
            candidateScroll.bottomAnchor.constraint(equalTo: candidateBar.bottomAnchor),
            candidateScroll.trailingAnchor.constraint(equalTo: expandButton.leadingAnchor, constant: -6),

            candidateStack.leadingAnchor.constraint(equalTo: candidateScroll.contentLayoutGuide.leadingAnchor),
            candidateStack.trailingAnchor.constraint(equalTo: candidateScroll.contentLayoutGuide.trailingAnchor),
            candidateStack.topAnchor.constraint(equalTo: candidateScroll.contentLayoutGuide.topAnchor),
            candidateStack.bottomAnchor.constraint(equalTo: candidateScroll.contentLayoutGuide.bottomAnchor),
            candidateStack.heightAnchor.constraint(equalTo: candidateScroll.frameLayoutGuide.heightAnchor),

            expandButton.trailingAnchor.constraint(equalTo: candidateBar.trailingAnchor),
            expandButton.centerYAnchor.constraint(equalTo: candidateBar.centerYAnchor),
            expandButton.widthAnchor.constraint(equalToConstant: 34),
            expandButton.heightAnchor.constraint(equalToConstant: 34)
        ])

        // Body Slot
        bodySlot.backgroundColor = bgColor
        bodySlot.translatesAutoresizingMaskIntoConstraints = false
        keyboardLayer.addArrangedSubview(bodySlot)

        keysStack.axis = .vertical
        keysStack.distribution = .fillEqually
        keysStack.spacing = 7
        keysStack.translatesAutoresizingMaskIntoConstraints = false
        bodySlot.addSubview(keysStack)
        NSLayoutConstraint.activate([
            keysStack.leadingAnchor.constraint(equalTo: bodySlot.leadingAnchor, constant: 6),
            keysStack.trailingAnchor.constraint(equalTo: bodySlot.trailingAnchor, constant: -6),
            keysStack.topAnchor.constraint(equalTo: bodySlot.topAnchor, constant: 2),
            keysStack.bottomAnchor.constraint(equalTo: bodySlot.bottomAnchor, constant: -7)
        ])

        // Expanded candidates overlay
        candidateOverlay.backgroundColor = bgColor
        candidateOverlay.isHidden = true
        candidateOverlay.translatesAutoresizingMaskIntoConstraints = false
        let expandV = UIStackView()
        expandV.axis = .vertical
        expandV.spacing = 6
        expandV.translatesAutoresizingMaskIntoConstraints = false
        candidateExpandBody.axis = .horizontal
        candidateExpandBody.spacing = 6
        expandV.addArrangedSubview(candidateExpandBody)
        expandV.addArrangedSubview(makeSimpleBottomBar(backAction: #selector(handleCloseExpand)))
        candidateOverlay.addSubview(expandV)
        bodySlot.addSubview(candidateOverlay)
        NSLayoutConstraint.activate([
            candidateOverlay.leadingAnchor.constraint(equalTo: bodySlot.leadingAnchor),
            candidateOverlay.trailingAnchor.constraint(equalTo: bodySlot.trailingAnchor),
            candidateOverlay.topAnchor.constraint(equalTo: bodySlot.topAnchor),
            candidateOverlay.bottomAnchor.constraint(equalTo: bodySlot.bottomAnchor),

            expandV.leadingAnchor.constraint(equalTo: candidateOverlay.leadingAnchor, constant: 8),
            expandV.trailingAnchor.constraint(equalTo: candidateOverlay.trailingAnchor, constant: -8),
            expandV.topAnchor.constraint(equalTo: candidateOverlay.topAnchor, constant: 2),
            expandV.bottomAnchor.constraint(equalTo: candidateOverlay.bottomAnchor, constant: -7)
        ])

        // Full-height panel overlay (Screenshots 2, 3, 4, 5, Keyboard Picker, Symbols, Phrases)
        panelOverlay.backgroundColor = bgColor
        panelOverlay.isHidden = true
        panelOverlay.translatesAutoresizingMaskIntoConstraints = false
        contentStack.addSubview(panelOverlay)
        NSLayoutConstraint.activate([
            panelOverlay.leadingAnchor.constraint(equalTo: contentStack.leadingAnchor),
            panelOverlay.trailingAnchor.constraint(equalTo: contentStack.trailingAnchor),
            panelOverlay.topAnchor.constraint(equalTo: contentStack.topAnchor),
            panelOverlay.bottomAnchor.constraint(equalTo: contentStack.bottomAnchor)
        ])
    }

    private func isKeyGridMode(_ mode: KeyboardMode) -> Bool {
        mode == .alpha || mode == .t9 || mode == .numpad
    }

    // MARK: - Screenshot 1 Top Bar (White Circular Controls)

    private func rebuildToolbarRow() {
        toolbarRow.arrangedSubviews.forEach {
            toolbarRow.removeArrangedSubview($0)
            $0.removeFromSuperview()
        }

        // Left: White circle (36pt) with bold green brand mark "衡"
        let logoBtn = makeCircleButton(title: "衡", tint: brandGreen, fontSize: 17, bold: true, action: #selector(handleOpenMenu))
        toolbarRow.addArrangedSubview(logoBtn)

        let spacer = UIView()
        spacer.setContentHuggingPriority(.defaultLow, for: .horizontal)
        toolbarRow.addArrangedSubview(spacer)

        // Right: User-customized pinned white circles
        let tools = HengPaths.toolbarItems.compactMap { ToolbarTool(rawValue: $0) }.prefix(ToolbarTool.maxPinned)
        for tool in tools {
            toolbarRow.addArrangedSubview(makeToolbarCircleButton(tool))
        }
    }

    private func makeToolbarCircleButton(_ tool: ToolbarTool) -> UIButton {
        switch tool {
        case .layout:
            if isT9Schema && !asciiMode {
                return makeCircleButton(title: "26", tint: iconTintColor, fontSize: 13, bold: true, action: #selector(handleToggleT9Layout))
            } else {
                return makeCircleButton(sfSymbol: "square.grid.3x3.fill", tint: iconTintColor, action: #selector(handleToggleT9Layout))
            }
        case .trad:
            return makeCircleButton(title: "繁", tint: tradMode ? brandGreen : iconTintColor, fontSize: 16, bold: tradMode, action: #selector(handleToggleTrad))
        case .emoji:
            return makeCircleButton(sfSymbol: "face.smiling", tint: iconTintColor, action: #selector(handleOpenEmoji))
        case .hide:
            return makeCircleButton(sfSymbol: "chevron.down", tint: iconTintColor, action: #selector(handleDismissKeyboard))
        case .phrases:
            return makeCircleButton(sfSymbol: "cube", tint: iconTintColor, action: #selector(handleOpenPhrases))
        case .symbols:
            return makeCircleButton(sfSymbol: "number", tint: iconTintColor, action: #selector(handleOpenSymbols))
        case .numpad:
            return makeCircleButton(title: "123", tint: iconTintColor, fontSize: 12, bold: true, action: #selector(handleOpenNumpad))
        case .height:
            return makeCircleButton(sfSymbol: "arrow.up.and.down.square", tint: iconTintColor, action: #selector(handleCycleHeight))
        }
    }

    // MARK: - Screenshot 1 Main Key Grids (9-Key T9, 26-Key Alpha, Numpad)

    private func rebuildMainBody() {
        stopBackspaceRepeat()
        t9LeftCard = nil
        t9SplitLabel = nil

        keysStack.arrangedSubviews.forEach {
            keysStack.removeArrangedSubview($0)
            $0.removeFromSuperview()
        }

        switch currentMode {
        case .t9: buildT9Body()
        case .numpad: buildNumpadBody()
        default: build26KeyBody()
        }
    }

    private func buildT9Body() {
        let gap: CGFloat = 6
        let outer = UIView()
        let leftCenter = UIView()
        let rightCol = UIView()
        layoutWeightedRow(outer, items: [(leftCenter, 4.08), (rightCol, 1.00)], spacing: gap)

        let upper3Rows = UIView()
        let bottomRow = UIView()
        layoutWeightedColumn(leftCenter, items: [(upper3Rows, 3.0), (bottomRow, 1.0)], spacing: gap)

        // Col 1 Rows 1-3: Unified gray card (4 equal punct rows when idle; T9 pinyin pills when composing)
        let leftCard = UIView()
        leftCard.backgroundColor = funcKeyBgColor
        leftCard.clipsToBounds = true
        applyWeTypeShadow(leftCard, clip: true)
        t9LeftCard = leftCard

        // Cols 2-4 Rows 1-3: Clean white 3x3 T9 tiles
        let gridStack = UIStackView()
        gridStack.axis = .vertical
        gridStack.distribution = .fillEqually
        gridStack.spacing = gap
        for (rIdx, rowSpecs) in KeyboardLayout.t9GridRows(isComposing: candidateState.isComposing).enumerated() {
            let rStack = UIStackView()
            rStack.axis = .horizontal
            rStack.distribution = .fillEqually
            rStack.spacing = gap
            for (cIdx, spec) in rowSpecs.enumerated() {
                let tile = makeGestureTile(spec: spec, showTopHint: false)
                if rIdx == 0 && cIdx == 0 {
                    t9SplitLabel = tile.mainLabel
                }
                rStack.addArrangedSubview(tile)
            }
            gridStack.addArrangedSubview(rStack)
        }
        layoutWeightedRow(upper3Rows, items: [(leftCard, 0.98), (gridStack, 3.10)], spacing: gap)

        // Row 4 Cols 1-4: [符号 (gray)] [123 (white)] [🌐? (white)] [空格 (white)] [中/英 (white two-tone)]
        var bottomItems: [(UIView, CGFloat)] = [
            (makeActionButton(spec: KeySpec("符号", action: .modeSymbols, isFunction: true)), 0.98),
            (makeActionButton(spec: KeySpec("123", action: .modeNumpad, isFunction: false)), 0.85)
        ]
        if needsInputModeSwitchKey {
            bottomItems.append((makeIconActionButton(sfSymbol: "globe", spec: KeySpec("", action: .globe, isFunction: false)), 0.72))
        }
        bottomItems.append((makeActionButton(spec: KeySpec("空格", action: .space, isFunction: false)), needsInputModeSwitchKey ? 1.15 : 1.40))
        bottomItems.append((makeLangToggleButton(ascii: false), 0.85))
        layoutWeightedRow(bottomRow, items: bottomItems, spacing: gap)

        // Right Col (Col 5): 4 EQUAL-HEIGHT ROWS matching Screenshot 1 [⌫] [重输] [☺] [换行]
        let bsBtn = makeIconActionButton(sfSymbol: "delete.left", spec: KeySpec("", action: .backspace, isFunction: true))
        let clearBtn = makeActionButton(spec: KeySpec("重输", action: .clearInput, isFunction: true))
        let emojiBtn = makeIconActionButton(sfSymbol: "face.smiling", spec: KeySpec("", action: .modeEmoji, isFunction: true))
        let retAccent = isReturnAccent()
        let retBtn = makeActionButton(spec: KeySpec(returnKeyLabel(), action: .returnKey, isFunction: !retAccent, isAccent: retAccent))
        layoutWeightedColumn(rightCol, items: [(bsBtn, 1.0), (clearBtn, 1.0), (emojiBtn, 1.0), (retBtn, 1.0)], spacing: gap)

        keysStack.addArrangedSubview(outer)
        refreshT9DynamicChrome()
    }

    private func refreshT9DynamicChrome() {
        let composing = candidateState.isComposing
        t9SplitLabel?.text = composing ? "分词" : "@#"

        guard let card = t9LeftCard else { return }
        card.subviews.forEach { $0.removeFromSuperview() }

        if composing && !candidateState.t9Syllables.isEmpty {
            let scroll = UIScrollView()
            scroll.showsVerticalScrollIndicator = false
            scroll.translatesAutoresizingMaskIntoConstraints = false
            let stack = UIStackView()
            stack.axis = .vertical
            stack.spacing = 4
            stack.translatesAutoresizingMaskIntoConstraints = false
            for syl in candidateState.t9Syllables {
                let btn = UIButton(type: .system)
                btn.setTitle(syl, for: .normal)
                btn.titleLabel?.font = UIFont.systemFont(ofSize: 15, weight: .semibold)
                btn.setTitleColor(candHlTextColor, for: .normal)
                btn.backgroundColor = keyBgColor
                btn.layer.cornerRadius = 6.5
                btn.heightAnchor.constraint(equalToConstant: 34).isActive = true
                btn.addTarget(self, action: #selector(handlePinSyllableTap(_:)), for: .touchUpInside)
                stack.addArrangedSubview(btn)
            }
            scroll.addSubview(stack)
            card.addSubview(scroll)
            NSLayoutConstraint.activate([
                scroll.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 4),
                scroll.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -4),
                scroll.topAnchor.constraint(equalTo: card.topAnchor, constant: 4),
                scroll.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -4),

                stack.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
                stack.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
                stack.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
                stack.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
                stack.widthAnchor.constraint(equalTo: scroll.frameLayoutGuide.widthAnchor)
            ])
        } else {
            // Screenshot 1 exact 4 equal stacked rows (， / 。 / ？ / ！) with hairlines
            let colStack = UIStackView()
            colStack.axis = .vertical
            colStack.distribution = .fillEqually
            colStack.spacing = 0
            colStack.translatesAutoresizingMaskIntoConstraints = false
            for (idx, punct) in KeyboardLayout.t9IdlePuncts.enumerated() {
                let cell = UIView()
                if idx > 0 {
                    let line = UIView()
                    line.backgroundColor = funcDividerColor.withAlphaComponent(0.55)
                    line.translatesAutoresizingMaskIntoConstraints = false
                    cell.addSubview(line)
                    NSLayoutConstraint.activate([
                        line.topAnchor.constraint(equalTo: cell.topAnchor),
                        line.leadingAnchor.constraint(equalTo: cell.leadingAnchor),
                        line.trailingAnchor.constraint(equalTo: cell.trailingAnchor),
                        line.heightAnchor.constraint(equalToConstant: 0.6)
                    ])
                }
                let btn = UIButton(type: .system)
                btn.setTitle(punct, for: .normal)
                btn.titleLabel?.font = UIFont.systemFont(ofSize: 18, weight: .regular)
                btn.setTitleColor(keyTextColor, for: .normal)
                btn.translatesAutoresizingMaskIntoConstraints = false
                btn.addTarget(self, action: #selector(handleDirectTitleTap(_:)), for: .touchUpInside)
                cell.addSubview(btn)
                NSLayoutConstraint.activate([
                    btn.leadingAnchor.constraint(equalTo: cell.leadingAnchor),
                    btn.trailingAnchor.constraint(equalTo: cell.trailingAnchor),
                    btn.topAnchor.constraint(equalTo: cell.topAnchor),
                    btn.bottomAnchor.constraint(equalTo: cell.bottomAnchor)
                ])
                colStack.addArrangedSubview(cell)
            }
            card.addSubview(colStack)
            NSLayoutConstraint.activate([
                colStack.leadingAnchor.constraint(equalTo: card.leadingAnchor),
                colStack.trailingAnchor.constraint(equalTo: card.trailingAnchor),
                colStack.topAnchor.constraint(equalTo: card.topAnchor),
                colStack.bottomAnchor.constraint(equalTo: card.bottomAnchor)
            ])
        }
    }

    private func build26KeyBody() {
        let rows = KeyboardLayout.alphaRows(
            shift: shiftState,
            asciiMode: asciiMode,
            needsGlobe: needsInputModeSwitchKey,
            spaceLabel: asciiMode ? "Space" : "空格",
            returnLabel: returnKeyLabel(),
            returnAccent: isReturnAccent()
        )
        for (rowIdx, rowSpecs) in rows.enumerated() {
            let rowView = UIView()
            var items: [(UIView, CGFloat)] = []
            if rowIdx == 1 { items.append((UIView(), 0.5)) }
            for spec in rowSpecs {
                let v: UIView
                switch spec.action {
                case .char:
                    v = makeGestureTile(spec: spec, showTopHint: true)
                case .shift:
                    let sym = shiftState == .capsLock ? "capslock.fill" : (shiftState == .once ? "shift.fill" : "shift")
                    v = makeIconActionButton(sfSymbol: sym, spec: spec)
                case .backspace:
                    v = makeIconActionButton(sfSymbol: "delete.left", spec: spec)
                case .globe:
                    v = makeIconActionButton(sfSymbol: "globe", spec: spec)
                case .toggleLang:
                    v = makeLangToggleButton(ascii: asciiMode)
                default:
                    v = makeActionButton(spec: spec)
                }
                items.append((v, spec.weight))
            }
            if rowIdx == 1 { items.append((UIView(), 0.5)) }
            layoutWeightedRow(rowView, items: items, spacing: 4)
            keysStack.addArrangedSubview(rowView)
        }
    }

    private func buildNumpadBody() {
        let gap: CGFloat = 6
        let outer = UIView()

        let leftBox = UIView()
        leftBox.backgroundColor = funcKeyBgColor
        leftBox.clipsToBounds = true
        applyWeTypeShadow(leftBox, clip: true)
        let leftScroll = UIScrollView()
        leftScroll.showsVerticalScrollIndicator = false
        leftScroll.translatesAutoresizingMaskIntoConstraints = false
        let leftStack = UIStackView()
        leftStack.axis = .vertical
        leftStack.spacing = 0
        leftStack.translatesAutoresizingMaskIntoConstraints = false
        for sym in KeyboardLayout.numpadLeftSymbols {
            let btn = UIButton(type: .system)
            btn.setTitle(sym, for: .normal)
            btn.titleLabel?.font = UIFont.systemFont(ofSize: 17)
            btn.setTitleColor(keyTextColor, for: .normal)
            btn.heightAnchor.constraint(equalToConstant: 40).isActive = true
            btn.addTarget(self, action: #selector(handleDirectTitleTap(_:)), for: .touchUpInside)
            leftStack.addArrangedSubview(btn)
        }
        leftScroll.addSubview(leftStack)
        leftBox.addSubview(leftScroll)
        NSLayoutConstraint.activate([
            leftScroll.leadingAnchor.constraint(equalTo: leftBox.leadingAnchor),
            leftScroll.trailingAnchor.constraint(equalTo: leftBox.trailingAnchor),
            leftScroll.topAnchor.constraint(equalTo: leftBox.topAnchor),
            leftScroll.bottomAnchor.constraint(equalTo: leftBox.bottomAnchor),

            leftStack.leadingAnchor.constraint(equalTo: leftScroll.contentLayoutGuide.leadingAnchor),
            leftStack.trailingAnchor.constraint(equalTo: leftScroll.contentLayoutGuide.trailingAnchor),
            leftStack.topAnchor.constraint(equalTo: leftScroll.contentLayoutGuide.topAnchor),
            leftStack.bottomAnchor.constraint(equalTo: leftScroll.contentLayoutGuide.bottomAnchor),
            leftStack.widthAnchor.constraint(equalTo: leftScroll.frameLayoutGuide.widthAnchor)
        ])

        let centerGrid = UIStackView()
        centerGrid.axis = .vertical
        centerGrid.distribution = .fillEqually
        centerGrid.spacing = gap
        for rowSpecs in KeyboardLayout.numpadGridRows() {
            let rStack = UIStackView()
            rStack.axis = .horizontal
            rStack.distribution = .fillEqually
            rStack.spacing = gap
            for spec in rowSpecs {
                let btn = makeActionButton(spec: spec)
                if case .directText = spec.action {
                    btn.titleLabel?.font = UIFont.systemFont(ofSize: 21, weight: .regular)
                }
                rStack.addArrangedSubview(btn)
            }
            centerGrid.addArrangedSubview(rStack)
        }

        let rightCol = UIView()
        let bsBtn = makeIconActionButton(sfSymbol: "delete.left", spec: KeySpec("", action: .backspace, isFunction: true))
        let atBtn = makeActionButton(spec: KeySpec("@", action: .directText("@"), isFunction: true))
        let backBtn = makeActionButton(spec: KeySpec((isT9Schema && !asciiMode) ? "九键" : "返回", action: .modeMain, isFunction: true))
        let retAccent = isReturnAccent()
        let retBtn = makeActionButton(spec: KeySpec(returnKeyLabel(), action: .returnKey, isFunction: !retAccent, isAccent: retAccent))
        layoutWeightedColumn(rightCol, items: [(bsBtn, 1.0), (atBtn, 1.0), (backBtn, 1.0), (retBtn, 1.0)], spacing: gap)

        layoutWeightedRow(outer, items: [(leftBox, 0.98), (centerGrid, 3.10), (rightCol, 1.00)], spacing: gap)
        keysStack.addArrangedSubview(outer)
    }

    // MARK: - Candidates & Expanded Grid

    private func updateCandidateUI() {
        if currentMode == .t9 {
            refreshT9DynamicChrome()
        }

        let composing = candidateState.isComposing
        let preedit = candidateState.preedit.isEmpty ? candidateState.input : candidateState.preedit
        preeditLabel.text = preedit
        preeditHeightConstraint?.constant = (composing && !preedit.isEmpty) ? 20 : 0

        let showBar = composing || !candidateState.candidates.isEmpty
        toolbarRow.isHidden = showBar
        candidateBar.isHidden = !showBar

        if !composing { expandedCandidates = false }
        if !showBar {
            candidateOverlay.isHidden = true
            return
        }

        candidateStack.arrangedSubviews.forEach {
            candidateStack.removeArrangedSubview($0)
            $0.removeFromSuperview()
        }
        for (idx, text) in candidateState.candidates.enumerated() {
            if idx > 0 {
                let sep = UIView()
                sep.backgroundColor = dividerColor
                sep.translatesAutoresizingMaskIntoConstraints = false
                sep.widthAnchor.constraint(equalToConstant: 0.75).isActive = true
                sep.heightAnchor.constraint(equalToConstant: 18).isActive = true
                candidateStack.addArrangedSubview(sep)
            }
            let isHl = composing && idx == candidateState.highlighted
            let btn = UIButton(type: .system)
            btn.tag = idx
            btn.setTitle(text, for: .normal)
            btn.titleLabel?.font = UIFont.systemFont(ofSize: isHl ? 18 : 17, weight: isHl ? .semibold : .regular)
            btn.setTitleColor(isHl ? candHlTextColor : keyTextColor, for: .normal)
            btn.contentEdgeInsets = UIEdgeInsets(top: 6, left: 13, bottom: 6, right: 13)
            btn.addTarget(self, action: #selector(handleCandidateTap(_:)), for: .touchUpInside)
            candidateStack.addArrangedSubview(btn)
        }
        candidateScroll.setContentOffset(.zero, animated: false)
        expandButton.isHidden = composing && candidateState.candidates.count <= 3
        let icon = composing ? (expandedCandidates ? "chevron.up" : "chevron.down") : "xmark"
        expandButton.setImage(sfImage(icon, pointSize: 14, weight: .semibold), for: .normal)

        if expandedCandidates {
            rebuildExpandedCandidatePanel()
            candidateOverlay.isHidden = false
        } else {
            candidateOverlay.isHidden = true
        }
    }

    private func rebuildExpandedCandidatePanel() {
        candidateExpandBody.arrangedSubviews.forEach {
            candidateExpandBody.removeArrangedSubview($0)
            $0.removeFromSuperview()
        }

        if isT9Schema && !candidateState.t9Syllables.isEmpty {
            let sScroll = UIScrollView()
            sScroll.showsVerticalScrollIndicator = false
            sScroll.widthAnchor.constraint(equalToConstant: 60).isActive = true
            let sStack = UIStackView()
            sStack.axis = .vertical
            sStack.spacing = 5
            sStack.translatesAutoresizingMaskIntoConstraints = false
            for syl in candidateState.t9Syllables {
                let btn = UIButton(type: .system)
                btn.setTitle(syl, for: .normal)
                btn.titleLabel?.font = UIFont.systemFont(ofSize: 15, weight: .semibold)
                btn.setTitleColor(candHlTextColor, for: .normal)
                btn.backgroundColor = keyBgColor
                applyWeTypeShadow(btn)
                btn.heightAnchor.constraint(equalToConstant: 36).isActive = true
                btn.addTarget(self, action: #selector(handlePinSyllableTap(_:)), for: .touchUpInside)
                sStack.addArrangedSubview(btn)
            }
            sScroll.addSubview(sStack)
            NSLayoutConstraint.activate([
                sStack.leadingAnchor.constraint(equalTo: sScroll.contentLayoutGuide.leadingAnchor),
                sStack.trailingAnchor.constraint(equalTo: sScroll.contentLayoutGuide.trailingAnchor),
                sStack.topAnchor.constraint(equalTo: sScroll.contentLayoutGuide.topAnchor),
                sStack.bottomAnchor.constraint(equalTo: sScroll.contentLayoutGuide.bottomAnchor),
                sStack.widthAnchor.constraint(equalTo: sScroll.frameLayoutGuide.widthAnchor)
            ])
            candidateExpandBody.addArrangedSubview(sScroll)
        }

        let scroll = UIScrollView()
        let grid = UIStackView()
        grid.axis = .vertical
        grid.spacing = 6
        grid.translatesAutoresizingMaskIntoConstraints = false
        let items = candidateState.candidates
        let cols = 4
        var i = 0
        while i < items.count {
            let row = UIStackView()
            row.axis = .horizontal
            row.distribution = .fillEqually
            row.spacing = 6
            for c in 0..<cols {
                let idx = i + c
                if idx < items.count {
                    let isHl = idx == candidateState.highlighted
                    let btn = UIButton(type: .system)
                    btn.tag = idx
                    btn.setTitle(items[idx], for: .normal)
                    btn.titleLabel?.font = UIFont.systemFont(ofSize: 16.5, weight: isHl ? .semibold : .regular)
                    btn.titleLabel?.lineBreakMode = .byTruncatingTail
                    btn.setTitleColor(isHl ? candHlTextColor : keyTextColor, for: .normal)
                    btn.backgroundColor = isHl ? candHlBgColor : keyBgColor
                    applyWeTypeShadow(btn)
                    btn.heightAnchor.constraint(equalToConstant: 40).isActive = true
                    btn.addTarget(self, action: #selector(handleCandidateTap(_:)), for: .touchUpInside)
                    row.addArrangedSubview(btn)
                } else {
                    row.addArrangedSubview(UIView())
                }
            }
            grid.addArrangedSubview(row)
            i += cols
        }
        scroll.addSubview(grid)
        NSLayoutConstraint.activate([
            grid.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            grid.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            grid.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            grid.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
            grid.widthAnchor.constraint(equalTo: scroll.frameLayoutGuide.widthAnchor)
        ])
        candidateExpandBody.addArrangedSubview(scroll)
    }

    // MARK: - Screenshots 2 & 3: Feature Menu Panel

    private struct FeatureCardItem {
        let title: String
        let sfSymbol: String?
        let glyph: String?
        let active: Bool
        let action: Selector
    }

    private func renderMenuPanel() {
        panelOverlay.subviews.forEach { $0.removeFromSuperview() }
        let root = makePanelRootStack()

        // Top Bar: White circle `⌃` + spacer + White pill `云同步` + White circle sliders
        let top = UIStackView()
        top.axis = .horizontal
        top.alignment = .center
        top.spacing = 10
        top.isLayoutMarginsRelativeArrangement = true
        top.layoutMargins = UIEdgeInsets(top: 6, left: 14, bottom: 4, right: 14)
        top.heightAnchor.constraint(equalToConstant: 50).isActive = true

        top.addArrangedSubview(makeCircleButton(sfSymbol: "chevron.up", tint: keyTextColor, action: #selector(handleExitPanel)))
        let spacer = UIView()
        spacer.setContentHuggingPriority(.defaultLow, for: .horizontal)
        top.addArrangedSubview(spacer)

        let syncPill = UIButton(type: .system)
        syncPill.setImage(sfImage("paperplane", pointSize: 14, weight: .medium), for: .normal)
        syncPill.setTitle(" " + syncBannerText, for: .normal)
        syncPill.titleLabel?.font = UIFont.systemFont(ofSize: 13.5, weight: .medium)
        syncPill.tintColor = iconTintColor
        syncPill.setTitleColor(iconTintColor, for: .normal)
        syncPill.backgroundColor = circleBgColor
        syncPill.layer.cornerRadius = 18
        syncPill.contentEdgeInsets = UIEdgeInsets(top: 0, left: 14, bottom: 0, right: 14)
        syncPill.heightAnchor.constraint(equalToConstant: 36).isActive = true
        syncPill.addTarget(self, action: #selector(handleTriggerSync), for: .touchUpInside)
        top.addArrangedSubview(syncPill)

        top.addArrangedSubview(makeCircleButton(sfSymbol: "slider.horizontal.3", tint: iconTintColor, action: #selector(handleOpenKeyboardPicker)))
        root.addArrangedSubview(top)

        let typoOn = HengBridge.shared.getFeature(HengFeatures.typoCorrection)
        let enPriOn = HengBridge.shared.getFeature(HengFeatures.englishPriority)
        let emojiCandOn = HengBridge.shared.getFeature(HengFeatures.emojiCandidates)
        let hapticOn = HengPaths.hapticEnabled
        let heightLabel = HengPaths.keyboardHeightLevel == 0 ? "高度·紧凑" : (HengPaths.keyboardHeightLevel == 2 ? "高度·宽大" : "键盘调节")

        let page1: [FeatureCardItem] = [
            FeatureCardItem(title: "表情", sfSymbol: "face.smiling", glyph: nil, active: false, action: #selector(handleOpenEmoji)),
            FeatureCardItem(title: "键盘选择", sfSymbol: "square.grid.3x3.fill", glyph: nil, active: false, action: #selector(handleOpenKeyboardPicker)),
            FeatureCardItem(title: "定制工具栏", sfSymbol: "wand.and.stars", glyph: nil, active: false, action: #selector(handleOpenCustomizeToolbar)),
            FeatureCardItem(title: "常用语", sfSymbol: "cube", glyph: nil, active: false, action: #selector(handleOpenPhrases)),
            FeatureCardItem(title: "繁体输入", sfSymbol: nil, glyph: "繁", active: tradMode, action: #selector(handleToggleTrad)),
            FeatureCardItem(title: heightLabel, sfSymbol: "arrow.up.and.down.square", glyph: nil, active: false, action: #selector(handleCycleHeight)),
            FeatureCardItem(title: "快打纠错", sfSymbol: "sparkles", glyph: nil, active: typoOn, action: #selector(handleToggleTypo)),
            FeatureCardItem(title: "符号大全", sfSymbol: "number", glyph: nil, active: false, action: #selector(handleOpenSymbols))
        ]
        let page2: [FeatureCardItem] = [
            FeatureCardItem(title: "英文优先", sfSymbol: nil, glyph: "En", active: enPriOn, action: #selector(handleToggleEnglishPriority)),
            FeatureCardItem(title: "表情候选", sfSymbol: "face.smiling.inverse", glyph: nil, active: emojiCandOn, action: #selector(handleToggleEmojiCand)),
            FeatureCardItem(title: "按键触感", sfSymbol: "iphone.radiowaves.left.and.right", glyph: nil, active: hapticOn, action: #selector(handleToggleHaptic)),
            FeatureCardItem(title: "数字键盘", sfSymbol: nil, glyph: "123", active: false, action: #selector(handleOpenNumpad)),
            FeatureCardItem(title: asciiMode ? "切回中文" : "英文输入", sfSymbol: nil, glyph: asciiMode ? "中" : "英", active: asciiMode, action: #selector(handleToggleLang)),
            FeatureCardItem(title: "九键模式", sfSymbol: "square.grid.3x3", glyph: nil, active: schemaId == "t9", action: #selector(handlePickT9)),
            FeatureCardItem(title: "26键全拼", sfSymbol: "keyboard", glyph: nil, active: schemaId == "rime_ice", action: #selector(handlePickQuanpin)),
            FeatureCardItem(title: "收起键盘", sfSymbol: "chevron.down", glyph: nil, active: false, action: #selector(handleDismissKeyboard))
        ]

        let pages = [page1, page2]
        let safePage = min(max(menuPageIndex, 0), pages.count - 1)
        menuPageIndex = safePage

        let gridWrap = UIStackView()
        gridWrap.axis = .vertical
        gridWrap.distribution = .fillEqually
        gridWrap.spacing = 12
        gridWrap.isLayoutMarginsRelativeArrangement = true
        gridWrap.layoutMargins = UIEdgeInsets(top: 10, left: 16, bottom: 6, right: 16)
        let items = pages[safePage]
        for r in 0..<2 {
            let row = UIStackView()
            row.axis = .horizontal
            row.distribution = .fillEqually
            row.spacing = 12
            for c in 0..<4 {
                row.addArrangedSubview(makeFeatureCard(items[r * 4 + c]))
            }
            gridWrap.addArrangedSubview(row)
        }
        let swipeL = UISwipeGestureRecognizer(target: self, action: #selector(handleMenuSwipeLeft))
        swipeL.direction = .left
        let swipeR = UISwipeGestureRecognizer(target: self, action: #selector(handleMenuSwipeRight))
        swipeR.direction = .right
        gridWrap.addGestureRecognizer(swipeL)
        gridWrap.addGestureRecognizer(swipeR)
        root.addArrangedSubview(gridWrap)

        root.addArrangedSubview(makePageDots(count: pages.count, active: safePage, action: #selector(handleMenuDotTap(_:))))
    }

    private func makeFeatureCard(_ item: FeatureCardItem) -> UIControl {
        let card = UIControl()
        card.backgroundColor = item.active ? candHlBgColor : panelCardColor
        card.layer.cornerRadius = 15
        card.addTarget(self, action: item.action, for: .touchUpInside)

        let stack = UIStackView()
        stack.axis = .vertical
        stack.alignment = .center
        stack.spacing = 6
        stack.isUserInteractionEnabled = false
        stack.translatesAutoresizingMaskIntoConstraints = false

        let tint = item.active ? candHlTextColor : keyTextColor
        if let sym = item.sfSymbol {
            let iv = UIImageView(image: sfImage(sym, pointSize: 21, weight: .regular))
            iv.tintColor = tint
            iv.contentMode = .scaleAspectFit
            iv.heightAnchor.constraint(equalToConstant: 26).isActive = true
            stack.addArrangedSubview(iv)
        } else {
            let g = UILabel()
            g.text = item.glyph
            g.font = UIFont.systemFont(ofSize: 20, weight: .semibold)
            g.textColor = tint
            g.heightAnchor.constraint(equalToConstant: 26).isActive = true
            stack.addArrangedSubview(g)
        }

        let lbl = UILabel()
        lbl.text = item.title
        lbl.font = UIFont.systemFont(ofSize: 11.5, weight: .regular)
        lbl.textColor = item.active ? candHlTextColor : hintTextColor
        lbl.textAlignment = .center
        stack.addArrangedSubview(lbl)

        card.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.centerXAnchor.constraint(equalTo: card.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: card.centerYAnchor),
            stack.leadingAnchor.constraint(greaterThanOrEqualTo: card.leadingAnchor, constant: 4),
            stack.trailingAnchor.constraint(lessThanOrEqualTo: card.trailingAnchor, constant: -4)
        ])
        return card
    }

    // MARK: - Paged emoji and symbols

    private func renderEmojiPanel() { renderCharacterPanel(emoji: true) }
    private func renderSymbolPanel() { renderCharacterPanel(emoji: false) }

    private func renderCharacterPanel(emoji: Bool) {
        panelOverlay.subviews.forEach { $0.removeFromSuperview() }
        let root = makePanelRootStack()
        var groups = emoji ? KeyboardLayout.emojiCategories : KeyboardLayout.symbolCategories
        let bar = makeSimpleBottomBar(backAction: #selector(handleExitPanel))
        guard !groups.isEmpty else {
            let message = UILabel()
            message.textAlignment = .center
            message.text = "字符库未加载"
            root.addArrangedSubview(message)
            root.addArrangedSubview(bar)
            return
        }
        let recent = emoji ? HengPaths.recentEmojis : []
        if !recent.isEmpty {
            let values = recent + groups[0].items.filter { !recent.contains($0) }
            groups[0] = SymbolCategory(title: groups[0].title, items: Array(values.prefix(40)))
        }
        let header = UIStackView()
        header.alignment = .center
        header.isLayoutMarginsRelativeArrangement = true
        header.layoutMargins = UIEdgeInsets(top: 0, left: 14, bottom: 0, right: 12)
        header.heightAnchor.constraint(equalToConstant: 28).isActive = true
        let title = UILabel()
        title.font = .monospacedDigitSystemFont(ofSize: 13, weight: .medium)
        title.textColor = iconTintColor
        header.addArrangedSubview(title)
        let clear = UIButton(type: .system)
        clear.setTitle("清空最近", for: .normal)
        clear.titleLabel?.font = .systemFont(ofSize: 13)
        clear.setTitleColor(iconTintColor, for: .normal)
        clear.addTarget(self, action: #selector(handleClearRecentEmojis), for: .touchUpInside)
        header.addArrangedSubview(clear)
        root.addArrangedSubview(header)

        let strip = CategoryStrip()
        strip.showsHorizontalScrollIndicator = false
        strip.heightAnchor.constraint(equalToConstant: 34).isActive = true
        let spacer = bar.arrangedSubviews[1]
        spacer.removeFromSuperview()
        bar.insertArrangedSubview(strip, at: 1)
        bar.spacing = 5
        let pager = CharacterPager()
        pager.groups = groups
        pager.columns = emoji ? 8 : 6
        pager.isPagingEnabled = true
        pager.showsHorizontalScrollIndicator = false
        pager.canCancelContentTouches = true
        pager.contentInsetAdjustmentBehavior = .never
        pager.configureButton = { [weak self] text in
            let button = UIButton(type: .custom)
            guard let self else { return button }
            button.setTitle(text, for: .normal)
            button.titleLabel?.font = .systemFont(ofSize: emoji ? 25 : 18)
            button.titleLabel?.adjustsFontSizeToFitWidth = true
            button.titleLabel?.minimumScaleFactor = 0.45
            button.setTitleColor(self.keyTextColor, for: .normal)
            if !emoji {
                button.backgroundColor = self.keyBgColor
                button.layer.cornerRadius = 6
            }
            button.addTarget(self, action: emoji ? #selector(self.handleEmojiTap(_:)) : #selector(self.handleDirectTitleTap(_:)), for: .touchUpInside)
            return button
        }
        let tabs = groups.enumerated().map { index, group in
            let tab = UIButton(type: .system)
            tab.setTitle(group.title, for: .normal)
            tab.titleLabel?.font = .systemFont(ofSize: 14, weight: .medium)
            tab.layer.cornerRadius = 16
            tab.addAction(UIAction { [weak self, weak pager] _ in
                self?.triggerHaptic()
                pager?.jump(to: index)
            }, for: .touchUpInside)
            strip.addSubview(tab)
            return tab
        }
        strip.tabs = tabs
        pager.changed = { [weak self] index, number, total in
            guard let self else { return }
            if emoji { self.emojiCategoryIndex = index } else { self.symbolCategoryIndex = index }
            title.text = "\(groups[index].title)   \(number) / \(total)"
            clear.isHidden = index != 0 || recent.isEmpty
            for (i, tab) in tabs.enumerated() {
                tab.setTitleColor(i == index ? self.candHlTextColor : self.iconTintColor, for: .normal)
                tab.backgroundColor = i == index ? self.candHlBgColor : .clear
                tab.accessibilityTraits = i == index ? [.button, .selected] : .button
            }
            strip.show(index)
        }
        pager.prepare(initial: emoji ? emojiCategoryIndex : symbolCategoryIndex)
        root.addArrangedSubview(pager)
        root.addArrangedSubview(bar)
    }

    // MARK: - Screenshot 5: 定制工具栏

    private func renderCustomizeToolbarPanel() {
        panelOverlay.subviews.forEach { $0.removeFromSuperview() }
        let root = makePanelRootStack()

        let pinnedIds = HengPaths.toolbarItems
        let pinnedTools = pinnedIds.compactMap { ToolbarTool(rawValue: $0) }

        // Top Bar: Solid green ✓ circle + spacer + pinned white circles w/ `-` gray badges
        let top = UIStackView()
        top.axis = .horizontal
        top.alignment = .center
        top.spacing = 6
        top.isLayoutMarginsRelativeArrangement = true
        top.layoutMargins = UIEdgeInsets(top: 4, left: 12, bottom: 4, right: 12)
        top.heightAnchor.constraint(equalToConstant: 50).isActive = true

        let doneBtn = UIButton(type: .system)
        doneBtn.setImage(sfImage("checkmark", pointSize: 17, weight: .bold), for: .normal)
        doneBtn.tintColor = .white
        doneBtn.backgroundColor = brandGreen
        doneBtn.layer.cornerRadius = 18
        doneBtn.widthAnchor.constraint(equalToConstant: 36).isActive = true
        doneBtn.heightAnchor.constraint(equalToConstant: 36).isActive = true
        doneBtn.addTarget(self, action: #selector(handleExitPanel), for: .touchUpInside)
        top.addArrangedSubview(doneBtn)

        let spacer = UIView()
        spacer.setContentHuggingPriority(.defaultLow, for: .horizontal)
        top.addArrangedSubview(spacer)

        for (idx, tool) in pinnedTools.enumerated() {
            let slot = UIControl()
            slot.tag = idx
            slot.widthAnchor.constraint(equalToConstant: 42).isActive = true
            slot.heightAnchor.constraint(equalToConstant: 42).isActive = true
            slot.addTarget(self, action: #selector(handleRemovePinnedTool(_:)), for: .touchUpInside)

            let circle = UIView()
            circle.backgroundColor = circleBgColor
            circle.layer.cornerRadius = 17
            circle.isUserInteractionEnabled = false
            circle.translatesAutoresizingMaskIntoConstraints = false
            slot.addSubview(circle)
            let glyphView = makeToolGlyphView(tool: tool, tint: iconTintColor, pointSize: 15)
            glyphView.translatesAutoresizingMaskIntoConstraints = false
            circle.addSubview(glyphView)

            let minus = UILabel()
            minus.text = "−"
            minus.font = UIFont.systemFont(ofSize: 11, weight: .bold)
            minus.textColor = .white
            minus.textAlignment = .center
            minus.backgroundColor = minusBadgeColor
            minus.layer.cornerRadius = 7.5
            minus.clipsToBounds = true
            minus.isUserInteractionEnabled = false
            minus.translatesAutoresizingMaskIntoConstraints = false
            slot.addSubview(minus)

            NSLayoutConstraint.activate([
                circle.centerXAnchor.constraint(equalTo: slot.centerXAnchor),
                circle.centerYAnchor.constraint(equalTo: slot.centerYAnchor),
                circle.widthAnchor.constraint(equalToConstant: 34),
                circle.heightAnchor.constraint(equalToConstant: 34),

                glyphView.centerXAnchor.constraint(equalTo: circle.centerXAnchor),
                glyphView.centerYAnchor.constraint(equalTo: circle.centerYAnchor),

                minus.topAnchor.constraint(equalTo: slot.topAnchor, constant: 1),
                minus.trailingAnchor.constraint(equalTo: slot.trailingAnchor, constant: -1),
                minus.widthAnchor.constraint(equalToConstant: 15),
                minus.heightAnchor.constraint(equalToConstant: 15)
            ])
            top.addArrangedSubview(slot)
        }
        root.addArrangedSubview(top)

        // Large white rounded sheet (18pt radius) with circular tool toggles
        let sheetWrap = UIView()
        let sheet = UIView()
        sheet.backgroundColor = panelSheetColor
        sheet.layer.cornerRadius = 18
        sheet.translatesAutoresizingMaskIntoConstraints = false
        sheetWrap.addSubview(sheet)
        NSLayoutConstraint.activate([
            sheet.leadingAnchor.constraint(equalTo: sheetWrap.leadingAnchor, constant: 12),
            sheet.trailingAnchor.constraint(equalTo: sheetWrap.trailingAnchor, constant: -12),
            sheet.topAnchor.constraint(equalTo: sheetWrap.topAnchor, constant: 6),
            sheet.bottomAnchor.constraint(equalTo: sheetWrap.bottomAnchor, constant: -10)
        ])

        let grid = UIStackView()
        grid.axis = .vertical
        grid.distribution = .fillEqually
        grid.spacing = 10
        grid.translatesAutoresizingMaskIntoConstraints = false
        let allTools = ToolbarTool.allCases
        for r in 0..<2 {
            let row = UIStackView()
            row.axis = .horizontal
            row.distribution = .fillEqually
            for c in 0..<4 {
                let idx = r * 4 + c
                if idx < allTools.count {
                    let tool = allTools[idx]
                    let isPinned = pinnedIds.contains(tool.rawValue)
                    let itemBtn = UIControl()
                    itemBtn.tag = idx
                    itemBtn.addTarget(self, action: #selector(handleToggleCustomizeTool(_:)), for: .touchUpInside)

                    let col = UIStackView()
                    col.axis = .vertical
                    col.alignment = .center
                    col.spacing = 6
                    col.isUserInteractionEnabled = false
                    col.translatesAutoresizingMaskIntoConstraints = false

                    let circle = UIView()
                    circle.backgroundColor = isPinned ? candHlBgColor : panelCardColor
                    circle.layer.cornerRadius = 24
                    circle.translatesAutoresizingMaskIntoConstraints = false
                    circle.widthAnchor.constraint(equalToConstant: 48).isActive = true
                    circle.heightAnchor.constraint(equalToConstant: 48).isActive = true

                    let gv = makeToolGlyphView(tool: tool, tint: isPinned ? candHlTextColor : iconTintColor, pointSize: 19)
                    gv.translatesAutoresizingMaskIntoConstraints = false
                    circle.addSubview(gv)
                    NSLayoutConstraint.activate([
                        gv.centerXAnchor.constraint(equalTo: circle.centerXAnchor),
                        gv.centerYAnchor.constraint(equalTo: circle.centerYAnchor)
                    ])

                    let lbl = UILabel()
                    lbl.text = tool.label
                    lbl.font = UIFont.systemFont(ofSize: 11.5)
                    lbl.textColor = isPinned ? candHlTextColor : hintTextColor

                    col.addArrangedSubview(circle)
                    col.addArrangedSubview(lbl)
                    itemBtn.addSubview(col)
                    NSLayoutConstraint.activate([
                        col.centerXAnchor.constraint(equalTo: itemBtn.centerXAnchor),
                        col.centerYAnchor.constraint(equalTo: itemBtn.centerYAnchor)
                    ])
                    row.addArrangedSubview(itemBtn)
                } else {
                    row.addArrangedSubview(UIView())
                }
            }
            grid.addArrangedSubview(row)
        }
        sheet.addSubview(grid)
        NSLayoutConstraint.activate([
            grid.leadingAnchor.constraint(equalTo: sheet.leadingAnchor, constant: 10),
            grid.trailingAnchor.constraint(equalTo: sheet.trailingAnchor, constant: -10),
            grid.topAnchor.constraint(equalTo: sheet.topAnchor, constant: 14),
            grid.bottomAnchor.constraint(equalTo: sheet.bottomAnchor, constant: -14)
        ])
        root.addArrangedSubview(sheetWrap)
    }

    // MARK: - Sub-Panels: 键盘选择, 符号, 常用语

    private func renderKeyboardPickerPanel() {
        panelOverlay.subviews.forEach { $0.removeFromSuperview() }
        let root = makePanelRootStack()
        root.addArrangedSubview(makeSubPanelTopBar(title: "键盘选择"))

        let schemas = HengBridge.shared.getSchemas()
        let scroll = UIScrollView()
        scroll.showsVerticalScrollIndicator = false
        let grid = UIStackView()
        grid.axis = .vertical
        grid.spacing = 8
        grid.isLayoutMarginsRelativeArrangement = true
        grid.layoutMargins = UIEdgeInsets(top: 4, left: 12, bottom: 10, right: 12)
        grid.translatesAutoresizingMaskIntoConstraints = false

        var i = 0
        while i < schemas.count {
            let row = UIStackView()
            row.axis = .horizontal
            row.distribution = .fillEqually
            row.spacing = 8
            for c in 0..<2 {
                let idx = i + c
                if idx < schemas.count {
                    let s = schemas[idx]
                    let active = s.id == schemaId
                    let btn = UIButton(type: .system)
                    btn.tag = idx
                    btn.setTitle(active ? "\(s.name) ✓" : s.name, for: .normal)
                    btn.titleLabel?.font = UIFont.systemFont(ofSize: 14, weight: active ? .semibold : .regular)
                    btn.setTitleColor(active ? candHlTextColor : keyTextColor, for: .normal)
                    btn.backgroundColor = active ? candHlBgColor : panelSheetColor
                    btn.layer.cornerRadius = 11
                    btn.heightAnchor.constraint(equalToConstant: 44).isActive = true
                    btn.addTarget(self, action: #selector(handlePickSchemaByTag(_:)), for: .touchUpInside)
                    row.addArrangedSubview(btn)
                } else {
                    row.addArrangedSubview(UIView())
                }
            }
            grid.addArrangedSubview(row)
            i += 2
        }
        scroll.addSubview(grid)
        NSLayoutConstraint.activate([
            grid.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            grid.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            grid.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            grid.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
            grid.widthAnchor.constraint(equalTo: scroll.frameLayoutGuide.widthAnchor)
        ])
        root.addArrangedSubview(scroll)
    }

    private func renderPhrasesPanel() {
        panelOverlay.subviews.forEach { $0.removeFromSuperview() }
        let root = makePanelRootStack()
        root.addArrangedSubview(makeSubPanelTopBar(title: "常用语"))

        let phrases = HengPaths.quickPhrases
        let scroll = UIScrollView()
        scroll.showsVerticalScrollIndicator = false
        let list = UIStackView()
        list.axis = .vertical
        list.spacing = 8
        list.isLayoutMarginsRelativeArrangement = true
        list.layoutMargins = UIEdgeInsets(top: 4, left: 12, bottom: 10, right: 12)
        list.translatesAutoresizingMaskIntoConstraints = false
        for phrase in phrases {
            let btn = UIButton(type: .system)
            btn.setTitle(phrase, for: .normal)
            btn.titleLabel?.font = UIFont.systemFont(ofSize: 14.5)
            btn.titleLabel?.lineBreakMode = .byTruncatingTail
            btn.contentHorizontalAlignment = .leading
            btn.setTitleColor(keyTextColor, for: .normal)
            btn.backgroundColor = panelSheetColor
            btn.layer.cornerRadius = 11
            btn.contentEdgeInsets = UIEdgeInsets(top: 11, left: 14, bottom: 11, right: 14)
            btn.addTarget(self, action: #selector(handlePhraseTap(_:)), for: .touchUpInside)
            list.addArrangedSubview(btn)
        }
        scroll.addSubview(list)
        NSLayoutConstraint.activate([
            list.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            list.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            list.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            list.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
            list.widthAnchor.constraint(equalTo: scroll.frameLayoutGuide.widthAnchor)
        ])
        root.addArrangedSubview(scroll)
    }

    // MARK: - Reusable UI Components

    private func sfImage(_ name: String, pointSize: CGFloat, weight: UIImage.SymbolWeight = .medium) -> UIImage? {
        let cfg = UIImage.SymbolConfiguration(pointSize: pointSize, weight: weight)
        return UIImage(systemName: name, withConfiguration: cfg)
    }

    private func applyWeTypeShadow(_ v: UIView, clip: Bool = false) {
        v.layer.cornerRadius = 8.5
        if !clip {
            v.layer.shadowColor = UIColor.black.cgColor
            v.layer.shadowOffset = CGSize(width: 0, height: 1)
            v.layer.shadowRadius = 0.5
            v.layer.shadowOpacity = 0.16
        }
    }

    private func makeCircleButton(title: String? = nil, sfSymbol: String? = nil, tint: UIColor, fontSize: CGFloat = 15, bold: Bool = false, action: Selector) -> UIButton {
        let btn = UIButton(type: .system)
        if let sym = sfSymbol {
            btn.setImage(sfImage(sym, pointSize: 16, weight: .medium), for: .normal)
            btn.tintColor = tint
        } else if let t = title {
            btn.setTitle(t, for: .normal)
            btn.titleLabel?.font = UIFont.systemFont(ofSize: fontSize, weight: bold ? .bold : .medium)
            btn.setTitleColor(tint, for: .normal)
        }
        btn.backgroundColor = circleBgColor
        btn.layer.cornerRadius = 18
        btn.layer.shadowColor = UIColor.black.cgColor
        btn.layer.shadowOffset = CGSize(width: 0, height: 0.8)
        btn.layer.shadowRadius = 0.6
        btn.layer.shadowOpacity = 0.08
        btn.widthAnchor.constraint(equalToConstant: 36).isActive = true
        btn.heightAnchor.constraint(equalToConstant: 36).isActive = true
        btn.addTarget(self, action: action, for: .touchUpInside)
        return btn
    }

    private func makeToolGlyphView(tool: ToolbarTool, tint: UIColor, pointSize: CGFloat) -> UIView {
        if let sym = tool.sfSymbol {
            let iv = UIImageView(image: sfImage(sym, pointSize: pointSize, weight: .medium))
            iv.tintColor = tint
            return iv
        }
        let lbl = UILabel()
        lbl.text = tool == .trad ? "繁" : "123"
        lbl.font = UIFont.systemFont(ofSize: tool == .trad ? pointSize : pointSize - 3, weight: .semibold)
        lbl.textColor = tint
        return lbl
    }

    private func makePanelRootStack() -> UIStackView {
        let root = UIStackView()
        root.axis = .vertical
        root.spacing = 0
        root.translatesAutoresizingMaskIntoConstraints = false
        panelOverlay.addSubview(root)
        NSLayoutConstraint.activate([
            root.leadingAnchor.constraint(equalTo: panelOverlay.leadingAnchor),
            root.trailingAnchor.constraint(equalTo: panelOverlay.trailingAnchor),
            root.topAnchor.constraint(equalTo: panelOverlay.topAnchor),
            root.bottomAnchor.constraint(equalTo: panelOverlay.bottomAnchor)
        ])
        return root
    }

    private func makeSubPanelTopBar(title: String) -> UIStackView {
        let bar = UIStackView()
        bar.axis = .horizontal
        bar.alignment = .center
        bar.spacing = 12
        bar.isLayoutMarginsRelativeArrangement = true
        bar.layoutMargins = UIEdgeInsets(top: 6, left: 12, bottom: 4, right: 12)
        bar.heightAnchor.constraint(equalToConstant: 48).isActive = true
        bar.addArrangedSubview(makeCircleButton(sfSymbol: "chevron.up", tint: keyTextColor, action: #selector(handleExitPanel)))
        let lbl = UILabel()
        lbl.text = title
        lbl.font = UIFont.systemFont(ofSize: 15.5, weight: .semibold)
        lbl.textColor = keyTextColor
        bar.addArrangedSubview(lbl)
        return bar
    }

    private func makeGreenBackPill(action: Selector) -> UIButton {
        let btn = UIButton(type: .system)
        btn.setImage(sfImage("arrow.left", pointSize: 16, weight: .semibold), for: .normal)
        btn.tintColor = .white
        btn.backgroundColor = accentGreen
        btn.layer.cornerRadius = 8.5
        btn.widthAnchor.constraint(equalToConstant: 52).isActive = true
        btn.heightAnchor.constraint(equalToConstant: 34).isActive = true
        btn.addTarget(self, action: action, for: .touchUpInside)
        return btn
    }

    private func makePanelBackspaceButton() -> UIButton {
        let btn = UIButton(type: .system)
        btn.setImage(sfImage("delete.left", pointSize: 19, weight: .regular), for: .normal)
        btn.tintColor = keyTextColor
        btn.widthAnchor.constraint(equalToConstant: 38).isActive = true
        btn.heightAnchor.constraint(equalToConstant: 34).isActive = true
        btn.addTarget(self, action: #selector(handleBackspaceDown), for: .touchDown)
        btn.addTarget(self, action: #selector(handleBackspaceUp), for: [.touchUpInside, .touchUpOutside, .touchCancel])
        return btn
    }

    private func makeSimpleBottomBar(backAction: Selector) -> UIStackView {
        let bar = UIStackView()
        bar.axis = .horizontal
        bar.alignment = .center
        bar.isLayoutMarginsRelativeArrangement = true
        bar.layoutMargins = UIEdgeInsets(top: 4, left: 10, bottom: 6, right: 10)
        bar.heightAnchor.constraint(equalToConstant: 44).isActive = true
        bar.addArrangedSubview(makeGreenBackPill(action: backAction))
        let sp = UIView()
        sp.setContentHuggingPriority(.defaultLow, for: .horizontal)
        bar.addArrangedSubview(sp)
        bar.addArrangedSubview(makePanelBackspaceButton())
        return bar
    }

    private func makePageDots(count: Int, active: Int, action: Selector) -> UIView {
        let wrap = UIView()
        wrap.heightAnchor.constraint(equalToConstant: 30).isActive = true
        let row = UIStackView()
        row.axis = .horizontal
        row.spacing = 10
        row.alignment = .center
        row.translatesAutoresizingMaskIntoConstraints = false
        for i in 0..<count {
            let btn = UIButton(type: .custom)
            btn.tag = i
            btn.backgroundColor = (i == active) ? iconTintColor : dotInactiveColor
            btn.layer.cornerRadius = 3.5
            btn.widthAnchor.constraint(equalToConstant: 7).isActive = true
            btn.heightAnchor.constraint(equalToConstant: 7).isActive = true
            btn.addTarget(self, action: action, for: .touchUpInside)
            row.addArrangedSubview(btn)
        }
        wrap.addSubview(row)
        NSLayoutConstraint.activate([
            row.centerXAnchor.constraint(equalTo: wrap.centerXAnchor),
            row.centerYAnchor.constraint(equalTo: wrap.centerYAnchor)
        ])
        return wrap
    }

    /// Screenshot 1 two-tone stacked 中/英 white key.
    private func makeLangToggleButton(ascii: Bool) -> UIControl {
        let box = UIControl()
        box.backgroundColor = keyBgColor
        applyWeTypeShadow(box)
        box.addTarget(self, action: #selector(handleToggleLang), for: .touchUpInside)

        let inner = UIView()
        inner.isUserInteractionEnabled = false
        inner.translatesAutoresizingMaskIntoConstraints = false
        box.addSubview(inner)

        let primary = UILabel()
        primary.text = ascii ? "英" : "中"
        primary.font = UIFont.systemFont(ofSize: 15.5, weight: .medium)
        primary.textColor = keyTextColor
        primary.translatesAutoresizingMaskIntoConstraints = false

        let secondary = UILabel()
        secondary.text = ascii ? "中" : "英"
        secondary.font = UIFont.systemFont(ofSize: 11, weight: .regular)
        secondary.textColor = hintTextColor
        secondary.translatesAutoresizingMaskIntoConstraints = false

        inner.addSubview(primary)
        inner.addSubview(secondary)
        NSLayoutConstraint.activate([
            inner.centerXAnchor.constraint(equalTo: box.centerXAnchor),
            inner.centerYAnchor.constraint(equalTo: box.centerYAnchor),
            inner.widthAnchor.constraint(equalToConstant: 28),
            inner.heightAnchor.constraint(equalToConstant: 26),

            primary.topAnchor.constraint(equalTo: inner.topAnchor),
            primary.leadingAnchor.constraint(equalTo: inner.leadingAnchor),
            secondary.bottomAnchor.constraint(equalTo: inner.bottomAnchor),
            secondary.trailingAnchor.constraint(equalTo: inner.trailingAnchor)
        ])
        return box
    }

    private func makeGestureTile(spec: KeySpec, showTopHint: Bool) -> WeTypeGestureKey {
        let key = WeTypeGestureKey(
            spec: spec,
            showTopHint: showTopHint,
            faceColor: keyBgColor,
            textColor: keyTextColor,
            hintColor: hintTextColor,
            accentColor: brandGreen
        )
        applyWeTypeShadow(key)
        key.onTap = { [weak self] s in
            guard let self = self else { return }
            self.triggerHaptic()
            if !showTopHint && s.swipeUpText == "1" {
                if self.candidateState.isComposing {
                    self.handleT9Split()
                } else {
                    self.commitDirect("@")
                }
            } else {
                self.dispatchKeySpec(s)
            }
        }
        key.onSwipeUpOrLongPress = { [weak self] secondary in
            guard let self = self else { return }
            self.triggerHaptic()
            self.commitDirect(secondary)
        }
        return key
    }

    private func makeIconActionButton(sfSymbol: String, spec: KeySpec) -> UIButton {
        let btn = KeyButton(spec: spec)
        btn.setImage(sfImage(sfSymbol, pointSize: 18, weight: .regular), for: .normal)
        applyWeTypeShadow(btn)
        if spec.isAccent {
            btn.backgroundColor = accentGreen
            btn.tintColor = .white
        } else if spec.isFunction {
            btn.backgroundColor = funcKeyBgColor
            btn.tintColor = keyTextColor
        } else {
            btn.backgroundColor = keyBgColor
            btn.tintColor = keyTextColor
        }
        attachSpecialHandlers(btn, spec: spec)
        return btn
    }

    private func makeActionButton(spec: KeySpec) -> UIButton {
        let btn = KeyButton(spec: spec)
        btn.setTitle(spec.label, for: .normal)
        btn.titleLabel?.font = UIFont.systemFont(
            ofSize: spec.action.isSpaceOrLang ? 15 : 16,
            weight: spec.isAccent ? .semibold : .regular
        )
        applyWeTypeShadow(btn)
        if spec.isAccent {
            btn.backgroundColor = accentGreen
            btn.setTitleColor(.white, for: .normal)
        } else if spec.isFunction {
            btn.backgroundColor = funcKeyBgColor
            btn.setTitleColor(keyTextColor, for: .normal)
        } else {
            btn.backgroundColor = keyBgColor
            btn.setTitleColor(keyTextColor, for: .normal)
        }
        attachSpecialHandlers(btn, spec: spec)
        return btn
    }

    private func attachSpecialHandlers(_ btn: UIButton, spec: KeySpec) {
        if case .backspace = spec.action {
            btn.addTarget(self, action: #selector(handleBackspaceDown), for: .touchDown)
            btn.addTarget(self, action: #selector(handleBackspaceUp), for: [.touchUpInside, .touchUpOutside, .touchCancel])
            let swipeLeft = UISwipeGestureRecognizer(target: self, action: #selector(handleBackspaceSwipeLeft))
            swipeLeft.direction = .left
            btn.addGestureRecognizer(swipeLeft)
        } else if case .space = spec.action {
            btn.addTarget(self, action: #selector(handleKeyTap(_:)), for: .touchUpInside)
            btn.addGestureRecognizer(UIPanGestureRecognizer(target: self, action: #selector(handleSpacePan(_:))))
        } else if case .globe = spec.action {
            btn.addTarget(self, action: #selector(handleInputModeList(from:with:)), for: .allTouchEvents)
        } else {
            btn.addTarget(self, action: #selector(handleKeyTap(_:)), for: .touchUpInside)
        }
    }

    // MARK: - Weighted Layout Helpers

    private func layoutWeightedRow(_ container: UIView, items: [(UIView, CGFloat)], spacing: CGFloat) {
        let totalWeight = items.reduce(CGFloat(0)) { $0 + $1.1 }
        let totalGap = spacing * CGFloat(max(items.count - 1, 0))
        var prev: UIView? = nil
        for (idx, (sub, w)) in items.enumerated() {
            sub.translatesAutoresizingMaskIntoConstraints = false
            container.addSubview(sub)
            NSLayoutConstraint.activate([
                sub.topAnchor.constraint(equalTo: container.topAnchor),
                sub.bottomAnchor.constraint(equalTo: container.bottomAnchor)
            ])
            if let p = prev {
                sub.leadingAnchor.constraint(equalTo: p.trailingAnchor, constant: spacing).isActive = true
            } else {
                sub.leadingAnchor.constraint(equalTo: container.leadingAnchor).isActive = true
            }
            if idx == items.count - 1 {
                sub.trailingAnchor.constraint(equalTo: container.trailingAnchor).isActive = true
            }
            let ratio = w / totalWeight
            sub.widthAnchor.constraint(equalTo: container.widthAnchor, multiplier: ratio, constant: -totalGap * ratio).isActive = true
            prev = sub
        }
    }

    private func layoutWeightedColumn(_ container: UIView, items: [(UIView, CGFloat)], spacing: CGFloat) {
        let totalWeight = items.reduce(CGFloat(0)) { $0 + $1.1 }
        let totalGap = spacing * CGFloat(max(items.count - 1, 0))
        var prev: UIView? = nil
        for (idx, (sub, w)) in items.enumerated() {
            sub.translatesAutoresizingMaskIntoConstraints = false
            container.addSubview(sub)
            NSLayoutConstraint.activate([
                sub.leadingAnchor.constraint(equalTo: container.leadingAnchor),
                sub.trailingAnchor.constraint(equalTo: container.trailingAnchor)
            ])
            if let p = prev {
                sub.topAnchor.constraint(equalTo: p.bottomAnchor, constant: spacing).isActive = true
            } else {
                sub.topAnchor.constraint(equalTo: container.topAnchor).isActive = true
            }
            if idx == items.count - 1 {
                sub.bottomAnchor.constraint(equalTo: container.bottomAnchor).isActive = true
            }
            let ratio = w / totalWeight
            sub.heightAnchor.constraint(equalTo: container.heightAnchor, multiplier: ratio, constant: -totalGap * ratio).isActive = true
            prev = sub
        }
    }

    // MARK: - Mode Switching & Actions

    private func setMode(_ mode: KeyboardMode) {
        currentMode = mode
        expandedCandidates = false
        candidateOverlay.isHidden = true
        stopBackspaceRepeat()

        if isKeyGridMode(mode) {
            panelOverlay.isHidden = true
            keyboardLayer.isHidden = false
            rebuildMainBody()
            rebuildToolbarRow()
            updateCandidateUI()
        } else {
            keyboardLayer.isHidden = true
            panelOverlay.isHidden = false
            switch mode {
            case .menu: renderMenuPanel()
            case .emoji: renderEmojiPanel()
            case .customizeToolbar: renderCustomizeToolbarPanel()
            case .keyboardPicker: renderKeyboardPickerPanel()
            case .symbols: renderSymbolPanel()
            case .phrases: renderPhrasesPanel()
            default: break
            }
        }
    }

    private func triggerHaptic() {
        if HengPaths.hapticEnabled { HengPaths.playHaptic(level: HengPaths.hapticLevel) }
    }

    private func commitDirect(_ text: String) {
        commitPendingIfAny()
        textDocumentProxy.insertText(text)
    }

    private func dispatchKeySpec(_ spec: KeySpec) {
        switch spec.action {
        case .char(let ch): handleCharInput(ch)
        case .t9Digit(let d): handleT9Digit(d)
        case .t9Split: handleT9Split()
        case .clearInput:
            if sessionId != 0 { HengBridge.shared.clear(session: sessionId) }
            candidateState = .empty
            updateCandidateUI()
        case .directText(let t): commitDirect(t)
        case .shift: handleShiftTap()
        case .backspace: performBackspace()
        case .modeNumpad: setMode(.numpad)
        case .modeSymbols: setMode(.symbols)
        case .modeEmoji: setMode(.emoji)
        case .modeMain: setMode(defaultMainMode)
        case .toggleLang: handleToggleLang()
        case .globe: advanceToNextInputMode()
        case .space: handleSpace()
        case .returnKey: handleReturn()
        }
    }

    @objc private func handleKeyTap(_ sender: KeyButton) { triggerHaptic(); dispatchKeySpec(sender.spec) }
    @objc private func handleDirectTitleTap(_ sender: UIButton) {
        triggerHaptic()
        if let t = sender.title(for: .normal), !t.isEmpty { commitDirect(t) }
    }
    @objc private func handleEmojiTap(_ sender: UIButton) {
        triggerHaptic()
        if let em = sender.title(for: .normal), !em.isEmpty {
            HengPaths.recordRecentEmoji(em)
            commitDirect(em)
        }
    }
    @objc private func handlePhraseTap(_ sender: UIButton) {
        triggerHaptic()
        if let t = sender.title(for: .normal), !t.isEmpty {
            commitDirect(t)
            setMode(defaultMainMode)
        }
    }
    @objc private func handleClearRecentEmojis() {
        triggerHaptic()
        HengPaths.recentEmojis = []
        renderEmojiPanel()
    }
    @objc private func handlePinSyllableTap(_ sender: UIButton) {
        triggerHaptic()
        guard sessionId != 0, let syl = sender.title(for: .normal), !syl.isEmpty else { return }
        if HengBridge.shared.pinT9Syllable(session: sessionId, syllable: syl) { refreshComposition() }
    }
    @objc private func handleCandidateTap(_ sender: UIButton) {
        triggerHaptic()
        guard sessionId != 0 else { return }
        expandedCandidates = false
        if let commit = HengBridge.shared.selectCandidateGlobal(session: sessionId, index: Int32(sender.tag)), !commit.isEmpty {
            textDocumentProxy.insertText(commit)
        }
        refreshComposition()
    }
    @objc private func handleToggleExpand() {
        triggerHaptic()
        if !candidateState.isComposing { clearContext(); return }
        expandedCandidates.toggle()
        updateCandidateUI()
    }
    @objc private func handleCloseExpand() { triggerHaptic(); expandedCandidates = false; updateCandidateUI() }
    @objc private func handleOpenMenu() { triggerHaptic(); setMode(.menu) }
    @objc private func handleOpenEmoji() { triggerHaptic(); setMode(.emoji) }
    @objc private func handleOpenSymbols() { triggerHaptic(); setMode(.symbols) }
    @objc private func handleOpenNumpad() { triggerHaptic(); setMode(.numpad) }
    @objc private func handleOpenPhrases() { triggerHaptic(); setMode(.phrases) }
    @objc private func handleOpenKeyboardPicker() { triggerHaptic(); setMode(.keyboardPicker) }
    @objc private func handleOpenCustomizeToolbar() { triggerHaptic(); setMode(.customizeToolbar) }
    @objc private func handleExitPanel() { triggerHaptic(); setMode(defaultMainMode) }
    @objc private func handleDismissKeyboard() { triggerHaptic(); dismissKeyboard() }

    @objc private func handleTriggerSync() {
        triggerHaptic()
        let cfg = HengBridge.shared.syncConfig()
        if !cfg.configured {
            syncBannerText = "请在App配置"
        } else {
            let ok = HengBridge.shared.syncNow()
            syncBannerText = ok ? "已触发同步" : "同步未就绪"
            if ok { HengPaths.notifySettingsChanged() }
        }
        if currentMode == .menu { renderMenuPanel() }
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) { [weak self] in
            self?.syncBannerText = "云同步"
            if self?.currentMode == .menu { self?.renderMenuPanel() }
        }
    }

    @objc private func handleMenuSwipeLeft() {
        if menuPageIndex < 1 { menuPageIndex += 1; renderMenuPanel() }
    }
    @objc private func handleMenuSwipeRight() {
        if menuPageIndex > 0 { menuPageIndex -= 1; renderMenuPanel() }
    }
    @objc private func handleMenuDotTap(_ sender: UIButton) {
        triggerHaptic()
        menuPageIndex = sender.tag
        renderMenuPanel()
    }
    @objc private func handleRemovePinnedTool(_ sender: UIControl) {
        triggerHaptic()
        var list = HengPaths.toolbarItems
        guard sender.tag >= 0 && sender.tag < list.count else { return }
        list.remove(at: sender.tag)
        HengPaths.toolbarItems = list
        renderCustomizeToolbarPanel()
    }
    @objc private func handleToggleCustomizeTool(_ sender: UIControl) {
        triggerHaptic()
        let all = ToolbarTool.allCases
        guard sender.tag >= 0 && sender.tag < all.count else { return }
        let id = all[sender.tag].rawValue
        var list = HengPaths.toolbarItems
        if let idx = list.firstIndex(of: id) {
            list.remove(at: idx)
        } else {
            if list.count >= ToolbarTool.maxPinned { list.removeFirst() }
            list.append(id)
        }
        HengPaths.toolbarItems = list
        renderCustomizeToolbarPanel()
    }
    @objc private func handlePickSchemaByTag(_ sender: UIButton) {
        triggerHaptic()
        let schemas = HengBridge.shared.getSchemas()
        guard sender.tag >= 0 && sender.tag < schemas.count else { return }
        selectSchemaAndSwitch(schemas[sender.tag].id)
    }

    @objc private func handleToggleT9Layout() {
        triggerHaptic()
        let target = isT9Schema ? HengPaths.last26KeySchema : "t9"
        selectSchemaAndSwitch(target)
    }
    @objc private func handlePickT9() { triggerHaptic(); selectSchemaAndSwitch("t9") }
    @objc private func handlePickQuanpin() { triggerHaptic(); selectSchemaAndSwitch("rime_ice") }

    private func selectSchemaAndSwitch(_ target: String) {
        commitPendingIfAny()
        if target != "t9" { HengPaths.last26KeySchema = target }
        if sessionId != 0 {
            HengBridge.shared.selectSchema(session: 0, schemaId: target)
            HengBridge.shared.selectSchema(session: sessionId, schemaId: target)
            if asciiMode && target == "t9" {
                asciiMode = false
                HengBridge.shared.setOption(session: sessionId, option: HengOptions.asciiMode, value: false)
            }
            refreshEngineFlags()
        } else {
            schemaId = target
        }
        HengPaths.sharedSelectedSchemaId = target
        setMode(defaultMainMode)
    }

    @objc private func handleToggleLang() {
        triggerHaptic()
        commitPendingIfAny()
        asciiMode.toggle()
        if sessionId != 0 {
            HengBridge.shared.setOption(session: sessionId, option: HengOptions.asciiMode, value: asciiMode)
        }
        setMode(defaultMainMode)
    }

    @objc private func handleToggleTrad() {
        triggerHaptic()
        tradMode.toggle()
        if sessionId != 0 {
            HengBridge.shared.setOption(session: sessionId, option: HengOptions.traditionalization, value: tradMode)
        }
        HengPaths.sharedTraditionalMode = tradMode
        rebuildToolbarRow()
        if currentMode == .menu { renderMenuPanel() }
        refreshComposition()
    }

    @objc private func handleCycleHeight() {
        triggerHaptic()
        HengPaths.keyboardHeightLevel = (HengPaths.keyboardHeightLevel + 1) % 3
        contentHeightConstraint?.constant = totalContentHeightPt()
        view.setNeedsLayout()
        if currentMode == .menu { renderMenuPanel() }
    }

    @objc private func handleToggleTypo() {
        triggerHaptic()
        let next = !HengBridge.shared.getFeature(HengFeatures.typoCorrection)
        HengBridge.shared.setFeature(HengFeatures.typoCorrection, value: next)
        HengPaths.sharedTypoCorrection = next
        if currentMode == .menu { renderMenuPanel() }
    }

    @objc private func handleToggleEnglishPriority() {
        triggerHaptic()
        let next = !HengBridge.shared.getFeature(HengFeatures.englishPriority)
        HengBridge.shared.setFeature(HengFeatures.englishPriority, value: next)
        HengPaths.sharedEnglishPriority = next
        if currentMode == .menu { renderMenuPanel() }
    }

    @objc private func handleToggleEmojiCand() {
        triggerHaptic()
        let next = !HengBridge.shared.getFeature(HengFeatures.emojiCandidates)
        HengBridge.shared.setFeature(HengFeatures.emojiCandidates, value: next)
        HengPaths.sharedEmojiCandidates = next
        if currentMode == .menu { renderMenuPanel() }
    }

    @objc private func handleToggleHaptic() {
        HengPaths.hapticEnabled = !HengPaths.hapticEnabled
        triggerHaptic()
        if currentMode == .menu { renderMenuPanel() }
    }

    @objc private func handleBackspaceDown() {
        triggerHaptic()
        performBackspace()
        stopBackspaceRepeat()
        backspaceTimer = Timer.scheduledTimer(withTimeInterval: 0.35, repeats: false) { [weak self] _ in
            self?.backspaceTimer = Timer.scheduledTimer(withTimeInterval: 0.06, repeats: true) { [weak self] _ in
                self?.triggerHaptic()
                self?.performBackspace()
            }
        }
    }
    @objc private func handleBackspaceUp() { stopBackspaceRepeat() }
    @objc private func handleBackspaceSwipeLeft() {
        guard candidateState.isComposing, sessionId != 0 else { return }
        stopBackspaceRepeat()
        triggerHaptic()
        HengBridge.shared.clear(session: sessionId)
        candidateState = .empty
        updateCandidateUI()
    }

    private var lastSpacePanX: CGFloat = 0
    @objc private func handleSpacePan(_ gesture: UIPanGestureRecognizer) {
        guard !candidateState.isComposing else { return }
        switch gesture.state {
        case .began: lastSpacePanX = 0
        case .changed:
            let tx = gesture.translation(in: gesture.view).x
            let step: CGFloat = 14
            let delta = Int((tx - lastSpacePanX) / step)
            if delta != 0 {
                lastSpacePanX += CGFloat(delta) * step
                triggerHaptic()
                clearContext()
                textDocumentProxy.adjustTextPosition(byCharacterOffset: delta)
            }
        default: lastSpacePanX = 0
        }
    }

    private func stopBackspaceRepeat() {
        backspaceTimer?.invalidate()
        backspaceTimer = nil
    }

    // MARK: - Core Input Logic

    private func handleT9Digit(_ digit: Character) {
        guard sessionId != 0 else { textDocumentProxy.insertText(String(digit)); return }
        let res = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.fromChar(digit), mask: 0)
        if let commit = res.commitText, !commit.isEmpty { textDocumentProxy.insertText(commit) }
        refreshComposition()
    }

    private func handleT9Split() {
        guard sessionId != 0, candidateState.isComposing else { return }
        _ = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.fromChar("1"), mask: 0)
        refreshComposition()
    }

    private func handleCharInput(_ ch: Character) {
        if asciiMode || sessionId == 0 {
            let out = (shiftState == .off) ? String(ch) : String(ch).uppercased()
            textDocumentProxy.insertText(out)
            consumeSingleShift()
            return
        }
        let mask: Int32 = shiftState == .once ? HengKeysym.shiftMask : (shiftState == .capsLock ? HengKeysym.lockMask : 0)
        let res = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.fromChar(ch), mask: mask)
        if let commit = res.commitText, !commit.isEmpty {
            textDocumentProxy.insertText(commit)
        } else if !res.handled {
            textDocumentProxy.insertText(String(ch))
        }
        consumeSingleShift()
        refreshComposition()
    }

    private func handleShiftTap() {
        let now = Date().timeIntervalSinceReferenceDate
        switch shiftState {
        case .off: shiftState = .once
        case .once: shiftState = (now - lastShiftTapTime <= 0.35) ? .capsLock : .off
        case .capsLock: shiftState = .off
        }
        lastShiftTapTime = now
        if currentMode == .alpha { rebuildMainBody() }
    }

    private func consumeSingleShift() {
        if shiftState == .once {
            shiftState = .off
            if currentMode == .alpha { rebuildMainBody() }
        }
    }

    private func performBackspace() {
        if candidateState.isComposing && sessionId != 0 {
            let res = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.backspace)
            if let commit = res.commitText, !commit.isEmpty { textDocumentProxy.insertText(commit) }
            refreshComposition()
        } else {
            clearContext()
            textDocumentProxy.deleteBackward()
        }
    }

    private func handleSpace() {
        if candidateState.isComposing && sessionId != 0 {
            let res = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.space)
            if let commit = res.commitText, !commit.isEmpty { textDocumentProxy.insertText(commit) }
            refreshComposition()
        } else {
            clearContext()
            textDocumentProxy.insertText(" ")
        }
    }

    private func handleReturn() {
        if candidateState.isComposing && sessionId != 0 {
            let res = HengBridge.shared.processKey(session: sessionId, keysym: HengKeysym.return)
            if let commit = res.commitText, !commit.isEmpty {
                textDocumentProxy.insertText(commit)
            } else if let fallback = HengBridge.shared.commitComposition(session: sessionId) {
                textDocumentProxy.insertText(fallback)
            }
            refreshComposition()
            return
        }
        clearContext()
        textDocumentProxy.insertText("\n")
    }

    private func commitPendingIfAny() {
        guard sessionId != 0 else { return }
        if candidateState.isComposing, let commit = HengBridge.shared.commitComposition(session: sessionId), !commit.isEmpty {
            textDocumentProxy.insertText(commit)
        }
        clearContext()
    }

    private func clearContext() {
        guard sessionId != 0 else { return }
        HengBridge.shared.clear(session: sessionId)
        candidateState = .empty
        updateCandidateUI()
    }

    private func refreshComposition() {
        guard sessionId != 0 else { return }
        candidateState = HengBridge.shared.getCandidates(session: sessionId, maxCount: 60)
        updateCandidateUI()
    }

    private func refreshEngineFlags() {
        guard sessionId != 0 else { return }
        let st = HengBridge.shared.getStatus(session: sessionId)
        asciiMode = st.isAsciiMode
        schemaId = st.schemaId
        schemaName = st.schemaName
        if schemaId != "t9" { HengPaths.last26KeySchema = schemaId }
        tradMode = HengBridge.shared.getOption(session: sessionId, option: HengOptions.traditionalization)
    }

    private func isReturnAccent() -> Bool {
        switch textDocumentProxy.returnKeyType {
        case .search, .send, .go, .done: return true
        default: return false
        }
    }

    private func returnKeyLabel() -> String {
        switch textDocumentProxy.returnKeyType {
        case .search: return "搜索"
        case .send: return "发送"
        case .go: return "前往"
        case .done: return "完成"
        case .next: return "下一项"
        case .join: return "加入"
        default: return "换行"
        }
    }
}

private extension KeyAction {
    var isSpaceOrLang: Bool {
        if case .space = self { return true }
        if case .toggleLang = self { return true }
        return false
    }
}

private final class KeyButton: UIButton {
    let spec: KeySpec
    init(spec: KeySpec) { self.spec = spec; super.init(frame: .zero) }
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }
    override var isHighlighted: Bool { didSet { alpha = isHighlighted ? 0.65 : 1.0 } }
}

private final class WeTypeGestureKey: UIView {
    let spec: KeySpec
    let mainLabel = UILabel()
    private let hintLabel = UILabel()
    private let showTopHint: Bool
    private let accentColor: UIColor
    private let hintColor: UIColor
    private let textColor: UIColor

    var onTap: ((KeySpec) -> Void)?
    var onSwipeUpOrLongPress: ((String) -> Void)?

    private var startPoint: CGPoint = .zero
    private var swipeUpActive = false
    private var longPressTimer: Timer?

    init(
        spec: KeySpec,
        showTopHint: Bool,
        faceColor: UIColor,
        textColor: UIColor,
        hintColor: UIColor,
        accentColor: UIColor
    ) {
        self.spec = spec
        self.showTopHint = showTopHint
        self.accentColor = accentColor
        self.hintColor = hintColor
        self.textColor = textColor
        super.init(frame: .zero)

        backgroundColor = faceColor
        isUserInteractionEnabled = true

        mainLabel.text = spec.label
        mainLabel.textAlignment = .center
        mainLabel.font = UIFont.systemFont(ofSize: showTopHint ? 20 : 19.5, weight: .regular)
        mainLabel.textColor = textColor
        mainLabel.translatesAutoresizingMaskIntoConstraints = false
        addSubview(mainLabel)

        if showTopHint {
            hintLabel.text = spec.swipeUpText
            hintLabel.textAlignment = .center
            hintLabel.font = UIFont.systemFont(ofSize: 9.5, weight: .regular)
            hintLabel.textColor = hintColor
            hintLabel.translatesAutoresizingMaskIntoConstraints = false
            addSubview(hintLabel)
            NSLayoutConstraint.activate([
                hintLabel.topAnchor.constraint(equalTo: topAnchor, constant: 2),
                hintLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
                hintLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),

                mainLabel.centerXAnchor.constraint(equalTo: centerXAnchor),
                mainLabel.centerYAnchor.constraint(equalTo: centerYAnchor, constant: 5),
                mainLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 1),
                mainLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -1)
            ])
        } else {
            NSLayoutConstraint.activate([
                mainLabel.centerXAnchor.constraint(equalTo: centerXAnchor),
                mainLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
                mainLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
                mainLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2)
            ])
        }
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard let t = touches.first else { return }
        startPoint = t.location(in: self)
        swipeUpActive = false
        alpha = 0.72
        if !spec.swipeUpText.isEmpty {
            longPressTimer?.invalidate()
            longPressTimer = Timer.scheduledTimer(withTimeInterval: 0.34, repeats: false) { [weak self] _ in
                guard let self = self else { return }
                self.swipeUpActive = true
                if self.showTopHint {
                    self.hintLabel.textColor = self.accentColor
                    self.hintLabel.transform = CGAffineTransform(scaleX: 1.35, y: 1.35)
                } else {
                    self.mainLabel.text = self.spec.swipeUpText
                    self.mainLabel.textColor = self.accentColor
                }
            }
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard !spec.swipeUpText.isEmpty, let t = touches.first else { return }
        let dy = startPoint.y - t.location(in: self).y
        if dy >= 22 && !swipeUpActive {
            longPressTimer?.invalidate()
            swipeUpActive = true
            if showTopHint {
                hintLabel.textColor = accentColor
                hintLabel.transform = CGAffineTransform(scaleX: 1.35, y: 1.35)
            } else {
                mainLabel.text = spec.swipeUpText
                mainLabel.textColor = accentColor
            }
        } else if dy < 12 && swipeUpActive {
            swipeUpActive = false
            resetVisuals()
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        longPressTimer?.invalidate()
        let wasSwipe = swipeUpActive
        resetVisuals()
        if wasSwipe && !spec.swipeUpText.isEmpty {
            onSwipeUpOrLongPress?(spec.swipeUpText)
        } else {
            onTap?(spec)
        }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        longPressTimer?.invalidate()
        swipeUpActive = false
        resetVisuals()
    }

    private func resetVisuals() {
        alpha = 1.0
        if showTopHint {
            hintLabel.textColor = hintColor
            hintLabel.transform = .identity
        } else {
            mainLabel.text = spec.label
            mainLabel.textColor = textColor
        }
    }
}

/// Fit whole category labels between the two fixed controls, including on narrow phones.
private final class CategoryStrip: UIScrollView {
    var tabs: [UIButton] = []
    private var selected = 0
    private var lastWidth: CGFloat = 0

    override func layoutSubviews() {
        super.layoutSubviews()
        guard bounds.width > 0, bounds.width != lastWidth else { return }
        lastWidth = bounds.width
        let slot = bounds.width / max(1, (bounds.width / 50).rounded(.down))
        for (i, tab) in tabs.enumerated() {
            tab.frame = CGRect(x: CGFloat(i) * slot + 2, y: 1, width: slot - 4, height: 32)
        }
        contentSize = CGSize(width: CGFloat(tabs.count) * slot, height: 34)
        show(selected)
    }

    func show(_ index: Int) {
        selected = index
        guard lastWidth > 0, tabs.indices.contains(index) else { return }
        let slot = tabs[index].bounds.width + 4
        let leading = CGFloat(index) - floor(lastWidth / slot / 2)
        let x = max(0, min(leading * slot, contentSize.width - lastWidth))
        setContentOffset(CGPoint(x: x, y: 0), animated: false)
    }
}

/// Keep at most three pages of buttons alive, even for the largest symbol groups.
private final class CharacterPager: UIScrollView {
    var groups: [SymbolCategory] = []
    var columns = 8
    var configureButton: ((String) -> UIButton)?
    var changed: ((Int, Int, Int) -> Void)?
    private var pages: [(group: Int, start: Int)] = []
    private var first: [Int] = []
    private var visible: [Int: UIView] = [:]
    private var page = 0
    private var lastSize = CGSize.zero
    private let rows = 5

    func prepare(initial: Int) {
        for (index, group) in groups.enumerated() {
            first.append(pages.count)
            for start in stride(from: 0, to: group.items.count, by: columns * rows) {
                pages.append((index, start))
            }
        }
        first.append(pages.count)
        page = first[initial]
    }

    func jump(to index: Int) {
        setContentOffset(CGPoint(x: CGFloat(first[index]) * bounds.width, y: 0), animated: false)
    }

    override func touchesShouldCancel(in view: UIView) -> Bool { true }

    override func layoutSubviews() {
        super.layoutSubviews()
        let size = bounds.size
        guard size.width > 0, size.height > 0, !pages.isEmpty else { return }
        let resized = lastSize != size
        if resized {
            lastSize = size
            contentSize = CGSize(width: size.width * CGFloat(pages.count), height: size.height)
            contentOffset = CGPoint(x: size.width * CGFloat(page), y: 0)
            visible.values.forEach { $0.removeFromSuperview() }
            visible.removeAll()
        }
        let next = max(0, min(pages.count - 1, Int((contentOffset.x / size.width).rounded())))
        guard resized || page != next else { return }
        page = next
        let group = pages[page].group
        changed?(group, page - first[group] + 1, first[group+1] - first[group])
        for old in visible.keys.filter({ abs($0 - page) > 1 }) {
            visible.removeValue(forKey: old)?.removeFromSuperview()
        }
        for i in max(0, page-1)...min(pages.count-1, page+1) where visible[i] == nil {
            let grid = UIView(frame: CGRect(x: CGFloat(i)*size.width, y: 0, width: size.width, height: size.height))
            visible[i] = grid
            addSubview(grid)
            let data = pages[i]
            let width = (size.width - 12) / CGFloat(columns)
            let height = size.height / CGFloat(rows)
            for (j, item) in groups[data.group].items.dropFirst(data.start).prefix(columns * rows).enumerated() {
                guard let button = configureButton?(item) else { continue }
                let tile = CGRect(x: 6 + CGFloat(j % columns)*width, y: CGFloat(j / columns)*height, width: width, height: height)
                button.frame = columns == 8 ? tile : tile.insetBy(dx: 2, dy: 2)
                grid.addSubview(button)
            }
        }
    }
}
