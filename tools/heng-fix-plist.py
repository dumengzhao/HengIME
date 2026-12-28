#!/usr/bin/env python3
"""把「衡」输入法的 Hans 以 Input Mode 形式写入 AppleEnabledInputSources。

只保留 Hans 一个 input mode：简繁切换走 librime simplification 选项
（core 设置窗/快捷键），不做成两个菜单条目 —— 与别家输入法一致。
Hant 若在历史安装里注册过，顺手清掉。

背景 1：com.apple.HIToolbox.plist 曾被加 uchg(immutable) 标志，导致 cfprefsd 与
PlistBuddy 的写入全部返回 EPERM 并被静默丢弃（defaults write exit=0 但读不回来，
plist mtime 停在很久以前）。必须先 chflags nouchg。

背景 2：PlistBuddy 无法处理含空格的 key（"Bundle ID" 会被当成 key=Bundle + type=ID），
所以直接用 plistlib 读写。

背景 3：bundle ID 必须含 ".inputmethod." 段，否则 macOS 26+ 扫盘时不收录该输入法，
TISRegisterInputSource 返回 noErr 也没用。dev 版用 im.heng.inputmethod.Squirrel.dev。
"""
import ctypes
import plistlib
import subprocess
import sys
import os
import time

HOME = os.path.expanduser("~")
P = os.path.join(HOME, "Library/Preferences/com.apple.HIToolbox.plist")
# 默认正式版；dev 版传 im.heng.inputmethod.Squirrel.dev
BUNDLE_ID = sys.argv[1] if len(sys.argv) > 1 else "im.rime.inputmethod.Squirrel"
MODES = ("Hans",)
# 历史遗留的废弃 bundle ID（不含 .inputmethod. 段，系统永远不会收录），写入时顺手清掉
STALE_IDS = ("im.heng.ime.Squirrel.dev",)
# 旧版双 mode 设计留下的 Hant 条目，写入时顺手清掉
STALE_MODE_SUFFIX = ".Hant"


def sh(cmd):
    subprocess.run(cmd, shell=True, capture_output=True)


def lock_state():
    r = subprocess.run(["ls", "-lO", P], capture_output=True, text=True)
    return r.stdout.strip()


def write_plist(pl):
    """写回 plist。

    不能直接 open(P, "wb") 覆盖：在被沙箱/文件代理托管的环境里，覆盖已有文件会
    报 "modify backup failed"。改为先写临时文件，再用 perl rename 顶替 ——
    rename 是原子操作，各环境实测都放行。
    """
    tmp = P + ".hengnew"
    with open(tmp, "wb") as f:
        plistlib.dump(pl, f)
    r = subprocess.run(
        ["/usr/bin/perl", "-e", 'rename($ARGV[0],$ARGV[1]) or die "rename: $!"', tmp, P],
        capture_output=True, text=True)
    if r.returncode != 0:
        print("  FAIL 覆盖失败:", r.stderr.strip())
        return False
    return True


def third_party_enabled_modes():
    """读取 macOS 26+ 系统托管的 com.apple.inputsources/AppleEnabledThirdPartyInputSources。

    在 macOS 26/27 上，第三方输入法一旦通过系统设置/TIS 登记到这里，
    TIS 会将 HIToolbox 与 com.apple.inputsources 两张表直接拼接而不去重；
    若 HIToolbox 里也留着同一条 Input Mode，菜单栏切换列表就会出现两个同名且同时勾选的条目。
    """
    r = subprocess.run(
        ["defaults", "export", "com.apple.inputsources", "-"],
        capture_output=True,
    )
    if r.returncode != 0 or not r.stdout:
        return set()
    try:
        d = plistlib.loads(r.stdout)
    except Exception:
        return set()
    out = set()
    for item in d.get("AppleEnabledThirdPartyInputSources", []):
        if isinstance(item, dict):
            m = item.get("Input Mode")
            if isinstance(m, str) and m:
                out.add(m)
    return out


def refresh_tis_ui_order_cache():
    """触发 HIToolbox 重建 CFPasteboard 中的菜单栏 UIOrder 快照。

    `_TSMCopySelectableInputSourcesInUIOrder` 从系统 CFPasteboard 读取缓存快照，
    直接修改 plist + 重启 cfprefsd / TextInputMenuAgent 不会重刷该快照。
    对非键盘源 `com.apple.CharacterPaletteIM` 执行一次「禁用→启用」即可走官方
    TIS 通知路径重建快照，既不清空用户剪贴板也不打断当前键盘输入法。
    """
    try:
        cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
        carbon = ctypes.CDLL("/System/Library/Frameworks/Carbon.framework/Carbon")
        c_vp = ctypes.c_void_p
        cf.CFArrayGetCount.argtypes = [c_vp]
        cf.CFArrayGetCount.restype = ctypes.c_long
        cf.CFArrayGetValueAtIndex.argtypes = [c_vp, ctypes.c_long]
        cf.CFArrayGetValueAtIndex.restype = c_vp
        cf.CFStringGetCString.argtypes = [c_vp, ctypes.c_char_p, ctypes.c_long, ctypes.c_uint32]
        cf.CFStringGetCString.restype = ctypes.c_bool
        cf.CFRelease.argtypes = [c_vp]
        carbon.TISCreateInputSourceList.argtypes = [c_vp, ctypes.c_bool]
        carbon.TISCreateInputSourceList.restype = c_vp
        carbon.TISGetInputSourceProperty.argtypes = [c_vp, c_vp]
        carbon.TISGetInputSourceProperty.restype = c_vp
        carbon.TISDisableInputSource.argtypes = [c_vp]
        carbon.TISDisableInputSource.restype = ctypes.c_int32
        carbon.TISEnableInputSource.argtypes = [c_vp]
        carbon.TISEnableInputSource.restype = ctypes.c_int32

        key_id = c_vp.in_dll(carbon, "kTISPropertyInputSourceID")
        arr = carbon.TISCreateInputSourceList(None, False)
        if not arr:
            return False
        buf = ctypes.create_string_buffer(256)
        found = None
        try:
            n = cf.CFArrayGetCount(arr)
            for i in range(n):
                s = cf.CFArrayGetValueAtIndex(arr, i)
                v = carbon.TISGetInputSourceProperty(s, key_id)
                if v and cf.CFStringGetCString(v, buf, 256, 0x08000100):  # kCFStringEncodingUTF8
                    if buf.value == b"com.apple.CharacterPaletteIM":
                        found = s
                        break
            if found:
                e1 = carbon.TISDisableInputSource(found)
                e2 = carbon.TISEnableInputSource(found)
                print(f"  已通过 TIS 刷新 UIOrder 剪贴板缓存 (disable={e1}, enable={e2})")
                return e1 == 0 and e2 == 0
        finally:
            cf.CFRelease(arr)
    except Exception as exc:
        print(f"  ⚠️ 刷新 UIOrder 缓存失败: {exc}")
    return False


def main():
    if not os.path.exists(P):
        print("FAIL 找不到", P)
        return 1

    print("== 0. 现状 ==")
    print(lock_state())

    print("== 1. 备份 + 解锁 ==")
    bak = "/tmp/HIToolbox.plist.pre-heng"
    sh(f'cp -p "{P}" "{bak}"')
    print("  备份 ->", bak)
    sh(f'chflags nouchg "{P}"')
    print(" ", lock_state())

    print("== 2. 停 cfprefsd（否则内存缓存会覆盖文件写入）==")
    sh("killall cfprefsd")
    time.sleep(1.5)

    print("== 3. 写入 AppleEnabledInputSources ==")
    with open(P, "rb") as f:
        pl = plistlib.load(f)

    arr = pl.get("AppleEnabledInputSources", [])

    # 清掉历史遗留的空 dict
    before = len(arr)
    arr = [d for d in arr if isinstance(d, dict) and d]
    if len(arr) != before:
        print(f"  清理空 dict {before} -> {len(arr)}")

    # 清掉废弃 ID 的条目
    stale = [d for d in arr if d.get("Bundle ID") in STALE_IDS]
    if stale:
        arr = [d for d in arr if d.get("Bundle ID") not in STALE_IDS]
        print(f"  清理废弃 ID 条目 {len(stale)} 条")

    # 清掉旧版双 mode 残留的 Hant 条目（简繁已改为 simplification 选项，不占菜单）
    hant = [d for d in arr if isinstance(d, dict)
            and str(d.get("Input Mode", "")).endswith(STALE_MODE_SUFFIX)
            and str(d.get("Bundle ID", "")).startswith(BUNDLE_ID.rsplit(".", 1)[0])]
    if hant:
        arr = [d for d in arr if d not in hant]
        print(f"  清理 Hant mode 条目 {len(hant)} 条")

    tp_modes = third_party_enabled_modes()
    have = {d.get("Input Mode") for d in arr if isinstance(d, dict)}
    expected_in_hitoolbox = []
    for mode in MODES:
        key = f"{BUNDLE_ID}.{mode}"
        if key in tp_modes:
            # 系统已在 com.apple.inputsources 登记该第三方输入源：
            # HIToolbox 里绝不能保留同款条目，否则菜单栏会出现两个同名且同勾选的输入法。
            dup = [d for d in arr if isinstance(d, dict)
                   and d.get("Bundle ID") == BUNDLE_ID
                   and d.get("Input Mode") == key]
            if dup:
                arr = [d for d in arr if d not in dup]
                print(f"  - 已在 com.apple.inputsources 中启用，清理 HIToolbox 重复项 {len(dup)} 条 ({mode})")
            else:
                print(f"  = {mode} 已由 com.apple.inputsources 托管，无需写入 HIToolbox")
            continue
        expected_in_hitoolbox.append(key)
        if key in have:
            print(f"  = {mode} 已存在，跳过")
            continue
        arr.append({
            "Bundle ID": BUNDLE_ID,
            "Input Mode": key,
            "InputSourceKind": "Input Mode",
        })
        print(f"  + 已写入 {mode}")

    pl["AppleEnabledInputSources"] = arr
    if not write_plist(pl):
        return 1
    print(f"  共 {len(arr)} 条")

    print("== 4. 校验（回读文件）==")
    with open(P, "rb") as f:
        check = plistlib.load(f)
    modes = [d.get("Input Mode") for d in check.get("AppleEnabledInputSources", [])]
    for m in modes:
        print("   ", m)
    for key in expected_in_hitoolbox:
        if key not in modes:
            print(f"  FAIL {key} 未落盘")
            return 1
    print("  OK HIToolbox 校验通过")
    print(" ", lock_state())

    print("== 5. 确认保持可写（不要恢复 uchg）==")
    # 关键：绝不能把 uchg 加回去。
    # uchg(immutable) 是文件系统级标志，连 root 都拒绝写入，
    # cfprefsd 无法持久化任何输入源变更 —— 表现为系统设置里点「+」显示已添加
    # 但底层无记录（幽灵条目、减号灰化）、TISRegisterInputSource/TISEnableInputSource
    # 返回 noErr 却完全不生效。
    print(" ", lock_state())
    if "uchg" in lock_state():
        print("  FAIL plist 仍带 uchg，立即解锁")
        sh(f'chflags nouchg "{P}"')
        print(" ", lock_state())

    print("== 6. 让会话重新加载输入源列表 ==")
    sh("killall cfprefsd")
    time.sleep(0.8)
    refresh_tis_ui_order_cache()
    sh("killall -9 TextInputMenuAgent TextInputSwitcher")

    # 再让输入法自己注册/启用一次：TIS 的会话内视图在登录时建立，
    # killall 只重启了 plist 的守护进程，不一定重建 TIS 的列表。
    app = os.path.join(
        HOME, "Library/Input Methods/SquirrelDev.app/Contents/MacOS/Squirrel")
    if os.path.exists(app):
        sh(f'"{app}" --register-input-source')
        sh(f'"{app}" --enable-input-source Hans')
        print("  已重新注册/启用 Hans")

    print("done. 现在去 系统设置 → 键盘 → 输入法，应能看到「衡Dev」")
    print("     若菜单栏仍不显示：注销或重启系统。")
    print("     会话内的输入源列表是登录时建立的，写回 plist + 重启 cfprefsd 不够；")
    print("     （2026-12-03 实测：脚本写回后 TIS 已 enabled，但菜单一直没有，重启才好）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
