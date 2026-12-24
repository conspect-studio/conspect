package studio.conspect.cast.tv.live.session

import org.junit.Assert.*
import org.junit.Test

class TallyTest {
    private fun feed(s: TallyStream, text: String) = text.split('\n').mapNotNull { s.line(it) }

    @Test fun snapshotThenChangesHeartbeatsAndEnd() {
        val s = TallyStream()
        val out = feed(s, "retry: 2000\nid: 1\nevent: tally\ndata: {\"source_id\":\"phone\",\"state\":\"on_preview\",\"audible\":false,\"programmes\":[]}\n\n" +
            ": hb\n" +
            "id: 2\nevent: tally\ndata: {\"source_id\":\"phone\",\"state\":\"on_programme\",\"audible\":true,\"programmes\":[\"main\",\"output:7\"]}\n\n" +
            "event: ended\ndata: {\"reason\":\"session_ended\"}\n\n")
        assertEquals(TallyEvent.Retry(2000), out[0])
        assertEquals(TallyEvent.Update(Tally(TallyState.ON_PREVIEW, false, emptyList()), snapshot = true), out[1])
        assertEquals(TallyEvent.Heartbeat, out[2])
        assertEquals(TallyEvent.Update(Tally(TallyState.ON_PROGRAMME, true, listOf("main", "output:7")), snapshot = false), out[3])
        assertEquals(TallyEvent.Ended("session_ended"), out[4])
        s.reconnected()
        val again = feed(s, "id: 1\nevent: tally\ndata: {\"state\":\"not_used\",\"audible\":true}\n\n")
        val u = again.single() as TallyEvent.Update
        assertTrue(u.snapshot); assertTrue(u.tally.heardNotSeen)
    }

    @Test fun unknownIsNeverAudibleAndBadInputIsIgnored() {
        assertEquals(Tally.UNKNOWN, Tally.parse("{\"state\":\"unknown\",\"audible\":true,\"programmes\":[\"main\"]}"))
        assertEquals(TallyState.UNKNOWN, Tally.parse("{\"state\":\"something_new\"}").state)
        assertTrue(Tally.parse("{\"state\":\"on_preview\",\"programmes\":[\"main\"]}").programmes.isEmpty())
        assertTrue(feed(TallyStream(), "event: tally\ndata: not json\n\n").isEmpty())
    }

    @Test fun silenceMeansUnknownNotAStaleOnAir() {
        val w = TallyWatch(staleMs = 3_000)
        w.on(TallyEvent.Update(Tally(TallyState.ON_PROGRAMME, true, listOf("main")), true), 0)
        assertEquals(TallyState.ON_PROGRAMME, w.shown(2_000).state)
        w.on(TallyEvent.Heartbeat, 2_500)
        assertEquals(TallyState.ON_PROGRAMME, w.shown(5_000).state)
        assertEquals(TallyState.UNKNOWN, w.shown(5_600).state)
        w.on(TallyEvent.Heartbeat, 6_000)
        assertEquals(TallyState.ON_PROGRAMME, w.shown(6_000).state)
        w.disconnected()
        assertEquals(TallyState.UNKNOWN, w.shown(6_001).state)
    }
}
