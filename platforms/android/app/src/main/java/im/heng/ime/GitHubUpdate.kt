package im.heng.ime

import android.content.Context
import android.content.pm.PackageManager
import androidx.core.content.pm.PackageInfoCompat
import org.json.JSONArray
import java.io.File
import java.io.IOException
import java.net.URL
import java.security.MessageDigest
import javax.net.ssl.HttpsURLConnection

internal data class AndroidRelease(
    val version: String, val code: Long, val size: Long, val digest: String, val notes: String
) {
    val page get() = "${GitHubUpdate.REPO}/releases/tag/android-v$version"
    val url get() = "${GitHubUpdate.REPO}/releases/download/android-v$version/HengIME-android-v$version-arm64-v8a.apk"
}

internal object GitHubUpdate {
    const val REPO = "https://github.com/dumengzhao/HengIME"
    private const val API = "https://api.github.com/repos/dumengzhao/HengIME/releases"
    private val tag = Regex("""android-v(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})""")
    private val sha = Regex("sha256:[0-9a-f]{64}")

    fun latest(releases: JSONArray): AndroidRelease? {
        var best: AndroidRelease? = null
        for (i in 0 until releases.length()) {
            val row = releases.optJSONObject(i) ?: continue
            if (row.optBoolean("draft") || row.optBoolean("prerelease")) continue
            val name = row.optString("tag_name")
            val match = tag.matchEntire(name) ?: continue
            val (a, b, c) = match.destructured
            val code = a.toLong() * 1_000_000 + b.toLong() * 1000 + c.toLong()
            if (code <= (best?.code ?: 1)) continue
            val assets = row.optJSONArray("assets") ?: continue
            for (j in 0 until assets.length()) {
                val file = assets.optJSONObject(j) ?: continue
                if (file.optString("name") != "HengIME-$name-arm64-v8a.apk" ||
                    file.optString("state") != "uploaded") continue
                val digest = file.optString("digest")
                val bytes = file.optLong("size")
                if (!sha.matches(digest) || bytes !in 1L..300_000_000L) continue
                best = AndroidRelease(name.removePrefix("android-v"), code, bytes, digest.substringAfter(':'),
                    row.optString("body").take(900))
            }
        }
        return best
    }

    private fun <T> request(address: String, block: (HttpsURLConnection) -> T): T {
        val connection = URL(address).openConnection() as HttpsURLConnection
        try {
            connection.connectTimeout = 12_000
            connection.readTimeout = 30_000
            connection.setRequestProperty("User-Agent", "HengIME-Android")
            if (connection.responseCode != 200) throw IOException("GitHub 请求失败（HTTP ${connection.responseCode}）")
            return block(connection)
        } finally {
            connection.disconnect()
        }
    }

    fun check(): AndroidRelease? {
        // Other platforms share this repository. Skip pages containing only their releases.
        for (page in 1..10) {
            val rows = request("$API?per_page=30&page=$page") {
                it.inputStream.bufferedReader().use { reader -> JSONArray(reader.readText()) }
            }
            latest(rows)?.let { return it }
            if (rows.length() < 30) break
        }
        return null
    }

    @Suppress("DEPRECATION")
    fun download(context: Context, release: AndroidRelease, progress: (Int) -> Unit): File {
        val dir = File(context.cacheDir, "updates").also { it.mkdirs() }
        val temp = File.createTempFile("download", ".apk", dir)
        try {
            val hash = MessageDigest.getInstance("SHA-256")
            var count = 0L
            var last = -1
            request(release.url) { connection ->
                connection.inputStream.use { input ->
                    temp.outputStream().use { output ->
                        val buffer = ByteArray(64 * 1024)
                        while (true) {
                            if (Thread.currentThread().isInterrupted) throw InterruptedException()
                            val n = input.read(buffer)
                            if (n < 0) break
                            count += n
                            check(count <= release.size) { "安装包大小异常" }
                            hash.update(buffer, 0, n)
                            output.write(buffer, 0, n)
                            val percent = (count * 100 / release.size).toInt()
                            if (percent != last) { progress(percent); last = percent }
                        }
                    }
                }
            }
            check(count == release.size && hash.digest().joinToString("") { "%02x".format(it) } == release.digest) {
                "安装包校验失败，请重新下载"
            }
            val pm = context.packageManager
            val installed = pm.getPackageInfo(context.packageName, PackageManager.GET_SIGNATURES)
            val apk = pm.getPackageArchiveInfo(temp.path, PackageManager.GET_SIGNATURES)
            check(apk != null && apk.packageName == context.packageName &&
                PackageInfoCompat.getLongVersionCode(apk) == release.code &&
                release.code > PackageInfoCompat.getLongVersionCode(installed)) { "包名或版本不匹配，已取消安装" }
            val signers = installed.signatures
            check(!signers.isNullOrEmpty() && signers.contentEquals(apk.signatures)) { "签名不匹配，已取消安装" }
            val target = File(dir, "HengIME-${release.code}.apk")
            check(temp.renameTo(target)) { "无法保存安装包" }
            return target
        } finally {
            temp.delete()
        }
    }
}
