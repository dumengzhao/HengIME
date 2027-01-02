package im.heng.ime.engine

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID

enum class PersonalKind(val id: String, val title: String, val hint: String) {
    PHONE("phone", "手机号", "11 位手机号码"),
    EMAIL("email", "邮箱", "name@example.com"),
    QQ("qq", "QQ 号", "QQ 号码"),
    CUSTOM("custom", "自定义", "以字母或数字开头的内容");

    companion object {
        fun fromId(id: String?): PersonalKind =
            entries.firstOrNull { it.id == id } ?: CUSTOM
    }
}

data class PersonalEntry(
    val id: String = UUID.randomUUID().toString().uppercase(),
    val kind: PersonalKind,
    val value: String,
    val note: String = "",
    val allowSuffix: Boolean = false,
    val uses: Int = 0,
    val lastUsedMs: Long = 0L,
    val updatedAtMs: Long = 0L,
    val deleted: Boolean = false
) {
    fun display(mask: Boolean): String {
        if (!mask) return value
        if (kind == PersonalKind.EMAIL) {
            val at = value.lastIndexOf('@')
            if (at > 0) return value.substring(0, 1) + "•••" + value.substring(at)
        }
        if (value.length <= 5) return "•••" + value.takeLast(1)
        val head = if (kind == PersonalKind.PHONE) 3 else 1
        val tail = if (value.length > 8) 4 else 2
        return value.take(head) + "••••" + value.takeLast(tail)
    }
}

data class PersonalOptions(
    val enabled: Boolean = true,
    val prefix: Boolean = true,
    val suffix: Boolean = true,
    val ignoreCase: Boolean = true,
    val mask: Boolean = false,
    val minimum: Int = 3,
    val tailLength: Int = 4
)

data class PersonalMatch(
    val entry: PersonalEntry,
    val suffix: Boolean
) {
    fun candidateLabel(mask: Boolean): String {
        val parts = ArrayList<String>(2)
        if (suffix) parts.add("尾号")
        if (entry.note.isNotEmpty()) parts.add(entry.note)
        val meta = parts.joinToString("·")
        val shown = entry.display(mask)
        return if (meta.isEmpty()) shown else "$shown ($meta)"
    }
}

class PersonalValidationException(message: String) : IllegalArgumentException(message)

/**
 * 纯逻辑个人信息簿（与 macOS `PersonalBook` 规则完全一致）：
 * - 统一存于 `rime-user/.heng/personal.json`，由 core 沿用词库同步周期跨设备同步（设剪贴板口令时端到端加密），绝不写入拼音词库。
 * - 支持手机号、邮箱、QQ 号与自定义内容的前缀与数字尾号匹配、使用记忆与脱敏展示。
 */
data class PersonalBook(
    val entries: List<PersonalEntry> = emptyList(),
    val options: PersonalOptions = PersonalOptions(),
    val optionsUpdatedAtMs: Long = 0L,
    val preferences: Map<String, String> = emptyMap()
) {
    val activeEntries: List<PersonalEntry>
        get() = entries.filter { !it.deleted }

    val active: Boolean
        get() = options.enabled && (options.prefix || options.suffix) && activeEntries.isNotEmpty()

    private fun key(raw: String): String =
        if (options.ignoreCase) raw.lowercase() else raw

    fun updateOptions(nowMs: Long = System.currentTimeMillis(), transform: (PersonalOptions) -> PersonalOptions): PersonalBook =
        copy(
            options = transform(options),
            optionsUpdatedAtMs = maxOf(nowMs, optionsUpdatedAtMs + 1L)
        )

    fun save(input: PersonalEntry, nowMs: Long = System.currentTimeMillis()): PersonalBook {
        val value = input.value.trim()
        val note = input.note.trim()
        val normId = input.id.uppercase()
        if ((value + note).any { it.code < 0x20 || it.code == 0x7F }) {
            throw PersonalValidationException("内容和备注不能包含换行或控制字符。")
        }
        when (input.kind) {
            PersonalKind.PHONE -> {
                if (value.length != 11 || !value.startsWith('1') || !value.all(::isAsciiDigit)) {
                    throw PersonalValidationException("手机号应为 11 位数字，以 1 开头。")
                }
            }
            PersonalKind.QQ -> {
                if (value.length !in 5..12 || !value.all(::isAsciiDigit)) {
                    throw PersonalValidationException("请填写 5 到 12 位数字的 QQ 号。")
                }
            }
            PersonalKind.EMAIL -> {
                val parts = value.split('@')
                if (parts.size != 2 || parts[0].isEmpty() || !parts[1].contains('.') ||
                    parts[1].startsWith('.') || parts[1].endsWith('.') || value.contains("..") ||
                    !value.all(::isTokenChar)
                ) {
                    throw PersonalValidationException("请填写完整邮箱地址，例如 name@example.com。")
                }
            }
            PersonalKind.CUSTOM -> {
                val first = value.firstOrNull()
                if (first == null || !isAsciiAlphaNum(first)) {
                    throw PersonalValidationException("请填写以字母或数字开头的单行内容。")
                }
            }
        }
        if (entries.any { !it.deleted && !it.id.equals(normId, ignoreCase = true) && it.value.equals(value, ignoreCase = true) }) {
            throw PersonalValidationException("这条信息已保存。")
        }

        val nextEntries = entries.toMutableList()
        var nextPrefs = preferences
        val existingIdx = nextEntries.indexOfFirst { it.id.equals(normId, ignoreCase = true) }
        if (existingIdx >= 0) {
            val prev = nextEntries[existingIdx]
            val changed = prev.value != value || prev.kind != input.kind || prev.deleted
            if (changed) {
                nextPrefs = preferences.filterValues { !it.equals(normId, ignoreCase = true) }
            }
            nextEntries[existingIdx] = input.copy(
                id = normId,
                value = value,
                note = note,
                uses = if (changed) 0 else prev.uses,
                lastUsedMs = if (changed) 0L else prev.lastUsedMs,
                updatedAtMs = maxOf(nowMs, prev.updatedAtMs + 1L),
                deleted = false
            )
        } else {
            nextEntries.add(
                input.copy(
                    id = normId,
                    value = value,
                    note = note,
                    uses = 0,
                    lastUsedMs = 0L,
                    updatedAtMs = nowMs,
                    deleted = false
                )
            )
        }
        return copy(entries = nextEntries, preferences = nextPrefs)
    }

    fun saveBatch(lines: String): Pair<Int, PersonalBook> {
        var cur = this
        var added = 0
        val baseNow = System.currentTimeMillis()
        for (rawLine in lines.lineSequence()) {
            val tab = rawLine.indexOf('\t')
            val value = (if (tab >= 0) rawLine.substring(0, tab) else rawLine).trim()
            if (value.isEmpty()) continue
            val note = if (tab >= 0) rawLine.substring(tab + 1).trim() else ""
            val kind = detect(value)
            cur = cur.save(PersonalEntry(kind = kind, value = value, note = note), nowMs = baseNow + added)
            added++
        }
        return added to cur
    }

    fun delete(id: String, nowMs: Long = System.currentTimeMillis()): PersonalBook {
        val nextEntries = entries.map { e ->
            if (e.id.equals(id, ignoreCase = true)) {
                e.copy(deleted = true, updatedAtMs = maxOf(nowMs, e.updatedAtMs + 1L))
            } else {
                e
            }
        }
        return copy(
            entries = nextEntries,
            preferences = preferences.filterValues { !it.equals(id, ignoreCase = true) }
        )
    }

    fun matches(raw: String): List<PersonalMatch> {
        if (!active || raw.isEmpty() || !raw.all(::isTokenChar)) return emptyList()
        val testPrefix = options.prefix && raw.length >= options.minimum
        val testSuffix = options.suffix && raw.length == options.tailLength && raw.all(::isAsciiDigit)
        if (!testPrefix && !testSuffix) return emptyList()

        val q = key(raw)
        val preferredId = preferences[q]
        val list = ArrayList<PersonalMatch>()
        for (item in activeEntries) {
            if (item.value.length <= raw.length) continue
            if (testPrefix && key(item.value).startsWith(q)) {
                list.add(PersonalMatch(item, suffix = false))
            } else if (
                testSuffix &&
                (item.kind == PersonalKind.PHONE ||
                    item.kind == PersonalKind.QQ ||
                    (item.kind == PersonalKind.CUSTOM && item.allowSuffix)) &&
                item.value.endsWith(q)
            ) {
                list.add(PersonalMatch(item, suffix = true))
            }
        }
        return list.sortedWith { a, b ->
            val aPref = preferredId != null && a.entry.id.equals(preferredId, ignoreCase = true)
            val bPref = preferredId != null && b.entry.id.equals(preferredId, ignoreCase = true)
            if (aPref != bPref) return@sortedWith if (aPref) -1 else 1
            if (a.suffix != b.suffix) return@sortedWith if (!a.suffix) -1 else 1
            if (a.entry.lastUsedMs != b.entry.lastUsedMs) {
                return@sortedWith b.entry.lastUsedMs.compareTo(a.entry.lastUsedMs)
            }
            b.entry.uses.compareTo(a.entry.uses)
        }
    }

    fun canContinue(raw: String): Boolean {
        if (!active || !options.prefix || raw.isEmpty()) return false
        val q = key(raw)
        return activeEntries.any { key(it.value).startsWith(q) }
    }

    fun selected(match: PersonalMatch, raw: String, nowMs: Long = System.currentTimeMillis()): PersonalBook {
        val idx = entries.indexOfFirst { !it.deleted && it.id.equals(match.entry.id, ignoreCase = true) }
        if (idx < 0) return this
        val nextEntries = entries.toMutableList()
        val cur = nextEntries[idx]
        nextEntries[idx] = cur.copy(uses = cur.uses + 1, lastUsedMs = nowMs)
        val nextPrefs = preferences.toMutableMap()
        nextPrefs[key(raw)] = cur.id
        return copy(entries = nextEntries, preferences = nextPrefs)
    }

    fun toJson(): String {
        val root = JSONObject()
        val arr = JSONArray()
        for (e in entries) {
            arr.put(JSONObject().apply {
                put("id", e.id.uppercase())
                put("kind", e.kind.id)
                put("value", e.value)
                put("note", e.note)
                put("allowSuffix", e.allowSuffix)
                put("uses", e.uses)
                put("lastUsedMs", e.lastUsedMs)
                put("updatedAtMs", e.updatedAtMs)
                put("deleted", e.deleted)
            })
        }
        root.put("entries", arr)
        root.put("options", JSONObject().apply {
            put("enabled", options.enabled)
            put("prefix", options.prefix)
            put("suffix", options.suffix)
            put("ignoreCase", options.ignoreCase)
            put("mask", options.mask)
            put("minimum", options.minimum)
            put("tailLength", options.tailLength)
        })
        root.put("optionsUpdatedAtMs", optionsUpdatedAtMs)
        val prefObj = JSONObject()
        for ((k, v) in preferences) prefObj.put(k, v)
        root.put("preferences", prefObj)
        return root.toString()
    }

    companion object {
        fun isAsciiDigit(c: Char): Boolean = c in '0'..'9'

        fun isAsciiAlphaNum(c: Char): Boolean =
            c in '0'..'9' || c in 'a'..'z' || c in 'A'..'Z'

        fun isTokenChar(c: Char): Boolean =
            isAsciiAlphaNum(c) || c == '.' || c == '_' || c == '-' || c == '+' || c == '@'

        fun detect(raw: String): PersonalKind {
            val value = raw.trim()
            if (value.contains('@')) return PersonalKind.EMAIL
            if (value.isNotEmpty() && value.all(::isAsciiDigit)) {
                if (value.length == 11 && value.startsWith('1')) return PersonalKind.PHONE
                if (value.length in 5..12) return PersonalKind.QQ
            }
            return PersonalKind.CUSTOM
        }

        fun fromJson(json: String): PersonalBook {
            val root = JSONObject(json)
            val entriesArr = root.optJSONArray("entries") ?: JSONArray()
            val list = ArrayList<PersonalEntry>(entriesArr.length())
            for (i in 0 until entriesArr.length()) {
                val obj = entriesArr.optJSONObject(i) ?: continue
                val value = obj.optString("value", "")
                if (value.isEmpty()) continue
                list.add(
                    PersonalEntry(
                        id = obj.optString("id", "").ifEmpty { UUID.randomUUID().toString() }.uppercase(),
                        kind = PersonalKind.fromId(obj.optString("kind", "")),
                        value = value,
                        note = obj.optString("note", ""),
                        allowSuffix = obj.optBoolean("allowSuffix", false),
                        uses = obj.optInt("uses", 0),
                        lastUsedMs = obj.optLong("lastUsedMs", 0L),
                        updatedAtMs = obj.optLong("updatedAtMs", 0L),
                        deleted = obj.optBoolean("deleted", false)
                    )
                )
            }
            val optObj = root.optJSONObject("options")
            val options = if (optObj != null) {
                PersonalOptions(
                    enabled = optObj.optBoolean("enabled", true),
                    prefix = optObj.optBoolean("prefix", true),
                    suffix = optObj.optBoolean("suffix", true),
                    ignoreCase = optObj.optBoolean("ignoreCase", true),
                    mask = optObj.optBoolean("mask", false),
                    minimum = optObj.optInt("minimum", 3).coerceIn(2, 8),
                    tailLength = optObj.optInt("tailLength", 4).coerceIn(2, 8)
                )
            } else {
                PersonalOptions()
            }
            val optionsUpdatedAtMs = root.optLong("optionsUpdatedAtMs", 0L)
            val prefObj = root.optJSONObject("preferences")
            val prefs = LinkedHashMap<String, String>()
            if (prefObj != null) {
                val keys = prefObj.keys()
                while (keys.hasNext()) {
                    val k = keys.next()
                    val v = prefObj.optString(k, "")
                    if (v.isNotEmpty()) prefs[k] = v
                }
            }
            return PersonalBook(
                entries = list,
                options = options,
                optionsUpdatedAtMs = optionsUpdatedAtMs,
                preferences = prefs
            )
        }
    }
}

/**
 * 进程内线程安全单例：MainActivity 与 HengImeService 共用，统一保存至
 * `filesDir/rime-user/.heng/personal.json`（与 Rust `core/src/sync.rs` 共用路径以支持跨设备同步）。
 * 首次升级自动从旧路径 `filesDir/personal_info/items.json` 无损迁移，并在文件 mtime 变化时自动热重载。
 */
object PersonalInfoStore {
    private val lock = Any()
    @Volatile
    private var loaded = false
    @Volatile
    private var cached = PersonalBook()
    @Volatile
    private var loadedMtime: Long = -1L
    @Volatile
    private var lastStatMs: Long = 0L

    private fun legacyFile(context: Context): File =
        File(File(context.applicationContext.filesDir, "personal_info"), "items.json")

    internal fun storageFile(context: Context): File {
        val dir = File(File(context.applicationContext.filesDir, "rime-user"), ".heng")
        if (!dir.exists()) dir.mkdirs()
        return File(dir, "personal.json")
    }

    fun migrateLegacyIfNeeded(context: Context) {
        synchronized(lock) {
            val canonical = storageFile(context)
            if (!canonical.isFile) {
                val legacy = legacyFile(context)
                if (legacy.isFile) {
                    runCatching { writeAtomic(canonical, legacy.readText()) }
                }
            }
        }
    }

    fun get(context: Context, forceCheck: Boolean = false): PersonalBook {
        val now = System.currentTimeMillis()
        if (loaded && !forceCheck && now - lastStatMs < 1000L) return cached
        return synchronized(lock) {
            val f = storageFile(context)
            if (!f.isFile) {
                val legacy = legacyFile(context)
                if (legacy.isFile) {
                    runCatching { writeAtomic(f, legacy.readText()) }
                }
            }
            val mtime = if (f.isFile) f.lastModified() else -1L
            if (forceCheck || !loaded || mtime != loadedMtime) {
                cached = if (f.isFile) {
                    runCatching { PersonalBook.fromJson(f.readText()) }.getOrDefault(PersonalBook())
                } else {
                    PersonalBook()
                }
                loadedMtime = mtime
                loaded = true
            }
            lastStatMs = System.currentTimeMillis()
            cached
        }
    }

    fun isActive(context: Context): Boolean = get(context).active

    fun matches(context: Context, raw: String): List<PersonalMatch> = get(context).matches(raw)

    fun canContinue(context: Context, raw: String): Boolean = get(context).canContinue(raw)

    fun update(context: Context, transform: (PersonalBook) -> PersonalBook): PersonalBook =
        synchronized(lock) {
            val current = get(context, forceCheck = true)
            val next = transform(current)
            val f = storageFile(context)
            writeAtomic(f, next.toJson())
            cached = next
            loadedMtime = f.lastModified()
            lastStatMs = System.currentTimeMillis()
            loaded = true
            next
        }

    fun recordSelected(context: Context, match: PersonalMatch, raw: String) {
        runCatching {
            update(context) { it.selected(match, raw) }
        }
    }

    private fun writeAtomic(file: File, content: String) {
        file.parentFile?.mkdirs()
        val tmp = File(file.parentFile, "${file.name}.tmp")
        tmp.writeText(content)
        if (!tmp.renameTo(file)) {
            file.writeText(content)
            tmp.delete()
        }
    }
}
