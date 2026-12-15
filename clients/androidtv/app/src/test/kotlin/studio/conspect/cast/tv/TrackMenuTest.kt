package studio.conspect.cast.tv

import org.junit.Assert.assertEquals
import org.junit.Test

class TrackMenuTest {
    private val slots = listOf(
        AudioSlot("Program", "eng"), AudioSlot("NewsOne", "eng"), AudioSlot("Commentary", "fra"),
    )

    @Test fun namesMapByIndexWhenCountsMatch() {
        assertEquals(
            listOf("Program", "NewsOne", "Commentary"),
            TrackMenu.audioLabels(listOf("eng", "eng", "fra"), slots),
        )
    }

    @Test fun mismatchedCountFallsBackToPlayerLanguage() {
        assertEquals(listOf("eng", "Audio 2"), TrackMenu.audioLabels(listOf("eng", null), slots))
        assertEquals(listOf("Audio 1"), TrackMenu.audioLabels(listOf("und"), emptyList()))
    }

    @Test fun ladderAudioParses() {
        val a = LadderParser.parse(
            200,
            """{"v":1,"attach":{"rung":"srt","host":"h.example","port":9010,"sid":"AAAAAAAAAAAAAAAAAAAAAA",
            "audio":[{"name":"Program","language":"eng"},{"name":"NewsOne","language":null},{"name":"x","language":"EN"}]}}""",
        ) as LadderAnswer.Srt
        assertEquals(listOf(AudioSlot("Program", "eng"), AudioSlot("NewsOne", null), AudioSlot("x", null)), a.audio)
    }

    @Test fun languageDisplayNamesAreReadableAndTruthful() {
        assertEquals(TrackMenu.Language("English", "en"), TrackMenu.language("en"))
        assertEquals(TrackMenu.Language("Spanish", "es"), TrackMenu.language("es"))
        assertEquals(TrackMenu.Language("Spanish", "spa"), TrackMenu.language("spa"))
        assertEquals(TrackMenu.Language("English", "eng"), TrackMenu.language("ENG"))
        // Unknown or absent tags are never invented into a name.
        assertEquals(TrackMenu.Language("zzz", null), TrackMenu.language("zzz"))
        assertEquals(null, TrackMenu.language(null))
        assertEquals(null, TrackMenu.language(" "))
        assertEquals(null, TrackMenu.language("und"))
    }

    @Test fun audioRowsKeepSlotNamesAndMarkOnlyTheSelectedGroup() {
        val rows = TrackMenu.audioRows(listOf("eng", "eng", "fra"), slots, selected = 1)
        assertEquals(listOf("Program", "NewsOne", "Commentary"), rows.map { it.label })
        assertEquals(listOf("en", "en", "fr").map { it }, rows.map { it.code }.map { it?.take(2) })
        assertEquals(listOf(false, true, false), rows.map { it.selected })
    }

    @Test fun audioRowsFallBackToLanguageNameThenNumber() {
        val rows = TrackMenu.audioRows(listOf("spa", null), emptyList(), selected = 0)
        assertEquals(listOf("Spanish", "Audio 2"), rows.map { it.label })
        assertEquals(listOf("spa", null), rows.map { it.code })
    }

    @Test fun subtitleRowsStartWithOffAndOffIsSelectedOnlyWhenNoTextGroupIs() {
        val off = TrackMenu.subtitleRows(listOf("en", "es"), selected = -1)
        assertEquals(listOf("Off", "English", "Spanish"), off.map { it.label })
        assertEquals(listOf(true, false, false), off.map { it.selected })
        val es = TrackMenu.subtitleRows(listOf("en", null), selected = 0)
        assertEquals(listOf("Off", "English", "Subtitles 2"), es.map { it.label })
        assertEquals(listOf(false, true, false), es.map { it.selected })
    }

    @Test fun contentDescriptionNamesGroupAndState() {
        assertEquals("Audio: Spanish, selected", TrackMenu.describe("Audio", TrackMenu.Row("Spanish", "es", true)))
        assertEquals("Subtitles: Off, not selected", TrackMenu.describe("Subtitles", TrackMenu.Row("Off", null, false)))
    }

    @Test fun moreBelowFooterCountsHiddenRowsOnly() {
        assertEquals(null, TrackMenu.moreBelow(0))
        assertEquals("1 more below", TrackMenu.moreBelow(1))
        assertEquals("2 more below", TrackMenu.moreBelow(2))
    }

    @Test fun maxLengthEngineSlotNameIsKeptWholeForTheViewToWrap() {
        val name = "N".repeat(64)
        val rows = TrackMenu.audioRows(listOf("eng"), listOf(AudioSlot(name, "eng")), selected = 0)
        assertEquals(name, rows[0].label)
        assertEquals("en", rows[0].code?.take(2) ?: "")
        assertEquals("Audio: $name, selected", TrackMenu.describe("Audio", rows[0]))
    }

    // heading(0-40) rows 40-100,100-160 | heading 170-210 rows 210-270,270-330,330-390,390-450
    private val spans = listOf(
        TrackMenu.Span(0, 40, true), TrackMenu.Span(40, 100, false), TrackMenu.Span(100, 160, true),
        TrackMenu.Span(170, 210, true), TrackMenu.Span(210, 270, false), TrackMenu.Span(270, 330, true),
        TrackMenu.Span(330, 390, true), TrackMenu.Span(390, 450, true),
    )

    @Test fun focusedRowAlreadyWhollyVisibleDoesNotScroll() {
        assertEquals(0, TrackMenu.scrollDelta(spans, 450, 300, 0, 100, 160))
    }

    @Test fun scrollingDownLeavesWholeRowsAtBothEdges() {
        // viewport 300: row 390-450 needs y >= 150; the first anchor at or above the row's top and >= 150 is 170.
        val d = TrackMenu.scrollDelta(spans, 470, 300, 0, 390, 450)
        assertEquals(170, d)
        assertEquals(0, spans.filter { it.top < 170 && 170 < it.bottom }.size) // no span is cut at the top
    }

    @Test fun reverseNavigationReturnsToTheSameWindowsAndHeadings() {
        val down = TrackMenu.scrollDelta(spans, 470, 300, 0, 390, 450)
        val back = TrackMenu.scrollDelta(spans, 470, 300, down, 40, 100) // first row of a group: its heading shows too
        assertEquals(0, down + back) // back at the top, heading and all
        val midUp = TrackMenu.scrollDelta(spans, 470, 300, 170, 210, 270)
        assertEquals(0, midUp) // already visible, no jump
        val up2 = TrackMenu.scrollDelta(spans, 470, 300, 170, 100, 160)
        assertEquals(-70, up2) // the window starts exactly on that row, never mid-row
    }

    @Test fun shrinkingTheViewportRecomputesFromCurrentSizeOnly() {
        assertEquals(100, TrackMenu.scrollDelta(spans, 470, 300, 0, 330, 390))
        assertEquals(270, TrackMenu.scrollDelta(spans, 470, 200, 0, 330, 390)) // smaller window: a different anchor
        assertEquals(270, TrackMenu.scrollDelta(spans, 470, 200, 0, 390, 450))
        assertEquals(20, TrackMenu.endPadding(spans, 450, 200)) // recomputed per call, no stored state
        assertEquals(20, TrackMenu.endPadding(spans, 450, 300))
    }

    @Test fun endPaddingMakesTheLastWindowStartOnAnAnchor() {
        val pad = TrackMenu.endPadding(spans, 450, 300) // need 150 -> first anchor >= 150 is 170
        assertEquals(20, pad)
        assertEquals(0, TrackMenu.endPadding(spans, 450, 450))
    }

    @Test fun pageTargetsAreWholeRowWindowsForwardAndBack() {
        val fwd = TrackMenu.pageTarget(spans, 470, 300, 0, true)
        assertEquals(true, spans.any { it.anchor && it.top == fwd })
        val back = TrackMenu.pageTarget(spans, 470, 300, fwd, false)
        assertEquals(0, back)
    }

    @Test fun hiddenBelowCountsRowsNotWhollyInTheWindow() {
        val bottoms = listOf(100, 160, 270, 330, 390, 450)
        assertEquals(2, TrackMenu.hiddenBelow(bottoms, 330))
        assertEquals(0, TrackMenu.hiddenBelow(listOf(100, 160), 300))
    }

    /** Asserts neither edge of the window cuts a span: the top starts on a span start, the bottom ends on a span end. */
    private fun assertWhole(content: Int, viewport: Int, y: Int) {
        assertEquals("top cuts a row at y=$y", 0, spans.count { it.top < y && y < it.bottom })
        val bottom = TrackMenu.visibleBottom(spans, content, viewport, y)
        assertEquals("bottom cuts a row at y=$y", 0, spans.count { it.top < bottom && bottom < it.bottom })
    }

    @Test fun visibleBottomStopsAtTheLastWholeRow() {
        assertEquals(270, TrackMenu.visibleBottom(spans, 470, 300, 0))
        assertEquals(450, TrackMenu.visibleBottom(spans, 450, 300, 170))
        assertEquals(450, TrackMenu.visibleBottom(spans, 450, 500, 0))
    }

    @Test fun everySettledWindowShowsWholeRowsAtBothEdges() {
        for (viewport in listOf(200, 250, 300, 350)) {
            val content = 450 + TrackMenu.endPadding(spans, 450, viewport)
            for (s in spans) {
                val d = TrackMenu.scrollDelta(spans, content, viewport, 0, s.top, s.bottom)
                assertWhole(content, viewport, d)
                assertEquals(true, TrackMenu.visibleBottom(spans, content, viewport, d) >= s.bottom)
            }
        }
    }

    @Test fun bottomEdgeNeverLeavesAFragmentEvenAtTheEnd() {
        val d = TrackMenu.scrollDelta(spans, 470, 300, 0, 390, 450)
        assertWhole(470, 300, d)
        assertEquals(450, TrackMenu.visibleBottom(spans, 470, 300, d)) // the last row ends the window
    }

    @Test fun resizeClampLeavingTopClippedIsCorrected() {
        // a clamp left y=150 (mid-row, cutting 100-160); the focused row 100-160 must give a whole-row window
        val d = TrackMenu.scrollDelta(spans, 450, 300, 150, 100, 160)
        assertWhole(450, 300, 150 + d)
        assertEquals(true, 150 + d <= 100)
    }

    @Test fun pageTargetsNeverLandMidRowForEitherDirectionAndEverySize() {
        for (viewport in listOf(200, 250, 300)) {
            val content = 450 + TrackMenu.endPadding(spans, 450, viewport)
            val fwd = TrackMenu.pageTarget(spans, content, viewport, 0, true)
            assertWhole(content, viewport, fwd)
            assertEquals(true, fwd > 0)
            var y = fwd
            repeat(spans.size) {
                val back = TrackMenu.pageTarget(spans, content, viewport, y, false)
                assertWhole(content, viewport, back)
                assertEquals(true, back < y || y == 0)
                y = back
            }
            assertEquals(0, y) // paging back always reaches the top
        }
    }

    @Test fun directionalAndGenericAccessibilityActionsShareOnePagePath() {
        val n = android.view.accessibility.AccessibilityNodeInfo::class.java
        assertEquals(true, TrackMenu.pageForward(n.getField("ACTION_SCROLL_FORWARD").getInt(null)))
        assertEquals(false, TrackMenu.pageForward(n.getField("ACTION_SCROLL_BACKWARD").getInt(null)))
        assertEquals(true, TrackMenu.pageForward(android.R.id.accessibilityActionScrollDown))
        assertEquals(false, TrackMenu.pageForward(android.R.id.accessibilityActionScrollUp))
        assertEquals(null, TrackMenu.pageForward(-1))
    }
}
