package im.heng.ime

import im.heng.ime.engine.HengJsonParser
import im.heng.ime.engine.Keysym
import im.heng.ime.ime.HengFonts
import im.heng.ime.ime.KeyAction
import im.heng.ime.ime.KeyboardLayout
import im.heng.ime.ime.ShiftState
import im.heng.ime.ime.ToolbarTool
import im.heng.ime.ime.computeCursorTargetOffset
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HengImeUnitTest {

    @Test
    fun parseCandidateStateHandlesUnicodeEmojisAndT9Syllables() {
        val json = """{"preedit":"ni hao","input":"64426","highlighted":0,"candidates":["你好","👋","拟好"],"t9_syllables":["ni","mi","o"]}"""
        val state = HengJsonParser.parseCandidateState(json)
        assertEquals("ni hao", state.preedit)
        assertEquals("64426", state.input)
        assertEquals(0, state.highlighted)
        assertEquals(listOf("你好", "👋", "拟好"), state.candidates)
        assertEquals(listOf("ni", "mi", "o"), state.t9Syllables)
        assertTrue(state.isComposing)
    }

    @Test
    fun parseSchemasStripsNativeSuffixAndPreservesOrder() {
        val json = """[{"id":"rime_ice","name":"雾凇拼音 (Native)"},{"id":"t9","name":"中文九键 (Native)"}]"""
        val list = HengJsonParser.parseSchemas(json)
        assertEquals(2, list.size)
        assertEquals("rime_ice", list[0].id)
        assertEquals("26键全拼（雾凇）", list[0].name)
        assertEquals("t9", list[1].id)
        assertEquals("中文九键", list[1].name)
    }

    @Test
    fun parseStatusAndSyncJsonSafely() {
        val status = HengJsonParser.parseStatus(
            """{"schema_id":"double_pinyin_flypy","schema_name":"小鹤双拼 (Native)","is_ascii_mode":false,"is_composing":true,"is_full_shape":false}"""
        )
        assertEquals("double_pinyin_flypy", status.schemaId)
        assertEquals("小鹤双拼", status.schemaName)
        assertFalse(status.isAsciiMode)
        assertTrue(status.isComposing)

        val sync = HengJsonParser.parseSyncStatus(
            """{"state":"idle","last_error":"","installation_id":"android-pixel-a1b2c3","configured":true,"enabled":true}"""
        )
        assertTrue(sync.configured)
        assertTrue(sync.enabled)
        assertEquals("android-pixel-a1b2c3", sync.installationId)

        val clipCfg = HengJsonParser.parseClipboardConfig(
            """{"enabled":true,"has_passphrase":true,"sync_ready":true,"username":"admin","installation_id":"android-px-112233"}"""
        )
        assertTrue(clipCfg.enabled)
        assertTrue(clipCfg.hasPassphrase)
        assertTrue(clipCfg.syncReady)
        assertEquals("admin", clipCfg.username)

        val clipList = HengJsonParser.parseClipboardList(
            """[{"id":42,"installation_id":"macos-mbp-998877","device_name":"MacBook Pro","platform":"macos","text":"验证码 884210","decrypt_ok":true,"pinned":true,"created_at":1700000000,"expires_at":0,"is_self":false}]"""
        )
        assertEquals(1, clipList.size)
        assertEquals(42L, clipList[0].id)
        assertEquals("MacBook Pro", clipList[0].deviceName)
        assertEquals("验证码 884210", clipList[0].text)
        assertTrue(clipList[0].decryptOk)
        assertTrue(clipList[0].pinned)
        assertFalse(clipList[0].isSelf)
    }

    @Test
    fun weTypeScreenshotLayoutsToolbarAndEmojiCategoriesAreConsistent() {
        // Screenshot 1: 26-key matching visual grammar
        val zhAlpha = KeyboardLayout.alphaRows(ShiftState.OFF, asciiMode = false, "空格", "换行", returnAccent = false)
        assertEquals(4, zhAlpha.size)
        assertEquals(10, zhAlpha[0].size)
        assertEquals("q", zhAlpha[0][0].label)
        assertEquals("1", zhAlpha[0][0].swipeUpText)
        assertEquals("0", zhAlpha[0][9].swipeUpText)
        assertEquals("，", zhAlpha[2][1].swipeUpText)
        assertEquals("符号", zhAlpha[3][0].label)
        assertTrue(zhAlpha[3][0].isFunction)
        assertEquals("123", zhAlpha[3][1].label)
        assertFalse(zhAlpha[3][1].isFunction) // White 123 key matching Screenshot 1
        assertFalse(zhAlpha[3].last().isAccent)

        val enSend = KeyboardLayout.alphaRows(ShiftState.ONCE, asciiMode = true, "Space", "发送", returnAccent = true)
        assertEquals("Q", enSend[0][0].label)
        assertEquals(",", enSend[2][1].swipeUpText)
        assertEquals("发送", enSend[3].last().label)
        assertTrue(enSend[3].last().isAccent)

        // Screenshot 1: T9 clean white 3x3 tiles
        val t9Idle = KeyboardLayout.t9GridRows(isComposing = false)
        assertEquals(3, t9Idle.size)
        assertEquals("@#", t9Idle[0][0].label)
        assertFalse(t9Idle[0][0].isFunction) // White @# tile matching Screenshot 1
        assertEquals("ABC", t9Idle[0][1].label)
        assertEquals("2", t9Idle[0][1].swipeUpText)
        assertEquals("WXYZ", t9Idle[2][2].label)
        assertEquals("9", t9Idle[2][2].swipeUpText)

        val t9Comp = KeyboardLayout.t9GridRows(isComposing = true)
        assertEquals("分词", t9Comp[0][0].label)
        assertEquals(KeyAction.T9_SPLIT, t9Comp[0][0].action)

        // Screenshot 4: 7 Emoji icon categories
        assertEquals(7, KeyboardLayout.emojiCategories.size)
        assertEquals("常用", KeyboardLayout.emojiCategories[0].title)
        assertTrue(KeyboardLayout.emojiCategories.all { it.items.size >= 40 })

        // Screenshot 5: Toolbar customization defaults
        assertEquals(4, ToolbarTool.defaultIds.size)
        assertEquals(ToolbarTool.LAYOUT, ToolbarTool.fromId("layout"))
        assertEquals(ToolbarTool.EMOJI, ToolbarTool.fromId("emoji"))
        assertTrue(ToolbarTool.entries.size >= 10)

        assertTrue(KeyboardLayout.symbolCategories.size >= 5)
        assertEquals(0x61, Keysym.fromChar('a'))
        assertEquals(0xff08, Keysym.BACKSPACE)
    }

    @Test
    fun hengFontsParsesSystemXmlAndRejectsUserThemeFontPaths() {
        val sampleXml = """
            <familyset version="23">
              <family name="sans-serif">
                <font weight="400" style="normal">Roboto-Regular.ttf
                  <axis tag="wght" stylevalue="400.0" />
                </font>
                <font weight="500" style="normal">Roboto-Medium.ttf</font>
                <font weight="400" style="italic">Roboto-Italic.ttf</font>
              </family>
              <family lang="zh-Hans">
                <font weight="400" style="normal" index="2">NotoSansCJK-Regular.ttc</font>
                <font weight="400" style="normal" index="2" fallbackFor="serif">NotoSerifCJK-Regular.ttc</font>
              </family>
            </familyset>
        """.trimIndent()

        val parsed = HengFonts.parseSystemFontsXml(sampleXml)
        assertEquals(2, parsed.latinSans.size)
        assertEquals("Roboto-Regular.ttf", parsed.latinSans[0].fileName)
        assertEquals("'wght' 400.0", parsed.latinSans[0].variationSettings)
        assertEquals("Roboto-Medium.ttf", parsed.latinSans[1].fileName)

        assertEquals(1, parsed.zhHans.size)
        assertEquals("NotoSansCJK-Regular.ttc", parsed.zhHans[0].fileName)
        assertEquals(2, parsed.zhHans[0].ttcIndex)

        assertTrue(HengFonts.isImmutableSystemFontPath("/system/fonts/Roboto-Regular.ttf"))
        assertTrue(HengFonts.isImmutableSystemFontPath("/system/fonts/NotoSansCJK-Regular.ttc"))
        assertTrue(HengFonts.isImmutableSystemFontPath("/product/fonts/NotoSansCJK-Regular.ttc"))
        assertFalse(HengFonts.isImmutableSystemFontPath("/data/system/theme/fonts/Roboto-Regular.ttf"))
        assertFalse(HengFonts.isImmutableSystemFontPath("/data/themes/0/fonts/DroidSansChinese.ttf"))
        assertFalse(HengFonts.isImmutableSystemFontPath("/data/vfonts/custom.ttf"))
    }

    @Test
    fun cursorOffsetStepsCleanlyOverChineseAsciiEmojisSelectionsAndBounds() {
        // "你好🤔a": indices 0='你', 1='好', 2..4='🤔'(surrogate pair), 4='a', length=5
        val s = "你好🤔a"
        assertEquals(5, s.length)
        assertEquals(4, computeCursorTargetOffset(s, 5, 5, -1)) // before 'a'
        assertEquals(2, computeCursorTargetOffset(s, 4, 4, -1)) // jumps cleanly over '🤔'
        assertEquals(1, computeCursorTargetOffset(s, 2, 2, -1)) // before '好'
        assertEquals(0, computeCursorTargetOffset(s, 1, 1, -1)) // start
        assertEquals(0, computeCursorTargetOffset(s, 0, 0, -3)) // clamped at 0

        assertEquals(4, computeCursorTargetOffset(s, 2, 2, +1)) // forward over '🤔'
        assertEquals(5, computeCursorTargetOffset(s, 4, 4, +5)) // clamped at end

        // Multi-step
        assertEquals(1, computeCursorTargetOffset(s, 5, 5, -3))

        // Active selection collapse
        assertEquals(1, computeCursorTargetOffset("abcdef", 1, 4, -1))
        assertEquals(4, computeCursorTargetOffset("abcdef", 1, 4, +1))
        assertEquals(0, computeCursorTargetOffset("abcdef", 1, 4, -2))
        assertEquals(5, computeCursorTargetOffset("abcdef", 1, 4, +2))

        // Empty text
        assertEquals(0, computeCursorTargetOffset("", 0, 0, -1))
        assertEquals(0, computeCursorTargetOffset("", 0, 0, +1))
    }
}
