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

    @Test fun languageNamesAreReadable() {
        assertEquals("English", TrackMenu.languageName("en"))
        assertEquals("English", TrackMenu.languageName("eng"))
        assertEquals("Spanish", TrackMenu.languageName("es-MX"))
        assertEquals("French", TrackMenu.languageName("fra"))
        assertEquals(null, TrackMenu.languageName("und"))
        assertEquals(null, TrackMenu.languageName(null))
        assertEquals(null, TrackMenu.languageName("qqq"))
    }

    @Test fun audioRowsNeverShowRawCodes() {
        assertEquals(
            listOf("English \u2014 Program", "English \u2014 NewsOne", "French \u2014 Commentary"),
            TrackMenu.audioRows(listOf("eng", "eng", "fra"), slots),
        )
        assertEquals(listOf("English", "Audio 2"), TrackMenu.audioRows(listOf("eng", null), slots))
        assertEquals(listOf("Spanish"), TrackMenu.audioRows(listOf("es"), emptyList()))
    }

    @Test fun subtitleRowsFallBackToOrdinal() {
        assertEquals("Spanish", TrackMenu.subtitleRowLabel(0, "spa"))
        assertEquals("Subtitles 2", TrackMenu.subtitleRowLabel(1, null))
    }
}
