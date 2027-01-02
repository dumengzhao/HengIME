/*
 * heng_jni.c — Zero-C++ pure C JNI bridge to libheng_core.so (heng.h C ABI).
 *
 * Uses UTF-16 NewString / GetStringChars helpers so 4-byte UTF-8 emojis and
 * CJK Extension B-G characters never trigger ART CheckJNI Modified-UTF-8 faults.
 */
#include <jni.h>
#include <stdint.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include "heng.h"

/* Decode standard UTF-8 to Java UTF-16 jstring safely (handles surrogate pairs). */
static jstring utf8_to_jstring(JNIEnv *env, const char *s) {
    if (s == NULL) {
        return NULL;
    }
    size_t len = strlen(s);
    if (len == 0) {
        jchar empty = 0;
        return (*env)->NewString(env, &empty, 0);
    }
    /* Worst case: each UTF-8 byte maps to <= 1 jchar (2 jchars per 4-byte seq). */
    jchar *buf = (jchar *)malloc((len + 1) * sizeof(jchar));
    if (buf == NULL) {
        return NULL;
    }
    jsize out_len = 0;
    const unsigned char *p = (const unsigned char *)s;
    const unsigned char *end = p + len;

    while (p < end) {
        uint32_t cp = 0;
        unsigned char c = *p++;
        if (c < 0x80) {
            cp = c;
        } else if ((c & 0xE0) == 0xC0 && p < end) {
            cp = ((uint32_t)(c & 0x1F) << 6) | (uint32_t)(*p++ & 0x3F);
        } else if ((c & 0xF0) == 0xE0 && p + 1 < end) {
            cp = ((uint32_t)(c & 0x0F) << 12)
               | ((uint32_t)(p[0] & 0x3F) << 6)
               | (uint32_t)(p[1] & 0x3F);
            p += 2;
        } else if ((c & 0xF8) == 0xF0 && p + 2 < end) {
            cp = ((uint32_t)(c & 0x07) << 18)
               | ((uint32_t)(p[0] & 0x3F) << 12)
               | ((uint32_t)(p[1] & 0x3F) << 6)
               | (uint32_t)(p[2] & 0x3F);
            p += 3;
        } else {
            cp = 0xFFFD;
        }

        if (cp <= 0xFFFF) {
            buf[out_len++] = (jchar)cp;
        } else if (cp <= 0x10FFFF) {
            cp -= 0x10000;
            buf[out_len++] = (jchar)(0xD800 + (cp >> 10));
            buf[out_len++] = (jchar)(0xDC00 + (cp & 0x3FF));
        } else {
            buf[out_len++] = (jchar)0xFFFD;
        }
    }

    jstring res = (*env)->NewString(env, buf, out_len);
    free(buf);
    return res;
}

/* Encode Java UTF-16 jstring into a newly malloc'd standard UTF-8 C string. */
static char *jstring_to_utf8(JNIEnv *env, jstring js) {
    if (js == NULL) {
        return NULL;
    }
    jsize len = (*env)->GetStringLength(env, js);
    const jchar *chars = (*env)->GetStringChars(env, js, NULL);
    if (chars == NULL) {
        return NULL;
    }
    char *out = (char *)malloc((size_t)len * 4 + 1);
    if (out == NULL) {
        (*env)->ReleaseStringChars(env, js, chars);
        return NULL;
    }
    size_t pos = 0;
    for (jsize i = 0; i < len; i++) {
        uint32_t cp = chars[i];
        if (cp >= 0xD800 && cp <= 0xDBFF && i + 1 < len) {
            uint32_t lo = chars[i + 1];
            if (lo >= 0xDC00 && lo <= 0xDFFF) {
                cp = 0x10000 + (((cp - 0xD800) << 10) | (lo - 0xDC00));
                i++;
            }
        }
        if (cp < 0x80) {
            out[pos++] = (char)cp;
        } else if (cp < 0x800) {
            out[pos++] = (char)(0xC0 | (cp >> 6));
            out[pos++] = (char)(0x80 | (cp & 0x3F));
        } else if (cp < 0x10000) {
            out[pos++] = (char)(0xE0 | (cp >> 12));
            out[pos++] = (char)(0x80 | ((cp >> 6) & 0x3F));
            out[pos++] = (char)(0x80 | (cp & 0x3F));
        } else {
            out[pos++] = (char)(0xF0 | (cp >> 18));
            out[pos++] = (char)(0x80 | ((cp >> 12) & 0x3F));
            out[pos++] = (char)(0x80 | ((cp >> 6) & 0x3F));
            out[pos++] = (char)(0x80 | (cp & 0x3F));
        }
    }
    out[pos] = '\0';
    (*env)->ReleaseStringChars(env, js, chars);
    return out;
}

/* Minimal JSON string escaper for status payload. */
static void append_json_escaped(char *dst, size_t cap, size_t *pos, const char *src) {
    if (src == NULL) return;
    for (const unsigned char *p = (const unsigned char *)src; *p && *pos + 6 < cap; p++) {
        if (*p == '"' || *p == '\\') {
            dst[(*pos)++] = '\\';
            dst[(*pos)++] = (char)*p;
        } else if (*p == '\n') {
            dst[(*pos)++] = '\\';
            dst[(*pos)++] = 'n';
        } else if (*p >= 0x20) {
            dst[(*pos)++] = (char)*p;
        }
    }
    dst[*pos] = '\0';
}

JNIEXPORT jint JNICALL
Java_im_heng_ime_engine_HengNative_nativeCreate(
    JNIEnv *env, jclass clazz, jstring sharedDir, jstring userDir) {
    (void)clazz;
    char *shared = jstring_to_utf8(env, sharedDir);
    char *user = jstring_to_utf8(env, userDir);
    int rc = heng_create(shared, user);
    free(shared);
    free(user);
    return (jint)rc;
}

JNIEXPORT void JNICALL
Java_im_heng_ime_engine_HengNative_nativeDestroy(JNIEnv *env, jclass clazz) {
    (void)env;
    (void)clazz;
    heng_destroy();
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeVersion(JNIEnv *env, jclass clazz) {
    (void)clazz;
    return utf8_to_jstring(env, heng_version());
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeLastError(JNIEnv *env, jclass clazz) {
    (void)clazz;
    return utf8_to_jstring(env, heng_last_error());
}

JNIEXPORT jlong JNICALL
Java_im_heng_ime_engine_HengNative_nativeStartSession(
    JNIEnv *env, jclass clazz, jstring appId) {
    (void)clazz;
    char *app = jstring_to_utf8(env, appId);
    heng_session_t sid = heng_start_session(app ? app : "android");
    free(app);
    return (jlong)sid;
}

JNIEXPORT void JNICALL
Java_im_heng_ime_engine_HengNative_nativeEndSession(
    JNIEnv *env, jclass clazz, jlong session) {
    (void)env;
    (void)clazz;
    heng_end_session((heng_session_t)session);
}

JNIEXPORT jint JNICALL
Java_im_heng_ime_engine_HengNative_nativeSetSessionOwner(
    JNIEnv *env, jclass clazz, jlong session, jstring appId) {
    (void)clazz;
    char *app = jstring_to_utf8(env, appId);
    int rc = heng_set_session_owner((heng_session_t)session, app ? app : "android");
    free(app);
    return (jint)rc;
}

/*
 * Returns String[2]: [0] = "1"/"0" (handled), [1] = committed text or null.
 */
JNIEXPORT jobjectArray JNICALL
Java_im_heng_ime_engine_HengNative_nativeProcessKey(
    JNIEnv *env, jclass clazz, jlong session, jint keysym, jint mask) {
    (void)clazz;
    char *commit = NULL;
    int handled = heng_process_key_ex((heng_session_t)session, (int)keysym, (int)mask, &commit, NULL);

    jclass strCls = (*env)->FindClass(env, "java/lang/String");
    if (strCls == NULL) {
        if (commit) heng_free_string(commit);
        return NULL;
    }
    jobjectArray arr = (*env)->NewObjectArray(env, 2, strCls, NULL);
    if (arr != NULL) {
        jstring hStr = utf8_to_jstring(env, handled ? "1" : "0");
        (*env)->SetObjectArrayElement(env, arr, 0, hStr);
        if (hStr) (*env)->DeleteLocalRef(env, hStr);

        if (commit != NULL) {
            jstring cStr = utf8_to_jstring(env, commit);
            (*env)->SetObjectArrayElement(env, arr, 1, cStr);
            if (cStr) (*env)->DeleteLocalRef(env, cStr);
        }
    }
    if (commit != NULL) {
        heng_free_string(commit);
    }
    (*env)->DeleteLocalRef(env, strCls);
    return arr;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeGetCandidates(
    JNIEnv *env, jclass clazz, jlong session, jint maxCount) {
    (void)clazz;
    char *json = NULL;
    if (!heng_get_candidates((heng_session_t)session, (int)maxCount, &json) || json == NULL) {
        return NULL;
    }
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativePinT9Syllable(
    JNIEnv *env, jclass clazz, jlong session, jstring syllable) {
    (void)clazz;
    char *syl = jstring_to_utf8(env, syllable);
    int ok = syl ? heng_pin_t9_syllable((heng_session_t)session, syl) : 0;
    free(syl);
    return ok ? JNI_TRUE : JNI_FALSE;
}

/*
 * Returns committed text (possibly empty "" if partial selection still composing),
 * or NULL if selection failed.
 */
JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeSelectCandidateGlobal(
    JNIEnv *env, jclass clazz, jlong session, jint index) {
    (void)clazz;
    char *commit = NULL;
    int ok = heng_select_candidate_global((heng_session_t)session, (int)index, &commit);
    if (!ok) {
        if (commit) heng_free_string(commit);
        return NULL;
    }
    jstring res = utf8_to_jstring(env, commit ? commit : "");
    if (commit) heng_free_string(commit);
    return res;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeCommitComposition(
    JNIEnv *env, jclass clazz, jlong session) {
    (void)clazz;
    if (!heng_commit_composition((heng_session_t)session)) {
        return NULL;
    }
    char *commit = NULL;
    heng_commit_text((heng_session_t)session, &commit);
    jstring res = utf8_to_jstring(env, commit ? commit : "");
    if (commit) heng_free_string(commit);
    return res;
}

JNIEXPORT void JNICALL
Java_im_heng_ime_engine_HengNative_nativeClear(
    JNIEnv *env, jclass clazz, jlong session) {
    (void)env;
    (void)clazz;
    heng_clear((heng_session_t)session);
}

JNIEXPORT jint JNICALL
Java_im_heng_ime_engine_HengNative_nativeGetOption(
    JNIEnv *env, jclass clazz, jlong session, jstring option) {
    (void)clazz;
    char *opt = jstring_to_utf8(env, option);
    int v = opt ? heng_get_option((heng_session_t)session, opt) : -1;
    free(opt);
    return (jint)v;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSetOption(
    JNIEnv *env, jclass clazz, jlong session, jstring option, jboolean value) {
    (void)clazz;
    char *opt = jstring_to_utf8(env, option);
    int ok = opt ? heng_set_option((heng_session_t)session, opt, value ? 1 : 0) : 0;
    free(opt);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeGetStatus(
    JNIEnv *env, jclass clazz, jlong session) {
    (void)clazz;
    HengStatus st;
    memset(&st, 0, sizeof(st));
    st.data_size = (int)sizeof(HengStatus);
    if (!heng_get_status((heng_session_t)session, &st)) {
        return NULL;
    }
    char buf[1024];
    size_t pos = 0;
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, "{\"schema_id\":\"");
    append_json_escaped(buf, sizeof(buf), &pos, st.schema_id);
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, "\",\"schema_name\":\"");
    append_json_escaped(buf, sizeof(buf), &pos, st.schema_name);
    snprintf(
        buf + pos,
        sizeof(buf) - pos,
        "\",\"is_ascii_mode\":%s,\"is_composing\":%s,\"is_full_shape\":%s}",
        st.is_ascii_mode ? "true" : "false",
        st.is_composing ? "true" : "false",
        st.is_full_shape ? "true" : "false"
    );
    heng_free_status(&st);
    return utf8_to_jstring(env, buf);
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeGetSchemas(JNIEnv *env, jclass clazz) {
    (void)clazz;
    char *json = NULL;
    if (!heng_get_schemas(&json) || json == NULL) {
        return NULL;
    }
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSelectSchema(
    JNIEnv *env, jclass clazz, jlong session, jstring schemaId) {
    (void)clazz;
    char *sid = jstring_to_utf8(env, schemaId);
    int ok = sid ? heng_select_schema((heng_session_t)session, sid) : 0;
    free(sid);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeGetFeature(
    JNIEnv *env, jclass clazz, jstring key) {
    (void)clazz;
    char *k = jstring_to_utf8(env, key);
    int v = k ? heng_get_feature(k) : 0;
    free(k);
    return v ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSetFeature(
    JNIEnv *env, jclass clazz, jstring key, jboolean value) {
    (void)clazz;
    char *k = jstring_to_utf8(env, key);
    int ok = k ? heng_set_feature(k, value ? 1 : 0) : 0;
    free(k);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSyncConfigure(
    JNIEnv *env, jclass clazz, jstring serverUrl, jstring username, jstring password) {
    (void)clazz;
    char *url = jstring_to_utf8(env, serverUrl);
    char *user = jstring_to_utf8(env, username);
    char *pass = jstring_to_utf8(env, password);
    int ok = (url && user && pass) ? heng_sync_configure(url, user, pass) : 0;
    free(url);
    free(user);
    free(pass);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSyncSetEnabled(
    JNIEnv *env, jclass clazz, jboolean enabled) {
    (void)env;
    (void)clazz;
    return heng_sync_set_enabled(enabled ? 1 : 0) ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeSyncNow(JNIEnv *env, jclass clazz) {
    (void)env;
    (void)clazz;
    return heng_sync_now() ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeSyncConfig(JNIEnv *env, jclass clazz) {
    (void)clazz;
    char *json = NULL;
    if (!heng_sync_config(&json) || json == NULL) return NULL;
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeSyncStatus(JNIEnv *env, jclass clazz) {
    (void)clazz;
    char *json = NULL;
    if (!heng_sync_status(&json) || json == NULL) return NULL;
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeRedeploy(JNIEnv *env, jclass clazz) {
    (void)env;
    (void)clazz;
    return heng_redeploy() ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeFlushUserData(JNIEnv *env, jclass clazz) {
    (void)env;
    (void)clazz;
    return heng_flush_user_data() ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardSetConfig(
    JNIEnv *env, jclass clazz, jboolean enabled, jstring passphrase) {
    (void)clazz;
    char *pass = jstring_to_utf8(env, passphrase);
    int ok = heng_clipboard_set_config(enabled ? 1 : 0, pass);
    free(pass);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardConfig(JNIEnv *env, jclass clazz) {
    (void)clazz;
    char *json = NULL;
    if (!heng_clipboard_config(&json) || json == NULL) return NULL;
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardPush(
    JNIEnv *env, jclass clazz, jstring text) {
    (void)clazz;
    char *s = jstring_to_utf8(env, text);
    int ok = s ? heng_clipboard_push(s) : 0;
    free(s);
    return ok ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jstring JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardList(
    JNIEnv *env, jclass clazz, jint limit) {
    (void)clazz;
    char *json = NULL;
    if (!heng_clipboard_list((int)limit, &json) || json == NULL) return NULL;
    jstring res = utf8_to_jstring(env, json);
    heng_free_string(json);
    return res;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardPin(
    JNIEnv *env, jclass clazz, jlong id, jboolean pinned) {
    (void)env;
    (void)clazz;
    return heng_clipboard_pin((int64_t)id, pinned ? 1 : 0) ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardDelete(
    JNIEnv *env, jclass clazz, jlong id) {
    (void)env;
    (void)clazz;
    return heng_clipboard_delete((int64_t)id) ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeClipboardClear(JNIEnv *env, jclass clazz) {
    (void)env;
    (void)clazz;
    return heng_clipboard_clear() ? JNI_TRUE : JNI_FALSE;
}

/* Only signal a list change. Never retain clipboard text or a Java service reference
 * on the native long-poll thread. */
static atomic_int clip_changed;

static void notify_cloud_clip(void *ctx, const char *text, const char *device, const char *platform) {
    (void)ctx; (void)text; (void)device; (void)platform;
    atomic_store(&clip_changed, 1);
}

JNIEXPORT void JNICALL
Java_im_heng_ime_engine_HengNative_nativeWatchClipboard(JNIEnv *env, jclass clazz, jboolean enabled) {
    (void)env; (void)clazz;
    heng_set_clipboard_handler(enabled ? notify_cloud_clip : NULL, NULL);
}

JNIEXPORT jboolean JNICALL
Java_im_heng_ime_engine_HengNative_nativeTakeClipboardChange(JNIEnv *env, jclass clazz) {
    (void)env; (void)clazz;
    return atomic_exchange(&clip_changed, 0) ? JNI_TRUE : JNI_FALSE;
}
