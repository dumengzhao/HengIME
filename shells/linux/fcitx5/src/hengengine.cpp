// heng-fcitx5 —— HengIME 的 fcitx5 外壳（M-P1 自绘候选窗版）。
//
// 职责（docs/ROUTE-P.md §2）：按键/事件转发 + 会话生命周期挂钩 + 取 UI 提交。
// 候选窗由 core 内部自绘（heng_ui_sync，Slint + override-redirect），外壳不再
// 使用 classicui 候选列表；组合串（preedit）仍走 fcitx5 原生内联显示。
//
// 会话模型：每个 InputContext 一个 heng 会话。
// 热路径：keyEvent → heng_process_key_ex 单调用取回 commit + context（v5 ABI）。

#include <fcitx/action.h>
#include <fcitx/addonfactory.h>
#include <fcitx/event.h>
#include <fcitx/inputcontext.h>
#include <fcitx/inputcontextmanager.h>
#include <fcitx/inputmethodengine.h>
#include <fcitx/inputmethodentry.h>
#include <fcitx/inputpanel.h>
#include <fcitx/instance.h>
#include <fcitx/statusarea.h>
#include <fcitx/text.h>
#include <fcitx/userinterfacemanager.h>
#include <fcitx-utils/event.h>
#include <fcitx-utils/key.h>

#include <cctype>
#include <dlfcn.h>
#include <fcntl.h>
#include <gio/gio.h>
#include <linux/uinput.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cctype>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <fstream>
#include <iterator>
#include <string>
#include <vector>
#include <filesystem>
#include <functional>
#include <thread>
#include <unordered_map>
#include <utility>

extern char **environ;

extern "C" {
#include "heng.h"
}

namespace fcitx {

namespace {

// fcitx5 KeyState -> X modifier mask（librime 沿用 X 修饰键位）：
// Shift=1<<0 Lock(CapsLock)=1<<1 Control=1<<2 Alt(Mod1)=1<<3 Super(Mod4)=1<<6
//
// 注意：归一化后的 key().states() 不含 CapsLock（实测 X11 / GTK IM 都是 0），
// 大写锁定位只能从 rawKey() 取。core 据此把字母按大写直出，不再交给 pinyin
// 组字，否则大写模式下仍会弹候选窗。
int maskFromStates(const KeyEvent &event) {
    KeyStates states = event.key().states();
    int mask = 0;
    if (states.test(KeyState::Shift)) mask |= 1 << 0;
    if (states.test(KeyState::Ctrl)) mask |= 1 << 2;
    if (states.test(KeyState::Alt)) mask |= 1 << 3;
    if (states.test(KeyState::Super)) mask |= 1 << 6;
    if (event.rawKey().states().test(KeyState::CapsLock)) mask |= 1 << 1;
    return mask;
}

Text preeditText(const HengContext &ctx) {
    Text text(ctx.preedit ? ctx.preedit : "");
    if (ctx.preedit) {
        text.setCursor(ctx.cursor_pos);
    }
    return text;
}

// ===== uinput 虚拟键盘：Linux 版的 SendInput =====
//
// Wayland 原生客户端（Chrome/Electron 等）收不到 IM 的 forwardKey：
// 输入法只能提交文本/删除周边文本，不能注入按键。这里直接写 /dev/uinput，
// 让内核把按键当成真实键盘事件投给当前焦点窗口 —— 方向键、F 区、回车
// 都能到应用，等价于 Windows 的 SendInput。
// 需要 /dev/uinput 可写（udev 放行一次即可），不可用时调用方回退旧路径。
class UinputKeyboard {
public:
    bool ready() {
        if (fd_ >= 0) {
            return true;
        }
        if (tried_) {
            return false;
        }
        tried_ = true;
        int fd = ::open("/dev/uinput", O_WRONLY | O_NONBLOCK);
        if (fd < 0) {
            std::fprintf(stderr, "[heng] uinput 不可用: %s\n", std::strerror(errno));
            return false;
        }
        ::ioctl(fd, UI_SET_EVBIT, EV_KEY);
        ::ioctl(fd, UI_SET_EVBIT, EV_SYN);
        for (int k = 0; k <= KEY_MAX; ++k) {
            ::ioctl(fd, UI_SET_KEYBIT, k);
        }
        struct uinput_setup setup {};
        setup.id.bustype = BUS_USB;
        setup.id.vendor = 0x1209;
        setup.id.product = 0x0001;
        setup.id.version = 1;
        std::strncpy(setup.name, "HengIME Virtual Keyboard",
                     UINPUT_MAX_NAME_SIZE - 1);
        if (::ioctl(fd, UI_DEV_SETUP, &setup) < 0 ||
            ::ioctl(fd, UI_DEV_CREATE) < 0) {
            std::fprintf(stderr, "[heng] uinput 建设备失败: %s\n", std::strerror(errno));
            ::close(fd);
            return false;
        }
        fd_ = fd;
        std::fprintf(stderr, "[heng] uinput 就绪\n");
        return true;
    }

    // 返回 true = 已经以真实按键发出（调用方不要再走 IM 键路径）
    bool send(int keysym, int mask) {
        struct KeyOut out {};
        if (!map(keysym, out)) {
            return false;
        }
        int mods[4];
        int n = 0;
        if (mask & (1 << 2)) mods[n++] = KEY_LEFTCTRL;
        if (mask & (1 << 3)) mods[n++] = KEY_LEFTALT;
        if (mask & (1 << 6)) mods[n++] = KEY_LEFTMETA;
        if (out.shift) mods[n++] = KEY_LEFTSHIFT;
        for (int i = 0; i < n; ++i) emit(EV_KEY, mods[i], 1);
        sync();
        emit(EV_KEY, out.code, 1);
        sync();
        emit(EV_KEY, out.code, 0);
        sync();
        for (int i = n - 1; i >= 0; --i) emit(EV_KEY, mods[i], 0);
        sync();
        return true;
    }

private:
    struct KeyOut {
        int code = 0;
        bool shift = false;
    };

    void emit(int type, int code, int value) {
        struct input_event ev {};
        ev.type = static_cast<uint16_t>(type);
        ev.code = static_cast<uint16_t>(code);
        ev.value = value;
        if (::write(fd_, &ev, sizeof ev) != static_cast<ssize_t>(sizeof ev)) {
            // 写失败多半是设备被移除；下次 ready() 会重新打开
            ::close(fd_);
            fd_ = -1;
            tried_ = false;
        }
    }
    void sync() { emit(EV_SYN, SYN_REPORT, 0); }

    static int letterCode(int idx) {
        static const int codes[26] = {
            KEY_A, KEY_B, KEY_C, KEY_D, KEY_E, KEY_F, KEY_G, KEY_H, KEY_I, KEY_J,
            KEY_K, KEY_L, KEY_M, KEY_N, KEY_O, KEY_P, KEY_Q, KEY_R, KEY_S, KEY_T,
            KEY_U, KEY_V, KEY_W, KEY_X, KEY_Y, KEY_Z};
        return codes[idx];
    }

    static bool map(int ks, KeyOut &out) {
        // 字母键码不是按字母顺序连续的（QWERTY：KEY_A/S/D/F...），必须查表
        if (ks >= 'a' && ks <= 'z') {
            out = {letterCode(ks - 'a'), false};
            return true;
        }
        if (ks >= 'A' && ks <= 'Z') {
            out = {letterCode(ks - 'A'), true};
            return true;
        }
        if (ks >= '0' && ks <= '9') {
            out = {ks == '0' ? KEY_0 : KEY_1 + (ks - '1'), false};
            return true;
        }
        switch (ks) {
            case '!': out = {KEY_1, true}; return true;
            case '@': out = {KEY_2, true}; return true;
            case '#': out = {KEY_3, true}; return true;
            case '$': out = {KEY_4, true}; return true;
            case '%': out = {KEY_5, true}; return true;
            case '^': out = {KEY_6, true}; return true;
            case '&': out = {KEY_7, true}; return true;
            case '*': out = {KEY_8, true}; return true;
            case '(': out = {KEY_9, true}; return true;
            case ')': out = {KEY_0, true}; return true;
            case ' ': out = {KEY_SPACE, false}; return true;
            case '\t': out = {KEY_TAB, false}; return true;
            case '\n': out = {KEY_ENTER, false}; return true;
            case '`': out = {KEY_GRAVE, false}; return true;
            case '~': out = {KEY_GRAVE, true}; return true;
            case '-': out = {KEY_MINUS, false}; return true;
            case '_': out = {KEY_MINUS, true}; return true;
            case '=': out = {KEY_EQUAL, false}; return true;
            case '+': out = {KEY_EQUAL, true}; return true;
            case '[': out = {KEY_LEFTBRACE, false}; return true;
            case '{': out = {KEY_LEFTBRACE, true}; return true;
            case ']': out = {KEY_RIGHTBRACE, false}; return true;
            case '}': out = {KEY_RIGHTBRACE, true}; return true;
            case '\\': out = {KEY_BACKSLASH, false}; return true;
            case '|': out = {KEY_BACKSLASH, true}; return true;
            case ';': out = {KEY_SEMICOLON, false}; return true;
            case ':': out = {KEY_SEMICOLON, true}; return true;
            case '\'': out = {KEY_APOSTROPHE, false}; return true;
            case '"': out = {KEY_APOSTROPHE, true}; return true;
            case ',': out = {KEY_COMMA, false}; return true;
            case '<': out = {KEY_COMMA, true}; return true;
            case '.': out = {KEY_DOT, false}; return true;
            case '>': out = {KEY_DOT, true}; return true;
            case '/': out = {KEY_SLASH, false}; return true;
            case '?': out = {KEY_SLASH, true}; return true;
            case 0xFF08: out = {KEY_BACKSPACE, false}; return true;
            case 0xFF09: out = {KEY_TAB, false}; return true;
            case 0xFF0D: out = {KEY_ENTER, false}; return true;
            case 0xFF1B: out = {KEY_ESC, false}; return true;
            case 0xFFFF: out = {KEY_DELETE, false}; return true;
            case 0xFF63: out = {KEY_INSERT, false}; return true;
            case 0xFF51: out = {KEY_LEFT, false}; return true;
            case 0xFF52: out = {KEY_UP, false}; return true;
            case 0xFF53: out = {KEY_RIGHT, false}; return true;
            case 0xFF54: out = {KEY_DOWN, false}; return true;
            case 0xFF50: out = {KEY_HOME, false}; return true;
            case 0xFF57: out = {KEY_END, false}; return true;
            case 0xFF55: out = {KEY_PAGEUP, false}; return true;
            case 0xFF56: out = {KEY_PAGEDOWN, false}; return true;
            case 0xFF7F: out = {KEY_NUMLOCK, false}; return true;
            default: break;
        }
        if (ks >= 0xFFBE && ks <= 0xFFC9) {  // F1..F12
            int idx = ks - 0xFFBE;           // 0..11
            static const int fkeys[12] = {KEY_F1, KEY_F2, KEY_F3, KEY_F4, KEY_F5,
                                          KEY_F6, KEY_F7, KEY_F8, KEY_F9, KEY_F10,
                                          KEY_F11, KEY_F12};
            out = {fkeys[idx], false};
            return true;
        }
        return false;
    }

    int fd_ = -1;
    bool tried_ = false;
};

UinputKeyboard &uinputKeyboard() {
    static UinputKeyboard kb;
    return kb;
}

// 外部命令拉起：posix_spawn 在 fork+exec 间不碰堆，多线程进程里最稳。
// 每个子进程配一个 waitpid 线程回收：fcitx5 不处理 SIGCHLD，否则退出的
// 助手/剪贴板进程会一直挂在 <defunct>。
void spawn_detached(char *const argv[]) {
    pid_t pid = 0;
    if (posix_spawnp(&pid, argv[0], nullptr, nullptr, argv, environ) == 0 && pid > 0) {
        std::thread([pid] {
            int st = 0;
            ::waitpid(pid, &st, 0);
        }).detach();
    }
}

void spawn_detached_env(char *const argv[], char *const envp[]) {
    pid_t pid = 0;
    if (posix_spawnp(&pid, argv[0], nullptr, nullptr, argv, envp) == 0 && pid > 0) {
        std::thread([pid] {
            int st = 0;
            ::waitpid(pid, &st, 0);
        }).detach();
    }
}

// 系统截图：走 xdg-desktop-portal 的交互式截图（GNOME 拉起自带截图 UI）。
// 必须保持 D-Bus 连接直到 Response —— portal 在调用方断开时会取消请求，
// 所以开一条常驻线程跑 GLib 主循环等结果。直接用 GDBus，不依赖 python3-gi
// （本机 pygobject 调该方法会抛 KeyError，根本拿不到请求句柄）。
void on_shot_response(GDBusConnection *, const gchar *, const gchar *,
                      const gchar *, const gchar *, GVariant *params,
                      gpointer user_data) {
    guint32 response = 0xFFFFFFFF;
    GVariant *results = nullptr;
    g_variant_get(params, "(u@a{sv})", &response, &results);
    if (results) {
        const gchar *uri = nullptr;
        g_variant_lookup(results, "uri", "&s", &uri);
        std::fprintf(stderr, "[heng] 截图冻结 response=%u uri=%s\n", response,
                     uri ? uri : "-");
        g_variant_unref(results);
        if (response == 0 && uri) {
            GError *e = nullptr;
            gchar *path = g_filename_from_uri(uri, nullptr, &e);
            if (path) {
                heng_shot_begin(path);
                g_free(path);
            } else if (e) {
                std::fprintf(stderr, "[heng] 截图：uri 转路径失败: %s\n", e->message);
                g_error_free(e);
            }
        }
    } else {
        std::fprintf(stderr, "[heng] 截图响应 response=%u\n", response);
    }
    g_main_loop_quit(static_cast<GMainLoop *>(user_data));
}

gboolean shot_timeout(gpointer user_data) {
    g_main_loop_quit(static_cast<GMainLoop *>(user_data));
    return G_SOURCE_REMOVE;
}

// 从 cgroup 推 portal 眼里的 app id（systemd: app-<id>-<pid>.scope）。
// 自启动的 fcitx5 落在 app-gnome-heng\x2dfcitx5-<pid>.scope 里，
// portal 据此把它当成独立应用（app id 非空），非交互截图会先要一次
// 「允许截图」授权；而那次授权弹窗在没有父窗口的调用者下创建失败
// （journal: Failed to associate portal window with parent window），
// 结果直接 response=2 —— 表现就是「点截图没反应」。
// 终端里手动起的 fcitx5 没有 app-*.scope，app id 为空，早就被授权过。
static std::string portalAppIdFromCgroup() {
    FILE *f = std::fopen("/proc/self/cgroup", "r");
    if (!f) {
        return {};
    }
    char line[1024];
    std::string seg;
    while (std::fgets(line, sizeof line, f)) {
        const char *p = std::strstr(line, "app-");
        if (!p) {
            continue;
        }
        p += 4;
        const char *end = std::strpbrk(p, "/\n");
        seg.assign(p, end ? static_cast<size_t>(end - p) : std::strlen(p));
        break;
    }
    std::fclose(f);
    if (seg.empty()) {
        return {};
    }
    // 去掉 .scope / .slice 后缀
    for (const char *suffix : {".scope", ".slice"}) {
        size_t n = std::strlen(suffix);
        if (seg.size() > n && seg.compare(seg.size() - n, n, suffix) == 0) {
            seg.erase(seg.size() - n);
            break;
        }
    }
    // 去掉末尾 -<random>（portal 正则里的最后一段）
    size_t dash = seg.rfind('-');
    if (dash != std::string::npos && dash + 1 < seg.size()) {
        bool alnum = true;
        for (size_t k = dash + 1; k < seg.size(); ++k) {
            if (!std::isalnum(static_cast<unsigned char>(seg[k]))) {
                alnum = false;
            }
        }
        if (alnum) {
            seg.erase(dash);
        }
    }
    // 可选 launcher 前缀：GNOME 自启动的单元是 app-gnome-...
    size_t first = seg.find('-');
    if (first != std::string::npos && first > 0) {
        bool alnum = true;
        for (size_t k = 0; k < first; ++k) {
            if (!std::isalnum(static_cast<unsigned char>(seg[k]))) {
                alnum = false;
            }
        }
        if (alnum) {
            seg.erase(0, first + 1);
        }
    }
    // systemd 单元名把 '-' 转义成反斜杠 x2d，反转义回 app id
    std::string out;
    for (size_t k = 0; k < seg.size(); ++k) {
        if (seg[k] == '\\' && k + 3 < seg.size() && seg[k + 1] == 'x') {
            char hex[3] = {seg[k + 2], seg[k + 3], 0};
            out.push_back(static_cast<char>(std::strtol(hex, nullptr, 16)));
            k += 3;
        } else {
            out.push_back(seg[k]);
        }
    }
    return out;
}

// 把「允许截图」登记到 portal 权限库（等价于用户点过一次「允许」）。
// 用户此前已在同一权限表里授权过「应用截屏」，这里只是把自动启动后
// 被 portal 新分配的那个 app id 补上，避免走必然失败的授权弹窗。
static void ensure_shot_permission(GDBusConnection *conn) {
    std::string app_id = portalAppIdFromCgroup();
    if (app_id.empty()) {
        return;  // 空 app id 早已是 yes
    }
    const gchar *perms[] = {"yes", nullptr};
    GVariant *res = g_dbus_connection_call_sync(
        conn, "org.freedesktop.impl.portal.PermissionStore",
        "/org/freedesktop/impl/portal/PermissionStore",
        "org.freedesktop.impl.portal.PermissionStore", "SetPermission",
        g_variant_new("(sbss^as)", "screenshot", TRUE, "screenshot",
                      app_id.c_str(), perms),
        nullptr, G_DBUS_CALL_FLAGS_NONE, -1, nullptr, nullptr);
    if (res) {
        g_variant_unref(res);
        std::fprintf(stderr, "[heng] 截图：已登记 portal 权限 app_id=%s\n",
                     app_id.c_str());
    } else {
        std::fprintf(stderr, "[heng] 截图：登记 portal 权限失败 app_id=%s\n",
                     app_id.c_str());
    }
}

void open_system_screenshot() {
    std::thread([] {
        GMainContext *ctx = g_main_context_new();
        g_main_context_push_thread_default(ctx);
        GError *err = nullptr;
        GDBusConnection *conn = g_bus_get_sync(G_BUS_TYPE_SESSION, nullptr, &err);
        if (!conn) {
            std::fprintf(stderr, "[heng] 截图：会话总线不可用: %s\n",
                         err ? err->message : "-");
            if (err) {
                g_error_free(err);
            }
            g_main_context_pop_thread_default(ctx);
            g_main_context_unref(ctx);
            return;
        }
        // 自启动实例的 portal app id 没有截图授权：补登记，别走必失败的弹窗
        ensure_shot_permission(conn);
        gchar token[64];
        g_snprintf(token, sizeof token, "heng_shot_%lld",
                   (long long)g_get_monotonic_time());
        GVariantBuilder opts;
        g_variant_builder_init(&opts, G_VARIANT_TYPE_VARDICT);
        g_variant_builder_add(&opts, "{sv}", "handle_token",
                              g_variant_new_string(token));
        g_variant_builder_add(&opts, "{sv}", "interactive",
                              g_variant_new_boolean(FALSE));
        GVariant *res = g_dbus_connection_call_sync(
            conn, "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Screenshot",
            "Screenshot", g_variant_new("(sa{sv})", "", &opts),
            G_VARIANT_TYPE("(o)"), G_DBUS_CALL_FLAGS_NONE, -1, nullptr, &err);
        if (!res) {
            std::fprintf(stderr, "[heng] 截图请求失败: %s\n", err ? err->message : "-");
            if (err) {
                g_error_free(err);
            }
            g_object_unref(conn);
            g_main_context_pop_thread_default(ctx);
            g_main_context_unref(ctx);
            return;
        }
        gchar *path = nullptr;
        g_variant_get(res, "(o)", &path);
        g_variant_unref(res);
        if (!path) {
            g_object_unref(conn);
            g_main_context_pop_thread_default(ctx);
            g_main_context_unref(ctx);
            return;
        }
        std::fprintf(stderr, "[heng] 截图请求已发出 %s\n", path);
        GMainLoop *loop = g_main_loop_new(ctx, FALSE);
        guint sub = g_dbus_connection_signal_subscribe(
            conn, "org.freedesktop.portal.Desktop",
            "org.freedesktop.portal.Request", "Response", path, nullptr,
            G_DBUS_SIGNAL_FLAGS_NONE, on_shot_response, loop, nullptr);
        GSource *timer = g_timeout_source_new_seconds(300);
        g_source_set_callback(timer, shot_timeout, loop, nullptr);
        guint timer_id = g_source_attach(timer, ctx);
        g_main_loop_run(loop);
        g_source_remove(timer_id);
        g_dbus_connection_signal_unsubscribe(conn, sub);
        g_main_loop_unref(loop);
        g_free(path);
        g_object_unref(conn);
        g_main_context_pop_thread_default(ctx);
        g_main_context_unref(ctx);
    }).detach();
}

// ===== 截图取字（OCR）=====
//
// 推理层是独立 workspace（ocr/，tract 跑 ONNX，与 core 的 half 版本冲突所以
// 不能直接链进 core），产物 libheng_ocr.so 由外壳按需 dlopen；模型目录见
// HENG_OCR_DIR，dev-install 会把模型同步到 ~/.local/share/heng/ocr。
struct OcrLib {
    void *handle = nullptr;
    int (*load)(const char *, const char *, const char *) = nullptr;
    int (*ready)() = nullptr;
    char *(*recognize)(const uint8_t *, size_t) = nullptr;
    void (*free_str)(char *) = nullptr;
    void (*unload)() = nullptr;
    bool tried = false;
};

OcrLib &ocrLib() {
    static OcrLib lib;
    return lib;
}

std::string envOr(const char *name) {
    const char *v = std::getenv(name);
    return v ? std::string(v) : std::string();
}

// 插件自身目录（dladdr），用于找同目录的 libheng_ocr.so
std::string selfDir() {
    Dl_info info {};
    if (::dladdr(reinterpret_cast<void *>(&ocrLib), &info) && info.dli_fname) {
        return std::filesystem::path(info.dli_fname).parent_path().string();
    }
    return {};
}

std::string firstExisting(const std::vector<std::string> &cands) {
    for (const auto &p : cands) {
        if (!p.empty() && ::access(p.c_str(), R_OK) == 0) {
            return p;
        }
    }
    return {};
}

std::string ocrLibPath() {
    std::string env = envOr("HENG_OCR_LIB");
    std::string home = envOr("HOME");
    std::string dir = selfDir();
    return firstExisting({env, dir.empty() ? "" : dir + "/libheng_ocr.so",
                          home + "/.local/lib/fcitx5-dev/libheng_ocr.so",
                          home + "/.local/lib/fcitx5/libheng_ocr.so"});
}

std::string ocrModelDir() {
    std::string env = envOr("HENG_OCR_DIR");
    std::string home = envOr("HOME");
    std::string dir = firstExisting({env, home + "/.local/share/heng/ocr",
                                     home + "/.local/share/fcitx5/heng/ocr"});
    if (dir.empty()) {
        return {};
    }
    if (::access((dir + "/det.onnx").c_str(), R_OK) != 0) {
        return {};
    }
    return dir;
}

bool ocrEnsureLoaded() {
    OcrLib &lib = ocrLib();
    if (lib.ready && lib.ready() == 1) {
        return true;
    }
    if (lib.tried) {
        return false;
    }
    lib.tried = true;
    std::string libPath = ocrLibPath();
    std::string dir = ocrModelDir();
    if (libPath.empty() || dir.empty()) {
        std::fprintf(stderr, "[heng] 取字：未找到 libheng_ocr.so 或模型（HENG_OCR_DIR）\n");
        return false;
    }
    lib.handle = ::dlopen(libPath.c_str(), RTLD_NOW | RTLD_LOCAL);
    if (!lib.handle) {
        std::fprintf(stderr, "[heng] 取字：dlopen 失败: %s\n", ::dlerror());
        return false;
    }
    lib.load = reinterpret_cast<int (*)(const char *, const char *, const char *)>(
        ::dlsym(lib.handle, "heng_ocr_load"));
    lib.ready = reinterpret_cast<int (*)()>(::dlsym(lib.handle, "heng_ocr_ready"));
    lib.recognize = reinterpret_cast<char *(*)(const uint8_t *, size_t)>(
        ::dlsym(lib.handle, "heng_ocr_recognize"));
    lib.free_str = reinterpret_cast<void (*)(char *)>(
        ::dlsym(lib.handle, "heng_ocr_free"));
    lib.unload = reinterpret_cast<void (*)()>(::dlsym(lib.handle, "heng_ocr_unload"));
    if (!lib.load || !lib.ready || !lib.recognize || !lib.free_str) {
        std::fprintf(stderr, "[heng] 取字：符号缺失\n");
        return false;
    }
    std::string det = dir + "/det.onnx";
    std::string rec = dir + "/rec.onnx";
    std::string keys = dir + "/keys.txt";
    int rc = lib.load(det.c_str(), rec.c_str(), keys.c_str());
    if (rc != 0) {
        std::fprintf(stderr, "[heng] 取字：模型加载失败 rc=%d\n", rc);
        return false;
    }
    std::fprintf(stderr, "[heng] 取字：模型就绪 %s\n", dir.c_str());
    return true;
}

// 复制纯文本到剪贴板（Wayland 优先 wl-copy，X11/XWayland 依次尝试 xclip / xsel / Gtk X11 助手）
void copy_text_to_clipboard(const std::string &text) {
    static const char *kScript =
        "import os;os.environ['GDK_BACKEND']='x11';"
        "import sys,gi;"
        "gi.require_version('Gtk','3.0');"
        "from gi.repository import Gtk,Gdk,GLib;"
        "Gtk.init([]);"
        "t=open(sys.argv[1],encoding='utf-8').read();"
        "c=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD);"
        "c.set_text(t,-1);c.store();"
        "l=GLib.MainLoop();GLib.timeout_add_seconds(120,l.quit);l.run()";
    char tmpl[] = "/tmp/heng-copy-XXXXXX";
    int fd = ::mkstemp(tmpl);
    if (fd < 0) {
        return;
    }
    ssize_t off = 0;
    while (off < static_cast<ssize_t>(text.size())) {
        ssize_t n = ::write(fd, text.data() + off, text.size() - off);
        if (n <= 0) {
            break;
        }
        off += n;
    }
    ::close(fd);
    std::string cmd =
        "PATH=\"$HOME/.local/bin:$PATH\"; "
        "if [ -n \"$WAYLAND_DISPLAY\" ] && command -v wl-copy >/dev/null 2>&1; then "
        "  wl-copy --type text/plain < '" + std::string(tmpl) + "' >/dev/null 2>&1; "
        "elif [ -n \"$DISPLAY\" ] && command -v xclip >/dev/null 2>&1; then "
        "  xclip -selection clipboard < '" + std::string(tmpl) + "' >/dev/null 2>&1; "
        "elif [ -n \"$DISPLAY\" ] && command -v xsel >/dev/null 2>&1; then "
        "  xsel --clipboard --input < '" + std::string(tmpl) + "' >/dev/null 2>&1; "
        "else "
        "  python3 -c \"" + std::string(kScript) + "\" '" + std::string(tmpl) + "' >/dev/null 2>&1; "
        "fi; rm -f '" + std::string(tmpl) + "'";
    char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                          const_cast<char *>(cmd.c_str()), nullptr};
    spawn_detached(argv);
}

// ===== 跨设备端到端加密剪贴板桥接（Linux / Fcitx5）=====
//
// - 接收方向（手机/Mac/Web → Linux）：注册 heng_set_clipboard_handler，收到远端
//   明文后先登记防回环指纹，再调用 copy_text_to_clipboard 写入系统剪贴板。
// - 发送方向（Linux → 手机/Mac/Web）：仅当 core 已登录且开启剪贴板同步并设置了
//   本地口令时，后台线程以 1.2s 间隔读取剪贴板（优先 Wayland wl-paste，不可用时
//   回退 X11/XWayland xclip / xsel / python3-gi Gtk）；跳过密码管理器敏感 MIME
//   （x-kde-passwordManagerHint）与非纯文本，变更后经 heng_clipboard_push 加密上传。
namespace {

constexpr size_t kClipMaxBytes = 256 * 1024;
constexpr int kClipCmdTimeoutMs = 1500;

bool run_cmd_capture(const std::string &sh_cmd, size_t max_bytes, std::string &out) {
    out.clear();
    int fds[2];
    if (::pipe(fds) != 0) {
        return false;
    }
    int devnull = ::open("/dev/null", O_WRONLY);
    posix_spawn_file_actions_t actions;
    posix_spawn_file_actions_init(&actions);
    posix_spawn_file_actions_addclose(&actions, fds[0]);
    posix_spawn_file_actions_adddup2(&actions, fds[1], STDOUT_FILENO);
    posix_spawn_file_actions_addclose(&actions, fds[1]);
    if (devnull >= 0) {
        posix_spawn_file_actions_adddup2(&actions, devnull, STDERR_FILENO);
        posix_spawn_file_actions_addclose(&actions, devnull);
    }

    char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                          const_cast<char *>(sh_cmd.c_str()), nullptr};
    pid_t pid = -1;
    int rc = posix_spawnp(&pid, "sh", &actions, nullptr, argv, environ);
    posix_spawn_file_actions_destroy(&actions);
    ::close(fds[1]);
    if (devnull >= 0) {
        ::close(devnull);
    }
    if (rc != 0 || pid <= 0) {
        ::close(fds[0]);
        return false;
    }

    // 非阻塞读 + 总超时保护：防止卡死的 X11/Wayland 剪贴板持有者拖死监控线程
    int flags = ::fcntl(fds[0], F_GETFL, 0);
    if (flags >= 0) {
        ::fcntl(fds[0], F_SETFL, flags | O_NONBLOCK);
    }
    auto deadline = std::chrono::steady_clock::now() +
                    std::chrono::milliseconds(kClipCmdTimeoutMs);
    bool timed_out = false;
    bool overflow = false;
    char buf[4096];
    for (;;) {
        auto now_tp = std::chrono::steady_clock::now();
        if (now_tp >= deadline) {
            timed_out = true;
            break;
        }
        int remain_ms = static_cast<int>(
            std::chrono::duration_cast<std::chrono::milliseconds>(deadline - now_tp)
                .count());
        struct pollfd pfd {};
        pfd.fd = fds[0];
        pfd.events = POLLIN;
        int pr = ::poll(&pfd, 1, std::max(1, remain_ms));
        if (pr == 0) {
            timed_out = true;
            break;
        }
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        ssize_t n = ::read(fds[0], buf, sizeof buf);
        if (n > 0) {
            if (out.size() + static_cast<size_t>(n) > max_bytes) {
                overflow = true;
                break;
            }
            out.append(buf, static_cast<size_t>(n));
        } else if (n == 0) {
            break;
        } else if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
            break;
        }
    }
    ::close(fds[0]);

    if (timed_out || overflow) {
        ::kill(pid, SIGKILL);
    }
    int status = 0;
    ::waitpid(pid, &status, 0);
    if (timed_out || overflow) {
        out.clear();
        return false;
    }
    return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

bool contains_icase(const std::string &haystack, const char *needle) {
    size_t nlen = std::strlen(needle);
    if (nlen == 0 || haystack.size() < nlen) {
        return false;
    }
    for (size_t i = 0; i + nlen <= haystack.size(); ++i) {
        bool match = true;
        for (size_t j = 0; j < nlen; ++j) {
            if (std::tolower(static_cast<unsigned char>(haystack[i + j])) !=
                std::tolower(static_cast<unsigned char>(needle[j]))) {
                match = false;
                break;
            }
        }
        if (match) {
            return true;
        }
    }
    return false;
}

bool has_secret_mime(const std::string &types) {
    return contains_icase(types, "x-kde-passwordManagerHint") ||
           contains_icase(types, "password");
}

bool has_text_mime(const std::string &types) {
    return contains_icase(types, "text/plain") ||
           contains_icase(types, "UTF8_STRING") ||
           contains_icase(types, "STRING");
}

enum class ClipReadStatus {
    Ok,
    SkipSensitiveOrNonText,
    Unavailable,
};

ClipReadStatus read_local_clipboard(std::string &text_out) {
    text_out.clear();
    const char *wl = std::getenv("WAYLAND_DISPLAY");
    const char *x11 = std::getenv("DISPLAY");

    // 1. Wayland 原生路径（KDE / Sway / Hyprland / 支持 data-control 的合成器）
    if (wl && wl[0] != '\0') {
        std::string types;
        if (run_cmd_capture(
                "PATH=\"$HOME/.local/bin:$PATH\"; command -v wl-paste >/dev/null 2>&1 "
                "&& wl-paste --list-types",
                16 * 1024, types)) {
            if (has_secret_mime(types) || !has_text_mime(types)) {
                return ClipReadStatus::SkipSensitiveOrNonText;
            }
            if (run_cmd_capture(
                    "PATH=\"$HOME/.local/bin:$PATH\"; wl-paste --no-newline --type text/plain",
                    kClipMaxBytes, text_out)) {
                return ClipReadStatus::Ok;
            }
        }
    }

    // 2. X11 / XWayland 路径（xclip → xsel → python3 Gtk3 回退）
    if (x11 && x11[0] != '\0') {
        std::string targets;
        if (run_cmd_capture(
                "command -v xclip >/dev/null 2>&1 && xclip -o -selection clipboard -t TARGETS",
                16 * 1024, targets)) {
            if (has_secret_mime(targets) || !has_text_mime(targets)) {
                return ClipReadStatus::SkipSensitiveOrNonText;
            }
            if (run_cmd_capture(
                    "xclip -o -selection clipboard -t UTF8_STRING "
                    "|| xclip -o -selection clipboard -t text/plain",
                    kClipMaxBytes, text_out)) {
                return ClipReadStatus::Ok;
            }
        }
        if (run_cmd_capture(
                "command -v xsel >/dev/null 2>&1 && xsel -ob",
                kClipMaxBytes, text_out)) {
            return ClipReadStatus::Ok;
        }
        static const char *kGtkRead =
            "python3 -c \""
            "import os,sys;os.environ['GDK_BACKEND']='x11';"
            "import gi;gi.require_version('Gtk','3.0');"
            "from gi.repository import Gtk,Gdk;"
            "Gtk.init([]);"
            "c=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD);"
            "ok,tgs=c.wait_for_targets();"
            "names=[a.name() for a in tgs] if ok else [];"
            "low='\\n'.join(names).lower();"
            "sys.exit(2) if ('password' in low) else None;"
            "t=c.wait_for_text();"
            "sys.exit(1) if t is None else sys.stdout.write(t)\"";
        if (run_cmd_capture(kGtkRead, kClipMaxBytes, text_out)) {
            return ClipReadStatus::Ok;
        }
    }

    return ClipReadStatus::Unavailable;
}

bool is_core_clipboard_active() {
    char *json = nullptr;
    if (heng_clipboard_config(&json) != HENG_TRUE || !json) {
        return false;
    }
    std::string s(json);
    heng_free_string(json);
    return s.find("\"enabled\":true") != std::string::npos &&
           s.find("\"has_passphrase\":true") != std::string::npos &&
           s.find("\"sync_ready\":true") != std::string::npos;
}

class LinuxClipboardBridge {
public:
    void start() {
        stop_ = false;
        heng_set_clipboard_handler(&LinuxClipboardBridge::onRemote, this);
        worker_ = std::thread([this] { monitorLoop(); });
    }

    void stop() {
        heng_set_clipboard_handler(nullptr, nullptr);
        {
            std::lock_guard<std::mutex> lk(mu_);
            stop_ = true;
        }
        cv_.notify_all();
        if (worker_.joinable()) {
            worker_.join();
        }
    }

private:
    static void onRemote(void *ctx, const char *text, const char *dev, const char *plat) {
        if (!ctx || !text || text[0] == '\0') {
            return;
        }
        auto *self = static_cast<LinuxClipboardBridge *>(ctx);
        std::string payload(text);
        {
            std::lock_guard<std::mutex> lk(self->mu_);
            // 先记防回环基准再写入系统剪贴板，避免后台线程刚读出来又反推上云
            self->last_remote_ = payload;
            self->last_seen_ = payload;
            self->has_baseline_ = true;
        }
        std::fprintf(stderr, "[heng] 剪贴板同步：收到来自 %s (%s) 的文本 (%zu 字节)\n",
                     dev ? dev : "远端设备", plat ? plat : "", payload.size());
        copy_text_to_clipboard(payload);
    }

    void monitorLoop() {
        for (;;) {
            bool active = is_core_clipboard_active();
            if (!active) {
                std::unique_lock<std::mutex> lk(mu_);
                has_baseline_ = false;
                if (cv_.wait_for(lk, std::chrono::milliseconds(2500),
                                 [this] { return stop_; })) {
                    return;
                }
                continue;
            }

            std::string current;
            auto st = read_local_clipboard(current);
            int sleep_ms = 1200;
            if (st == ClipReadStatus::Ok && !current.empty()) {
                bool should_push = false;
                {
                    std::lock_guard<std::mutex> lk(mu_);
                    if (!has_baseline_) {
                        // 刚启动或刚开启开关时只建立基线，不把旧剪贴板偷偷推上云
                        last_seen_ = current;
                        has_baseline_ = true;
                    } else if (current != last_seen_) {
                        last_seen_ = current;
                        if (current != last_remote_) {
                            last_remote_.clear();
                            should_push = true;
                        }
                    }
                }
                if (should_push) {
                    heng_clipboard_push(current.c_str());
                }
            } else if (st == ClipReadStatus::Unavailable) {
                sleep_ms = 2500;
            }

            std::unique_lock<std::mutex> lk(mu_);
            if (cv_.wait_for(lk, std::chrono::milliseconds(sleep_ms),
                             [this] { return stop_; })) {
                return;
            }
        }
    }

    std::mutex mu_;
    std::condition_variable cv_;
    bool stop_ = false;
    bool has_baseline_ = false;
    std::string last_seen_;
    std::string last_remote_;
    std::thread worker_;
};

} // namespace

// 图片复制：核心把原图下载到本地缓存后，把路径交过来。
// wl-copy 按 MIME 保留 GIF 动图；没有 wl-copy 时退回 GTK 剪贴板（静态首帧）。
void copy_image_to_clipboard(const std::string &path) {
    std::string ext = path;
    auto dot = ext.find_last_of('.');
    ext = dot == std::string::npos ? std::string() : ext.substr(dot + 1);
    for (auto &c : ext) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    std::string mime = ext == "gif" ? "image/gif"
        : (ext == "jpg" || ext == "jpeg") ? "image/jpeg"
        : ext == "webp" ? "image/webp"
        : "image/png";
    static const char *kScript =
        "import os;os.environ['GDK_BACKEND']='x11';"
        "import sys,gi;"
        "gi.require_version('Gtk','3.0');"
        "from gi.repository import Gtk,Gdk,GdkPixbuf,GLib;"
        "Gtk.init([]);"
        "p=GdkPixbuf.Pixbuf.new_from_file(sys.argv[1]);"
        "c=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD);"
        "c.set_image(p);c.store();"
        "l=GLib.MainLoop();GLib.timeout_add_seconds(120,l.quit);l.run()";
    std::string cmd =
        "PATH=\"$HOME/.local/bin:$PATH\"; "
        "if command -v wl-copy >/dev/null 2>&1; then "
        "wl-copy --type " + mime + " < '" + path + "'; "
        "else python3 -c \"" + std::string(kScript) + "\" '" + path + "'; fi";
    char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                          const_cast<char *>(cmd.c_str()), nullptr};
    spawn_detached(argv);
}

void on_text_action(void *, int action, const char *text) {
    if (action == 20 && text) {
        copy_text_to_clipboard(text);
    } else if (action == 21 && text) {
        copy_image_to_clipboard(text);
    }
}

// 取字请求：读临时 PNG → 推理 → 把 JSON（或错误）送回 core
// 模型常驻会占几十 MB：对齐 macOS，空闲 90s 卸载（有请求就顺延）
std::mutex g_ocr_mu;
std::atomic<uint64_t> g_ocr_seq{0};

void ocr_idle_unload(uint64_t seq) {
    std::thread([seq] {
        std::this_thread::sleep_for(std::chrono::seconds(90));
        std::lock_guard<std::mutex> lk(g_ocr_mu);
        if (g_ocr_seq.load() != seq) {
            return;  // 期间又有识别请求，继续常驻
        }
        if (ocrLib().unload) {
            ocrLib().unload();
            std::fprintf(stderr, "[heng] 取字：空闲 90s，模型已卸载\n");
        }
    }).detach();
}

void on_ocr_request(void *, const char *png_path) {
    std::string path = png_path ? png_path : "";
    std::thread([path] {
        if (path.empty()) {
            heng_ocr_result(nullptr, "取字：输入为空");
            return;
        }
        std::ifstream in(path, std::ios::binary);
        std::vector<uint8_t> data((std::istreambuf_iterator<char>(in)),
                                  std::istreambuf_iterator<char>());
        ::unlink(path.c_str());
        if (data.empty()) {
            heng_ocr_result(nullptr, "取字：读取图片失败");
            return;
        }
        uint64_t seq;
        {
            std::lock_guard<std::mutex> lk(g_ocr_mu);
            seq = ++g_ocr_seq;
            if (!ocrEnsureLoaded()) {
                heng_ocr_result(nullptr, "取字引擎未就绪");
                return;
            }
            char *out = ocrLib().recognize(data.data(), data.size());
            if (out) {
                heng_ocr_result(out, nullptr);
                ocrLib().free_str(out);
            } else {
                heng_ocr_result(nullptr, "识别失败");
            }
        }
        ocr_idle_unload(seq);
    }).detach();
}
// 截图完成：临时 PNG → 桌面/衡截图-时间.png，同时放剪贴板并通知。
// 剪贴板在 Linux 上需要一个常驻进程持有选择区（没有 wl-copy/xclip 时用
// python3-gi + Gtk 剪贴板，持有 120 秒）。
void shot_copy_to_clipboard(const std::string &path) {
    // 必须用 X11 后端：GTK3 在 Wayland 下 set_image 之后别的进程读不到
    // （实测 wayland set → wayland read 也是 None），X11 选择区由 mutter
    // 桥接给 Wayland 应用。
    static const char *kClipScript =
        "import os;os.environ['GDK_BACKEND']='x11';"
        "import sys,gi;"
        "gi.require_version('Gtk','3.0');"
        "from gi.repository import Gtk,Gdk,GdkPixbuf,GLib;"
        "Gtk.init([]);"
        "p=GdkPixbuf.Pixbuf.new_from_file(sys.argv[1]);"
        "c=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD);"
        "c.set_image(p);c.store();"
        "os.unlink(sys.argv[1]);"
        "l=GLib.MainLoop();GLib.timeout_add_seconds(120,l.quit);l.run()";
    // 优先 wl-copy（Wayland 原生选择区，GNOME/Chrome 都能粘贴；
    // X11 选择区虽然浏览器能用，但 GTK Wayland 应用读不到图片）。
    // 没装 wl-clipboard 时退回 Gtk(X11) 常驻助手。
    // 自启动实例的 PATH 不含 ~/.local/bin（wl-copy 装在那里），先补上
    std::string cmd =
        "PATH=\"$HOME/.local/bin:$PATH\"; "
        "if command -v wl-copy >/dev/null 2>&1; then "
        "wl-copy --type image/png < '" + path + "'; "
        "else python3 -c \"" + std::string(kClipScript) + "\" '" + path + "'; fi";
    char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                          const_cast<char *>(cmd.c_str()), nullptr};
    spawn_detached(argv);
}

void on_shot_done(void *, const char *png_path, int action) {
    std::string src = png_path;
    // action 1 = 保存到文件夹：弹目录选择（zenity），取消则丢弃
    if (action == 1) {
        std::string cmd =
            "d=$(zenity --file-selection --directory 2>/dev/null) || { rm -f '" +
            src +
            "'; exit 0; }; "
            "n=\"衡截图-$(date +%Y%m%d-%H%M%S).png\"; "
            "cp '" +
            src + "' \"$d/$n\" && notify-send -a 衡 截图已保存 \"$d/$n\"; "
            "rm -f '" +
            src + "'";
        char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                              const_cast<char *>(cmd.c_str()), nullptr};
        spawn_detached(argv);
        return;
    }
    const char *home = std::getenv("HOME");
    if (!home) {
        return;
    }
    std::string dir = std::string(home) + "/桌面";
    if (::access(dir.c_str(), F_OK) != 0) {
        dir = std::string(home) + "/Desktop";
    }
    std::time_t now = std::time(nullptr);
    struct tm tmv {};
    localtime_r(&now, &tmv);
    char name[96];
    std::strftime(name, sizeof name, "衡截图-%Y%m%d-%H%M%S.png", &tmv);
    std::string dst = dir + "/" + name;
    std::error_code ec;
    std::filesystem::copy_file(src, dst, std::filesystem::copy_options::overwrite_existing, ec);
    if (ec) {
        std::fprintf(stderr, "[heng] 截图保存失败: %s\n", ec.message().c_str());
    } else {
        std::fprintf(stderr, "[heng] 截图已保存 %s\n", dst.c_str());
    }
    // 临时文件交给剪贴板 helper，它读完会自己删掉
    shot_copy_to_clipboard(src);
    char *const notify[] = {const_cast<char *>("notify-send"),
                            const_cast<char *>("-a"), const_cast<char *>("衡"),
                            const_cast<char *>("截图已保存"),
                            const_cast<char *>(dst.c_str()), nullptr};
    spawn_detached(notify);
}

void open_url(const char *url);

// 设置页「服务」的三类动作（值见 heng.h：2 重启 / 3 退出 / 4 打开程序目录）。
// 重启另起进程延迟执行，不能在当前进程里等自己被杀。
void open_install_dir() {
    Dl_info info {};
    if (::dladdr(reinterpret_cast<void *>(&open_install_dir), &info) &&
        info.dli_fname) {
        std::filesystem::path p(info.dli_fname);
        open_url(p.parent_path().c_str());
    }
}

void on_service(void *, int action) {
    std::fprintf(stderr, "[heng] service action=%d\n", action);
    switch (action) {
        case 2: {  // SERVICE_RESTART
            // 必须先 pkill 再起：只发 fcitx5 -d -r 时实测会留下旧实例，
            // 两个实例的软键盘/覆盖窗叠在同一位置，关掉一个还有一个，
            // 表现为「关不掉」。
            char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                                  const_cast<char *>(
                                      "sleep 0.3; pkill -x fcitx5; sleep 0.8; fcitx5 -d -r"),
                                  nullptr};
            spawn_detached(argv);
            break;
        }
        case 3: {  // SERVICE_QUIT
            char *const argv[] = {const_cast<char *>("sh"), const_cast<char *>("-c"),
                                  const_cast<char *>("sleep 0.3; pkill -x fcitx5"),
                                  nullptr};
            spawn_detached(argv);
            break;
        }
        case 4:  // SERVICE_OPEN_INSTALL
            open_install_dir();
            break;
        case 5: {  // SERVICE_PICK_DICT：Slint 设置窗的「导入词库」
            // core 没有 GUI 能力，选文件只能由外壳做；选完逐个交给 core 转换+部署。
            // 放后台线程：zenity 是模态的，不能卡住输入法主线程。
            std::thread([] {
                FILE *p = ::popen(
                    "sh -c \"command -v zenity >/dev/null 2>&1 || exit 0; "
                    "zenity --file-selection --multiple --separator='\\n' "
                    "--title='导入细胞词库' "
                    "--file-filter='细胞词库 | *.scel *.qcel' 2>/dev/null\"",
                    "r");
                if (!p) {
                    return;
                }
                char line[4096];
                while (std::fgets(line, sizeof line, p)) {
                    std::string path(line);
                    while (!path.empty() &&
                           (path.back() == '\n' || path.back() == '\r')) {
                        path.pop_back();
                    }
                    if (!path.empty()) {
                        heng_dict_import(path.c_str());
                    }
                }
                ::pclose(p);
            }).detach();
            break;
        }
        default:
            break;
    }
}


void open_url(const char *url) {
    char *const argv[] = {const_cast<char *>("xdg-open"),
                          const_cast<char *>(url), nullptr};
    spawn_detached(argv);
}

// 状态栏菜单项：点击即执行回调。SimpleAction 的 activate 是虚函数，
// 直接重写即可，不需要信号连接。
class MenuItemAction : public fcitx::SimpleAction {
public:
    explicit MenuItemAction(std::function<void()> fn) : fn_(std::move(fn)) {}
    void activate(fcitx::InputContext *) override { fn_(); }

private:
    std::function<void()> fn_;
};

} // namespace

// ---- 设置助手（HTML 版）的查找与拉起 ----
//
// Linux 上设置界面的首选是独立的 heng-settings（wry + 内嵌 HTML），
// 只有找不到可执行文件时才回落到 core 内置的 Slint 设置窗。
// 查找顺序：$HENG_SETTINGS_APP → ~/.local/bin/heng-settings → PATH。
static std::string find_settings_helper() {
    if (const char *env = std::getenv("HENG_SETTINGS_APP")) {
        if (env[0] != '\0' && ::access(env, X_OK) == 0) return env;
    }
    if (const char *home = std::getenv("HOME")) {
        std::string p = std::string(home) + "/.local/bin/heng-settings";
        if (::access(p.c_str(), X_OK) == 0) return p;
    }
    if (const char *path = std::getenv("PATH")) {
        const char *p = path;
        while (*p != '\0') {
            const char *q = std::strchr(p, ':');
            size_t len = q ? static_cast<size_t>(q - p) : std::strlen(p);
            std::string cand(p, len);
            if (!cand.empty()) {
                cand += "/heng-settings";
                if (::access(cand.c_str(), X_OK) == 0) return cand;
            }
            if (!q) break;
            p = q + 1;
        }
    }
    return {};
}

// 设置页打开方式（设置 → 服务 里切换）：window（默认）/ browser
static std::string settings_open_mode() {
    std::ifstream f(std::filesystem::path(HENG_USER_DIR) / ".heng" / "open_mode");
    std::string s;
    if (f) std::getline(f, s);
    while (!s.empty() && std::isspace(static_cast<unsigned char>(s.back()))) s.pop_back();
    size_t i = 0;
    while (i < s.size() && std::isspace(static_cast<unsigned char>(s[i]))) ++i;
    s.erase(0, i);
    return s == "browser" ? "browser" : "window";
}

// core 里的设置页 HTTP 服务（懒启动）：返回带 token 的地址，失败返回空串
static std::string settings_page_url(const char *page) {
    char *raw = page ? heng_settings_url(page) : heng_settings_url(nullptr);
    if (!raw) return {};
    std::string url(raw);
    heng_free_string(raw);
    return url;
}

// 已运行的助手收到 Reopen 时按这个文件重载新地址（端口/token 会变）
static void write_settings_url(const std::string &url) {
    std::error_code ec;
    std::filesystem::create_directories(
        std::filesystem::path(HENG_USER_DIR) / ".heng", ec);
    std::ofstream f(std::filesystem::path(HENG_USER_DIR) / ".heng" / "settings.url",
                    std::ios::trunc);
    if (f) f << url;
}

// 返回 false = 找不到助手（调用方回落浏览器/Slint 设置窗）
static bool launch_settings_helper(const char *page, const char *url = nullptr) {
    std::string exe = find_settings_helper();
    if (exe.empty()) return false;
    // 双 fork 脱钩：助手不能是 fcitx5 的直接子进程（fcitx5 重启会带走它）；
    // 中间进程立刻退出，也避免留僵尸
    pid_t pid = ::fork();
    if (pid < 0) return false;
    if (pid == 0) {
        ::setsid();
        pid_t inner = ::fork();
        if (inner > 0) ::_exit(0);
        // WebKitGTK：Wayland 下 wry 0.58 抛 UnsupportedWindowHandle；没有 DRI3 的
        // XWayland 上加速合成会失败（整窗只剩底色）。都强制走 X11 + 关合成。
        ::setenv("GDK_BACKEND", "x11", 1);
        ::unsetenv("WAYLAND_DISPLAY");
        ::setenv("WEBKIT_DISABLE_COMPOSITING_MODE", "1", 1);
        ::setenv("WEBKIT_DISABLE_DMABUF_RENDERER", "1", 1);
        if (url && url[0]) {
            // 页面由输入法进程的 HTTP 服务提供，助手只当 WebView 壳
            if (page) {
                ::execl(exe.c_str(), exe.c_str(), "--user", HENG_USER_DIR,
                        "--url", url, "--page", page, static_cast<char *>(nullptr));
            } else {
                ::execl(exe.c_str(), exe.c_str(), "--user", HENG_USER_DIR,
                        "--url", url, static_cast<char *>(nullptr));
            }
        } else if (page) {
            ::execl(exe.c_str(), exe.c_str(), "--user", HENG_USER_DIR, "--shared",
                    HENG_SHARED_DIR, "--page", page, static_cast<char *>(nullptr));
        } else {
            ::execl(exe.c_str(), exe.c_str(), "--user", HENG_USER_DIR, "--shared",
                    HENG_SHARED_DIR, static_cast<char *>(nullptr));
        }
        ::_exit(127);
    }
    int status = 0;
    ::waitpid(pid, &status, 0);
    return true;
}

// 打开设置：按「服务」页里的开关决定窗口还是浏览器；窗口起不来退回浏览器
static void open_settings_page(const char *page) {
    std::string url = settings_page_url(page);
    if (url.empty()) {
        // core 的设置服务没起来：退回助手自带页面，再退 Slint 设置窗
        if (launch_settings_helper(page, nullptr)) return;
        heng_settings_show(page && std::strcmp(page, "about") == 0 ? 8 : 0);
        return;
    }
    if (settings_open_mode() == "browser") {
        open_url(url.c_str());
        return;
    }
    write_settings_url(url);
    if (launch_settings_helper(page, url.c_str())) return;
    open_url(url.c_str());
}

class HengEngine : public InputMethodEngineV2 {
public:
    HengEngine(Instance *instance);
    ~HengEngine() override;

    void activate(const InputMethodEntry &entry, InputContextEvent &event) override;
    void deactivate(const InputMethodEntry &entry, InputContextEvent &event) override;
    void keyEvent(const InputMethodEntry &entry, KeyEvent &keyEvent) override;
    void reset(const InputMethodEntry &entry, InputContextEvent &event) override;

private:
    heng_session_t sessionFor(InputContext *ic);
    void endSession(InputContext *ic);
    // 按 session 解析当前仍存活（仍注册在 InputContextManager 里）的上下文；
    // 已销毁返回 nullptr。绝不直接使用 map 里保存的旧指针调用方法。
    InputContext *liveInputContext(heng_session_t session);
    // 结束并清掉一个已无对应上下文的 session（不解引用任何 InputContext）。
    void dropSession(heng_session_t session);
    // 取走 core 自绘候选窗点击产生的待上屏文本
    void drainUiCommit(InputContext *ic, heng_session_t session);
    // 更新组合串（内联）+ 同步自绘候选窗到光标位置
    void updateUI(InputContext *ic, heng_session_t session);
    // 软键盘按键回调：core 收到软键盘点击后转到这里，走与物理按键同一条链路
    void handleSoftKey(heng_session_t session, int keysym, int mask);

    Instance *instance_;
    // UI 点击/键盘选词的提交靠这个周期 timer 从 core 取出——必须持有引用，
    // 否则 addTimeEvent 返回的 unique_ptr 被丢弃、定时器即刻析构（历史 bug）
    std::unique_ptr<fcitx::EventSourceTime> drain_timer_;
    // 生命周期注意：fcitx5 的 InputContextDestroyed 事件是异步投递的，XIM 等
    // 前端在 destroy() 后会立刻 delete InputContext，事件里的指针已经悬空。
    // 所以这里只把 InputContext* 当地址键比较，绝不访问其成员；UUID 单独存值，
    // 真正调用 InputContext 方法前一律用 liveInputContext() 重新解析。
    std::unordered_map<InputContext *, heng_session_t> sessions_;
    std::unordered_map<heng_session_t, InputContext *> ics_;
    std::unordered_map<heng_session_t, ICUUID> ic_uuids_;
    // Shift 独按 → 中英切换：Shift 按下标记，期间无其它按键则释放时切换
    std::unordered_map<InputContext *, bool> shift_pending_;
    int last_x_ = 200;
    int last_y_ = 500;      // 光标底边 y（屏幕坐标）
    int last_caret_top_ = 460; // 光标行顶边 y

    // 状态栏（托盘图标）菜单：Linux 上唯一稳定的功能入口。候选条 ☰ 依赖
    // 自绘窗口可见，XWayland 下可能完全点不到；这里把入口挂到 fcitx5 的
    // 状态区，托盘菜单始终可用。
    //
    // 全部直接挂在一级：fcitx5 的托盘菜单只渲染 statusArea 里的 action，
    // 以前只挂一个带子菜单的「衡」，每次都要多开一层。
    MenuItemAction settingsAction_;
    MenuItemAction vkbdAction_;
    MenuItemAction emojiAction_;
    MenuItemAction symbolsAction_;
    MenuItemAction screenshotAction_;
    MenuItemAction aboutAction_;
    MenuItemAction updateAction_;
    LinuxClipboardBridge clipboardBridge_;
};

HengEngine::HengEngine(Instance *instance)
    : instance_(instance),
      settingsAction_([] { open_settings_page(nullptr); }),
      vkbdAction_([] { heng_vkbd_toggle(); }),
      emojiAction_([] { heng_emoji_show(); }),
      symbolsAction_([] { heng_symbols_show(); }),
      screenshotAction_([] { open_system_screenshot(); }),
      aboutAction_([] { open_settings_page("about"); }),
      updateAction_([] {
          open_url("https://github.com/dumengzhao/HengIME/releases");
      }) {
    // 状态栏菜单：设置 / 软键盘 / 表情 / 符号 / 关于
    settingsAction_.setShortText("设置");
    settingsAction_.setIcon("preferences-system");
    vkbdAction_.setShortText("软键盘");
    vkbdAction_.setIcon("input-keyboard");
    emojiAction_.setShortText("表情");
    emojiAction_.setIcon("face-smile");
    symbolsAction_.setShortText("符号");
    symbolsAction_.setIcon("accessories-character-map");
    screenshotAction_.setShortText("截图");
    screenshotAction_.setIcon("applets-screenshooter");
    aboutAction_.setShortText("关于");
    aboutAction_.setIcon("help-about");
    updateAction_.setShortText("检查更新");
    updateAction_.setIcon("system-software-update");
    // 顺序与 macOS 菜单一致：设置 / 表情 / 符号 / 软键盘 / 截图 / 关于 / 检查更新。
    // 这些 action 本身就要注册（托盘菜单点击时按 id 反查），但不放进子菜单。
    auto &uiManager = instance_->userInterfaceManager();
    uiManager.registerAction("heng-settings", &settingsAction_);
    uiManager.registerAction("heng-vkbd", &vkbdAction_);
    uiManager.registerAction("heng-emoji", &emojiAction_);
    uiManager.registerAction("heng-symbols", &symbolsAction_);
    uiManager.registerAction("heng-screenshot", &screenshotAction_);
    uiManager.registerAction("heng-about", &aboutAction_);
    uiManager.registerAction("heng-update", &updateAction_);

    // 引擎初始化失败不致命：打字时 keyEvent 会给出提示路径（试用版直接在日志可见）
    if (heng_create(HENG_SHARED_DIR, HENG_USER_DIR) != 0) {
        const char *err = heng_last_error();
        std::fprintf(stderr, "[heng] heng_create 失败: %s\n", err ? err : "(null)");
    }
    // 软键盘按键回传：core 只负责画键盘，真正的按键处理必须回到外壳的
    // processKey + updateUI 链路，否则内联预编辑与候选窗定位会失联。
    heng_set_shot_handler(on_shot_done, nullptr);
    heng_set_service_handler(on_service, nullptr);
    // 截图取字：core 请求识别 → 这边 dlopen libheng_ocr.so；识别完回填结果
    heng_set_ocr_handler(on_ocr_request, nullptr);
    heng_set_text_handler(on_text_action, nullptr);
    clipboardBridge_.start();
    heng_set_key_handler(
        [](void *ctx, heng_session_t session, int keysym, int mask) {
            static_cast<HengEngine *>(ctx)->handleSoftKey(session, keysym, mask);
        },
        this);
    instance_->watchEvent(
        EventType::InputContextDestroyed, EventWatcherPhase::PreInputMethod,
        [this](Event &event) {
            endSession(static_cast<InputContextDestroyedEvent &>(event).inputContext());
        });
    // 焦点离开任何输入上下文时隐藏自绘候选窗
    instance_->watchEvent(
        EventType::InputContextFocusOut, EventWatcherPhase::PreInputMethod,
        [](Event &) {
            heng_ui_set_active_session(0);
            heng_tools_search_cancel();
            heng_ui_hide();
        });
    // 周期取走 UI 点击产生的提交（点击发生在引擎内部，无按键事件伴随）
    // fcitx5 的 TimeEvent 构造即 one-shot（libuv 后端触发后 setEnabled(false)）：
    // 回调须重新启用 + setNextInterval 排下一次，否则周期 drain 只跑一次
    drain_timer_ = instance_->eventLoop().addTimeEvent(
        CLOCK_MONOTONIC, now(CLOCK_MONOTONIC) + 100000, 90000,
        [this](EventSourceTime *event, uint64_t) {
            event->setEnabled(true);
            event->setNextInterval(90000);
            // 先拍快照再逐个校验存活：回调里可能清理 session，不能边遍历边改 map
            std::vector<heng_session_t> sessions;
            sessions.reserve(ics_.size());
            for (const auto &entry : ics_) {
                sessions.push_back(entry.first);
            }
            for (heng_session_t session : sessions) {
                InputContext *ic = liveInputContext(session);
                if (!ic) {
                    // 已销毁但销毁事件还没到（或已丢失）：只清 session，绝不碰旧指针
                    dropSession(session);
                    continue;
                }
                drainUiCommit(ic, session);
            }
            return true;
        });
}

HengEngine::~HengEngine() {
    clipboardBridge_.stop();
    heng_ui_hide();
    for (auto &[id, session] : sessions_) {
        heng_end_session(session);
    }
    heng_destroy();
}

InputContext *HengEngine::liveInputContext(heng_session_t session) {
    auto uit = ic_uuids_.find(session);
    if (uit == ic_uuids_.end()) {
        return nullptr;
    }
    // 已 destroy 的 IC 会从 InputContextManager 注销，这里只会拿到仍然存活的；
    // 不会解引用 map 中可能已释放的旧指针。
    InputContext *ic = instance_->inputContextManager().findByUUID(uit->second);
    if (!ic) {
        return nullptr;
    }
    auto pit = ics_.find(session);
    if (pit == ics_.end() || pit->second != ic) {
        return nullptr;
    }
    return ic;
}

void HengEngine::dropSession(heng_session_t session) {
    bool known = false;
    auto it = ics_.find(session);
    if (it != ics_.end()) {
        // 仅以指针值作键删除，不解引用（IC 可能已被前端 delete）
        sessions_.erase(it->second);
        ics_.erase(it);
        known = true;
    }
    if (ic_uuids_.erase(session) > 0) {
        known = true;
    }
    // 定时器和销毁事件可能先后都来：已清过就不再重复 end
    if (known) {
        heng_end_session(session);
    }
}

heng_session_t HengEngine::sessionFor(InputContext *ic) {
    auto it = sessions_.find(ic);
    if (it != sessions_.end()) {
        auto uit = ic_uuids_.find(it->second);
        if (uit != ic_uuids_.end() && uit->second == ic->uuid()) {
            return it->second;
        }
        // 极端情况：旧 IC 释放后同一地址被新 IC 复用。旧会话作废重开。
        endSession(ic);
    }
    heng_session_t session = heng_start_session("fcitx5");
    if (session != 0) {
        sessions_[ic] = session;
        ics_[session] = ic;
        ic_uuids_[session] = ic->uuid();
    }
    return session;
}

void HengEngine::endSession(InputContext *ic) {
    // 销毁事件里的 ic 可能已经被前端 delete：只拿指针值查表，绝不访问成员。
    auto it = sessions_.find(ic);
    if (it != sessions_.end()) {
        heng_session_t session = it->second;
        heng_end_session(session);
        ics_.erase(session);
        ic_uuids_.erase(session);
        sessions_.erase(it);
    }
    shift_pending_.erase(ic);
}

void HengEngine::activate(const InputMethodEntry &, InputContextEvent &event) {
    // 状态栏菜单项挂到当前输入上下文（托盘菜单据此渲染）。
    // 全部放一级，顺序与 macOS 菜单一致；不再套「衡」子菜单。
    auto &statusArea = event.inputContext()->statusArea();
    statusArea.addAction(StatusGroup::InputMethod, &settingsAction_);
    statusArea.addAction(StatusGroup::InputMethod, &emojiAction_);
    statusArea.addAction(StatusGroup::InputMethod, &symbolsAction_);
    statusArea.addAction(StatusGroup::InputMethod, &vkbdAction_);
    statusArea.addAction(StatusGroup::InputMethod, &screenshotAction_);
    statusArea.addAction(StatusGroup::InputMethod, &aboutAction_);
    statusArea.addAction(StatusGroup::InputMethod, &updateAction_);
    // 拿焦点时提前建会话，首个按键零开销
    heng_session_t session = sessionFor(event.inputContext());
    // 工具窗（表情/符号/软键盘）上屏投给焦点会话，否则会落到上一个应用
    heng_ui_set_active_session(session);
}

void HengEngine::deactivate(const InputMethodEntry &, InputContextEvent &event) {
    auto *ic = event.inputContext();
    // 注意：这里绝不能 removeAction。点托盘图标会让应用失焦 → fcitx 先走
    // InputContextFocusOut → deactivate，然后才构建托盘菜单；撤掉的话菜单
    // 就是空的（实测「菜单全没了」）。StatusGroup::InputMethod 会在下一次
    // activate 前由 fcitx 自动清空，留着不会串到别的输入法。
    if (auto it = sessions_.find(ic); it != sessions_.end()) {
        heng_clear(it->second);
    }
    heng_ui_hide();
    ic->inputPanel().reset();
    ic->updatePreedit();
    ic->updateUserInterface(UserInterfaceComponent::InputPanel);
}

void HengEngine::reset(const InputMethodEntry &, InputContextEvent &event) {
    auto *ic = event.inputContext();
    if (auto it = sessions_.find(ic); it != sessions_.end()) {
        heng_clear(it->second);
    }
    heng_ui_hide();
    ic->inputPanel().reset();
    ic->updatePreedit();
    ic->updateUserInterface(UserInterfaceComponent::InputPanel);
}

void HengEngine::keyEvent(const InputMethodEntry &, KeyEvent &keyEvent) {
    auto *ic = keyEvent.inputContext();
    auto key = keyEvent.key();

    // 截图尺寸输入条：覆盖窗是 XWayland 的 override-redirect 窗口，合成器
    // 不给它键盘焦点（X 侧 grab 也收不到物理按键），而输入法本来就能拿到
    // 焦点应用的按键 —— 所以由这里把按键转给 core，不再上屏给应用。
    if (heng_shot_editor_active()) {
        if (key.isModifier()) {
            return;
        }
        if (keyEvent.isRelease()) {
            keyEvent.filterAndAccept();
            return;
        }
        const int sym = static_cast<int>(key.sym());
        int code = -9;
        if (sym >= 0x30 && sym <= 0x39) {           // 0..9
            code = sym;
        } else if (sym >= 0xFFB0 && sym <= 0xFFB9) { // 小键盘 0..9
            code = '0' + (sym - 0xFFB0);
        } else if (sym == 0xFF08) {                  // BackSpace
            code = -1;
        } else if (sym == 0xFF0D || sym == 0xFF8D) { // Return / KP_Enter
            code = -2;
        } else if (sym == 0xFF1B) {                  // Escape
            code = -3;
        } else if (sym == 0xFF09) {                  // Tab
            code = -4;
        }
        if (code != -9) {
            std::fprintf(stderr, "[heng] shot 编辑器按键 code=%d\n", code);
            heng_shot_editor_key(code);
        }
        keyEvent.filterAndAccept();
        return;
    }

    // 表情窗「斗图」搜索框：工具窗不抢焦点，键盘还在输入法这里，
    // 由外壳把按键转给 core（ASCII / 退格 / 回车 / Esc），不再上屏给应用。
    if (heng_tools_search_active()) {
        if (key.isModifier()) {
            return;
        }
        if (keyEvent.isRelease()) {
            keyEvent.filterAndAccept();
            return;
        }
        const auto st = key.states();
        if (st.test(KeyState::Ctrl) || st.test(KeyState::Alt) ||
            st.test(KeyState::Super)) {
            return; // 组合键留给应用（复制/粘贴等）
        }
        const int sym = static_cast<int>(key.sym());
        // 可打印 ASCII（含空格/数字）+ 退格/回车/Esc/Tab/Delete + 方向键
        // 与翻页键：后面这些在组字时用于选候选，未组字时交给 rime 直接忽略。
        const bool printable = sym >= 0x20 && sym <= 0x7e;
        const bool editing = sym == 0xFF08 || sym == 0xFF0D || sym == 0xFF8D ||
                             sym == 0xFF1B || sym == 0xFF09 || sym == 0xFFFF;
        const bool nav = sym >= 0xFF50 && sym <= 0xFF57;
        if (printable || editing || nav) {
            heng_tools_search_key(sym);
        }
        keyEvent.filterAndAccept();
        return;
    }

    // 大写锁定开启：中英切换整体禁用（Caps 期间不切模式、不弹切换提示）。
    // caps 状态只能从 rawKey 取——归一化后的 key().states() 里没有这一位。
    const bool caps_on = keyEvent.rawKey().states().test(KeyState::CapsLock);

    // Shift 独按释放 → 中英切换（ascii_mode 经 heng_set_option，含传播策略）
    if (key.isModifier()) {
        if (key.sym() == FcitxKey_Shift_L || key.sym() == FcitxKey_Shift_R) {
            if (keyEvent.isRelease()) {
                if (shift_pending_[ic]) {
                    shift_pending_[ic] = false;
                    if (caps_on) {
                        return; // 大写锁定期间 Shift 不切中英
                    }
                    heng_session_t session = sessionFor(ic);
                    if (session != 0) {
                        int cur = heng_get_option(session, "ascii_mode");
                        int next = cur == HENG_TRUE ? HENG_FALSE : HENG_TRUE;
                        heng_set_option(session, "ascii_mode", next);
                        // 不再弹「中 / 英」瞬态气泡：切换只改模式，界面零打扰。
                        auto rect = ic->cursorRect();
                        if (rect.left() != 0 || rect.top() != 0 || rect.right() != 0
                            || rect.bottom() != 0) {
                            last_x_ = rect.left();
                            last_y_ = rect.bottom();
                            last_caret_top_ = rect.top();
                        }
                        ic->updateUserInterface(UserInterfaceComponent::InputPanel);
                    }
                    keyEvent.filterAndAccept();
                }
            } else {
                shift_pending_[ic] = true;
            }
        }
        return; // 其余修饰键不进引擎
    }

    // 非修饰键打断 Shift 独按序列
    shift_pending_[ic] = false;
    if (keyEvent.isRelease()) {
        return;
    }

    // Ctrl+Shift+E / Ctrl+Shift+S：分别打开表情窗与符号窗。
    // 自绘候选窗在某些 XWayland 会话里不显示，☰ 菜单点不到 —— 给两条
    // 不依赖候选窗的入口。两窗都 NOACTIVATE、不抢焦点、常驻、由 ✕ 关闭。
    if (key.states().test(KeyState::Ctrl) && key.states().test(KeyState::Shift)) {
        if (key.sym() == FcitxKey_E || key.sym() == FcitxKey_e) {
            heng_emoji_show();
            keyEvent.filterAndAccept();
            return;
        }
        if (key.sym() == FcitxKey_S || key.sym() == FcitxKey_s) {
            heng_symbols_show();
            keyEvent.filterAndAccept();
            return;
        }
    }

    heng_session_t session = sessionFor(ic);
    if (session == 0) {
        const char *err = heng_last_error();
        std::fprintf(stderr, "[heng] 会话创建失败: %s\n", err ? err : "(null)");
        return; // 未处理 -> fcitx5 透传给应用
    }

    // 取走候选窗点击产生的提交（点击无按键事件伴随）
    drainUiCommit(ic, session);

    HengContext ctx = {0};
    ctx.data_size = sizeof(HengContext);
    char *commit = nullptr;
    int handled = heng_process_key_ex(session, static_cast<int>(key.sym()),
                                      maskFromStates(keyEvent), &commit, &ctx);
    if (!handled) {
        // 引擎不处理（数字/空组串下的退格回车/标点直通等）-> 透传给应用
        heng_free_context(&ctx);
        return;
    }
    keyEvent.filterAndAccept();

    if (commit) {
        ic->commitString(commit);
        heng_free_string(commit);
    }
    heng_free_context(&ctx);
    updateUI(ic, session);
}

void HengEngine::drainUiCommit(InputContext *ic, heng_session_t session) {
    char *text = nullptr;
    if (heng_take_ui_commit(session, &text) == HENG_TRUE && text) {
        std::fprintf(stderr, "[heng] drain commit: %s\n", text);
        ic->commitString(text);
        heng_free_string(text);
        ic->updateUserInterface(UserInterfaceComponent::InputPanel);
    }
}

void HengEngine::handleSoftKey(heng_session_t session, int keysym, int mask) {
    // core 的软键盘把 ↓/→ 定义成 0xFF53/0xFF54（与 X11 标准的
    // XK_Right=0xFF53、XK_Down=0xFF54 相反，macOS/Windows 外壳也按这个
    // 约定映射）。这里统一换算成标准 keysym，后续 uinput 与 forwardKey
    // 两条路径都按标准处理，避免「右键变下键」。
    if (keysym == 0xFF53) {
        keysym = 0xFF54;  // vkbd 的 ↓
    } else if (keysym == 0xFF54) {
        keysym = 0xFF53;  // vkbd 的 →
    }
    // 键盘自带功能键：截屏（-6）由外壳实现（core 在非 Windows 转给这里）
    if (keysym == -6) {
        open_system_screenshot();
        return;
    }
    // uinput 可用时注入真实按键：应用（含 Wayland 原生 Chrome/Electron）按
    // 普通键盘处理，方向键/F 区/回车不再依赖 forwardKey。注入的事件会再
    // 次进入本插件的 keyEvent，所以这里直接返回，避免重复上屏。
    if (uinputKeyboard().ready() && uinputKeyboard().send(keysym, mask)) {
        return;
    }
    InputContext *ic = liveInputContext(session);
    if (!ic) {
        std::fprintf(stderr, "[heng] soft ks=0x%x 会话 %llu 无对应输入上下文\n",
                     keysym, static_cast<unsigned long long>(session));
        dropSession(session);
        return;
    }
    if (keysym == -8) {
        int cur = heng_get_option(session, "ascii_mode");
        heng_set_option(session, "ascii_mode",
                        cur == HENG_TRUE ? HENG_FALSE : HENG_TRUE);
        updateUI(ic, session);
        return;
    }
    // 与 fcitx5 自带虚拟键盘（virtualkeyboard.cpp）同一条路径：
    // 构造 KeyEvent 交给 InputContext 走完整输入法链（含本插件的 keyEvent），
    // 未被消费再用 forwardKey 交回宿主。不能只自己喂 librime —— 那样宿主收不到
    // 退格/方向/回车这类「按键语义」，表现为只有字母能上屏。
    KeyStates states;
    if (mask & (1 << 0)) states |= KeyState::Shift;
    if (mask & (1 << 1)) states |= KeyState::CapsLock;
    if (mask & (1 << 2)) states |= KeyState::Ctrl;
    if (mask & (1 << 3)) states |= KeyState::Alt;
    if (mask & (1 << 6)) states |= KeyState::Super;
    Key key(static_cast<KeySym>(keysym), states);
    KeyEvent event(ic, key, false, 0);
    bool consumed = ic->keyEvent(event);
    if (!consumed) {
        // forwardKey 在部分前端（Chromium/Electron、Wayland 会话）不生效，
        // 表现就是「只有字母能上屏」。这里按文本语义兜底：
        // 可打印字符直接 commit，退格/删除走周边文本，其余才交回宿主。
        if (keysym == 0xFF08) {  // Backspace
            ic->deleteSurroundingText(-1, 1);
        } else if (keysym == 0xFFFF) {  // Delete
            ic->deleteSurroundingText(0, 1);
        } else if (keysym == 0xFF0D) {  // Return
            ic->commitString("\n");
        } else if (keysym == 0xFF09) {  // Tab
            ic->commitString("\t");
        } else if (keysym >= 0x20 && keysym <= 0x7E) {
            ic->commitString(std::string(1, static_cast<char>(keysym)));
        } else {
            ic->forwardKey(key, false);
            ic->forwardKey(key, true);
        }
    }
    std::fprintf(stderr, "[heng] soft ks=0x%x mask=0x%x sess=%llu consumed=%d\n",
                 keysym, mask, static_cast<unsigned long long>(session),
                 consumed ? 1 : 0);
    updateUI(ic, session);
}

void HengEngine::updateUI(InputContext *ic, heng_session_t session) {
    // preedit 显示语义（对齐 weasel inline_preedit）：
    // - 开（默认）：client preedit 内嵌到应用光标处，候选条只放候选
    // - 关：不推 client preedit，字母由 core 画在候选条最左侧
    //   （终端等不支持内联的应用靠此开关也能看到字母）
    const bool inline_on = heng_style_flag("inline_preedit", HENG_FALSE) == HENG_TRUE;

    auto &panel = ic->inputPanel();
    panel.reset();

    HengContext ctx = {0};
    ctx.data_size = sizeof(HengContext);
    if (inline_on && heng_get_context(session, &ctx) == HENG_TRUE && ctx.preedit) {
        panel.setClientPreedit(preeditText(ctx));
    }
    heng_free_context(&ctx);
    // updateUserInterface 只刷新 UI 管理器；client preedit 必须显式
    // updatePreedit() 才会推送 UpdateFormattedPreedit 给前端（参照
    // fcitx5-chinese-addons pinyin.cpp 的用法）。关态也要调：把空 preedit
    // 推给应用以清除残留组合串。
    ic->updatePreedit();
    ic->updateUserInterface(UserInterfaceComponent::InputPanel);

    // 自绘候选窗跟随光标（fcitx5 上报光标区域；无有效区域用上次位置）
    auto rect = ic->cursorRect();
    if (rect.left() != 0 || rect.top() != 0 || rect.right() != 0 || rect.bottom() != 0) {
        last_x_ = rect.left();
        last_y_ = rect.bottom();
        last_caret_top_ = rect.top();
    }
    // v8 ex 版：传光标行顶边，展开面板向上翻转不遮输入行
    heng_ui_sync_ex(session, last_x_, last_y_, last_caret_top_);
}

} // namespace fcitx

class HengEngineFactory : public fcitx::AddonFactory {
    fcitx::AddonInstance *create(fcitx::AddonManager *manager) override {
        return new fcitx::HengEngine(manager->instance());
    }
};

FCITX_ADDON_FACTORY(HengEngineFactory)
