package io.gitlab.hongtao1207.nudge.app

import org.junit.Assert.assertEquals
import org.junit.Test

class ContextUsageTest {
    @Test
    fun labelsARoundedPercentAndCapsTheBar() {
        for ((used, expected) in listOf(
            0L to ContextUsage(0f, "0% · 0 of 200k", CtxLevel.Normal),
            84_000L to ContextUsage(0.42f, "42% · 84k of 200k", CtxLevel.Normal),
            200_000L to ContextUsage(1f, "100% · 200k of 200k", CtxLevel.Error),
            210_000L to ContextUsage(1f, "105% · 210k of 200k", CtxLevel.Error),
        )) {
            assertEquals(expected, contextUsage(used, 200_000))
        }
        assertEquals("13% · 130k of 1M", contextUsage(130_000, 1_000_000).label)
    }

    @Test
    fun warnsFrom70PercentAndErrorsFrom90() {
        for ((used, level) in listOf(
            138_000L to CtxLevel.Normal,
            140_000L to CtxLevel.Warn,
            178_000L to CtxLevel.Warn,
            180_000L to CtxLevel.Error,
        )) {
            assertEquals("$used", level, contextUsage(used, 200_000).level)
        }
    }

    @Test
    fun withoutAWindowShowsTheTokenCount() {
        assertEquals(ContextUsage(null, "84k tokens", CtxLevel.Normal), contextUsage(84_000, null))
        assertEquals("1.5k tokens", contextUsage(1_500, 0).label)
        assertEquals("0 tokens", contextUsage(0, null).label)
    }
}
