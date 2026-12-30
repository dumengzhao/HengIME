/*
 * HengIME X11 键码与修饰位定义（纯头文件，不依赖 librime）。
 * 修饰位与 X11 / IBus / heng-core C ABI 保持一致。
 */
#ifndef HENG_KEY_TABLE_H_
#define HENG_KEY_TABLE_H_

#if defined(__has_include) && __has_include(<X11/keysym.h>)
#include <X11/keysym.h>
#endif

typedef enum {
  kShiftMask = 1 << 0,
  kLockMask = 1 << 1,
  kControlMask = 1 << 2,
  kMod1Mask = 1 << 3,
  kAltMask = kMod1Mask,
  kMod2Mask = 1 << 4,
  kMod3Mask = 1 << 5,
  kMod4Mask = 1 << 6,
  kMod5Mask = 1 << 7,
  kButton1Mask = 1 << 8,
  kButton2Mask = 1 << 9,
  kButton3Mask = 1 << 10,
  kButton4Mask = 1 << 11,
  kButton5Mask = 1 << 12,

  kHandledMask = 1 << 24,
  kForwardMask = 1 << 25,
  kIgnoredMask = kForwardMask,

  kSuperMask = 1 << 26,
  kHyperMask = 1 << 27,
  kMetaMask = 1 << 28,

  kReleaseMask = 1 << 30,

  kModifierMask = 0x5f001fff
} RimeModifier;

#endif /* HENG_KEY_TABLE_H_ */
