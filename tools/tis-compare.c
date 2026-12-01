// 对比输入源的 TIS 属性，用于找出「为什么微信输入法能让 Qt 转发按键，
// 而鼠须管/衡不能」——Qt 的 QShortcutMap 与按键转发判定都读这些属性。
//
// 编译：clang -x objective-c -fobjc-arc -framework Carbon -framework Foundation \
//         -o tis-compare tools/tis-compare.c
// 运行：./tis-compare

#include <Carbon/Carbon.h>
#include <stdio.h>
#include <string.h>

/// 打印一个 CF 值的可读形式。nil 也照实打印 —— 「有没有这个属性」
/// 本身就是关键信息（比如 UnicodeKeyLayoutData 为 nil 的输入源，
/// Qt 建不出快捷键映射表）。
static void dumpValue(CFTypeRef v) {
  if (!v) {
    printf("(nil)");
    return;
  }
  CFTypeID t = CFGetTypeID(v);
  if (t == CFBooleanGetTypeID()) {
    printf("%s", CFBooleanGetValue((CFBooleanRef)v) ? "true" : "false");
  } else if (t == CFStringGetTypeID()) {
    char buf[2048];
    if (CFStringGetCString((CFStringRef)v, buf, sizeof(buf), kCFStringEncodingUTF8)) {
      printf("\"%s\"", buf);
    } else {
      printf("<unprintable string>");
    }
  } else if (t == CFNumberGetTypeID()) {
    long n = 0;
    CFNumberGetValue((CFNumberRef)v, kCFNumberLongType, &n);
    printf("%ld", n);
  } else if (t == CFArrayGetTypeID()) {
    CFIndex n = CFArrayGetCount((CFArrayRef)v);
    printf("[");
    for (CFIndex i = 0; i < n; i++) {
      if (i) printf(", ");
      dumpValue(CFArrayGetValueAtIndex((CFArrayRef)v, i));
    }
    printf("]");
  } else if (t == CFDataGetTypeID()) {
    printf("<data %ld bytes>", (long)CFDataGetLength((CFDataRef)v));
  } else if (t == CFURLGetTypeID()) {
    CFStringRef s = CFURLGetString((CFURLRef)v);
    dumpValue(s);
    CFRelease(s);
  } else if (t == CFDictionaryGetTypeID()) {
    printf("<dict %ld keys>", (long)CFDictionaryGetCount((CFDictionaryRef)v));
  } else {
    printf("<type %lu>", (unsigned long)t);
  }
}

typedef struct {
  const char *label;
  CFStringRef key;
} Prop;

int main(void) {
  // 要对比的输入源：我们、微信、系统拼音（已知能用）、纯键盘布局（参照）
  const char *targets[] = {
    "im.heng.inputmethod.Squirrel.dev.Hans",
    "com.tencent.inputmethod.wetype.pinyin",
    "com.apple.inputmethod.SCIM.ITABC",
    "com.apple.keylayout.ABC",
  };
  const int targetCount = (int)(sizeof(targets) / sizeof(targets[0]));

  Prop props[] = {
    {"输入源类型", kTISPropertyInputSourceType},
    {"类别", kTISPropertyInputSourceCategory},
    {"已启用", kTISPropertyInputSourceIsEnabled},
    {"可启用", kTISPropertyInputSourceIsEnableCapable},
    {"可选中", kTISPropertyInputSourceIsSelectCapable},
    {"**ASCII 能力**", kTISPropertyInputSourceIsASCIICapable},
    {"语言列表", kTISPropertyInputSourceLanguages},
    {"**键盘布局数据**", kTISPropertyUnicodeKeyLayoutData},
    {"图标 URL", kTISPropertyIconImageURL},
    {"InputModeID", kTISPropertyInputModeID},
    {"本地化名", kTISPropertyLocalizedName},
    // 下面几个不是公开常量，但 Info.plist 里会写，Qt 也可能读
    {"字符集声明", CFSTR("tsInputMethodCharacterRepertoireKey")},
    {"主脚本", CFSTR("tsInputModePrimaryInScriptKey")},
    {"脚本", CFSTR("tsInputModeScriptKey")},
    {"是否输入法", CFSTR("TSInputMethodIsCharacterRepertoire")},
  };
  const int propCount = (int)(sizeof(props) / sizeof(props[0]));

  CFArrayRef list = TISCreateInputSourceList(NULL, false);
  if (!list) {
    printf("TISCreateInputSourceList 返回 nil\n");
    return 1;
  }

  for (int t = 0; t < targetCount; t++) {
    TISInputSourceRef found = NULL;
    for (CFIndex i = 0; i < CFArrayGetCount(list); i++) {
      TISInputSourceRef src = (TISInputSourceRef)CFArrayGetValueAtIndex(list, i);
      CFStringRef sid = (CFStringRef)TISGetInputSourceProperty(src, kTISPropertyInputSourceID);
      if (!sid) continue;
      char buf[512];
      if (CFStringGetCString(sid, buf, sizeof(buf), kCFStringEncodingUTF8) &&
          strcmp(buf, targets[t]) == 0) {
        found = src;
        break;
      }
    }

    printf("\n========== %s ==========\n", targets[t]);
    if (!found) {
      printf("  (未注册)\n");
      continue;
    }
    for (int p = 0; p < propCount; p++) {
      CFTypeRef v = TISGetInputSourceProperty(found, props[p].key);
      printf("  %-22s : ", props[p].label);
      dumpValue(v);
      printf("\n");
    }
  }

  CFRelease(list);
  return 0;
}
