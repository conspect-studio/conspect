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
}
