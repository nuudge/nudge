package io.gitlab.hongtao1207.nudge.app

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.lerp
import java.util.Locale

private val Green = Color(0xFF43A047)
private val Orange = Color(0xFFFB8C00)
private val Red = Color(0xFFE53935)

// Green to 30%, orange at 70% and red from 90%, the TUI's warn and error thresholds.
fun usageColor(fraction: Float): Color = when {
    fraction >= 0.9f -> Red
    fraction >= 0.7f -> lerp(Orange, Red, (fraction - 0.7f) / 0.2f)
    fraction > 0.3f -> lerp(Green, Orange, (fraction - 0.3f) / 0.4f)
    else -> Green
}

// `fraction` is null when the model's window is unknown, so only a token count shows.
data class ContextUsage(val fraction: Float?, val label: String)

fun contextUsage(used: Long, window: Long?): ContextUsage {
    if (window == null || window <= 0) return ContextUsage(null, "${tokens(used)} tokens")
    val pct = (used * 100 + window / 2) / window
    val fraction = (used.toFloat() / window).coerceAtMost(1f)
    return ContextUsage(fraction, "$pct% · ${tokens(used)} of ${tokens(window)}")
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
