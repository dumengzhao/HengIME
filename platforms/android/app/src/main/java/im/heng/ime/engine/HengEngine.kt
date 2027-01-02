package im.heng.ime.engine

import android.content.Context
import android.os.Build
import android.provider.Settings
import android.system.Os
import java.util.concurrent.CopyOnWriteArraySet

/**
 * Thread-safe process singleton wrapping HengNative (pure Rust heng-engine).
 * Shared cleanly between HengImeService and MainActivity.
 */
object HengEngine {
    private const val PREFS_NAME = "heng_ime_prefs"
    private const val PREF_HAPTIC = "haptic_feedback"
    private const val PREF_LAST_26_SCHEMA = "last_26_schema"
    private const val PREF_TOOLBAR_ITEMS = "toolbar_items_v1"
    private const val PREF_HEIGHT_LEVEL = "keyboard_height_level"
    private const val PREF_RECENT_EMOJIS = "recent_emojis_v1"
    private const val PREF_QUICK_PHRASES = "quick_phrases_v1"
    private const val PHRASE_SEP = "\u001F"

    private val defaultQuickPhrases = listOf(
        "好的，收到！",
        "稍等一下，马上回复你",
        "不好意思，现在不太方便接电话",
        "谢谢，辛苦了！",
        "正在路上，马上到",
        "好的，没问题"
    )

    const val EVENT_SCHEMA = "schema"
    const val EVENT_HAPTIC = "haptic"
    const val EVENT_SYNC = "sync"
    const val EVENT_OPTION_PREFIX = "option:"
    const val EVENT_FEATURE_PREFIX = "feature:"

    private val lock = Any()
    private val schemaListeners = CopyOnWriteArraySet<(String) -> Unit>()
    private val settingsListeners = CopyOnWriteArraySet<(String) -> Unit>()
    @Volatile
    private var latestTraditional: Boolean? = null
    @Volatile
    private var initialized = false
    @Volatile
    private var initError: String? = null

    fun addSchemaChangeListener(listener: (String) -> Unit) {
        schemaListeners.add(listener)
    }

    fun removeSchemaChangeListener(listener: (String) -> Unit) {
        schemaListeners.remove(listener)
    }

    fun addSettingsChangeListener(listener: (String) -> Unit) {
        settingsListeners.add(listener)
    }

    fun removeSettingsChangeListener(listener: (String) -> Unit) {
        settingsListeners.remove(listener)
    }

    internal fun notifySettingChanged(key: String) {
        for (l in settingsListeners) {
            runCatching { l(key) }
        }
    }

    fun ensureInitialized(context: Context): Boolean {
        if (initialized) return true
        synchronized(lock) {
            if (initialized) return true
            return try {
                runCatching {
                    val model = Build.MODEL?.trim().orEmpty()
                    if (model.isNotEmpty()) {
                        Os.setenv("HENG_DEVICE_NAME", model, true)
                    }
                    // API 26+ ANDROID_ID 绑定「设备 + 应用签名」，清数据与卸载重装后保持不变
                    val androidId = Settings.Secure.getString(
                        context.applicationContext.contentResolver,
                        Settings.Secure.ANDROID_ID
                    )?.trim().orEmpty()
                    if (androidId.isNotEmpty()) {
                        Os.setenv("HENG_DEVICE_ID", androidId, true)
                    }
                }
                val dirs = HengAssetManager.ensureExtracted(context.applicationContext)
                // 在 heng_create 拉起云同步前完成旧版 personal_info/items.json 无损迁移
                PersonalInfoStore.migrateLegacyIfNeeded(context.applicationContext)
                val rc = HengNative.nativeCreate(
                    dirs.sharedDir.absolutePath,
                    dirs.userDir.absolutePath
                )
                if (rc == 0) {
                    initialized = true
                    initError = null
                    true
                } else {
                    initError = HengNative.nativeLastError() ?: "heng_create returned $rc"
                    false
                }
            } catch (t: Throwable) {
                initError = t.message ?: t.javaClass.simpleName
                false
            }
        }
    }

    fun lastError(): String? = synchronized(lock) {
        initError ?: runCatching { HengNative.nativeLastError() }.getOrNull()
    }

    fun version(): String = synchronized(lock) {
        if (!initialized) return "not initialized"
        HengNative.nativeVersion() ?: "heng-engine"
    }

    fun startSession(appId: String): Long = synchronized(lock) {
        if (!initialized) return 0L
        HengNative.nativeStartSession(appId)
    }

    fun endSession(session: Long) = synchronized(lock) {
        if (!initialized || session == 0L) return
        HengNative.nativeEndSession(session)
    }

    fun setSessionOwner(session: Long, appId: String) {
        synchronized(lock) {
            if (!initialized || session == 0L) return
            HengNative.nativeSetSessionOwner(session, appId)
        }
    }

    fun processKey(session: Long, keysym: Int, mask: Int = 0): KeyResult = synchronized(lock) {
        if (!initialized || session == 0L) return KeyResult(false, null)
        val arr = HengNative.nativeProcessKey(session, keysym, mask) ?: return KeyResult(false, null)
        val handled = arr.getOrNull(0) == "1"
        val commit = arr.getOrNull(1)?.takeIf { it.isNotEmpty() }
        KeyResult(handled, commit)
    }

    fun getCandidates(session: Long, maxCount: Int = 60): CandidateState = synchronized(lock) {
        if (!initialized || session == 0L) return CandidateState()
        HengJsonParser.parseCandidateState(HengNative.nativeGetCandidates(session, maxCount))
    }

    fun pinT9Syllable(session: Long, syllable: String): Boolean = synchronized(lock) {
        if (!initialized || session == 0L) return false
        HengNative.nativePinT9Syllable(session, syllable)
    }

    fun selectCandidateGlobal(session: Long, index: Int): String? = synchronized(lock) {
        if (!initialized || session == 0L) return null
        HengNative.nativeSelectCandidateGlobal(session, index)
    }

    fun commitComposition(session: Long): String? = synchronized(lock) {
        if (!initialized || session == 0L) return null
        HengNative.nativeCommitComposition(session)?.takeIf { it.isNotEmpty() }
    }

    fun clear(session: Long) = synchronized(lock) {
        if (!initialized || session == 0L) return
        HengNative.nativeClear(session)
    }

    fun getOption(session: Long, option: String): Boolean = synchronized(lock) {
        if (!initialized || session == 0L) return false
        HengNative.nativeGetOption(session, option) > 0
    }

    fun setOption(session: Long, option: String, value: Boolean): Boolean {
        val ok = synchronized(lock) {
            if (!initialized || session == 0L) return false
            HengNative.nativeSetOption(session, option, value)
        }
        if (ok && option == HengOptions.TRADITIONALIZATION) {
            latestTraditional = value
            notifySettingChanged(EVENT_OPTION_PREFIX + option)
        }
        return ok
    }

    /**
     * Reads the latest cross-session value of an option (syncing [session] if another
     * component such as IME or Settings updated it on a different session).
     */
    fun syncAndGetOption(session: Long, option: String): Boolean {
        if (option == HengOptions.TRADITIONALIZATION) {
            val cached = latestTraditional
            if (cached != null) {
                synchronized(lock) {
                    if (initialized && session != 0L) {
                        val current = HengNative.nativeGetOption(session, option) > 0
                        if (current != cached) {
                            HengNative.nativeSetOption(session, option, cached)
                        }
                    }
                }
                return cached
            }
        }
        return getOption(session, option)
    }

    fun getStatus(session: Long): EngineStatus = synchronized(lock) {
        if (!initialized || session == 0L) return EngineStatus()
        HengJsonParser.parseStatus(HengNative.nativeGetStatus(session))
    }

    fun getSchemas(): List<SchemaItem> = synchronized(lock) {
        if (!initialized) return HengJsonParser.defaultSchemas()
        HengJsonParser.parseSchemas(HengNative.nativeGetSchemas())
    }

    fun selectSchema(session: Long, schemaId: String): Boolean {
        val ok = synchronized(lock) {
            if (!initialized) return false
            HengNative.nativeSelectSchema(session, schemaId)
        }
        if (ok) {
            for (l in schemaListeners) {
                runCatching { l(schemaId) }
            }
            notifySettingChanged(EVENT_SCHEMA)
        }
        return ok
    }

    fun getFeature(key: String): Boolean = synchronized(lock) {
        if (!initialized) return key != HengFeatures.TYPO_CORRECTION && key != HengFeatures.FUZZY_F_H
        HengNative.nativeGetFeature(key)
    }

    fun setFeature(key: String, value: Boolean): Boolean {
        val ok = synchronized(lock) {
            if (!initialized) return false
            HengNative.nativeSetFeature(key, value)
        }
        if (ok) {
            notifySettingChanged(EVENT_FEATURE_PREFIX + key)
        }
        return ok
    }

    fun syncConfigure(serverUrl: String, username: String, password: String): Boolean {
        val ok = synchronized(lock) {
            if (!initialized) return false
            HengNative.nativeSyncConfigure(serverUrl, username, password)
        }
        if (ok) notifySettingChanged(EVENT_SYNC)
        return ok
    }

    fun syncSetEnabled(enabled: Boolean): Boolean {
        val ok = synchronized(lock) {
            if (!initialized) return false
            HengNative.nativeSyncSetEnabled(enabled)
        }
        if (ok) notifySettingChanged(EVENT_SYNC)
        return ok
    }

    fun syncNow(): Boolean {
        val ok = synchronized(lock) {
            if (!initialized) return false
            HengNative.nativeSyncNow()
        }
        if (ok) notifySettingChanged(EVENT_SYNC)
        return ok
    }

    fun syncConfig(): SyncConfig = synchronized(lock) {
        if (!initialized) return SyncConfig()
        HengJsonParser.parseSyncConfig(HengNative.nativeSyncConfig())
    }

    fun syncStatus(): SyncStatus = synchronized(lock) {
        if (!initialized) return SyncStatus()
        HengJsonParser.parseSyncStatus(HengNative.nativeSyncStatus())
    }

    fun redeploy(): Boolean = synchronized(lock) {
        if (!initialized) return false
        HengNative.nativeRedeploy()
    }

    fun flushUserData(): Boolean = synchronized(lock) {
        if (!initialized) return false
        HengNative.nativeFlushUserData()
    }

    // Clipboard sync methods perform network IO and rely on Rust-side locking,
    // so they intentionally avoid holding HengEngine.lock to never block typing.
    fun clipboardSetConfig(enabled: Boolean, passphrase: String?): Boolean {
        if (!initialized) return false
        val ok = HengNative.nativeClipboardSetConfig(enabled, passphrase)
        if (ok) notifySettingChanged(EVENT_SYNC)
        return ok
    }

    fun clipboardConfig(): ClipboardConfig {
        if (!initialized) return ClipboardConfig()
        return HengJsonParser.parseClipboardConfig(HengNative.nativeClipboardConfig())
    }

    fun clipboardPush(text: String): Boolean {
        if (!initialized || text.isEmpty()) return false
        return HengNative.nativeClipboardPush(text)
    }

    fun watchClipboard(enabled: Boolean) {
        if (initialized) HengNative.nativeWatchClipboard(enabled)
    }

    fun takeClipboardChange(): Boolean = initialized && HengNative.nativeTakeClipboardChange()

    fun clipboardList(limit: Int = 30): List<CloudClipboardItem>? {
        if (!initialized) return null
        return HengJsonParser.parseClipboardList(HengNative.nativeClipboardList(limit) ?: return null)
    }

    fun clipboardPin(id: Long, pinned: Boolean): Boolean {
        if (!initialized) return false
        return HengNative.nativeClipboardPin(id, pinned)
    }

    fun clipboardDelete(id: Long): Boolean {
        if (!initialized) return false
        return HengNative.nativeClipboardDelete(id)
    }

    fun clipboardClear(): Boolean {
        if (!initialized) return false
        return HengNative.nativeClipboardClear()
    }

    fun hapticLevel(context: Context): Int =
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getInt("haptic_level", 3)
            .coerceIn(1, 5)

    fun setHapticLevel(context: Context, level: Int) {
        val clamped = level.coerceIn(1, 5)
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putInt("haptic_level", clamped)
            .apply()
        notifySettingChanged(EVENT_HAPTIC)
    }

    fun isHapticEnabled(context: Context): Boolean =
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getBoolean(PREF_HAPTIC, true)

    fun setHapticEnabled(context: Context, enabled: Boolean) {
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(PREF_HAPTIC, enabled)
            .apply()
        notifySettingChanged(EVENT_HAPTIC)
    }

    fun getLast26KeySchema(context: Context): String =
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(PREF_LAST_26_SCHEMA, "rime_ice") ?: "rime_ice"

    fun setLast26KeySchema(context: Context, schemaId: String) {
        if (schemaId == "t9") return
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(PREF_LAST_26_SCHEMA, schemaId)
            .apply()
    }

    fun getToolbarItems(context: Context): List<String> {
        val raw = context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(PREF_TOOLBAR_ITEMS, null)
        if (raw == null) return listOf("layout", "trad", "emoji", "hide")
        return raw.split(",").map { it.trim() }.filter { it.isNotEmpty() }.take(4)
    }

    fun setToolbarItems(context: Context, items: List<String>) {
        val clean = items.distinct().take(4).joinToString(",")
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(PREF_TOOLBAR_ITEMS, clean)
            .apply()
    }

    /** 0 = 紧凑 (234dp), 1 = 标准 (260dp), 2 = 宽大 (286dp) */
    fun getKeyboardHeightLevel(context: Context): Int =
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getInt(PREF_HEIGHT_LEVEL, 1)
            .coerceIn(0, 2)

    fun setKeyboardHeightLevel(context: Context, level: Int) {
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putInt(PREF_HEIGHT_LEVEL, level.coerceIn(0, 2))
            .apply()
    }

    fun getRecentEmojis(context: Context): List<String> {
        val raw = context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(PREF_RECENT_EMOJIS, null)
        if (raw.isNullOrEmpty()) return emptyList()
        return raw.split(PHRASE_SEP).filter { it.isNotEmpty() }
    }

    fun recordRecentEmoji(context: Context, emoji: String) {
        if (emoji.isEmpty()) return
        val cur = getRecentEmojis(context).toMutableList()
        cur.remove(emoji)
        cur.add(0, emoji)
        val trimmed = cur.take(32)
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(PREF_RECENT_EMOJIS, trimmed.joinToString(PHRASE_SEP))
            .apply()
    }

    fun clearRecentEmojis(context: Context) {
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .remove(PREF_RECENT_EMOJIS)
            .apply()
    }

    fun getQuickPhrases(context: Context): List<String> {
        val raw = context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(PREF_QUICK_PHRASES, null)
        if (raw == null) return defaultQuickPhrases
        if (raw.isEmpty()) return emptyList()
        return raw.split(PHRASE_SEP).filter { it.isNotEmpty() }
    }

    fun addQuickPhrase(context: Context, phrase: String): List<String> {
        val trimmed = phrase.trim()
        val cur = getQuickPhrases(context).toMutableList()
        if (trimmed.isNotEmpty()) {
            cur.remove(trimmed)
            cur.add(0, trimmed)
            val saved = cur.take(20)
            context.applicationContext
                .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(PREF_QUICK_PHRASES, saved.joinToString(PHRASE_SEP))
                .apply()
            return saved
        }
        return cur
    }

    fun removeQuickPhrase(context: Context, phrase: String): List<String> {
        val cur = getQuickPhrases(context).toMutableList()
        cur.remove(phrase)
        context.applicationContext
            .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(PREF_QUICK_PHRASES, cur.joinToString(PHRASE_SEP))
            .apply()
        return cur
    }
}
