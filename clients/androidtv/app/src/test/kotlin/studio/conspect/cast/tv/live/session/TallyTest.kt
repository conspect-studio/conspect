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

    @Test fun contractIdsEndedSlugsAndOtherSources() {
        val s = TallyStream(sourceId = "phone")
        val out = feed(s, "retry: 2000\nid: 1\nevent: tally\ndata: {\"source_id\":\"other\",\"state\":\"on_programme\",\"audible\":true,\"programmes\":[\"main\"]}\n\n" +
            "id: 7\nevent: ended\ndata: {\"reason\":\"taken-over\"}\n\n")
        assertEquals(Tally.UNKNOWN, (out[1] as TallyEvent.Update).tally)      // never another source's tally as ours
        assertEquals("7", s.lastId)
        val ended = out[2] as TallyEvent.Ended
        assertEquals(PersonReason.TAKEN_OVER, ended.person)
        assertTrue(TallyEvent.Ended("revoked").revoked)
        assertNull(TallyEvent.Ended("session-ended").person)
        assertEquals(TallyEvent.Ended("session-ended"), feed(TallyStream(), "event: ended\ndata: {}\n\n").single())
    }

    @Test fun twoSecondsOfSilenceIsUnknown() {
        val w = TallyWatch()
        w.on(TallyEvent.Update(Tally(TallyState.ON_PROGRAMME, true, listOf("main")), true), 0)
        assertEquals(TallyState.ON_PROGRAMME, w.shown(2_000).state)
        assertEquals(TallyState.UNKNOWN, w.shown(2_001).state)
    }

    @Test fun reconnectPolicy() {
        val p = TallyPolicy()
        assertEquals(TallyNext.Person(PersonReason.MEMBER_REMOVED), p.afterEnd(TallyEvent.Ended("member-removed")))
        assertEquals(TallyNext.Person(PersonReason.REVOKED), p.afterEnd(TallyEvent.Ended("revoked")))
        assertEquals(TallyNext.NeedsSession, p.afterEnd(TallyEvent.Ended("session-ended")))
        assertEquals(TallyNext.NeedsSession, p.afterFailure(401, null))
        assertEquals(TallyNext.Forbidden, p.afterFailure(403, null))
        assertEquals(TallyNext.Person(PersonReason.OPERATOR_ENDED), p.afterFailure(410, "operator-ended"))
        assertEquals(TallyNext.Reconnect(2_000), p.afterFailure(null, null))
        assertEquals(TallyNext.Reconnect(4_000), p.afterFailure(503, null))
        assertEquals(TallyNext.Reconnect(10_000), p.afterFailure(429, "too-many-streams"))
        repeat(5) { p.afterFailure(null, null) }
        assertEquals(TallyNext.Reconnect(30_000), p.afterFailure(null, null))
        p.connected()
        assertEquals(TallyNext.Reconnect(2_000), p.afterFailure(null, null))
    }

    /** source-tally: `ended replaced` is terminal for the stream (never reconnected by itself) and shows unknown. */
    @Test fun replacedIsTerminalAndShowsUnknown() {
        val st = TallyStream("src")
        val w = TallyWatch()
        listOf("event: tally", "data: {\"source_id\":\"src\",\"state\":\"on_programme\",\"audible\":true,\"programmes\":[\"A\"]}", "")
            .forEach { l -> st.line(l)?.let { w.on(it, 0) } }
        assertEquals(TallyState.ON_PROGRAMME, w.shown(500).state)
        var ended: TallyEvent? = null
        listOf("event: ended", "data: {\"reason\":\"replaced\"}", "").forEach { l -> st.line(l)?.let { ended = it; w.on(it, 600) } }
        assertEquals(TallyEvent.Ended("replaced"), ended)
        assertEquals(TallyNext.Replaced, TallyPolicy().afterEnd(ended as TallyEvent.Ended))
        assertEquals(Tally.UNKNOWN, w.shown(700))
        assertFalse(TallyPolicy().afterEnd(ended as TallyEvent.Ended) is TallyNext.Reconnect)
    }
}
