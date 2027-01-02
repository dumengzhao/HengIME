package im.heng.ime.engine

/**
 * Direct JNI bridge to libheng_core.so via heng_jni.c.
 */
object HengNative {
    init {
        System.loadLibrary("heng_core")
        System.loadLibrary("heng_jni")
    }

    @JvmStatic external fun nativeCreate(sharedDir: String, userDir: String): Int
    @JvmStatic external fun nativeDestroy()
    @JvmStatic external fun nativeVersion(): String?
    @JvmStatic external fun nativeLastError(): String?

    @JvmStatic external fun nativeStartSession(appId: String): Long
    @JvmStatic external fun nativeEndSession(session: Long)
    @JvmStatic external fun nativeSetSessionOwner(session: Long, appId: String): Int

    @JvmStatic external fun nativeProcessKey(session: Long, keysym: Int, mask: Int): Array<String?>?
    @JvmStatic external fun nativeGetCandidates(session: Long, maxCount: Int): String?
    @JvmStatic external fun nativePinT9Syllable(session: Long, syllable: String): Boolean
    @JvmStatic external fun nativeSelectCandidateGlobal(session: Long, index: Int): String?
    @JvmStatic external fun nativeCommitComposition(session: Long): String?
    @JvmStatic external fun nativeClear(session: Long)

    @JvmStatic external fun nativeGetOption(session: Long, option: String): Int
    @JvmStatic external fun nativeSetOption(session: Long, option: String, value: Boolean): Boolean
    @JvmStatic external fun nativeGetStatus(session: Long): String?

    @JvmStatic external fun nativeGetSchemas(): String?
    @JvmStatic external fun nativeSelectSchema(session: Long, schemaId: String): Boolean

    @JvmStatic external fun nativeGetFeature(key: String): Boolean
    @JvmStatic external fun nativeSetFeature(key: String, value: Boolean): Boolean

    @JvmStatic external fun nativeSyncConfigure(serverUrl: String, username: String, password: String): Boolean
    @JvmStatic external fun nativeSyncSetEnabled(enabled: Boolean): Boolean
    @JvmStatic external fun nativeSyncNow(): Boolean
    @JvmStatic external fun nativeSyncConfig(): String?
    @JvmStatic external fun nativeSyncStatus(): String?

    @JvmStatic external fun nativeRedeploy(): Boolean
    @JvmStatic external fun nativeFlushUserData(): Boolean

    @JvmStatic external fun nativeClipboardSetConfig(enabled: Boolean, passphrase: String?): Boolean
    @JvmStatic external fun nativeClipboardConfig(): String?
    @JvmStatic external fun nativeClipboardPush(text: String): Boolean
    @JvmStatic external fun nativeWatchClipboard(enabled: Boolean)
    @JvmStatic external fun nativeTakeClipboardChange(): Boolean
    @JvmStatic external fun nativeClipboardList(limit: Int): String?
    @JvmStatic external fun nativeClipboardPin(id: Long, pinned: Boolean): Boolean
    @JvmStatic external fun nativeClipboardDelete(id: Long): Boolean
    @JvmStatic external fun nativeClipboardClear(): Boolean
}
