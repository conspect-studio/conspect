package studio.conspect.cast.tv.link

import java.io.File
import java.security.MessageDigest
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class SourceConsentTest {
    // Web #770 cc81a1c8f14a1d0cb9e6808b3e2189b30ad69e51. Offline comparison only.
    private val bytes = File("src/test/resources/source-cc81a1c8/vectors.json").readBytes()
    private val doc = JSONObject(bytes.toString(Charsets.UTF_8))
    private val cases = doc.getJSONArray("cases")
    private val example = cases.getJSONObject(0).getJSONArray("steps").getJSONObject(0).getJSONObject("tuple")
    private val both = TrackChoice(right = true, consent = true)
    private val neither = TrackChoice(right = false, consent = false)

    private fun binding(t: JSONObject) = SourceBinding(
        t.getString("session"), t.getString("proof"), t.getString("tenant"), t.getString("device"),
        t.getString("instance"), t.getString("object"), t.getString("grant"), t.getString("grantEpoch"),
        t.getString("destination"), t.getString("destinationRevision"), t.getString("revokeGeneration"),
        t.getString("operation"), t.getString("cameraResource"), t.getString("micResource"),
    )

    private fun step(model: SourceConsent, row: JSONObject): SourceDecision {
        val key = binding(row.getJSONObject("tuple"))
        fun choice(kind: String) = TrackChoice(row.getBoolean(kind + "Right"), row.getBoolean(kind + "Consent"))
        val track = when (row.getString("track")) {
            "camera" -> SourceTrack.CAMERA
            "mic" -> SourceTrack.MIC
            "none" -> null
            else -> error("unknown track")
        }
        fun selected() = choice(checkNotNull(track).name.lowercase())
        return when (row.getString("action")) {
            "pair", "broker", "reconnect" -> SourceDecision.IGNORED // Not source events.
            "approve" -> model.approveLocal(key, choice("camera"), choice("mic"))
            "start" -> model.startLocal(key, checkNotNull(track), selected())
            "callback" -> model.callback(key, checkNotNull(track), selected())
            "stop", "loss", "revokeTrack" -> model.stop(key, checkNotNull(track))
            "revokeSession", "lock", "background", "offline", "expire" -> model.end(key)
            else -> error("unknown action")
        }
    }

    @Test fun compareEveryPinnedTransition() {
        val sha = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
        assertEquals("cfa99735d3fd3759b3427bd589067b21a7dd97b2348afafd22a32219494085dc", sha)
        assertEquals("HOLD_OFFLINE", doc.getString("status"))
        assertEquals(13, cases.length())
        var count = 0
        repeat(cases.length()) { index ->
            val case = cases.getJSONObject(index)
            val model = SourceConsent()
            val steps = case.getJSONArray("steps")
            val expected = case.getJSONArray("expected")
            assertEquals(steps.length(), expected.length())
            repeat(steps.length()) { i ->
                val actual = step(model, steps.getJSONObject(i))
                assertEquals("${case.getString("id")}[$i]", expected.getString(i), actual.name.lowercase())
                count++
            }
        }
        assertEquals(76, count)
    }

    @Test fun noChangedBindingCanStartStopOrRevokeEitherTrack() {
        val key = binding(example)
        assertEquals(14, example.length())
        for (name in example.keys()) {
            val stale = binding(JSONObject(example.toString()).put(name, "changed"))
            val m = SourceConsent()
            assertEquals(SourceDecision.ACCEPTED, m.approveLocal(key, both, both))
            for (track in SourceTrack.entries) {
                assertEquals(name, SourceDecision.DENIED, m.startLocal(stale, track, both))
                assertEquals(SourceDecision.ACCEPTED, m.startLocal(key, track, both))
                assertEquals(name, SourceDecision.DENIED, m.callback(stale, track, neither))
                assertEquals(name, SourceDecision.DENIED, m.stop(stale, track))
                assertEquals(name, SourceDecision.DENIED, m.end(stale))
                assertEquals(SourceDecision.ACCEPTED, m.callback(key, track, both))
            }
        }
    }

    @Test fun selectedTrackLossIsTerminalAndNewSessionRejectsLateEvents() {
        val key = binding(example)
        for (track in SourceTrack.entries) for (lost in listOf(TrackChoice(true, false), TrackChoice(false, true))) {
            val peer = SourceTrack.entries.single { it != track }
            val m = SourceConsent()
            m.approveLocal(key, both, both)
            for (t in SourceTrack.entries) assertEquals(SourceDecision.ACCEPTED, m.startLocal(key, t, both))
            assertEquals(SourceDecision.DENIED, m.callback(key, track, lost))
            assertEquals(SourceDecision.DENIED, m.startLocal(key, track, both))
            assertEquals(SourceDecision.ACCEPTED, m.callback(key, peer, both))
            m.stopAllLocal()
            assertEquals(SourceDecision.DENIED, m.callback(key, peer, both))
            val next = key.copy(session = "session_b")
            assertEquals(SourceDecision.DENIED, m.approveLocal(next, both, both))
            val replacement = SourceConsent()
            replacement.approveLocal(next, both, both)
            replacement.startLocal(next, track, both)
            assertEquals(SourceDecision.DENIED, replacement.callback(key, track, both))
            assertEquals(SourceDecision.DENIED, replacement.end(key))
            assertEquals(SourceDecision.ACCEPTED, replacement.callback(next, track, both))
        }
    }

    @Test fun rejectEmptyOrAliasedResourcesAndLatchEarlyLocalClose() {
        val key = binding(example)
        for (bad in listOf(key.copy(cameraResource = key.micResource), key.copy(destination = " "),
            key.copy(operation = "render"), key.copy(grantEpoch = ""))) {
            assertEquals(SourceDecision.DENIED, SourceConsent().approveLocal(bad, both, both))
        }
        val closed = SourceConsent()
        closed.stopAllLocal()
        assertEquals(SourceDecision.DENIED, closed.approveLocal(key, both, both))
    }
}
