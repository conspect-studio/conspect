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
}
