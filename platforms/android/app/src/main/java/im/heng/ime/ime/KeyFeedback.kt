package im.heng.ime.ime

import android.media.AudioAttributes
import android.os.Build
import android.os.VibrationEffect
import android.os.Vibrator
import android.provider.Settings
import android.view.HapticFeedbackConstants
import android.view.View

object KeyFeedback {
    val levels = listOf("很轻", "轻柔", "适中", "较强", "强烈")
    private val durations = longArrayOf(6, 10, 15, 21, 28)
    private val amplitudes = intArrayOf(40, 75, 120, 180, 255)
    private val usage = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_ASSISTANCE_SONIFICATION).build()

    @Suppress("DEPRECATION")
    fun play(view: View, strength: Int) {
        val context = view.context
        if (!view.isHapticFeedbackEnabled ||
            Settings.System.getInt(context.contentResolver, Settings.System.HAPTIC_FEEDBACK_ENABLED, 1) == 0) return
        val index = strength.coerceIn(1, 5) - 1
        val vibrator = context.getSystemService(Vibrator::class.java)
        if (vibrator == null || !vibrator.hasVibrator()) {
            view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
            return
        }
        try {
            if (Build.VERSION.SDK_INT >= 26) {
                val amplitude = if (vibrator.hasAmplitudeControl()) amplitudes[index] else VibrationEffect.DEFAULT_AMPLITUDE
                vibrator.vibrate(VibrationEffect.createOneShot(durations[index], amplitude), usage)
            } else {
                vibrator.vibrate(durations[index], usage)
            }
        } catch (_: SecurityException) {
            view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        }
    }
}
