package im.heng.ime.ime

import android.graphics.Typeface
import android.graphics.fonts.Font
import android.graphics.fonts.FontFamily
import android.graphics.fonts.FontStyle
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.TypedValue
import android.widget.TextView
import androidx.annotation.RequiresApi
import java.io.File

internal data class SystemFontEntry(
    val fileName: String,
    val weight: Int = 400,
    val ttcIndex: Int = 0,
    val variationSettings: String? = null
)

internal data class ParsedSystemFonts(
    val latinSans: List<SystemFontEntry>,
    val zhHans: List<SystemFontEntry>
)

/**
 * Isolated clean sans-serif typography for HengIME that bypasses OEM custom system theme fonts
 * (MIUI/HyperOS, HarmonyOS, ColorOS, OriginOS, OneUI theme store fonts in /data/...).
 *
 * Strategy:
 * - On API 29+ (Android 10+): construct a brand-new Typeface via CustomFallbackBuilder from
 *   immutable read-only partition font files (/system/fonts, /product/fonts, /system_ext/fonts),
 *   strictly rejecting any symlink resolving into /data/ (where OEM theme engines place custom fonts).
 * - Open font files via ParcelFileDescriptor so native minikin mmaps directly without exposing
 *   font names to OEM Typeface filename-redirect hooks.
 * - Explicitly stack: (1) Stock Latin Roboto/Sans -> (2) Stock zh-Hans CJK (NotoSansCJK / factory SC)
 *   -> (3) Stock Symbols & NotoColorEmoji -> (4) sans-serif system fallback for rare glyphs only.
 */
object HengFonts {

    enum class Weight {
        REGULAR,
        MEDIUM,
        BOLD
    }

    @Volatile
    private var initialized = false
    @Volatile
    private var cachedRegular: Typeface? = null
    @Volatile
    private var cachedMedium: Typeface? = null
    @Volatile
    private var cachedBold: Typeface? = null

    fun regular(): Typeface {
        ensureLoaded()
        return cachedRegular ?: Typeface.SANS_SERIF
    }

    fun medium(): Typeface {
        ensureLoaded()
        return cachedMedium ?: cachedRegular ?: Typeface.SANS_SERIF
    }

    fun bold(): Typeface {
        ensureLoaded()
        return cachedBold ?: cachedMedium ?: cachedRegular ?: Typeface.DEFAULT_BOLD
    }

    fun of(weight: Weight): Typeface = when (weight) {
        Weight.REGULAR -> regular()
        Weight.MEDIUM -> medium()
        Weight.BOLD -> bold()
    }

    private fun ensureLoaded() {
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                buildApi29Typefaces()
            } else {
                buildLegacyTypefaces()
            }
            initialized = true
        }
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun buildApi29Typefaces() {
        val parsed = readSystemFontsXml()

        val latinRegular = buildFontFamily(
            resolveLatinCandidates(parsed.latinSans, targetWeight = 400)
        )
        val latinMedium = buildFontFamily(
            resolveLatinCandidates(parsed.latinSans, targetWeight = 500)
        ) ?: latinRegular
        val latinBold = buildFontFamily(
            resolveLatinCandidates(parsed.latinSans, targetWeight = 700)
        ) ?: latinMedium

        val cjkRegular = buildFontFamily(
            resolveCjkCandidates(parsed.zhHans, targetWeight = 400)
        )
        val cjkMedium = buildFontFamily(
            resolveCjkCandidates(parsed.zhHans, targetWeight = 500)
        ) ?: cjkRegular
        val cjkBold = buildFontFamily(
            resolveCjkCandidates(parsed.zhHans, targetWeight = 700)
        ) ?: cjkMedium

        val symbolFamilies = buildAuxiliaryFamilies()

        cachedRegular = assembleTypeface(latinRegular, cjkRegular, symbolFamilies, FontStyle.FONT_WEIGHT_NORMAL)
        cachedMedium = assembleTypeface(latinMedium, cjkMedium, symbolFamilies, FontStyle.FONT_WEIGHT_MEDIUM)
        cachedBold = assembleTypeface(latinBold, cjkBold, symbolFamilies, FontStyle.FONT_WEIGHT_BOLD)
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun assembleTypeface(
        primary: FontFamily?,
        cjk: FontFamily?,
        aux: List<FontFamily>,
        weight: Int
    ): Typeface? {
        val first = primary ?: cjk ?: return null
        return runCatching {
            val builder = Typeface.CustomFallbackBuilder(first)
                .setStyle(FontStyle(weight, FontStyle.FONT_SLANT_UPRIGHT))
            if (primary != null && cjk != null) {
                builder.addCustomFallback(cjk)
            }
            aux.forEach { builder.addCustomFallback(it) }
            builder.setSystemFallback("sans-serif")
            builder.build()
        }.getOrNull()
    }

    private fun buildLegacyTypefaces() {
        val regFile = findImmutableFontFile("RobotoStatic-Regular.ttf")
            ?: findImmutableFontFile("Roboto-Regular.ttf")
        val medFile = findImmutableFontFile("RobotoStatic-Medium.ttf")
            ?: findImmutableFontFile("Roboto-Medium.ttf")
            ?: regFile
        val boldFile = findImmutableFontFile("RobotoStatic-Bold.ttf")
            ?: findImmutableFontFile("Roboto-Bold.ttf")
            ?: medFile
        cachedRegular = regFile?.let { runCatching { Typeface.createFromFile(it) }.getOrNull() }
        cachedMedium = medFile?.let { runCatching { Typeface.createFromFile(it) }.getOrNull() }
        cachedBold = boldFile?.let { runCatching { Typeface.createFromFile(it) }.getOrNull() }
    }

    private fun resolveLatinCandidates(
        xmlLatin: List<SystemFontEntry>,
        targetWeight: Int
    ): List<SystemFontEntry> {
        val out = mutableListOf<SystemFontEntry>()
        when (targetWeight) {
            700 -> {
                out += SystemFontEntry("RobotoStatic-Bold.ttf", 700)
                out += SystemFontEntry("Roboto-Bold.ttf", 700)
                out += SystemFontEntry("Roboto-Regular.ttf", 700, variationSettings = "'wght' 700")
            }
            500 -> {
                out += SystemFontEntry("RobotoStatic-Medium.ttf", 500)
                out += SystemFontEntry("Roboto-Medium.ttf", 500)
                out += SystemFontEntry("Roboto-Regular.ttf", 500, variationSettings = "'wght' 500")
            }
            else -> {
                out += SystemFontEntry("RobotoStatic-Regular.ttf", 400)
                out += SystemFontEntry("Roboto-Regular.ttf", 400)
            }
        }
        // Append stock XML sans-serif entries sorted by closeness to targetWeight
        out += xmlLatin.sortedBy { kotlin.math.abs(it.weight - targetWeight) }
        return out
    }

    private fun resolveCjkCandidates(
        xmlZhHans: List<SystemFontEntry>,
        targetWeight: Int
    ): List<SystemFontEntry> {
        val out = mutableListOf<SystemFontEntry>()
        val sortedXml = xmlZhHans.sortedBy { kotlin.math.abs(it.weight - targetWeight) }

        // 1. Prefer NotoSansCJK declared in /system/etc/font_fallback.xml or fonts.xml
        //    (gives exact device-native TTC index & variation axis).
        out += sortedXml.filter { it.fileName.contains("NotoSansCJK", ignoreCase = true) }

        // 2. Direct immutable NotoSansCJK fallbacks (SC = TTC index 2 on standard AOSP/CDD builds)
        when (targetWeight) {
            700 -> {
                out += SystemFontEntry("NotoSansCJK-Bold.ttc", 700, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-Medium.ttc", 500, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-VF.ttf", 700, variationSettings = "'wght' 700")
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 0)
            }
            500 -> {
                out += SystemFontEntry("NotoSansCJK-Medium.ttc", 500, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-VF.ttf", 500, variationSettings = "'wght' 500")
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 0)
            }
            else -> {
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 2)
                out += SystemFontEntry("NotoSansCJK-VF.ttf", 400)
                out += SystemFontEntry("NotoSansCJK-Regular.ttc", 400, ttcIndex = 0)
            }
        }

        // 3. Remaining immutable stock zh-Hans entries from fonts.xml (e.g. MiSansVF / HarmonyOS_Sans_SC)
        out += sortedXml.filterNot { it.fileName.contains("NotoSansCJK", ignoreCase = true) }

        // 4. Common immutable factory CJK fonts on Chinese OEM ROMs (strictly canonicalized off /data)
        val wVar = if (targetWeight == 400) null else "'wght' $targetWeight"
        out += listOf(
            SystemFontEntry("NotoSansCJKsc-Regular.otf", 400),
            SystemFontEntry("SourceHanSansCN-Regular.otf", 400),
            SystemFontEntry("MiSansVF.ttf", targetWeight, variationSettings = wVar),
            SystemFontEntry("MiLanProVF.ttf", targetWeight, variationSettings = wVar),
            SystemFontEntry("HarmonyOS_Sans_SC.ttf", targetWeight, variationSettings = wVar),
            SystemFontEntry("HarmonyOS_Sans_SC_Regular.ttf", 400),
            SystemFontEntry("OplusSans3-Regular.ttf", 400),
            SystemFontEntry("OPPOSans-Regular.ttf", 400),
            SystemFontEntry("DroidSansFallback.ttf", 400)
        )
        return out
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun buildAuxiliaryFamilies(): List<FontFamily> {
        val auxFiles = listOf(
            "NotoSansSymbols-Regular-Subsetted.ttf",
            "NotoSansSymbols-Regular-Subsetted2.ttf",
            "NotoColorEmoji.ttf",
            "NotoColorEmojiFlags.ttf"
        )
        return auxFiles.mapNotNull { name ->
            val file = findImmutableFontFile(name) ?: return@mapNotNull null
            loadSingleFont(file, SystemFontEntry(name, 400))?.let { font ->
                runCatching { FontFamily.Builder(font).build() }.getOrNull()
            }
        }
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun buildFontFamily(candidates: List<SystemFontEntry>): FontFamily? {
        for (entry in candidates) {
            val file = findImmutableFontFile(entry.fileName) ?: continue
            val font = loadSingleFont(file, entry) ?: continue
            val family = runCatching { FontFamily.Builder(font).build() }.getOrNull()
            if (family != null) return family
        }
        return null
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun loadSingleFont(canonicalFile: File, entry: SystemFontEntry): Font? {
        // Open via ParcelFileDescriptor so native minikin mmaps directly without exposing
        // the font file path string to OEM Typeface/Font filename redirection hooks.
        val viaFd = runCatching {
            ParcelFileDescriptor.open(canonicalFile, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
                val b = Font.Builder(pfd)
                    .setWeight(entry.weight)
                    .setSlant(FontStyle.FONT_SLANT_UPRIGHT)
                if (entry.ttcIndex > 0) {
                    b.setTtcIndex(entry.ttcIndex)
                }
                if (!entry.variationSettings.isNullOrBlank()) {
                    b.setFontVariationSettings(entry.variationSettings)
                }
                b.build()
            }
        }.getOrNull()
        if (viaFd != null) return viaFd

        return runCatching {
            val b = Font.Builder(canonicalFile)
                .setWeight(entry.weight)
                .setSlant(FontStyle.FONT_SLANT_UPRIGHT)
            if (entry.ttcIndex > 0) {
                b.setTtcIndex(entry.ttcIndex)
            }
            if (!entry.variationSettings.isNullOrBlank()) {
                b.setFontVariationSettings(entry.variationSettings)
            }
            b.build()
        }.getOrNull()
    }

    private val systemFontDirs = listOf(
        "/system/fonts",
        "/product/fonts",
        "/system_ext/fonts",
        "/system/product/fonts",
        "/system/system_ext/fonts"
    )

    private fun findImmutableFontFile(fileName: String): File? {
        val cleanName = fileName.trim()
        if (cleanName.isEmpty()) return null
        val direct = if (cleanName.startsWith("/")) File(cleanName) else null
        val candidates = buildList {
            if (direct != null) add(direct)
            else systemFontDirs.forEach { dir -> add(File(dir, cleanName)) }
        }
        for (f in candidates) {
            if (!f.exists() || !f.isFile || !f.canRead()) continue
            val canonical = runCatching { f.canonicalPath }.getOrNull() ?: continue
            if (isImmutableSystemFontPath(canonical)) {
                return File(canonical)
            }
        }
        return null
    }

    private fun readSystemFontsXml(): ParsedSystemFonts {
        val xmlPaths = listOf(
            "/system/etc/font_fallback.xml",
            "/system/etc/fonts.xml"
        )
        val latin = mutableListOf<SystemFontEntry>()
        val zhHans = mutableListOf<SystemFontEntry>()
        for (path in xmlPaths) {
            val f = File(path)
            if (!f.exists() || !f.canRead()) continue
            val text = runCatching { f.readText() }.getOrNull() ?: continue
            val parsed = parseSystemFontsXml(text)
            latin += parsed.latinSans
            zhHans += parsed.zhHans
        }
        return ParsedSystemFonts(latinSans = latin, zhHans = zhHans)
    }

    internal fun isImmutableSystemFontPath(canonicalPath: String): Boolean {
        return canonicalPath.startsWith("/system/fonts/") ||
            canonicalPath.startsWith("/product/fonts/") ||
            canonicalPath.startsWith("/system_ext/fonts/") ||
            canonicalPath.startsWith("/system/product/fonts/") ||
            canonicalPath.startsWith("/system/system_ext/fonts/")
    }

    private val familyBlockRegex = Regex(
        """<family\b([^>]*)>(.*?)</family>""",
        setOf(RegexOption.DOT_MATCHES_ALL, RegexOption.IGNORE_CASE)
    )
    private val fontBlockRegex = Regex(
        """<font\b([^>]*)>(.*?)</font>""",
        setOf(RegexOption.DOT_MATCHES_ALL, RegexOption.IGNORE_CASE)
    )
    private val axisTagRegex = Regex(
        """<axis\b([^>]*)/>""",
        setOf(RegexOption.DOT_MATCHES_ALL, RegexOption.IGNORE_CASE)
    )
    private val attrRegex = Regex("""(\w+)\s*=\s*"([^"]*)"""")

    internal fun parseSystemFontsXml(xml: String): ParsedSystemFonts {
        val latin = mutableListOf<SystemFontEntry>()
        val zhHans = mutableListOf<SystemFontEntry>()

        for (famMatch in familyBlockRegex.findAll(xml)) {
            val famAttrs = parseAttrs(famMatch.groupValues[1])
            val famName = famAttrs["name"]?.lowercase()
            val famLang = famAttrs["lang"]?.lowercase()
            val isSans = famName == "sans-serif"
            val isZhHans = famLang != null && (
                famLang.split(',', ' ').any { tok ->
                    val t = tok.trim()
                    t == "zh-hans" || t == "zh-cn" || t == "und-hans"
                }
            )
            if (!isSans && !isZhHans) continue

            val body = famMatch.groupValues[2]
            for (fontMatch in fontBlockRegex.findAll(body)) {
                val attrs = parseAttrs(fontMatch.groupValues[1])
                if (attrs["style"]?.equals("italic", ignoreCase = true) == true) continue
                val fallbackFor = attrs["fallbackfor"]
                if (fallbackFor != null && !fallbackFor.equals("sans-serif", ignoreCase = true)) continue
                val inner = fontMatch.groupValues[2]
                val axes = mutableListOf<String>()
                for (ax in axisTagRegex.findAll(inner)) {
                    val axAttrs = parseAttrs(ax.groupValues[1])
                    val tag = axAttrs["tag"]
                    val value = axAttrs["stylevalue"]
                    if (!tag.isNullOrBlank() && !value.isNullOrBlank()) {
                        axes += "'$tag' $value"
                    }
                }
                val fileName = axisTagRegex.replace(inner, "").trim()
                if (fileName.isEmpty()) continue
                val entry = SystemFontEntry(
                    fileName = fileName,
                    weight = attrs["weight"]?.toIntOrNull() ?: 400,
                    ttcIndex = attrs["index"]?.toIntOrNull() ?: 0,
                    variationSettings = axes.takeIf { it.isNotEmpty() }?.joinToString(", ")
                )
                if (isSans) latin += entry
                if (isZhHans) zhHans += entry
            }
        }
        return ParsedSystemFonts(latinSans = latin, zhHans = zhHans)
    }

    private fun parseAttrs(raw: String): Map<String, String> {
        val map = HashMap<String, String>()
        for (m in attrRegex.findAll(raw)) {
            map[m.groupValues[1].lowercase()] = m.groupValues[2]
        }
        return map
    }
}

/**
 * Applies HengIME's isolated clean sans-serif typeface and fixed-DP sizing (ignoring system
 * font theme overrides AND system fontScale).
 */
internal fun TextView.applyImeTextStyle(
    sizeDp: Float,
    weight: HengFonts.Weight = HengFonts.Weight.REGULAR
) {
    setTextSize(TypedValue.COMPLEX_UNIT_DIP, sizeDp)
    typeface = HengFonts.of(weight)
}
