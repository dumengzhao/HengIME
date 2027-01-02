package im.heng.ime

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class GitHubUpdateTest {
    private fun release(tag: String) = JSONObject().put("tag_name", tag).put("assets", JSONArray().put(
        JSONObject().put("name", "HengIME-$tag-arm64-v8a.apk").put("state", "uploaded")
            .put("size", 1234).put("digest", "sha256:" + "a".repeat(64))))

    @Test fun choosesHighestAndroidVersion() {
        val result = GitHubUpdate.latest(JSONArray()
            .put(release("server-v9.0.0")).put(release("android-v0.10.0"))
            .put(release("android-v0.9.8")).put(release("android-v2.0.0").put("draft", true))
            .put(release("android-v1.0.0").put("prerelease", true)))!!
        assertEquals(10000L, result.code)
        assertEquals("https://github.com/dumengzhao/HengIME/releases/download/android-v0.10.0/HengIME-android-v0.10.0-arm64-v8a.apk", result.url)
    }

    @Test fun rejectsUnverifiedOrMismatchedArtifacts() {
        for ((key, invalid) in listOf("digest" to "", "name" to "other.apk", "state" to "open", "size" to 0)) {
            val item = release("android-v1.0.0")
            item.getJSONArray("assets").getJSONObject(0).put(key, invalid)
            assertNull(GitHubUpdate.latest(JSONArray().put(item)))
        }
        assertNull(GitHubUpdate.latest(JSONArray().put(release("android-v1.0.0-beta"))))
    }
}
