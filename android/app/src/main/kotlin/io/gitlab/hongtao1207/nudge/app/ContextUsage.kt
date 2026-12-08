package io.gitlab.hongtao1207.nudge.app

import java.util.Locale

enum class CtxLevel { Normal, Warn, Error }

data class CtxPill(val text: String, val level: CtxLevel)

private const val CELLS = 8L

// `ctx ▰▰▰▱▱▱▱▱ 42%`, or `ctx 84k` when the model's window is unknown.
fun ctxPill(used: Long, window: Long?): CtxPill {
    if (window == null || window <= 0) return CtxPill("ctx ${tokens(used)}", CtxLevel.Normal)
    val pct = (used * 100 + window / 2) / window
    val filled = ((used * CELLS + window / 2) / window).coerceAtMost(CELLS).toInt()
    val bar = "▰".repeat(filled) + "▱".repeat(CELLS.toInt() - filled)
    val level = when {
        pct >= 90 -> CtxLevel.Error
        pct >= 70 -> CtxLevel.Warn
        else -> CtxLevel.Normal
    }
    return CtxPill("ctx $bar $pct%", level)
}

fun tokens(n: Long): String {
    fun scaled(unit: Long, suffix: String) =
        if (n < 10 * unit) "%.1f%s".format(Locale.ROOT, n.toDouble() / unit, suffix).replace(".0", "")
        else "${n / unit}$suffix"
    return when {
        n < 1_000 -> n.toString()
        n < 1_000_000 -> scaled(1_000, "k")
        else -> scaled(1_000_000, "M")
    }
}
