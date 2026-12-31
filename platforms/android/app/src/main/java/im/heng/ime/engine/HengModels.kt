package im.heng.ime.engine

import org.json.JSONArray
import org.json.JSONObject

object Keysym {
    const val BACKSPACE = 0xff08
    const val TAB = 0xff09
    const val RETURN = 0xff0d
    const val ESCAPE = 0xff1b
    const val SPACE = 0x0020
    const val SHIFT_MASK = 1 shl 0
    const val LOCK_MASK = 1 shl 1

    fun fromChar(ch: Char): Int = ch.code
}

object HengFeatures {
    const val ENGLISH_PRIORITY = "heng/english_priority"
    const val EMOJI_CANDIDATES = "heng/emoji_candidates"
    const val TYPO_CORRECTION = "heng/typo_correction"

    const val FUZZY_ZH_Z = "heng/fuzzy_zh_z"
    const val FUZZY_CH_C = "heng/fuzzy_ch_c"
    const val FUZZY_SH_S = "heng/fuzzy_sh_s"
    const val FUZZY_L_N = "heng/fuzzy_l_n"
    const val FUZZY_F_H = "heng/fuzzy_f_h"
    const val FUZZY_AN_ANG = "heng/fuzzy_an_ang"
    const val FUZZY_EN_ENG = "heng/fuzzy_en_eng"
    const val FUZZY_IN_ING = "heng/fuzzy_in_ing"

    data class FuzzySpec(
        val key: String,
        val pair: String,
        val desc: String,
        val defaultOn: Boolean
    )

    val FUZZY_SPECS: List<FuzzySpec> = listOf(
        FuzzySpec(FUZZY_ZH_Z, "z ↔ zh", "平翘舌", true),
        FuzzySpec(FUZZY_CH_C, "c ↔ ch", "平翘舌", true),
        FuzzySpec(FUZZY_SH_S, "s ↔ sh", "平翘舌", true),
        FuzzySpec(FUZZY_L_N, "l ↔ n", "鼻边音", true),
        FuzzySpec(FUZZY_F_H, "f ↔ h", "唇齿/舌根", false),
        FuzzySpec(FUZZY_AN_ANG, "an ↔ ang", "前后鼻音", true),
        FuzzySpec(FUZZY_EN_ENG, "en ↔ eng", "前后鼻音", true),
        FuzzySpec(FUZZY_IN_ING, "in ↔ ing", "前后鼻音", true)
    )
}

object HengOptions {
    const val ASCII_MODE = "ascii_mode"
    const val TRADITIONALIZATION = "traditionalization"
    const val ASCII_PUNCT = "ascii_punct"
    const val FULL_SHAPE = "full_shape"
}

data class KeyResult(
    val handled: Boolean,
    val commitText: String?
)

data class CandidateState(
    val preedit: String = "",
    val input: String = "",
    val highlighted: Int = 0,
    val candidates: List<String> = emptyList(),
    val t9Syllables: List<String> = emptyList()
) {
    val isComposing: Boolean get() = preedit.isNotEmpty() || input.isNotEmpty()
}

data class SchemaItem(
    val id: String,
    val name: String
)

data class EngineStatus(
    val schemaId: String = "rime_ice",
    val schemaName: String = "雾凇拼音",
    val isAsciiMode: Boolean = false,
    val isComposing: Boolean = false,
    val isFullShape: Boolean = false
)

data class SyncConfig(
    val serverUrl: String = "",
    val username: String = "",
    val enabled: Boolean = false,
    val configured: Boolean = false
)

data class SyncStatus(
    val state: String = "idle",
    val lastError: String = "",
    val lastSyncAt: Long = 0L,
    val installationId: String = "",
    val configured: Boolean = false,
    val enabled: Boolean = false
)

data class ClipboardConfig(
    val enabled: Boolean = false,
    val hasPassphrase: Boolean = false,
    val syncReady: Boolean = false,
    val username: String = "",
    val installationId: String = ""
)

data class CloudClipboardItem(
    val id: Long,
    val installationId: String,
    val deviceName: String,
    val platform: String,
    val text: String,
    val decryptOk: Boolean,
    val pinned: Boolean,
    val createdAt: Long,
    val expiresAt: Long,
    val isSelf: Boolean
)

data class DisplayClipboardItem(
    val cloudId: Long? = null,
    val text: String,
    val sourceLabel: String,
    val platform: String = "",
    val createdAt: Long = 0L,
    val pinned: Boolean = false,
    val decryptOk: Boolean = true,
    val isRemote: Boolean = false
)

object HengJsonParser {
    fun parseCandidateState(json: String?): CandidateState {
        if (json.isNullOrBlank()) return CandidateState()
        return try {
            val obj = JSONObject(json)
            val arr = obj.optJSONArray("candidates") ?: JSONArray()
            val list = ArrayList<String>(arr.length())
            for (i in 0 until arr.length()) {
                val s = arr.optString(i, "")
                if (s.isNotEmpty()) list.add(s)
            }
            val sylArr = obj.optJSONArray("t9_syllables")
            val syls = ArrayList<String>(sylArr?.length() ?: 0)
            if (sylArr != null) {
                for (i in 0 until sylArr.length()) {
                    val s = sylArr.optString(i, "")
                    if (s.isNotEmpty()) syls.add(s)
                }
            }
            CandidateState(
                preedit = obj.optString("preedit", ""),
                input = obj.optString("input", ""),
                highlighted = obj.optInt("highlighted", 0),
                candidates = list,
                t9Syllables = syls
            )
        } catch (_: Throwable) {
            CandidateState()
        }
    }

    fun parseSchemas(json: String?): List<SchemaItem> {
        if (json.isNullOrBlank()) return defaultSchemas()
        return try {
            val arr = JSONArray(json)
            val list = ArrayList<SchemaItem>(arr.length())
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                val id = obj.optString("id", "")
                val name = obj.optString("name", id)
                if (id.isNotEmpty()) {
                    list.add(SchemaItem(id, formatSchemaName(id, name)))
                }
            }
            if (list.isEmpty()) defaultSchemas() else list
        } catch (_: Throwable) {
            defaultSchemas()
        }
    }

    fun parseStatus(json: String?): EngineStatus {
        if (json.isNullOrBlank()) return EngineStatus()
        return try {
            val obj = JSONObject(json)
            val sid = obj.optString("schema_id", "rime_ice")
            EngineStatus(
                schemaId = sid,
                schemaName = formatSchemaName(sid, obj.optString("schema_name", "雾凇拼音")),
                isAsciiMode = obj.optBoolean("is_ascii_mode", false),
                isComposing = obj.optBoolean("is_composing", false),
                isFullShape = obj.optBoolean("is_full_shape", false)
            )
        } catch (_: Throwable) {
            EngineStatus()
        }
    }

    fun parseSyncConfig(json: String?): SyncConfig {
        if (json.isNullOrBlank()) return SyncConfig()
        return try {
            val obj = JSONObject(json)
            SyncConfig(
                serverUrl = obj.optString("server_url", ""),
                username = obj.optString("username", ""),
                enabled = obj.optBoolean("enabled", false),
                configured = obj.optBoolean("configured", false)
            )
        } catch (_: Throwable) {
            SyncConfig()
        }
    }

    fun parseSyncStatus(json: String?): SyncStatus {
        if (json.isNullOrBlank()) return SyncStatus()
        return try {
            val obj = JSONObject(json)
            SyncStatus(
                state = obj.optString("state", "idle"),
                lastError = obj.optString("last_error", ""),
                lastSyncAt = obj.optLong("last_sync_at", 0L),
                installationId = obj.optString("installation_id", ""),
                configured = obj.optBoolean("configured", false),
                enabled = obj.optBoolean("enabled", false)
            )
        } catch (_: Throwable) {
            SyncStatus()
        }
    }

    fun parseClipboardConfig(json: String?): ClipboardConfig {
        if (json.isNullOrBlank()) return ClipboardConfig()
        return try {
            val obj = JSONObject(json)
            ClipboardConfig(
                enabled = obj.optBoolean("enabled", false),
                hasPassphrase = obj.optBoolean("has_passphrase", false),
                syncReady = obj.optBoolean("sync_ready", false),
                username = obj.optString("username", ""),
                installationId = obj.optString("installation_id", "")
            )
        } catch (_: Throwable) {
            ClipboardConfig()
        }
    }

    fun parseClipboardList(json: String?): List<CloudClipboardItem> {
        if (json.isNullOrBlank()) return emptyList()
        return try {
            val arr = JSONArray(json)
            val list = ArrayList<CloudClipboardItem>(arr.length())
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                list.add(
                    CloudClipboardItem(
                        id = obj.optLong("id", 0L),
                        installationId = obj.optString("installation_id", ""),
                        deviceName = obj.optString("device_name", ""),
                        platform = obj.optString("platform", ""),
                        text = obj.optString("text", ""),
                        decryptOk = obj.optBoolean("decrypt_ok", false),
                        pinned = obj.optBoolean("pinned", false),
                        createdAt = obj.optLong("created_at", 0L),
                        expiresAt = obj.optLong("expires_at", 0L),
                        isSelf = obj.optBoolean("is_self", false)
                    )
                )
            }
            list
        } catch (_: Throwable) {
            emptyList()
        }
    }

    fun formatSchemaName(id: String, rawName: String): String {
        val clean = rawName.removeSuffix(" (Native)").trim()
        return when (id) {
            "rime_ice" -> "26键全拼（雾凇）"
            "t9" -> "中文九键"
            else -> clean.ifEmpty { id }
        }
    }

    fun defaultSchemas(): List<SchemaItem> = listOf(
        SchemaItem("rime_ice", "26键全拼（雾凇）"),
        SchemaItem("t9", "中文九键"),
        SchemaItem("double_pinyin_flypy", "小鹤双拼"),
        SchemaItem("double_pinyin", "自然码双拼"),
        SchemaItem("double_pinyin_mspy", "微软双拼"),
        SchemaItem("double_pinyin_abc", "智能 ABC 双拼"),
        SchemaItem("double_pinyin_sogou", "搜狗双拼"),
        SchemaItem("double_pinyin_ziguang", "紫光双拼"),
        SchemaItem("double_pinyin_jiajia", "拼音加加双拼")
    )
}
