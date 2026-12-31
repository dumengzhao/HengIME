#!/bin/bash
# Squirrel 测试版部署：从 Debug 构建产物生成独立身份的测试版，
# 安装到 ~/Library/Input Methods/SquirrelDev.app（用户目录，免 sudo，
# 与 /Library 下的正式版完全隔离）。
#
# 身份差异：
#   Bundle ID / 输入源 ID: im.heng.inputmethod.Squirrel.dev(.Hans)
#   IMK 连接名:            im_heng_inputmethod_Squirrel_dev_Connection
#   rime 用户目录:         ~/Library/Rime-dev（Info.plist HengRimeUserDirName）
#   显示名:                衡Dev / Heng Dev（三语言 InfoPlist.strings 品牌化）
#
# 关键约束 1 —— bundle ID 必须含 ".inputmethod." 段：
#   macOS 26/27 系统扫盘时只收录 bundle ID 里带 ".inputmethod." 的第三方输入法。
#   不含该段时 TISRegisterInputSource 仍返回 noErr，但 TIS 列表里永远没有它，
#   系统设置「+」里也看不到 —— 完全静默失败。故 dev 版用
#   im.heng.inputmethod.Squirrel.dev，而不是 im.heng.ime.Squirrel.dev。
#
# 关键约束 2 —— app 级输入法键必须齐：
#   上游 Squirrel 缺 tsInputMethodIconFileKey / tsInputMethodCharacterRepertoireKey，
#   后果是 (a) 输入源列表里 app 级条目没有图标，
#        (b) 系统无法把该输入法归入正确语言分组。
#   WeType 两个键都有。这里按同样方式补上。
#
# 关键约束 3 —— 同一个 bundle ID 在 LaunchServices 里只能有【一条】记录：
#   系统按 bundle ID 解析第三方输入法。只要 LS 里存在第二条同 ID 记录
#   （旧的 staging 副本、挪走的旧包、已删除但记录还在的死路径……），
#   解析就会产生歧义 —— 症状是「注册上了、TIS 里能看到，过一会儿自己消失，
#   甚至直接整个不见了」。所以 staging 用完要 lsregister -u，收尾还要按 ID 全量去重。
#   脚本末尾有自检：该 ID 的记录数必须为 1。
#
# 关键约束 4 —— app 包内的写权限（实测）：
#   新建文件 ✅ / cp 到【新】路径 ✅ / perl rename ✅
#   cp -f 覆盖【已有】文件 ❌ / rm ❌ / mv 覆盖 ❌ / Python open(...,"w") ❌
#   → 覆盖包内已有文件一律「落到 .new 再 perl rename」，见 put_in_bundle()。
#   → 整个旧包【不挪不删】，一律原地 ditto 覆盖（见「关键约束 5」）。
#
# 关键约束 5 —— 【不要给 app 包留备份副本】：
#   本机 `rm` 会把 app 包路由到 `~/.Trash/`，而 LaunchServices 会立刻把废纸篓里
#   那份按【同一个 bundle ID】重新注册。于是 LS 里该 ID 的记录数凭空暴涨
#   —— 实测从 1 跳到 6，再跳到 13；连不带 `.app` 后缀的备份目录
#   （stage-bak.* / stage.*）也照注册不误。
#   症状：输入源在「注册上了 ↔ 自己消失 ↔ 整个不见了」之间反复。
#   → 所以安装一律【原地 ditto 覆盖】，不 mv 备份、不 rm 旧包。
#   → 收尾必须 lsr_dedup_id 兜底，并用 lsregister_count 自检必须为 1。
#
# 已排除、不必再试的伪变量（实测均与收录无关）：
#   * 签名档位（adhoc + spctl rejected 照样收录）、entitlements 少 get-task-allow
#   * 安装位置（~/Library 与 /Library 都会被扫）
#   * com.apple.inputsources 的 AppleEnabledThirdPartyInputSources 第三方白名单
#     —— 曾误判为「不在名单就活不下来」。实测：dev 版不在该名单里，
#     照样扛过 killall TextInputMenuAgent + killall cfprefsd 的完整列表重建。
#     而且该域是系统托管 + com.apple.* 前缀受文件代理保护，根本写不进去。
set -e
# 必须指向本仓 -derivedDataPath build 的产物。曾指向 Xcode DerivedData，
# 那里是陈旧构建 → 「编译成功但装上去的包没变化」，白排查半天。
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# macOS 外壳源码已入库（platforms/macos），不再是 third_party 下的上游树
SQUIRREL_DIR="$REPO_ROOT/platforms/macos"
APP_SRC="${APP_SRC:-$SQUIRREL_DIR/build/Build/Products/Debug/Squirrel.app}"
APP_DST="$HOME/Library/Input Methods/SquirrelDev.app"
STAGING="/tmp/SquirrelDev-stage.app"
ASIDE="/tmp/heng-uninstalled"
# 2026-12-08：Squirrel.dev / Squirrel.dev2 的第三方白名单条目都被写坏（只剩 bundle 级
# Keyboard Input Method：设置里灰、删不掉、菜单看不到），该文件受 SIP + com.apple.macl
# 保护，脚本写不进去（PermissionError），系统设置 UI 也删不掉 → 只能换一个系统从未见过的
# ID，让它以「未添加」状态出现在设置 + 列表里，由系统自己写条目。
DEV_ID="im.heng.inputmethod.Squirrel.dev3"
PB=/usr/libexec/PlistBuddy
PY=/usr/bin/python3
LSR=/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister
mkdir -p "$ASIDE"

# 覆盖 app 包内【已存在】的文件：cp -f 会被文件代理拒绝
# （目标在 _CodeSignature/CodeResources 里），必须先落到同目录的 .new 新文件，
# 再用 perl rename 顶替 —— 同卷 rename 原子且放行。
put_in_bundle() {   # $1 = 源文件（任意位置）   $2 = bundle 内目标路径
  cp -f "$1" "$2.new" || return 1
  /usr/bin/perl -e 'rename($ARGV[0],$ARGV[1]) or die "rename: $!"' "$2.new" "$2"
}

# 注销某路径在 LaunchServices 里的登记（同 ID 多记录的源头就是它）
lsr_forget() {      # $1 = app 路径
  [ -n "$1" ] || return 0
  "$LSR" -u "$1" 2>/dev/null || true
  # /tmp 是 /private/tmp 的软链，两种写法都要注销
  case "$1" in
    /tmp/*) "$LSR" -u "/private$1" 2>/dev/null || true ;;
    /private/tmp/*) "$LSR" -u "${1#/private}" 2>/dev/null || true ;;
  esac
}

# 保证某个 bundle ID 在 LaunchServices 里【只剩 $2 这一条】记录：
# 注销所有「ID 相同但路径不是 $2」的记录 —— 死路径、旧 staging、挪走的旧包、
# .Trash 里的副本都算。历史事故就是这类记录造成的解析歧义。
lsr_dedup_id() {    # $1 = bundle ID   $2 = 要保留的路径
  "$LSR" -dump 2>/dev/null | /usr/bin/awk -v want="$1" -v keep="$2" '
    /^bundle id:[[:space:]]/ { cur="" }
    /^path:[[:space:]]/ { match($0,/^path:[[:space:]]+/); p=substr($0,RLENGTH+1);
      if ((i=index(p," (0x"))>0) p=substr(p,1,i-1); cur=p }
    /^identifier:[[:space:]]/ { match($0,/^identifier:[[:space:]]+/); id=substr($0,RLENGTH+1);
      sub(/[[:space:]]+$/,"",id);
      if (id == want && cur != "" && cur != keep) print cur }
  ' | sort -u | while IFS= read -r p; do
      "$LSR" -u "$p" 2>/dev/null || true
      echo "  LS 去重: 注销同 ID 的旁支记录 $p"
    done
}

# 某个 bundle ID 在 LaunchServices 里的记录条数（正常必须为 1）
# 某个 bundle ID 在 LaunchServices 里的记录条数（正常必须为 1）
lsregister_count() {   # $1 = bundle ID
  "$LSR" -dump 2>/dev/null \
    | /usr/bin/grep -c -E "^[[:space:]]*identifier:[[:space:]]+$1[[:space:]]*$" || true
}

# 1. staging：原地 ditto 覆盖（不挪旧包、不留备份，见文件头「关键约束 5」）
[ -d "$APP_SRC" ] || { echo "❌找不到构建产物：$APP_SRC"; echo "   先编译：cd platforms/macos && make debug"; exit 1; }

# core 的 dylib 会被拷进 app 的 Frameworks/。若 core 改过而这里没同步，
# 链接期会报「symbol(s) not found for architecture arm64」——
# 看起来像 Swift 写错，其实是拿到旧的 dylib。改 core 后必须先同步。
CORE_SRC="$REPO_ROOT/target/release/libheng_core.dylib"
CORE_DST="$SQUIRREL_DIR/lib/libheng_core.dylib"

# 设置页的 HTML/JS 是 include_str! 编进 core 的：ui 改了却没重编 core，
# 浏览器/窗口拿到的还是旧页面（改了半天"没生效"就是这个）。
# 同理 core/crates 里的 .rs 改了也要重编 —— 之前只盯 settings-app/ui，
# 导致「ui.rs 改完装上去还是老样子」白查半天。
if [ -f "$CORE_SRC" ]; then
  NEED_BUILD=0
  if [ -n "$(/usr/bin/find "$REPO_ROOT/core" "$REPO_ROOT/crates" -type f \( -name '*.rs' -o -name 'Cargo.toml' \) -newer "$CORE_SRC" 2>/dev/null | /usr/bin/head -1)" ]; then
    NEED_BUILD=1
  fi
  if [ -f "$REPO_ROOT/settings-app/ui/app.js" ] && \
     { [ "$REPO_ROOT/settings-app/ui/app.js" -nt "$CORE_SRC" ] || [ "$REPO_ROOT/settings-app/ui/index.html" -nt "$CORE_SRC" ]; }; then
    NEED_BUILD=1
  fi
  if [ "$NEED_BUILD" = "1" ]; then
    echo "  core 源码有更新，重编 core..."
    ( cd "$REPO_ROOT" && cargo build --release -p heng-core ) || echo "  ⚠️ core 重编失败"
  fi
fi
if [ ! -f "$CORE_SRC" ]; then
  echo "❌找不到 core：$CORE_SRC"; echo "   先编译：cargo build --release -p heng-core"; exit 1
fi
# Xcode 的 HEADER_SEARCH_PATHS 已直接指向 core/include，无需再拷贝 heng.h。
CORE_TOUCHED=0
if [ "$CORE_SRC" -nt "$CORE_DST" ]; then
  echo "  core 有更新，同步 dylib..."
  cp "$CORE_SRC" "$CORE_DST.new" && /usr/bin/perl -e 'rename($ARGV[0],$ARGV[1]) or die "rename: $!"' "$CORE_DST.new" "$CORE_DST"
  CORE_TOUCHED=1
fi
if [ "$CORE_TOUCHED" = "1" ]; then
  echo "  ✅ core 同步完成 —— 请重新编译 Squirrel（xcodebuild），本次只更新了 dylib"
  exit 2
fi

# 取字的推理库：ocr/ 是独立 crate，产物同步到 platforms/macos/lib/ 供打包。
# 源码比产物新就先编译一次；编译失败只警告，不阻断截图主流程。
OCR_LIB_SRC="$REPO_ROOT/ocr/target/release/libheng_ocr.dylib"
OCR_LIB_DST="$SQUIRREL_DIR/lib/libheng_ocr.dylib"
if [ ! -f "$OCR_LIB_DST" ]    || [ -n "$(/usr/bin/find "$REPO_ROOT/ocr" -type f \( -name '*.rs' -o -name 'Cargo.toml' \) -newer "$OCR_LIB_DST" 2>/dev/null | /usr/bin/head -1)" ]; then
  echo "  编译 heng_ocr..."
  if ( cargo build --release --manifest-path "$REPO_ROOT/ocr/Cargo.toml" >/dev/null 2>&1 ); then
    echo "  ✅ heng_ocr 编译完成"
  else
    echo "  ⚠️ heng_ocr 编译失败，本次取字功能不可用"
  fi
fi
if [ -f "$OCR_LIB_SRC" ] && { [ ! -f "$OCR_LIB_DST" ] || [ "$OCR_LIB_SRC" -nt "$OCR_LIB_DST" ]; }; then
  mkdir -p "$SQUIRREL_DIR/lib"
  cp "$OCR_LIB_SRC" "$OCR_LIB_DST.new"     && /usr/bin/perl -e 'rename($ARGV[0],$ARGV[1]) or die "rename: $!"' "$OCR_LIB_DST.new" "$OCR_LIB_DST"     && echo "  heng_ocr 已同步"
fi
SRC_BIN="$APP_SRC/Contents/MacOS/Squirrel"
NEWEST_SRC=$(/usr/bin/find "$SQUIRREL_DIR/sources" "$SQUIRREL_DIR/resources" -type f -newer "$SRC_BIN" 2>/dev/null | /usr/bin/head -3)
if [ -n "$NEWEST_SRC" ]; then
  echo "❌ 构建产物比源码旧，安装了也看不到改动。请重新编译："
  /usr/bin/echo "$NEWEST_SRC" | /usr/bin/sed 's/^/     /'
  exit 1
fi
# staging 必须每次重建：ditto 是合并，旧产物里的文件会留下来。
# 实测踩过：某次构建把 pen-cursor.png 转成了 pen-cursor.tiff，之后即使构建产物
# 只剩 PNG，staging 里那份 tiff 还在，装上去的包永远加载到旧图。
rm -rf "$STAGING"
/usr/bin/ditto "$APP_SRC" "$STAGING"

# 取字：模型（15MB）与推理库都放在 bundle 里，随包签名
if [ -d "$REPO_ROOT/platforms/macos/data/ocr" ]; then
  mkdir -p "$STAGING/Contents/SharedSupport/ocr"
  /usr/bin/ditto "$REPO_ROOT/platforms/macos/data/ocr/." "$STAGING/Contents/SharedSupport/ocr/" \
    && echo "  ocr 模型 ok"
fi

# 手写板模型（HCCR，MobileNetV2 3755 类）与取字模型互不依赖
if [ -d "$REPO_ROOT/platforms/macos/data/hw" ]; then
  mkdir -p "$STAGING/Contents/SharedSupport/hw"
  /usr/bin/ditto "$REPO_ROOT/platforms/macos/data/hw/." "$STAGING/Contents/SharedSupport/hw/" \
    && echo "  hw 手写模型 ok"
fi
# 设置助手：wry + 内嵌 HTML 的独立 app，放进 Contents/Helpers
if [ -d "$REPO_ROOT/settings-app" ]; then
  echo "  编译 heng-settings..."
  if ( cd "$REPO_ROOT/settings-app" && cargo build --release >/dev/null 2>&1 ); then
    H="$STAGING/Contents/Helpers/HengSettings.app/Contents"
    mkdir -p "$H/MacOS" "$H/Resources"
    # 助手图标与菜单栏一致：「中」字，浅灰圆角底
    ICON="${HENG_SETTINGS_ICNS:-$(dirname "$0")/icons/HengSettings.icns}"
    /usr/bin/ditto "$REPO_ROOT/settings-app/target/release/heng-settings" "$H/MacOS/heng-settings" \
      && /usr/bin/ditto "$REPO_ROOT/settings-app/Info.plist" "$H/Info.plist" \
      && { [ -f "$ICON" ] && /usr/bin/ditto "$ICON" "$H/Resources/AppIcon.icns" || true; } \
      && /usr/bin/touch "$STAGING/Contents/Helpers/HengSettings.app" \
      && echo "  设置助手 ok"
  else
    echo "  ⚠️ heng-settings 编译失败，设置继续走 Slint"
  fi
fi

if [ -f "$SQUIRREL_DIR/lib/libheng_ocr.dylib" ]; then
  mkdir -p "$STAGING/Contents/Frameworks"
  /usr/bin/ditto "$SQUIRREL_DIR/lib/libheng_ocr.dylib" "$STAGING/Contents/Frameworks/libheng_ocr.dylib" \
    && echo "  libheng_ocr.dylib ok"
fi

# Rime 方案补丁：仓库里的 patches/rime/rime-ice.schema.yaml 才是真相源，
# 但 Xcode 从 platforms/macos/data/plum/ 拷（且该目录被 gitignore）。
# 这里在签名前把补丁版同步进 staging，避免"改了补丁但装上去的是上游旧版"。
if [ -f "$REPO_ROOT/runtime/rime-shared/rime_ice.schema.yaml" ]; then
  /usr/bin/ditto \
    "$REPO_ROOT/runtime/rime-shared/rime_ice.schema.yaml" \
    "$STAGING/Contents/SharedSupport/rime_ice.schema.yaml" && echo "  rime_ice.schema.yaml 已同步（来自 patches）"
fi

# 生僻字：41448 大字表（龘/鱻/𠀀…）在雾凇里默认是注释掉的，这里统一打开。
# 装包后 staging 里的 dict 是 Xcode 从 data/plum 拷来的，可能还是上游原版，
# 所以每次装都必须在这里补一刀；用户自己的覆盖文件（部署优先读它）也一起补。
sh "$REPO_ROOT/tools/ci/enable_rare_dict.sh" \
  "$STAGING/Contents/SharedSupport/rime_ice.dict.yaml" >/dev/null 2>&1 \
  || echo "  ⚠️ 41448 未启用（staging 里的 rime_ice.dict.yaml 没找到那一行）"
if [ -f "$HOME/Library/Rime-dev/rime_ice.dict.yaml" ]; then
  sh "$REPO_ROOT/tools/ci/enable_rare_dict.sh" \
    "$HOME/Library/Rime-dev/rime_ice.dict.yaml" soft >/dev/null 2>&1 || true
fi

P="$STAGING/Contents/Info.plist"
plutil -convert xml1 "$P"
/usr/bin/perl -pi -e "s/im\\.rime\\.inputmethod\\.Squirrel/$DEV_ID/g" "$P"
/usr/libexec/PlistBuddy -c "Set :CFBundleName 衡Dev" "$P" 2>/dev/null || true
/usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName 衡Dev" "$P" 2>/dev/null || true
$PB -c "Set :InputMethodConnectionName im_heng_inputmethod_Heng_dev_Connection" "$P"
$PB -c "Set :CFBundleName 衡Dev" "$P"
$PB -c "Add :HengRimeUserDirName string Rime-dev" "$P" 2>/dev/null || $PB -c "Set :HengRimeUserDirName Rime-dev" "$P"

# 1.2 app 级输入法键（上游缺，见文件头「关键约束 2」）
$PB -c "Add :tsInputMethodIconFileKey string rime.pdf" "$P" 2>/dev/null \
  || $PB -c "Set :tsInputMethodIconFileKey rime.pdf" "$P"
if ! $PB -c "Print :tsInputMethodCharacterRepertoireKey" "$P" >/dev/null 2>&1; then
  $PB -c "Add :tsInputMethodCharacterRepertoireKey array" "$P"
fi
$PB -c "Add :tsInputMethodCharacterRepertoireKey:0 string Hans" "$P" 2>/dev/null \
  || $PB -c "Set :tsInputMethodCharacterRepertoireKey:0 Hans" "$P"
$PB -c "Add :tsInputMethodCharacterRepertoireKey:1 string Hant" "$P" 2>/dev/null \
  || $PB -c "Set :tsInputMethodCharacterRepertoireKey:1 Hant" "$P"
# `Latn`：对齐微信输入法的声明（Hans/Hant/Latn），让 TIS 把输入源标成
# IsASCIICapable=1。**这不是 HBuilderX ⌘F 失效的修法**（补上后仍失效，已实测）；
# 只是让元数据与商业输入法一致，避免系统在「ASCII 场景自动切换输入源」这类
# 判断上把我们当异类。真因见 data/squirrel.yaml 的 keyboard_layout。
$PB -c "Add :tsInputMethodCharacterRepertoireKey:2 string Latn" "$P" 2>/dev/null \
  || $PB -c "Set :tsInputMethodCharacterRepertoireKey:2 Latn" "$P"
plutil -lint "$P"

# 1.5 InfoPlist.strings：以输入源 ID 为 key 的名字必须同步到新 bundle ID，
#     否则系统取不到名字，输入源列表里会退化成显示 bundle ID。
#     Hant 的 key 直接删掉（mode 字典里也没了，留着会显示孤儿条目）。
for lp in zh-Hans zh-Hant en; do
  F="$STAGING/Contents/Resources/$lp.lproj/InfoPlist.strings"
  plutil -convert xml1 "$F"
  /usr/bin/perl -pi -e "s/im\\.rime\\.inputmethod\\.Squirrel/$DEV_ID/g" "$F"
  if [ "$lp" = "en" ]; then NAME="Heng Dev"; else NAME="衡Dev"; fi
  $PB -c "Set :CFBundleDisplayName $NAME" "$F"
  $PB -c "Set :CFBundleName $NAME" "$F"
  $PB -c "Set :$DEV_ID $NAME" "$F"
  $PB -c "Set :$DEV_ID.Hans $NAME" "$F"
  $PB -c "Delete :$DEV_ID.Hant" "$F" 2>/dev/null || true
  plutil -lint "$F"
done

# 1.6 只保留 Hans 一个 input mode：简繁切换走 librime simplification 选项
#     （core 设置窗/快捷键），不做成两个菜单条目 —— 与别家输入法一致。
#     Hant 残留会成为孤儿条目（菜单显示第二个「衡Dev」），必须删。
#     ⚠️ mode 字典嵌套在 ComponentInputModeDict 下，路径必须带前缀——
#     少了前缀 PlistBuddy 报 Does Not Exist，被 || true 吞掉 → 静默不删。
$PB -c "Delete :ComponentInputModeDict:tsInputModeListKey:$DEV_ID.Hant" "$P" 2>/dev/null \
  || $PB -c "Delete :ComponentInputModeDict:tsInputModeListKey:im.rime.inputmethod.Squirrel.Hant" "$P" 2>/dev/null \
  || true
# 可见 mode 顺序数组里的 Hant ID 同样要摘掉，否则 TIS 照旧登记孤儿输入源
$PB -c "Delete :ComponentInputModeDict:tsVisibleInputModeOrderedArrayKey" "$P" 2>/dev/null || true
$PB -c "Add :ComponentInputModeDict:tsVisibleInputModeOrderedArrayKey array" "$P" 2>/dev/null || true
$PB -c "Add :ComponentInputModeDict:tsVisibleInputModeOrderedArrayKey:0 string $DEV_ID.Hans" "$P" 2>/dev/null || true
if $PB -c "Print :ComponentInputModeDict:tsInputModeListKey:$DEV_ID.Hant" "$P" >/dev/null 2>&1; then
  echo "  ⚠️ Hant mode 条目未删净，菜单可能出现第二个衡Dev"
fi
if $PB -c "Print :ComponentInputModeDict:tsVisibleInputModeOrderedArrayKey" "$P" 2>/dev/null | /usr/bin/grep -q "$DEV_ID.Hant"; then
  echo "  ⚠️ Hant 仍在可见 mode 顺序数组里，菜单可能出现第二个衡Dev"
fi
echo "strings ok"

# 1.7 输入模式声明向微信输入法对齐（2026-11-06）
#
# 症状：HBuilderX（QtWebEngine）代码区里 ⌘F/⌘S/⌘⇧F 这类「要在编辑器里处理的」
# 快捷键全部失效，而 ⌘C/V/X/Z（Chromium 原生编辑命令）和 ⌘H（AppKit 菜单项）正常。
#
# 结论：**这两项不是修法**。它们只让元数据与微信一致（微信声明具体语言脚本、
# 且不带模式级字符集），实测改完 ⌘F 仍失效。真正的根因在宿主侧——Qt 用「当前
# 输入源」的 kTISPropertyUnicodeKeyLayoutData 构建快捷键映射表，不带布局数据
# 的输入源会让表为空。修法见 data/squirrel.yaml 的 `keyboard_layout: default`
# （→ activateServer 调 client.overrideKeyboard(ABC)）。这两项保留只为对齐声明。
#
#   tsInputModeScriptKey: smUnicodeScript → smSimpChinese
#     smUnicodeScript 是「万能 Unicode 输入法」的标记；微信这类商业输入法统一
#     声明具体语言脚本。
#   模式级 tsInputModeCharacterRepertoireKey（Hans/Hant）→ 删除（微信没有）
MODE=":ComponentInputModeDict:tsInputModeListKey:$DEV_ID.Hans"
$PB -c "Set $MODE:tsInputModeScriptKey smSimpChinese" "$P" 2>/dev/null || true
$PB -c "Delete $MODE:tsInputModeCharacterRepertoireKey" "$P" 2>/dev/null || true

# dev 图标（灰底，区别于正式版蓝底）
DEV_ICNS="${HENG_DEV_ICNS:-$(dirname "$0")/icons/HengDev.icns}"
if [ -f "$DEV_ICNS" ]; then
  put_in_bundle "$DEV_ICNS" "$STAGING/Contents/Resources/Rime.icns" && echo "  Rime.icns ok"
fi

# 菜单栏 / 输入源列表图标 rime.pdf
#   Info.plist 里 tsInputMethodIconFileKey 与三个 per-mode 的
#   tsInputMode*IconFileKey 都指向 rime.pdf，输入源列表与菜单栏显示的都是它，
#   不是 Rime.icns。上游原版是纯黑方块（实测 22x16 渲染全黑），必须替换。
#   用 gen-rime-pdf.m（CoreText 矢量字形「衡」+ 圆角徽章，16x16pt 与 WeType 一致）；
#   gen-rime-pdf.py 只作兜底——它的细白杠 16pt 下低于渲染阈值，会退化成色块。
DEV_PDF_BG="${HENG_PDF_BG:-#6E768C}"
if [ -n "$DEV_PDF_BG" ]; then
  PDF_SRC="$(dirname "$0")/gen-rime-pdf.m"
  PDF_GEN="$ASIDE/gen-rime-pdf"
  if [ ! -x "$PDF_GEN" ] || [ "$PDF_SRC" -nt "$PDF_GEN" ]; then
    /usr/bin/clang -x objective-c -framework CoreText -framework CoreGraphics \
      -framework Foundation -o "$PDF_GEN" "$PDF_SRC" 2>/dev/null \
      || echo "  ⚠️ gen-rime-pdf.m 编译失败，退回 gen-rime-pdf.py"
  fi
  PDF_TMP="$ASIDE/rime-dev.$$.pdf"
  if [ -x "$PDF_GEN" ]; then
    "$PDF_GEN" "$PDF_TMP" "$DEV_PDF_BG" \
      && put_in_bundle "$PDF_TMP" "$STAGING/Contents/Resources/rime.pdf" \
      && echo "  rime.pdf ok ($DEV_PDF_BG)"
  else
    # 绝不能退回 gen-rime-pdf.py：它生成的是不带镂空的实心色块，
    # 菜单栏 template 渲染后就是「白方块」（2026-12-03 踩过）。
    # 宁可保留包里的旧图标，也不要用坏图标覆盖。
    echo "  ❌ 缺 tools/gen-rime-pdf.m 或编译失败：保留现有 rime.pdf（不要退回 .py）"
  fi
fi

# 重签必须带 entitlements：Xcode 原产物含 disable-library-validation，
# codesign -s - 不带 --entitlements 会丢弃，系统随后无法激活该输入法。
#
# 签名身份必须固定（默认复用本机已有的自签证书），不能用 `-s -`：
# ad-hoc 的 designated requirement 锚的是 CDHash，每次编译都变，
# 系统会把新版当成另一个 app，「输入监控 / 辅助功能」授权随之失效，
# CGEventTap 直接拿不到权限。固定证书的 DR 只锚证书指纹，稳定。
ENTITLEMENTS="${HENG_ENTITLEMENTS:-$REPO_ROOT/platforms/macos/resources/Squirrel.entitlements}"
SIGN_IDENTITY="${HENG_SIGN_IDENTITY:-ClipSync Dev}"
if [[ "$(security find-identity -v -p codesigning 2>/dev/null | grep -cF "$SIGN_IDENTITY")" -gt 0 ]]; then
  codesign --force --deep -s "$SIGN_IDENTITY" --entitlements "$ENTITLEMENTS" "$STAGING" 2>/dev/null \
    && echo "  signed: $SIGN_IDENTITY"
else
  # 绝不回退 ad-hoc：ad-hoc 的 DR 锚 CDHash，每次编译都变，系统会把新版当成
  # 另一个 app，「屏幕录制 / 输入监控 / 辅助功能」授权全部失效且要重新授权。
  # 宁可安装失败，也不要悄悄降级。
  echo "  ❌ 未找到代码签名身份「$SIGN_IDENTITY」"
  echo "     可用的签名身份：" >&2
  security find-identity -v -p codesigning >&2 2>/dev/null || true
  echo "     修复：security find-identity -v -p codesigning 里挑一个，或用 HENG_SIGN_IDENTITY=xxx 指定" >&2
  exit 1
fi
echo "staging ok"
echo "  icns    : $(stat -f%z "$STAGING/Contents/Resources/Rime.icns") bytes"
echo "  rime.pdf: $(stat -f%z "$STAGING/Contents/Resources/rime.pdf") bytes"

# 只匹配开发版主程序，避免误伤命令参数里提到 SquirrelDev 的终端或脚本。
dev_input_method_pids() {
  /bin/ps -axww -o pid=,comm= | /usr/bin/awk -v exe="$APP_DST/Contents/MacOS/Squirrel" '
    { pid=$1; sub(/^[[:space:]]*[0-9]+[[:space:]]+/, ""); if ($0 == exe) print pid }'
}

# 路径相同不代表文件相同。lsof 按设备和 inode 对照进程实际映射的文件。
dev_input_method_is_current() {
  local pid="$1" binary
  for binary in MacOS/Squirrel Frameworks/libheng_core.dylib MacOS/Squirrel.debug.dylib; do
    if [ "$binary" = MacOS/Squirrel.debug.dylib ] && [ ! -f "$APP_SRC/Contents/$binary" ]; then
      continue
    fi
    /usr/sbin/lsof -an -p "$pid" -d txt -t "$APP_DST/Contents/$binary" >/dev/null 2>&1 || return 1
  done
}

# 2. 停旧 + 原地 ditto 覆盖安装
"$APP_DST/Contents/MacOS/Squirrel" --quit 2>/dev/null || true
sleep 1
/usr/bin/ditto "$STAGING" "$APP_DST"
echo "installed"

# ditto 是「合并覆盖」：旧包里存在、staging 里没有的文件会被留下
# （实测 SharedSupport/runtime/rime-user/installation.yaml），而它不在新封条里，
# codesign 立刻报 "a sealed resource is missing or invalid"。系统随后把输入法
# 图标标灰、切不过去，TIS 却仍显示 enabled/selectable —— 极难查（2026-12-08）。
# 所以装完必须自检封条，坏了就原地重签（身份与 entitlements 与 staging 一致）。
if ! codesign --verify --deep --strict "$APP_DST" >/dev/null 2>&1; then
  echo "  ⚠️ 封条失效（旧包残留文件未在新封条里），原地重签..."
  codesign --force --deep -s "$SIGN_IDENTITY" --entitlements "$ENTITLEMENTS" "$APP_DST" 2>/dev/null \
    && echo "  ✅ 重签完成" || echo "  ❌ 重签失败：文件仍可能被系统标灰"
fi
# staging 留在 /tmp 供下轮复用，但要把它从 LS 登记里摘掉，避免同 ID 两条
lsr_forget "$STAGING"
lsr_dedup_id "$DEV_ID" "$APP_DST"

# 3. register + enable
#    换了新 bundle ID 后 LS 里一条记录都没有（Xcode 只登记 build 产物路径），
#    这里显式把安装位置登记进去，否则自检「记录数必须为 1」会一直是 0。
"$LSR" -f -R -trusted "$APP_DST" >/dev/null 2>&1 || true
"$APP_DST/Contents/MacOS/Squirrel" --register-input-source

# 4. 修正 AppleEnabledInputSources
#    TISEnableInputSource 对 Input Mode 类型只改会话内存视图，不落盘；
#    Hans 必须以 "Input Mode" 条目存在于 AppleEnabledInputSources 才生效。
#    （旧版还写 Hant，双 mode 设计已废弃：简繁走 simplification 选项。）
#    另注意 plist 可能带 uchg 标志，会让所有写入被静默丢弃。
#    这里用 Python 处理：PlistBuddy 无法写含空格的 key（"Bundle ID" 会被
#    解析成 key=Bundle + type=ID），且需要先 chflags nouchg。
#    HENG_SKIP_ENABLE=1：不写 AppleEnabledInputSources，把输入源留在「未添加」状态，
#    由系统设置 → 键盘 → 输入法 → + 手动添加（白名单条目损坏时靠系统 UI 重建）。
if [ -n "${HENG_SKIP_ENABLE:-}" ]; then
  echo "  HENG_SKIP_ENABLE=1：跳过写 AppleEnabledInputSources（请用系统设置 + 添加）"
else
  "$PY" "$(dirname "$0")/heng-fix-plist.py" "$DEV_ID" || true
fi

# 5. 最后再注册一次
#    heng-fix-plist.py 结尾会重启 cfprefsd / TextInputMenuAgent，
#    会把第 3、4 步之前注册的输入源冲掉，所以必须补这一步。
"$APP_DST/Contents/MacOS/Squirrel" --register-input-source || true
if [ -z "${HENG_SKIP_ENABLE:-}" ]; then
  "$APP_DST/Contents/MacOS/Squirrel" --enable-input-source Hans || true
  # 旧版双 mode 残留的 Hant 输入源要禁用，否则菜单仍显示第二个「衡Dev」
  "$APP_DST/Contents/MacOS/Squirrel" --disable-input-source Hant || true
fi

# 6. 收尾：再兜一次 LS 去重 + 把 staging 挪出 .app 形态
#    中途 heng-fix-plist.py 会 killall cfprefsd / TextInputMenuAgent，
#    而且这期间任何对 app 包的移动都可能让 LS 补登记，所以落盘后再兜一次底。
lsr_dedup_id "$DEV_ID" "$APP_DST"
lsr_forget "$STAGING"

# 7. 自检
echo "---- 自检 ----"
N=$(lsregister_count "$DEV_ID")
echo "  LaunchServices 中 $DEV_ID 记录数: $N （必须为 1）"
if [ "$N" != "1" ]; then
  echo "  ⚠️ 记录数不为 1。常见元凶：~/.Trash 里还躺着 SquirrelDev 副本"
  echo "     （本机 rm 会把 app 包送废纸篓，LS 会把废纸篓那份也注册进来）。"
  echo "     处理：清空废纸篓后重跑本脚本。"
  echo "     排查: $LSR -dump | grep -B4 \"identifier:.*$DEV_ID\""
fi
PROBE_SRC="$(dirname "$0")/tis-probe2.c"
if [ -f "$PROBE_SRC" ]; then
  PROBE_BIN="$ASIDE/tis-probe.$$"
  if /usr/bin/clang -x objective-c -o "$PROBE_BIN" "$PROBE_SRC" \
       -framework Carbon -framework Foundation 2>/dev/null; then
    echo "  TIS 里的条目:"
    "$PROBE_BIN" 2>/dev/null | /usr/bin/grep -F "$DEV_ID" | /usr/bin/sed 's/^/    /' || true
    rm -f "$PROBE_BIN" 2>/dev/null || true
  fi
fi

# 当前输入源仍是衡时，macOS 会在 ditto 完成前自动拉起旧程序。
# 等签名和注册全部结束再检查，避免把旧设置页和旧菜单误判为更新成功。
for pid in $(dev_input_method_pids); do
  if ! dev_input_method_is_current "$pid"; then
    echo "  检测到安装期间启动的旧进程 $pid，重新加载衡 Dev"
    # 避开 Main.swift 的两秒连续启动保护。
    sleep 2.1
    "$APP_DST/Contents/MacOS/Squirrel" --quit
    sleep 1
    break
  fi
done
current_pid=""
for _ in {1..12}; do
  pids=$(dev_input_method_pids)
  if [ -z "$pids" ]; then
    open "$APP_DST" >/dev/null 2>&1 || true
  elif dev_input_method_is_current "$pids"; then
    current_pid="$pids"
    break
  fi
  sleep 0.5
done
if [ -z "$current_pid" ]; then
  echo "❌ 未能确认衡 Dev 已加载新程序和核心库，请检查进程及签名。" >&2
  exit 1
fi
echo "  已确认衡 Dev 进程 $current_pid 加载本次安装的程序和核心库"

echo "✅ HengDev ready ($DEV_ID)"
