package io.gitlab.hongtao1207.nudge.app

import java.util.Locale

enum class CtxLevel { Normal, Warn, Error }

// `fraction` is null when the model's window is unknown, so only a token count shows.
data class ContextUsage(val fraction: Float?, val label: String, val level: CtxLevel)

fun contextUsage(used: Long, window: Long?): ContextUsage {
    if (window == null || window <= 0) return ContextUsage(null, "${tokens(used)} tokens", CtxLevel.Normal)
    val pct = (used * 100 + window / 2) / window
    val level = when {
        pct >= 90 -> CtxLevel.Error
        pct >= 70 -> CtxLevel.Warn
        else -> CtxLevel.Normal
    }
    val fraction = (used.toFloat() / window).coerceAtMost(1f)
    return ContextUsage(fraction, "$pct% · ${tokens(used)} of ${tokens(window)}", level)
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
