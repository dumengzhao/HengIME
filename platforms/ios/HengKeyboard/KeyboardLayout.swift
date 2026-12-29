import Foundation

enum KeyboardMode {
    case alpha
    case t9
    case numpad
    case symbols
    case emoji
    case phrases
    case menu
    case keyboardPicker
    case customizeToolbar
}

enum ShiftState {
    case off
    case once
    case capsLock
}

enum KeyAction {
    case char(Character)
    case directText(String)
    case t9Digit(Character)
    case t9Split
    case clearInput
    case shift
    case backspace
    case modeNumpad
    case modeSymbols
    case modeEmoji
    case modeMain
    case toggleLang
    case globe
    case space
    case returnKey
}

enum ToolbarTool: String, CaseIterable {
    case layout
    case trad
    case emoji
    case hide
    case phrases
    case symbols
    case numpad
    case height

    static let defaultIds: [String] = ["layout", "trad", "emoji", "hide"]
    static let maxPinned: Int = 4

    var label: String {
        switch self {
        case .layout: return "九键/26键"
        case .trad: return "繁体输入"
        case .emoji: return "表情"
        case .hide: return "收起键盘"
        case .phrases: return "常用语"
        case .symbols: return "符号"
        case .numpad: return "数字键盘"
        case .height: return "键盘调节"
        }
    }

    var sfSymbol: String? {
        switch self {
        case .layout: return "square.grid.3x3.fill"
        case .trad: return nil
        case .emoji: return "face.smiling"
        case .hide: return "chevron.down"
        case .phrases: return "cube"
        case .symbols: return "number"
        case .numpad: return nil
        case .height: return "arrow.up.and.down.square"
        }
    }
}

struct KeySpec {
    let label: String
    let swipeUpText: String
    let action: KeyAction
    let weight: CGFloat
    let isFunction: Bool
    let isAccent: Bool

    init(
        _ label: String,
        swipeUpText: String = "",
        action: KeyAction,
        weight: CGFloat = 1.0,
        isFunction: Bool = false,
        isAccent: Bool = false
    ) {
        self.label = label
        self.swipeUpText = swipeUpText
        self.action = action
        self.weight = weight
        self.isFunction = isFunction
        self.isAccent = isAccent
    }
}

struct SymbolCategory {
    let title: String
    let items: [String]
}

struct EmojiCategory {
    let title: String
    let sfSymbol: String
    let items: [String]
}

enum KeyboardLayout {
    static let t9IdlePuncts: [String] = ["，", "。", "？", "！"]
    static let numpadLeftSymbols: [String] = ["+", "-", "×", "÷", "=", "%", ":", "/", "#", "@"]

    /// Screenshot 1: Clean white 3x3 T9 tiles (@#, ABC, DEF ... WXYZ); swipe-up/long-press enters 1-9.
    static func t9GridRows(isComposing: Bool) -> [[KeySpec]] {
        [
            [
                KeySpec(isComposing ? "分词" : "@#", swipeUpText: "1", action: isComposing ? .t9Split : .directText("@")),
                KeySpec("ABC", swipeUpText: "2", action: .t9Digit("2")),
                KeySpec("DEF", swipeUpText: "3", action: .t9Digit("3"))
            ],
            [
                KeySpec("GHI", swipeUpText: "4", action: .t9Digit("4")),
                KeySpec("JKL", swipeUpText: "5", action: .t9Digit("5")),
                KeySpec("MNO", swipeUpText: "6", action: .t9Digit("6"))
            ],
            [
                KeySpec("PQRS", swipeUpText: "7", action: .t9Digit("7")),
                KeySpec("TUV", swipeUpText: "8", action: .t9Digit("8")),
                KeySpec("WXYZ", swipeUpText: "9", action: .t9Digit("9"))
            ]
        ]
    }

    static func numpadGridRows() -> [[KeySpec]] {
        [
            [KeySpec("1", action: .directText("1")), KeySpec("2", action: .directText("2")), KeySpec("3", action: .directText("3"))],
            [KeySpec("4", action: .directText("4")), KeySpec("5", action: .directText("5")), KeySpec("6", action: .directText("6"))],
            [KeySpec("7", action: .directText("7")), KeySpec("8", action: .directText("8")), KeySpec("9", action: .directText("9"))],
            [
                KeySpec(".", action: .directText(".")),
                KeySpec("0", action: .directText("0")),
                KeySpec("空格", action: .space)
            ]
        ]
    }

    static func alphaRows(
        shift: ShiftState,
        asciiMode: Bool,
        needsGlobe: Bool,
        spaceLabel: String,
        returnLabel: String,
        returnAccent: Bool
    ) -> [[KeySpec]] {
        let upper = shift != .off
        let r1Chars = Array("qwertyuiop")
        let r1Hints = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"]
        let r2Chars = Array("asdfghjkl")
        let r2Hints = ["@", "#", "$", "%", "&", "-", "+", "(", ")"]
        let r3Chars = Array("zxcvbnm")
        let r3Hints = asciiMode
            ? [",", ".", "?", "!", ":", ";", "/"]
            : ["，", "。", "？", "！", "：", "；", "、"]

        var row3: [KeySpec] = [
            KeySpec("", action: .shift, weight: 1.45, isFunction: !upper, isAccent: upper)
        ]
        for (i, ch) in r3Chars.enumerated() {
            row3.append(letterKey(ch, upper: upper, upHint: r3Hints[i]))
        }
        row3.append(KeySpec("", action: .backspace, weight: 1.45, isFunction: true))

        var row4: [KeySpec] = [
            KeySpec("符号", action: .modeSymbols, weight: 1.35, isFunction: true),
            KeySpec("123", action: .modeNumpad, weight: 1.20, isFunction: false)
        ]
        if needsGlobe {
            row4.append(KeySpec("", action: .globe, weight: 1.00, isFunction: false))
        }
        row4.append(KeySpec(spaceLabel, action: .space, weight: needsGlobe ? 2.85 : 3.65, isFunction: false))
        row4.append(KeySpec("", action: .toggleLang, weight: 1.35, isFunction: false))
        row4.append(KeySpec(returnLabel, action: .returnKey, weight: 1.80, isFunction: !returnAccent, isAccent: returnAccent))

        return [
            r1Chars.enumerated().map { letterKey($0.element, upper: upper, upHint: r1Hints[$0.offset]) },
            r2Chars.enumerated().map { letterKey($0.element, upper: upper, upHint: r2Hints[$0.offset]) },
            row3,
            row4
        ]
    }

    private static func letterKey(_ ch: Character, upper: Bool, upHint: String) -> KeySpec {
        let s = upper ? String(ch).uppercased() : String(ch)
        return KeySpec(s, swipeUpText: upHint, action: .char(s.first ?? ch))
    }

    static let symbolCategories: [SymbolCategory] = [
        SymbolCategory(title: "常用", items: [
            "，", "。", "？", "！", "、",
            "：", "；", "“", "”", "‘",
            "（", "）", "《", "》", "——",
            "……", "～", "·", "￥", "@",
            "#", "%", "&", "*", "/"
        ]),
        SymbolCategory(title: "中文", items: [
            "「", "」", "『", "』", "【",
            "】", "〔", "〕", "〈", "〉",
            "《", "》", "（", "）", "—",
            "……", "、", "：", "；", "’",
            "“", "”", "！", "？", "。"
        ]),
        SymbolCategory(title: "英文", items: [
            ",", ".", "?", "!", ":",
            ";", "\"", "'", "(", ")",
            "[", "]", "{", "}", "<",
            ">", "-", "_", "/", "\\",
            "|", "~", "`", "^", "$"
        ]),
        SymbolCategory(title: "数学", items: [
            "+", "-", "×", "÷", "=",
            "≠", "≈", "≤", "≥", "±",
            "%", "‰", "°", "℃", "√",
            "∞", "∑", "π", "²", "³",
            "½", "¼", "¾", "→", "←"
        ]),
        SymbolCategory(title: "序号", items: [
            "①", "②", "③", "④", "⑤",
            "⑥", "⑦", "⑧", "⑨", "⑩",
            "⑴", "⑵", "⑶", "⑷", "⑸",
            "一", "二", "三", "四", "五",
            "★", "☆", "✓", "✗", "●"
        ])
    ]

    /// Screenshot 4: 7 bottom-bar icon categories matching WeType.
    static let emojiCategories: [EmojiCategory] = [
        EmojiCategory(title: "常用", sfSymbol: "clock", items: [
            "🤔", "👍", "😏", "😀", "🥹", "😊", "😉", "😂",
            "🙃", "🧁", "🥮", "😃", "😅", "☺️", "😌", "😍",
            "🎉", "🎲", "👧", "🤣", "😄", "😇", "🥰", "😘",
            "🎂", "❓", "💰", "😁", "🙂", "😆", "🥲", "👌",
            "🐶", "❤️", "🔥", "✨", "💯", "🙏", "👏", "💪"
        ]),
        EmojiCategory(title: "表情", sfSymbol: "face.smiling", items: [
            "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂",
            "🙂", "🙃", "😉", "😊", "😇", "🥰", "😍", "🤩",
            "😘", "😗", "😚", "😋", "😛", "😜", "🤪", "🤨",
            "🧐", "🤓", "😎", "🥸", "🥳", "😏", "😒", "😞",
            "😔", "😟", "😢", "😭", "😤", "😠", "🤯", "😱"
        ]),
        EmojiCategory(title: "自然", sfSymbol: "leaf", items: [
            "🐶", "🐱", "🐭", "🐹", "🐰", "🦊", "🐻", "🐼",
            "🐨", "🐯", "🦁", "🐮", "🐷", "🐸", "🐵", "🦄",
            "🌸", "🌺", "🌻", "🌹", "🌷", "🌼", "🍀", "🌿",
            "🍁", "🍂", "🌵", "🌴", "☀️", "🌙", "⭐", "🌈",
            "☁️", "⛈️", "❄️", "🔥", "💧", "🌊", "🌍", "🪐"
        ]),
        EmojiCategory(title: "食物", sfSymbol: "cup.and.saucer", items: [
            "🍎", "🍐", "🍊", "🍋", "🍌", "🍉", "🍇", "🍓",
            "🍑", "🍒", "🥭", "🍍", "🥑", "🌽", "🍔", "🍟",
            "🍕", "🌭", "🥪", "🌮", "🍜", "🍝", "🍣", "🥟",
            "🍱", "🍚", "🍰", "🎂", "🧁", "🥮", "🍩", "🍪",
            "🍫", "🍿", "☕", "🍵", "🧋", "🍺", "🥂", "🍷"
        ]),
        EmojiCategory(title: "活动", sfSymbol: "sportscourt", items: [
            "⚽", "🏀", "🏈", "⚾", "🎾", "🏐", "🏓", "🏸",
            "🥊", "⛳", "🎯", "🎳", "🎮", "🕹️", "🎲", "🧩",
            "🎸", "🎹", "🎤", "🎧", "🎬", "🎨", "🎭", "🎪",
            "🏆", "🥇", "🥈", "🥉", "🏅", "🎖️", "🎉", "🎊",
            "🎈", "🎁", "🎀", "🎆", "🎇", "✨", "🚀", "✈️"
        ]),
        EmojiCategory(title: "手势与符号", sfSymbol: "number", items: [
            "👋", "🤚", "✋", "👌", "🤌", "🤏", "✌️", "🤞",
            "🤟", "🤘", "🤙", "👈", "👉", "👆", "👇", "👍",
            "👎", "✊", "👊", "👏", "🙌", "🫶", "🤝", "🙏",
            "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "🤍",
            "💔", "💯", "💢", "💥", "💫", "💦", "✅", "❓"
        ]),
        EmojiCategory(title: "物品与旗帜", sfSymbol: "flag", items: [
            "💻", "🖥️", "📱", "⌚", "📷", "🎥", "💡", "🔋",
            "🔌", "💰", "💳", "💎", "📦", "📫", "📝", "📚",
            "📌", "📎", "🔑", "🔒", "🛠️", "⚙️", "🧭", "⏰",
            "🏠", "🏢", "🚗", "🚕", "🚄", "🚇", "🛳️", "⛱️",
            "🇨🇳", "🇭🇰", "🇲🇴", "🇯🇵", "🇰🇷", "🇺🇸", "🇬🇧", "🏁"
        ])
    ]
}
