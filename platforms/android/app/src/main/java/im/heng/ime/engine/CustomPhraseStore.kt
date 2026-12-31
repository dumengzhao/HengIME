package im.heng.ime.engine

import android.content.Context
import java.io.File

data class CustomPhraseEntry(
    val lineIndex: Int,
    val code: String,
    val text: String,
    val weight: Int
)

/**
 * 读写 `rime-user/custom_phrase.txt`（标准 Rime 格式：`短语\t编码\t权重`），
 * 保留原有 `#` 注释头，与桌面端 `crates/heng-settings-core/src/config.rs` 行为保持一致。
 */
object CustomPhraseStore {
    private val defaultHeader = listOf(
        "# Rime table",
        "# coding: utf-8",
        "#@db_name\tcustom_phrase.txt",
        "#@db_type\ttabledb",
        "# 格式：文本<Tab>编码<Tab>权重（保存后自动生效）",
        ""
    )

    fun file(context: Context): File {
        val userDir = File(context.applicationContext.filesDir, "rime-user")
        if (!userDir.exists()) userDir.mkdirs()
        return File(userDir, "custom_phrase.txt")
    }

    fun parseLines(lines: List<String>): List<CustomPhraseEntry> {
        val out = ArrayList<CustomPhraseEntry>()
        lines.forEachIndexed { idx, raw ->
            val trimmed = raw.trim()
            if (trimmed.isEmpty() || trimmed.startsWith('#')) return@forEachIndexed
            val parts = raw.split('\t')
            if (parts.size < 2) return@forEachIndexed
            val text = parts[0].trim()
            val code = parts[1].trim()
            if (text.isEmpty() || code.isEmpty()) return@forEachIndexed
            val weight = parts.getOrNull(2)?.trim()?.toIntOrNull()?.coerceIn(1, 999_999) ?: 100
            out.add(CustomPhraseEntry(idx, code, text, weight))
        }
        return out
    }

    fun list(context: Context): List<CustomPhraseEntry> {
        val f = file(context)
        if (!f.isFile) return emptyList()
        return parseLines(runCatching { f.readLines() }.getOrDefault(emptyList()))
    }

    fun saveLines(
        existingLines: List<String>,
        editLineIndex: Int?,
        codeRaw: String,
        textRaw: String,
        weightRaw: Int
    ): List<String> {
        val code = codeRaw.trim()
        val text = textRaw.trim()
        if (code.isEmpty() || text.isEmpty()) {
            throw IllegalArgumentException("快捷编码和上屏内容都不能为空")
        }
        if (code.any { it == '\t' || it == '\n' || it == '\r' } ||
            text.any { it == '\t' || it == '\n' || it == '\r' }
        ) {
            throw IllegalArgumentException("编码和内容不能包含制表符或换行")
        }
        val weight = weightRaw.coerceIn(1, 999_999)
        val formatted = "$text\t$code\t$weight"
        val out = if (existingLines.isEmpty()) defaultHeader.toMutableList() else existingLines.toMutableList()
        if (editLineIndex != null && editLineIndex in out.indices) {
            out[editLineIndex] = formatted
        } else {
            out.add(formatted)
        }
        return out
    }

    fun deleteLine(existingLines: List<String>, lineIndex: Int): List<String> {
        if (lineIndex !in existingLines.indices) return existingLines
        val out = existingLines.toMutableList()
        out.removeAt(lineIndex)
        return out
    }

    fun save(
        context: Context,
        editLineIndex: Int?,
        code: String,
        text: String,
        weight: Int = 100
    ): List<CustomPhraseEntry> {
        val f = file(context)
        val cur = if (f.isFile) runCatching { f.readLines() }.getOrDefault(emptyList()) else emptyList()
        val next = saveLines(cur, editLineIndex, code, text, weight)
        writeAtomic(f, next.joinToString("\n") + "\n")
        return parseLines(next)
    }

    fun delete(context: Context, lineIndex: Int): List<CustomPhraseEntry> {
        val f = file(context)
        if (!f.isFile) return emptyList()
        val cur = runCatching { f.readLines() }.getOrDefault(emptyList())
        val next = deleteLine(cur, lineIndex)
        writeAtomic(f, next.joinToString("\n") + "\n")
        return parseLines(next)
    }

    private fun writeAtomic(file: File, content: String) {
        file.parentFile?.mkdirs()
        val tmp = File(file.parentFile, "${file.name}.tmp")
        tmp.writeText(content)
        if (!tmp.renameTo(file)) {
            file.writeText(content)
            tmp.delete()
        }
    }
}
