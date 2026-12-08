package io.gitlab.hongtao1207.nudge.app

import androidx.compose.ui.graphics.Color
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ContextUsageTest {
    private fun assertNear(expected: Color, actual: Color, at: Float) {
        for ((e, a) in listOf(expected.red to actual.red, expected.green to actual.green, expected.blue to actual.blue)) {
            assertEquals("at $at: $actual", e, a, 0.01f)
        }
    }

    @Test
    fun colourGoesFromGreenThroughOrangeToRed() {
        assertNear(Color(0xFF43A047), usageColor(0f), 0f)
        assertNear(Color(0xFF43A047), usageColor(0.3f), 0.3f)
        assertNear(Color(0xFFFB8C00), usageColor(0.7f), 0.7f)
        assertNear(Color(0xFFE53935), usageColor(0.9f), 0.9f)
        assertNear(Color(0xFFE53935), usageColor(1f), 1f)
        val midway = usageColor(0.5f)
        assertTrue("$midway", midway.red > 0.27f && midway.red < 0.98f && midway.blue < 0.28f)
    }

    @Test
    fun labelsARoundedPercentAndCapsTheBar() {
        for ((used, expected) in listOf(
            0L to ContextUsage(0f, "0% · 0 of 200k"),
            84_000L to ContextUsage(0.42f, "42% · 84k of 200k"),
            200_000L to ContextUsage(1f, "100% · 200k of 200k"),
            210_000L to ContextUsage(1f, "105% · 210k of 200k"),
        )) {
            assertEquals(expected, contextUsage(used, 200_000))
        }
        assertEquals("13% · 130k of 1M", contextUsage(130_000, 1_000_000).label)
    }

    @Test
    fun withoutAWindowShowsTheTokenCount() {
        assertEquals(ContextUsage(null, "84k tokens"), contextUsage(84_000, null))
        assertEquals("1.5k tokens", contextUsage(1_500, 0).label)
        assertEquals("0 tokens", contextUsage(0, null).label)
    }
}
