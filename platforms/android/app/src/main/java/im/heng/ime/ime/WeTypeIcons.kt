package im.heng.ime.ime

import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorFilter
import android.graphics.LinearGradient
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.PorterDuff
import android.graphics.PorterDuffXfermode
import android.graphics.RectF
import android.graphics.Shader
import android.graphics.drawable.Drawable

enum class WeIcon {
    BACKSPACE,
    CHEVRON_DOWN,
    CHEVRON_UP,
    CHECK,
    BACK_ARROW,
    SLIDERS,
    SMILEY,
    GRID_9,
    CUSTOMIZE,
    CLIPBOARD,
    PHRASES,
    HEIGHT_ADJUST,
    SPARKLE,
    SYNC_SEND,
    HAPTIC,
    CLOCK,
    FLOWER,
    CAKE,
    BALL,
    SYMBOLS,
    FLAG,
    EMOJI_SPARK,
    SHIFT,
    SHIFT_LOCK
}

/**
 * Crisp DPI-independent minimalist line-art icons matching WeType screenshots.
 */
class WeIconDrawable(
    private val icon: WeIcon,
    private val tintColor: Int,
    private val strokeDp: Float = 1.9f,
    private val density: Float = 3f,
    private val sizePx: Int = (24f * density + 0.5f).toInt()
) : Drawable() {

    override fun getIntrinsicWidth(): Int = sizePx

    override fun getIntrinsicHeight(): Int = sizePx

    private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = tintColor
        style = Paint.Style.STROKE
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
        strokeWidth = strokeDp * density
    }

    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = tintColor
        style = Paint.Style.FILL
    }

    override fun draw(canvas: Canvas) {
        val b = bounds
        val size = minOf(b.width(), b.height()).toFloat()
        if (size <= 0f) return
        val cx = b.exactCenterX()
        val cy = b.exactCenterY()
        val u = size / 24f // 24x24 virtual viewport
        canvas.save()
        canvas.translate(cx - 12f * u, cy - 12f * u)

        when (icon) {
            WeIcon.BACKSPACE -> {
                val p = Path().apply {
                    moveTo(8.5f * u, 6.2f * u)
                    lineTo(20.0f * u, 6.2f * u)
                    quadTo(21.4f * u, 6.2f * u, 21.4f * u, 7.6f * u)
                    lineTo(21.4f * u, 16.4f * u)
                    quadTo(21.4f * u, 17.8f * u, 20.0f * u, 17.8f * u)
                    lineTo(8.5f * u, 17.8f * u)
                    lineTo(3.2f * u, 12.0f * u)
                    close()
                }
                canvas.drawPath(p, strokePaint)
                canvas.drawLine(12.2f * u, 9.6f * u, 16.6f * u, 14.4f * u, strokePaint)
                canvas.drawLine(16.6f * u, 9.6f * u, 12.2f * u, 14.4f * u, strokePaint)
            }
            WeIcon.CHEVRON_DOWN -> {
                val p = Path().apply {
                    moveTo(6.5f * u, 9.5f * u)
                    lineTo(12f * u, 15.0f * u)
                    lineTo(17.5f * u, 9.5f * u)
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.CHEVRON_UP -> {
                val p = Path().apply {
                    moveTo(6.5f * u, 14.8f * u)
                    lineTo(12f * u, 9.3f * u)
                    lineTo(17.5f * u, 14.8f * u)
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.CHECK -> {
                val p = Path().apply {
                    moveTo(5.8f * u, 12.3f * u)
                    lineTo(10.2f * u, 16.7f * u)
                    lineTo(18.5f * u, 7.8f * u)
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.BACK_ARROW -> {
                canvas.drawLine(6.0f * u, 12f * u, 18.5f * u, 12f * u, strokePaint)
                val p = Path().apply {
                    moveTo(11.0f * u, 7.0f * u)
                    lineTo(6.0f * u, 12f * u)
                    lineTo(11.0f * u, 17.0f * u)
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.SLIDERS -> {
                canvas.drawLine(4.5f * u, 8.2f * u, 19.5f * u, 8.2f * u, strokePaint)
                canvas.drawLine(4.5f * u, 15.8f * u, 19.5f * u, 15.8f * u, strokePaint)
                canvas.drawCircle(9.5f * u, 8.2f * u, 2.1f * u, fillPaint)
                canvas.drawCircle(15.0f * u, 15.8f * u, 2.1f * u, fillPaint)
            }
            WeIcon.SMILEY -> {
                canvas.drawCircle(12f * u, 12f * u, 8.6f * u, strokePaint)
                canvas.drawCircle(9.0f * u, 10.0f * u, 1.15f * u, fillPaint)
                canvas.drawCircle(15.0f * u, 10.0f * u, 1.15f * u, fillPaint)
                val mouth = RectF(7.6f * u, 8.2f * u, 16.4f * u, 16.6f * u)
                canvas.drawArc(mouth, 20f, 140f, false, strokePaint)
            }
            WeIcon.EMOJI_SPARK -> {
                canvas.drawCircle(12.2f * u, 13.0f * u, 1.4f * u, fillPaint)
                val arc = RectF(8.0f * u, 11.2f * u, 16.4f * u, 18.2f * u)
                canvas.drawArc(arc, 20f, 140f, false, strokePaint)
                val brow = RectF(13.2f * u, 7.6f * u, 18.6f * u, 11.2f * u)
                canvas.drawArc(brow, 200f, 140f, false, strokePaint)
                // Small sparkle at top-left
                canvas.drawLine(7.4f * u, 6.2f * u, 7.4f * u, 10.2f * u, strokePaint)
                canvas.drawLine(5.4f * u, 8.2f * u, 9.4f * u, 8.2f * u, strokePaint)
            }
            WeIcon.GRID_9 -> {
                val coords = floatArrayOf(6.5f, 12f, 17.5f)
                for (y in coords) {
                    for (x in coords) {
                        canvas.drawRoundRect(
                            RectF((x - 1.55f) * u, (y - 1.55f) * u, (x + 1.55f) * u, (y + 1.55f) * u),
                            0.8f * u, 0.8f * u, fillPaint
                        )
                    }
                }
            }
            WeIcon.CUSTOMIZE -> {
                val arc = RectF(7.5f * u, 6.2f * u, 19.5f * u, 18.5f * u)
                canvas.drawArc(arc, 145f, 130f, false, strokePaint)
                canvas.drawLine(14.0f * u, 13.0f * u, 19.0f * u, 13.0f * u, strokePaint)
                canvas.drawLine(16.5f * u, 10.5f * u, 16.5f * u, 15.5f * u, strokePaint)
                canvas.drawLine(6.8f * u, 7.2f * u, 6.8f * u, 11.4f * u, strokePaint)
                canvas.drawLine(4.7f * u, 9.3f * u, 8.9f * u, 9.3f * u, strokePaint)
            }
            WeIcon.CLIPBOARD -> {
                canvas.drawRoundRect(RectF(6.2f * u, 5.8f * u, 17.8f * u, 19.6f * u), 2.0f * u, 2.0f * u, strokePaint)
                canvas.drawRoundRect(RectF(9.2f * u, 4.0f * u, 14.8f * u, 7.2f * u), 1.0f * u, 1.0f * u, strokePaint)
                canvas.drawLine(9.0f * u, 11.0f * u, 15.0f * u, 11.0f * u, strokePaint)
                canvas.drawLine(9.0f * u, 14.8f * u, 13.5f * u, 14.8f * u, strokePaint)
            }
            WeIcon.PHRASES -> {
                val p = Path().apply {
                    moveTo(12f * u, 4.5f * u)
                    lineTo(18.8f * u, 8.3f * u)
                    lineTo(18.8f * u, 15.7f * u)
                    lineTo(12f * u, 19.5f * u)
                    lineTo(5.2f * u, 15.7f * u)
                    lineTo(5.2f * u, 8.3f * u)
                    close()
                }
                canvas.drawPath(p, strokePaint)
                canvas.drawLine(5.2f * u, 8.3f * u, 12f * u, 12.1f * u, strokePaint)
                canvas.drawLine(18.8f * u, 8.3f * u, 12f * u, 12.1f * u, strokePaint)
                canvas.drawLine(12f * u, 12.1f * u, 12f * u, 19.5f * u, strokePaint)
            }
            WeIcon.HEIGHT_ADJUST -> {
                canvas.drawRoundRect(RectF(5.5f * u, 5.2f * u, 18.5f * u, 18.8f * u), 2.0f * u, 2.0f * u, strokePaint)
                canvas.drawLine(12f * u, 8.0f * u, 12f * u, 16.0f * u, strokePaint)
                canvas.drawLine(9.5f * u, 10.3f * u, 12f * u, 7.8f * u, strokePaint)
                canvas.drawLine(14.5f * u, 10.3f * u, 12f * u, 7.8f * u, strokePaint)
                canvas.drawLine(9.5f * u, 13.7f * u, 12f * u, 16.2f * u, strokePaint)
                canvas.drawLine(14.5f * u, 13.7f * u, 12f * u, 16.2f * u, strokePaint)
            }
            WeIcon.SPARKLE -> {
                val p = Path().apply {
                    moveTo(12f * u, 4.5f * u)
                    quadTo(12.8f * u, 11.2f * u, 19.5f * u, 12f * u)
                    quadTo(12.8f * u, 12.8f * u, 12f * u, 19.5f * u)
                    quadTo(11.2f * u, 12.8f * u, 4.5f * u, 12f * u)
                    quadTo(11.2f * u, 11.2f * u, 12f * u, 4.5f * u)
                    close()
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.SYNC_SEND -> {
                val p = Path().apply {
                    moveTo(4.5f * u, 11.5f * u)
                    lineTo(19.2f * u, 5.2f * u)
                    lineTo(14.8f * u, 19.0f * u)
                    lineTo(11.2f * u, 13.5f * u)
                    close()
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.HAPTIC -> {
                canvas.drawRoundRect(RectF(8.6f * u, 5.6f * u, 15.4f * u, 18.4f * u), 1.6f * u, 1.6f * u, strokePaint)
                canvas.drawLine(5.4f * u, 8.2f * u, 5.4f * u, 15.8f * u, strokePaint)
                canvas.drawLine(18.6f * u, 8.2f * u, 18.6f * u, 15.8f * u, strokePaint)
            }
            WeIcon.CLOCK -> {
                canvas.drawCircle(12f * u, 12f * u, 8.2f * u, strokePaint)
                canvas.drawLine(12f * u, 7.6f * u, 12f * u, 12f * u, strokePaint)
                canvas.drawLine(12f * u, 12f * u, 15.4f * u, 14.0f * u, strokePaint)
            }
            WeIcon.FLOWER -> {
                canvas.drawCircle(12f * u, 12f * u, 2.3f * u, strokePaint)
                canvas.drawCircle(12f * u, 7.2f * u, 2.4f * u, strokePaint)
                canvas.drawCircle(12f * u, 16.8f * u, 2.4f * u, strokePaint)
                canvas.drawCircle(7.4f * u, 12f * u, 2.4f * u, strokePaint)
                canvas.drawCircle(16.6f * u, 12f * u, 2.4f * u, strokePaint)
            }
            WeIcon.CAKE -> {
                canvas.drawRoundRect(RectF(5.5f * u, 11.2f * u, 18.5f * u, 18.6f * u), 1.6f * u, 1.6f * u, strokePaint)
                canvas.drawLine(9.0f * u, 7.2f * u, 9.0f * u, 11.0f * u, strokePaint)
                canvas.drawLine(12f * u, 6.4f * u, 12f * u, 11.0f * u, strokePaint)
                canvas.drawLine(15.0f * u, 7.2f * u, 15.0f * u, 11.0f * u, strokePaint)
            }
            WeIcon.BALL -> {
                canvas.drawCircle(12f * u, 12f * u, 8.2f * u, strokePaint)
                canvas.drawLine(4.0f * u, 12f * u, 20.0f * u, 12f * u, strokePaint)
                canvas.drawLine(12f * u, 4.0f * u, 12f * u, 20.0f * u, strokePaint)
            }
            WeIcon.SYMBOLS -> {
                canvas.drawLine(6.0f * u, 9.0f * u, 18.0f * u, 9.0f * u, strokePaint)
                canvas.drawLine(6.0f * u, 15.0f * u, 18.0f * u, 15.0f * u, strokePaint)
                canvas.drawLine(9.5f * u, 5.5f * u, 8.2f * u, 18.5f * u, strokePaint)
                canvas.drawLine(15.8f * u, 5.5f * u, 14.5f * u, 18.5f * u, strokePaint)
            }
            WeIcon.FLAG -> {
                canvas.drawLine(7.0f * u, 5.0f * u, 7.0f * u, 19.2f * u, strokePaint)
                val p = Path().apply {
                    moveTo(7.0f * u, 5.6f * u)
                    lineTo(17.5f * u, 7.6f * u)
                    lineTo(17.5f * u, 13.6f * u)
                    lineTo(7.0f * u, 12.6f * u)
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.SHIFT -> {
                val p = Path().apply {
                    moveTo(12f * u, 5.0f * u)
                    lineTo(19.2f * u, 12.8f * u)
                    lineTo(15.2f * u, 12.8f * u)
                    lineTo(15.2f * u, 18.8f * u)
                    lineTo(8.8f * u, 18.8f * u)
                    lineTo(8.8f * u, 12.8f * u)
                    lineTo(4.8f * u, 12.8f * u)
                    close()
                }
                canvas.drawPath(p, strokePaint)
            }
            WeIcon.SHIFT_LOCK -> {
                val p = Path().apply {
                    moveTo(12f * u, 4.4f * u)
                    lineTo(19.2f * u, 11.8f * u)
                    lineTo(15.2f * u, 11.8f * u)
                    lineTo(15.2f * u, 16.2f * u)
                    lineTo(8.8f * u, 16.2f * u)
                    lineTo(8.8f * u, 11.8f * u)
                    lineTo(4.8f * u, 11.8f * u)
                    close()
                }
                canvas.drawPath(p, fillPaint)
                canvas.drawLine(8.2f * u, 19.2f * u, 15.8f * u, 19.2f * u, strokePaint)
            }
        }
        canvas.restore()
    }

    override fun setAlpha(alpha: Int) {
        strokePaint.alpha = alpha
        fillPaint.alpha = alpha
    }

    override fun setColorFilter(colorFilter: ColorFilter?) {
        strokePaint.colorFilter = colorFilter
        fillPaint.colorFilter = colorFilter
    }

    @Deprecated("Deprecated in Java")
    override fun getOpacity(): Int = PixelFormat.TRANSLUCENT
}

/**
 * T1 Ocean-Teal HengIME brand icon inside a clean circular button (matching the neighboring
 * white toolbar circles in light mode and dark circles in dark mode), with the emblem scaled
 * to ~48% of the circle diameter for generous breathing room.
 */
class HengBrandLogoDrawable(
    private val circleFillColor: Int = Color.WHITE,
    private val shadowColor: Int = Color.argb(110, 196, 200, 208),
    private val density: Float = 3f,
    private val sizePx: Int = (38f * density + 0.5f).toInt()
) : Drawable() {

    override fun getIntrinsicWidth(): Int = sizePx
    override fun getIntrinsicHeight(): Int = sizePx

    private val circlePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = circleFillColor
    }
    private val shadowPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = shadowColor
    }
    private val pillarPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val accentPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val clearPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        xfermode = PorterDuffXfermode(PorterDuff.Mode.CLEAR)
    }

    private var cachedLeft = Float.NaN
    private var cachedTop = Float.NaN
    private var cachedDiam = Float.NaN

    private val rectLeft = RectF()
    private val rectRight = RectF()
    private val rectBridge = RectF()
    private val rectCutout = RectF()
    private val rectDot = RectF()
    private val layerBounds = RectF()

    override fun draw(canvas: Canvas) {
        val b = bounds
        val availW = b.width().toFloat()
        val availH = b.height().toFloat()
        val shadowOffset = 1.0f * density
        val diam = minOf(availW, availH - shadowOffset)
        if (diam <= 0f) return

        val left = b.exactCenterX() - diam / 2f
        val top = b.exactCenterY() - (diam + shadowOffset) / 2f
        val cx = left + diam / 2f
        val cy = top + diam / 2f
        val radius = diam / 2f

        if (left != cachedLeft || top != cachedTop || diam != cachedDiam) {
            cachedLeft = left
            cachedTop = top
            cachedDiam = diam

            // Map canonical 1024 emblem into centered inner 78% box (~48% visible emblem diameter)
            val box = diam * 0.78f
            val bx = cx - box / 2f
            val by = cy - box / 2f
            val s = box / 1024f

            // T1: Cobalt Blue (#246BF2) -> Jade Teal (#12BA8C) pillars + Emerald-Teal bridge & pill
            pillarPaint.shader = LinearGradient(
                bx + 204f * s, by + 186f * s, bx + 820f * s, by + 838f * s,
                Color.rgb(36, 107, 242),
                Color.rgb(18, 186, 140),
                Shader.TileMode.CLAMP
            )
            accentPaint.shader = LinearGradient(
                bx + 350f * s, by + 188f * s, bx + 765f * s, by + 590f * s,
                Color.rgb(26, 209, 158),
                Color.rgb(15, 173, 128),
                Shader.TileMode.CLAMP
            )

            rectLeft.set(bx + 204f * s, by + 186f * s, bx + 426f * s, by + 714f * s)
            rectRight.set(bx + 598f * s, by + 310f * s, bx + 820f * s, by + 838f * s)
            rectBridge.set(bx + 350f * s, by + 436f * s, bx + 674f * s, by + 588f * s)
            val pad = 36f * s
            rectCutout.set(
                rectBridge.left - pad,
                rectBridge.top - pad,
                rectBridge.right + pad,
                rectBridge.bottom + pad
            )
            rectDot.set(bx + 653f * s, by + 188f * s, bx + 765f * s, by + 246f * s)
            layerBounds.set(left, top, left + diam, top + diam)
        }

        // Subtle contact shadow + clean circular face matching neighboring toolbar buttons
        canvas.drawCircle(cx, cy + shadowOffset, radius, shadowPaint)
        canvas.drawCircle(cx, cy, radius, circlePaint)

        // Staggered blue-teal pillars with transparent cutout notch revealing the clean circle face
        val saveCount = canvas.saveLayer(layerBounds, null)
        val pillarRadius = rectLeft.width() / 2f
        canvas.drawRoundRect(rectLeft, pillarRadius, pillarRadius, pillarPaint)
        canvas.drawRoundRect(rectRight, pillarRadius, pillarRadius, pillarPaint)
        val cutoutRadius = rectCutout.height() / 2f
        canvas.drawRoundRect(rectCutout, cutoutRadius, cutoutRadius, clearPaint)
        canvas.restoreToCount(saveCount)

        // Bright emerald-teal center bridge & top-right accent pill
        val bridgeRadius = rectBridge.height() / 2f
        canvas.drawRoundRect(rectBridge, bridgeRadius, bridgeRadius, accentPaint)
        val dotRadius = rectDot.height() / 2f
        canvas.drawRoundRect(rectDot, dotRadius, dotRadius, accentPaint)
    }

    override fun setAlpha(alpha: Int) {
        circlePaint.alpha = alpha
        pillarPaint.alpha = alpha
        accentPaint.alpha = alpha
        shadowPaint.alpha = (Color.alpha(shadowColor) * alpha) / 255
    }

    override fun setColorFilter(colorFilter: ColorFilter?) {
        circlePaint.colorFilter = colorFilter
        pillarPaint.colorFilter = colorFilter
        accentPaint.colorFilter = colorFilter
    }

    @Deprecated("Deprecated in Java")
    override fun getOpacity(): Int = PixelFormat.TRANSLUCENT
}
