package studio.conspect.cast.tv.live.session

import org.junit.Assert.*
import org.junit.Test

class LeasesTest {
    @Test fun redactionRemovesEveryCredentialShape() {
        val inputs = listOf(
            "dial https://e.example:443/moq/ingest/cam?ticket=AbC123_-x failed",
            "GET /moq/?token=secret&x=1",
            "Authorization: Bearer ces1.abcdef.ghi",
            "grant cgr1.eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ4In0.c2ln used",
            "jwt [JWT]",
            "callback?code=xyz&state=1",
        )
        val secrets = listOf("AbC123_-x", "secret", "ces1.abcdef", "eyJzdWIiOiJ4In0", "c2lnYXR1cmU", "xyz")
        for (i in inputs) {
            val out = Redact.text(i)
            for (s in secrets) assertFalse("$out leaks $s", out.contains(s))
        }
        assertEquals("dial https://e.example:443/moq/ingest/cam?ticket=<redacted> failed", Redact.text(inputs[0]))
        assertEquals("https://e.example:443", Redact.origin("https://e.example:443/moq/x?ticket=t"))
        assertEquals("", Redact.text(null))
    }

    @Test fun playLeaseParsesMixMinusShapeAndNeverPrintsUrl() {
        val json = """{"lease_id":"l1","generation":3,"expires_at":"2026-12-24T04:00:00Z","expires_in_ms":60000,
            "url":"https://studio.example/moq/?ticket=SECRET","broadcast":"media","protocol":"moqt-16",
            "video":{"codec":"avc1.64001f","coded_width":1280,"coded_height":720,"description":"01"},
            "video_alternatives":[],
            "audio":[{"track":"audio_ret","codec":"mp4a.40.2","sample_rate":48000,"number_of_channels":2,"description":"1190"}],
            "clock_wall_micros":1}"""
        val l = Lease.parsePlay(json, startedMs = 1_000)
        assertEquals("audio_ret", l.audioTrack)
        assertEquals("video", l.videoTrack)
        assertEquals(61_000L, l.timer.deadlineMs)
        assertFalse(l.toString().contains("SECRET"))
        assertThrows(IllegalArgumentException::class.java) {
            Lease.parsePlay(json.replace("https://studio", "http://studio"), 0)
        }
    }

    @Test fun returnLeaseFollowsMoveWithoutDeletingOnReplacementEngine() {
        val requests = mutableListOf<Triple<String, String, String?>>()
        val http = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
                requests += Triple(method, url, bearer)
                return EngineResponse(201, """{"lease_id":"id","generation":1,"expires_in_ms":9000,
                    "url":"https://media.test/moq","broadcast":"media"}""", null)
            }
        }
        var base = "https://old.test"
        var token = "old"
        val leases = EnginePlayLeases(http, { LeaseConnection(base, token) }, "return", { 0L })
        val old = leases.acquire()
        base = "https://new.test"
        token = "new"
        val next = leases.acquire()
        leases.release(old)
        leases.release(next)
        val path = "/api/v1/preview/outputs/return/moq"
        assertEquals(listOf(Triple("POST", "https://old.test$path", "old"),
            Triple("POST", "https://new.test$path", "new"),
            Triple("DELETE", "https://new.test$path/id?generation=1", "new")), requests)
    }

    @Test fun publishLeaseUsesTicketExpiryForTheDial() {
        val json = """{"lease_id":"p1","generation":1,"url":"https://e/moq/ingest/cam-1?ticket=T","broadcast":"cam-1",
            "protocol":"moq-transport-16","tracks":{"camera":true,"mic":false},"ticket_expires_in_ms":30000,
            "expires_at":"2026-12-24T08:00:00Z","expires_in_ms":14400000}"""
        val (lease, grant) = Lease.parsePublish(json, 0)
        assertEquals(30_000L, lease.expiresInMs)
        assertEquals(PublishGrant(camera = true, mic = false, sessionExpiresInMs = 14_400_000), grant)
    }

    @Test fun ingestStatusDrivesSendingAndEndReasons() {
        val s = IngestStatus.parse("""{"lease_id":"p","generation":1,"state":"receiving","receiving":{"video":true,"audio":false},
            "decoded_keyframe":true,"dropped_units":2,"last_media_ms_ago":12,"tally":"unknown","end_reason":null}""")
        assertTrue(s.receiving); assertTrue(s.video); assertFalse(s.audio); assertNull(s.endFailure())
        val waiting = s.copy(state = "connected")
        assertFalse(waiting.receiving)
        assertEquals(LegFailure.PersonNeeded(PersonReason.TAKEN_OVER), s.copy(state = "ended", endReason = "taken_over").endFailure())
        assertEquals(LegFailure.TicketRejected(403), s.copy(endReason = "revoked").endFailure())
        // Owner decision (#1070): an expired lease is redialled with a fresh lease, it does not end the leg.
        assertEquals(LegFailure.TicketRejected(408), s.copy(endReason = "expired").endFailure())
        assertNull(s.copy(endReason = "expired").endFailure()!!.hold)
        assertTrue(s.copy(endReason = "refused").endFailure() is LegFailure.Codec)
    }

    @Test fun ingestReasonCodesFromMoqInteropItems9to14() {
        val s = IngestStatus.parse("""{"state":"ended","receiving":{"video":false,"audio":false},"end_reason":"refused",
            "refusal":"unsupported_codec","degraded":null,"reserved_ms":900000}""")
        assertEquals("unsupported_codec", s.refusal); assertEquals(900_000L, s.reservedMs); assertNull(s.degraded)
        assertTrue(s.endFailure() is LegFailure.Codec)
        for ((r, p) in listOf("taken_over" to PersonReason.TAKEN_OVER, "operator_ended" to PersonReason.OPERATOR_ENDED,
            "member_removed" to PersonReason.MEMBER_REMOVED, "engine_unlinked" to PersonReason.ENGINE_UNLINKED)) {
            assertEquals(LegFailure.PersonNeeded(p), s.copy(endReason = r).endFailure())
        }
        for (r in listOf("closed", "superseded", "stopped", "shutdown", "something_new")) {
            assertNull(r, s.copy(endReason = r).endFailure()!!.hold)
        }
        assertEquals(LegFailure.PersonNeeded(PersonReason.OPERATOR_ENDED), closeCodeFailure("app code=410"))
        assertEquals(LegFailure.PersonNeeded(PersonReason.MEMBER_REMOVED), closeCodeFailure("app code=423"))
        assertEquals(LegFailure.PersonNeeded(PersonReason.ENGINE_UNLINKED), closeCodeFailure("app code=424"))
        assertEquals(LegFailure.PersonNeeded(PersonReason.MEMBER_REMOVED), LegFailure.fromHttp(403, "/problems/member-removed"))
        assertTrue(LegFailure.fromHttp(429, "/problems/moq-capacity") is LegFailure.Busy)
        assertTrue(LegFailure.fromHttp(409, "/problems/moq-publisher-conflict") is LegFailure.Busy)
        assertTrue(LegFailure.fromHttp(503, "/problems/account-unavailable") is LegFailure.Busy)
    }

    @Test fun closeCodesMapToHeldOrRedialledFailures() {
        assertEquals(LegFailure.PersonNeeded(PersonReason.TAKEN_OVER), closeCodeFailure("session closed: app code=409"))
        assertEquals(LegFailure.TicketRejected(408), closeCodeFailure("x app code=408"))
        assertNull(closeCodeFailure("x app code=408")!!.hold)
        assertEquals(LegFailure.TicketRejected(403), closeCodeFailure("app code=403"))
        assertEquals(LegFailure.TicketRejected(401), closeCodeFailure("app code=401"))
        assertTrue(closeCodeFailure("app code=422") is LegFailure.Codec)
        assertNull(closeCodeFailure("connection reset"))
        assertNull(closeCodeFailure(null))
        assertEquals(HoldKind.PERSON, LegFailure.PersonNeeded(PersonReason.TAKEN_OVER).hold)
    }

    private class FakeHttp(val status: Int, val body: String? = null, val problem: String? = null) : EngineHttp {
        val calls = ArrayList<Triple<String, String, String?>>()
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
            calls += Triple(method, url, bearer)
            return EngineResponse(status, this.body, problem)
        }
    }

    @Test fun leaseRequestsSendTheSessionTokenInTheHeaderOnly() {
        val http = FakeHttp(201, """{"lease_id":"p1","generation":7,"url":"https://e/moq/ingest/cam%201?ticket=T",
            "broadcast":"cam 1","protocol":"moq-transport-16","tracks":{"camera":true,"mic":true},
            "ticket_expires_in_ms":30000,"expires_at":"x","expires_in_ms":1000}""")
        val src = EnginePublishLeases(http, "https://e", "cam 1", { "ces1.TOKEN" }, { 5 })
        val lease = src.acquire()
        src.release(lease)
        assertEquals(Triple("POST", "https://e/api/v1/sources/cam%201/moq-publish", "ces1.TOKEN"), http.calls[0])
        assertEquals("DELETE", http.calls[1].first)
        assertEquals("https://e/api/v1/sources/cam%201/moq-publish/p1?generation=7", http.calls[1].second)
        assertTrue(http.calls.none { it.second.contains("TOKEN") })
    }

    @Test fun refusedLeasesAreClassified() {
        fun refused(status: Int, problem: String? = null) = try {
            EnginePublishLeases(FakeHttp(status, "{}", problem), "https://e", "s", { "t" }, { 0 }).acquire(); null
        } catch (e: LeaseRefused) { e.failure }
        assertEquals(LegFailure.SessionAuth(401), refused(401))
        // 409 with an unnamed reason is transient (often our own half-open session): retried, not a hold.
        assertEquals(LegFailure.Busy(409), refused(409, "/problems/moq-publisher-conflict"))
        assertEquals(LegFailure.Unavailable(503), refused(503, "/problems/moq-unavailable"))
        assertEquals(LegFailure.Unavailable(404), refused(404))
        assertTrue(refused(0) is LegFailure.Network)
        assertThrows(IllegalArgumentException::class.java) {
            EnginePublishLeases(FakeHttp(201), "http://e", "s", { "t" }, { 0 })
        }
    }
}
