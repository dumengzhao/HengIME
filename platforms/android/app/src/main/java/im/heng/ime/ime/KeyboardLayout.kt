package im.heng.ime.ime

enum class KeyboardMode {
    ALPHA,
    T9,
    NUMPAD,
    SYMBOLS,
    EMOJI,
    CLIPBOARD,
    PHRASES,
    MENU,
    KEYBOARD_PICKER,
    CUSTOMIZE_TOOLBAR
}

enum class ShiftState {
    OFF,
    ONCE,
    CAPS_LOCK
}

enum class KeyAction {
    CHAR,
    DIRECT_TEXT,
    T9_DIGIT,
    T9_SPLIT,
    CLEAR_INPUT,
    SHIFT,
    BACKSPACE,
    MODE_NUMPAD,
    MODE_SYMBOLS,
    MODE_EMOJI,
    MODE_MAIN,
    TOGGLE_LANG,
    SPACE,
    RETURN
}

enum class ToolbarTool(
    val id: String,
    val label: String,
    val icon: WeIcon? = null
) {
    LAYOUT("layout", "九键/26键", WeIcon.GRID_9),
    TRAD("trad", "繁体输入", null),
    EMOJI("emoji", "表情", WeIcon.EMOJI_SPARK),
    HIDE("hide", "收起键盘", WeIcon.CHEVRON_DOWN),
    CLIPBOARD("clipboard", "剪贴板", WeIcon.CLIPBOARD),
    PHRASES("phrases", "常用语", WeIcon.PHRASES),
    SYMBOLS("symbols", "符号", WeIcon.SYMBOLS),
    NUMPAD("numpad", "数字键盘", null),
    HEIGHT("height", "键盘调节", WeIcon.HEIGHT_ADJUST),
    SETTINGS("settings", "设置", WeIcon.SLIDERS);

    companion object {
        val defaultIds: List<String> = listOf(LAYOUT.id, TRAD.id, EMOJI.id, HIDE.id)
        const val MAX_PINNED: Int = 4

        fun fromId(id: String): ToolbarTool? = entries.firstOrNull { it.id == id }
    }
}

data class KeySpec(
    val label: String,
    val action: KeyAction,
    val charValue: Char = '\u0000',
    val directText: String = "",
    /** Secondary text triggered on swipe-up or long-press. */
    val swipeUpText: String = "",
    val weight: Float = 1.0f,
    val isFunction: Boolean = false,
    val isAccent: Boolean = false
)

data class SymbolCategory(
    val title: String,
    val items: List<String>
)

data class EmojiCategory(
    val title: String,
    val icon: WeIcon,
    val items: List<String>
)

object KeyboardLayout {
    /** Screenshot 1: Left gray column 4 primary stacked punctuation slots. */
    val t9IdlePuncts: List<String> = listOf("，", "。", "？", "！", "、", "：", "……", "@")

    val numpadLeftSymbols: List<String> = listOf("+", "-", "×", "÷", "=", "%", ":", "/", "#", "@")

    /**
     * Screenshot 1: Pure white 3×3 T9 center tiles.
     * Clean centered typography (@#, ABC, DEF ... WXYZ); swipe-up or long-press inserts digits 1–9.
     */
    fun t9GridRows(isComposing: Boolean): List<List<KeySpec>> = listOf(
        listOf(
            KeySpec(
                label = if (isComposing) "分词" else "@#",
                action = if (isComposing) KeyAction.T9_SPLIT else KeyAction.DIRECT_TEXT,
                directText = "@",
                swipeUpText = "1"
            ),
            KeySpec(label = "ABC", action = KeyAction.T9_DIGIT, charValue = '2', swipeUpText = "2"),
            KeySpec(label = "DEF", action = KeyAction.T9_DIGIT, charValue = '3', swipeUpText = "3")
        ),
        listOf(
            KeySpec(label = "GHI", action = KeyAction.T9_DIGIT, charValue = '4', swipeUpText = "4"),
            KeySpec(label = "JKL", action = KeyAction.T9_DIGIT, charValue = '5', swipeUpText = "5"),
            KeySpec(label = "MNO", action = KeyAction.T9_DIGIT, charValue = '6', swipeUpText = "6")
        ),
        listOf(
            KeySpec(label = "PQRS", action = KeyAction.T9_DIGIT, charValue = '7', swipeUpText = "7"),
            KeySpec(label = "TUV", action = KeyAction.T9_DIGIT, charValue = '8', swipeUpText = "8"),
            KeySpec(label = "WXYZ", action = KeyAction.T9_DIGIT, charValue = '9', swipeUpText = "9")
        )
    )

    fun numpadGridRows(): List<List<KeySpec>> = listOf(
        listOf(
            KeySpec("1", KeyAction.DIRECT_TEXT, directText = "1"),
            KeySpec("2", KeyAction.DIRECT_TEXT, directText = "2"),
            KeySpec("3", KeyAction.DIRECT_TEXT, directText = "3")
        ),
        listOf(
            KeySpec("4", KeyAction.DIRECT_TEXT, directText = "4"),
            KeySpec("5", KeyAction.DIRECT_TEXT, directText = "5"),
            KeySpec("6", KeyAction.DIRECT_TEXT, directText = "6")
        ),
        listOf(
            KeySpec("7", KeyAction.DIRECT_TEXT, directText = "7"),
            KeySpec("8", KeyAction.DIRECT_TEXT, directText = "8"),
            KeySpec("9", KeyAction.DIRECT_TEXT, directText = "9")
        ),
        listOf(
            KeySpec(".", KeyAction.DIRECT_TEXT, directText = "."),
            KeySpec("0", KeyAction.DIRECT_TEXT, directText = "0"),
            KeySpec("空格", KeyAction.SPACE)
        )
    )

    /**
     * WeType 26-key layout matching Screenshot 1 visual grammar:
     * - Row 1: q..p with top swipe-up digit hints 1..0
     * - Row 2: a..l with top swipe-up symbol hints
     * - Row 3: Shift + z..m + Backspace
     * - Row 4: [符号 (gray)] [123 (white)] [空格 (white)] [中/英 (white)] [换行/发送]
     */
    fun alphaRows(
        shift: ShiftState,
        asciiMode: Boolean,
        spaceLabel: String,
        returnLabel: String,
        returnAccent: Boolean = false
    ): List<List<KeySpec>> {
        val upper = shift != ShiftState.OFF
        val shiftLabel = when (shift) {
            ShiftState.OFF -> "⇧"
            ShiftState.ONCE -> "⬆"
            ShiftState.CAPS_LOCK -> "⇪"
        }
        val row1Keys = "qwertyuiop"
        val row1Up = arrayOf("1", "2", "3", "4", "5", "6", "7", "8", "9", "0")

        val row2Keys = "asdfghjkl"
        val row2Up = arrayOf("@", "#", "$", "%", "&", "-", "+", "(", ")")

        val row3Keys = "zxcvbnm"
        val row3Up = if (asciiMode) {
            arrayOf(",", ".", "?", "!", ":", ";", "/")
        } else {
            arrayOf("，", "。", "？", "！", "：", "；", "、")
        }

        val langLabel = if (asciiMode) "英/中" else "中/英"

        return listOf(
            row1Keys.mapIndexed { idx, c -> letterKey(c, upper, row1Up[idx]) },
            row2Keys.mapIndexed { idx, c -> letterKey(c, upper, row2Up[idx]) },
            buildList {
                add(KeySpec(shiftLabel, KeyAction.SHIFT, weight = 1.45f, isFunction = true, isAccent = upper))
                row3Keys.forEachIndexed { idx, c -> add(letterKey(c, upper, row3Up[idx])) }
                add(KeySpec("⌫", KeyAction.BACKSPACE, weight = 1.45f, isFunction = true))
            },
            listOf(
                KeySpec("符号", KeyAction.MODE_SYMBOLS, weight = 1.45f, isFunction = true),
                KeySpec("123", KeyAction.MODE_NUMPAD, weight = 1.25f, isFunction = false),
                KeySpec(spaceLabel, KeyAction.SPACE, weight = 3.65f, isFunction = false),
                KeySpec(langLabel, KeyAction.TOGGLE_LANG, weight = 1.45f, isFunction = false),
                KeySpec(returnLabel, KeyAction.RETURN, weight = 1.85f, isFunction = !returnAccent, isAccent = returnAccent)
            )
        )
    }

    private fun letterKey(c: Char, upper: Boolean, upHint: String): KeySpec {
        val ch = if (upper) c.uppercaseChar() else c
        return KeySpec(label = ch.toString(), action = KeyAction.CHAR, charValue = ch, swipeUpText = upHint)
    }

    val symbolCategories: List<SymbolCategory> = listOf(
        SymbolCategory(
            "常用",
            listOf(
                "，", "。", "？", "！", "、",
                "：", "；", "“", "”", "‘",
                "（", "）", "《", "》", "——",
                "……", "～", "·", "￥", "@",
                "#", "%", "&", "*", "/"
            )
        ),
        SymbolCategory(
            "中文",
            listOf(
                "「", "」", "『", "』", "【",
                "】", "〔", "〕", "〈", "〉",
                "《", "》", "（", "）", "—",
                "……", "、", "：", "；", "’",
                "“", "”", "！", "？", "。"
            )
        ),
        SymbolCategory(
            "英文",
            listOf(
                ",", ".", "?", "!", ":",
                ";", "\"", "'", "(", ")",
                "[", "]", "{", "}", "<",
                ">", "-", "_", "/", "\\",
                "|", "~", "`", "^", "$"
            )
        ),
        SymbolCategory(
            "数学",
            listOf(
                "+", "-", "×", "÷", "=",
                "≠", "≈", "≤", "≥", "±",
                "%", "‰", "°", "℃", "√",
                "∞", "∑", "π", "²", "³",
                "½", "¼", "¾", "→", "←"
            )
        ),
        SymbolCategory(
            "序号",
            listOf(
                "①", "②", "③", "④", "⑤",
                "⑥", "⑦", "⑧", "⑨", "⑩",
                "⑴", "⑵", "⑶", "⑷", "⑸",
                "一", "二", "三", "四", "五",
                "★", "☆", "✓", "✗", "●"
            )
        )
    )

    /** Screenshot 4: 7 bottom-bar icon categories (常用 / 表情 / 自然 / 食物 / 活动 / 符号 / 旗帜). */
    val emojiCategories: List<EmojiCategory> = listOf(
        EmojiCategory(
            "常用",
            WeIcon.CLOCK,
            listOf(
                "🤔", "👍", "😏", "😀", "🥹", "😊", "😉", "😂",
                "🙃", "🧁", "🥮", "😃", "😅", "☺️", "😌", "😍",
                "🎉", "🎲", "👧", "🤣", "😄", "😇", "🥰", "😘",
                "🎂", "❓", "💰", "😁", "🙂", "😆", "🥲", "👌",
                "🐶", "❤️", "🔥", "✨", "💯", "🙏", "👏", "💪"
            )
        ),
        EmojiCategory(
            "表情",
            WeIcon.SMILEY,
            listOf(
                "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂",
                "🙂", "🙃", "😉", "😊", "😇", "🥰", "😍", "🤩",
                "😘", "😗", "😚", "😋", "😛", "😜", "🤪", "🤨",
                "🧐", "🤓", "😎", "🥸", "🥳", "😏", "😒", "😞",
                "😔", "😟", "😢", "😭", "😤", "😠", "🤯", "😱"
            )
        ),
        EmojiCategory(
            "自然",
            WeIcon.FLOWER,
            listOf(
                "🐶", "🐱", "🐭", "🐹", "🐰", "🦊", "🐻", "🐼",
                "🐨", "🐯", "🦁", "🐮", "🐷", "🐸", "🐵", "🦄",
                "🌸", "🌺", "🌻", "🌹", "🌷", "🌼", "🍀", "🌿",
                "🍁", "🍂", "🌵", "🌴", "☀️", "🌙", "⭐", "🌈",
                "☁️", "⛈️", "❄️", "🔥", "💧", "🌊", "🌍", "🪐"
            )
        ),
        EmojiCategory(
            "食物",
            WeIcon.CAKE,
            listOf(
                "🍎", "🍐", "🍊", "🍋", "🍌", "🍉", "🍇", "🍓",
                "🍑", "🍒", "🥭", "🍍", "🥑", "🌽", "🍔", "🍟",
                "🍕", "🌭", "🥪", "🌮", "🍜", "🍝", "🍣", "🥟",
                "🍱", "🍚", "🍰", "🎂", "🧁", "🥮", "🍩", "🍪",
                "🍫", "🍿", "☕", "🍵", "🧋", "🍺", "🥂", "🍷"
            )
        ),
        EmojiCategory(
            "活动",
            WeIcon.BALL,
            listOf(
                "⚽", "🏀", "🏈", "⚾", "🎾", "🏐", "🏓", "🏸",
                "🥊", "⛳", "🎯", "🎳", "🎮", "🕹️", "🎲", "🧩",
                "🎸", "🎹", "🎤", "🎧", "🎬", "🎨", "🎭", "🎪",
                "🏆", "🥇", "🥈", "🥉", "🏅", "🎖️", "🎉", "🎊",
                "🎈", "🎁", "🎀", "🎆", "🎇", "✨", "🚀", "✈️"
            )
        ),
        EmojiCategory(
            "手势与符号",
            WeIcon.SYMBOLS,
            listOf(
                "👋", "🤚", "✋", "👌", "🤌", "🤏", "✌️", "🤞",
                "🤟", "🤘", "🤙", "👈", "👉", "👆", "👇", "👍",
                "👎", "✊", "👊", "👏", "🙌", "🫶", "🤝", "🙏",
                "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "🤍",
                "💔", "💯", "💢", "💥", "💫", "💦", "✅", "❓"
            )
        ),
        EmojiCategory(
            "物品与旗帜",
            WeIcon.FLAG,
            listOf(
                "💻", "🖥️", "📱", "⌚", "📷", "🎥", "💡", "🔋",
                "🔌", "💰", "💳", "💎", "📦", "📫", "📝", "📚",
                "📌", "📎", "🔑", "🔒", "🛠️", "⚙️", "🧭", "⏰",
                "🏠", "🏢", "🚗", "🚕", "🚄", "🚇", "🛳️", "⛱️",
                "🇨🇳", "🇭🇰", "🇲🇴", "🇯🇵", "🇰🇷", "🇺🇸", "🇬🇧", "🏁"
            )
        )
    )
}
