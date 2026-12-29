package im.heng.ime.engine

import android.content.Context
import java.io.File
import java.io.FileOutputStream

/**
 * Extracts precompiled mobile assets (rime_ice.hdict + aux dicts/yaml) from APK assets
 * into filesDir/rime-shared once per asset_version.txt stamp.
 */
object HengAssetManager {
    private const val ASSET_ROOT = "rime-shared"
    private const val STAMP_FILE = "asset_version.txt"

    data class EngineDirs(val sharedDir: File, val userDir: File)

    fun ensureExtracted(context: Context): EngineDirs {
        val sharedDir = File(context.filesDir, ASSET_ROOT)
        val userDir = File(context.filesDir, "rime-user")
        userDir.mkdirs()

        val packagedVersion = readAssetText(context, "$ASSET_ROOT/$STAMP_FILE")?.trim() ?: "v1"
        val installedStamp = File(sharedDir, STAMP_FILE)
        val hdictFile = File(sharedDir, "build/rime_ice.hdict")

        if (installedStamp.isFile && hdictFile.isFile) {
            val currentVersion = runCatching { installedStamp.readText().trim() }.getOrNull()
            if (currentVersion == packagedVersion) {
                return EngineDirs(sharedDir, userDir)
            }
        }

        val tmpDir = File(context.filesDir, "${ASSET_ROOT}_staging")
        if (tmpDir.exists()) tmpDir.deleteRecursively()
        tmpDir.mkdirs()

        copyAssetTree(context, ASSET_ROOT, tmpDir)

        if (sharedDir.exists()) sharedDir.deleteRecursively()
        if (!tmpDir.renameTo(sharedDir)) {
            tmpDir.copyRecursively(sharedDir, overwrite = true)
            tmpDir.deleteRecursively()
        }
        return EngineDirs(sharedDir, userDir)
    }

    private fun readAssetText(context: Context, assetPath: String): String? =
        runCatching {
            context.assets.open(assetPath).bufferedReader().use { it.readText() }
        }.getOrNull()

    private fun copyAssetTree(context: Context, assetPath: String, targetDir: File) {
        val entries = context.assets.list(assetPath) ?: return
        if (entries.isEmpty()) {
            targetDir.parentFile?.mkdirs()
            context.assets.open(assetPath).use { input ->
                FileOutputStream(targetDir).use { output ->
                    input.copyTo(output, bufferSize = 64 * 1024)
                }
            }
        } else {
            targetDir.mkdirs()
            for (child in entries) {
                copyAssetTree(context, "$assetPath/$child", File(targetDir, child))
            }
        }
    }
}
