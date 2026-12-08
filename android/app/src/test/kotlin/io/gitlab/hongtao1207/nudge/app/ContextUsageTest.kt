package io.gitlab.hongtao1207.nudge.app

import org.junit.Assert.assertEquals
import org.junit.Test

class ContextUsageTest {
    @Test
    fun showsAnEightCellBarAndARoundedPercent() {
        for ((used, text) in listOf(
            0L to "ctx ▱▱▱▱▱▱▱▱ 0%",
            84_000L to "ctx ▰▰▰▱▱▱▱▱ 42%",
            200_000L to "ctx ▰▰▰▰▰▰▰▰ 100%",
            210_000L to "ctx ▰▰▰▰▰▰▰▰ 105%",
        )) {
            assertEquals(text, ctxPill(used, 200_000).text)
        }
    }

    @Test
    fun warnsFrom70PercentAndErrorsFrom90() {
        for ((used, level) in listOf(
            138_000L to CtxLevel.Normal,
            140_000L to CtxLevel.Warn,
            178_000L to CtxLevel.Warn,
            180_000L to CtxLevel.Error,
        )) {
            assertEquals("$used", level, ctxPill(used, 200_000).level)
        }
    }

    @Test
    fun withoutAWindowShowsTheTokenCount() {
        assertEquals(CtxPill("ctx 84k", CtxLevel.Normal), ctxPill(84_000, null))
        assertEquals(CtxPill("ctx 1.5k", CtxLevel.Normal), ctxPill(1_500, 0))
        assertEquals("ctx 2M", ctxPill(2_000_000, null).text)
    }
}
