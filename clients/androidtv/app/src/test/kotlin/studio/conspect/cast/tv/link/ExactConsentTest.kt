package studio.conspect.cast.tv.link

import java.io.File
import org.junit.Assert.*
import org.junit.Test

class ExactConsentTest {
    private val dir = File("src/androidTest/assets/offline-b721d8a9")
    private val proposal = File(dir, "proposal.json").readText()
    private val decision = File(dir, "decision.json").readText()
    private val now = 1800000001L
    private val model = ExactConsent(proposal, decision)
    private val rows = model.review

    @Test fun reviewIsExactlyThePinnedRenderOnlyOffer() {
        assertEquals("Café Fixture", rows.organization)
        assertEquals(listOf("Studio A", "Studio B"), rows.resources.map { it.label })
        assertEquals(listOf("ib_fixture_a", "ib_fixture_b"), rows.resources.map { it.instance })
        assertEquals(listOf("grant_a", "grant_b"), rows.resources.map { it.grant })
        assertTrue(rows.resources.all { it.direction == "render" })
        assertFalse(rows.camera || rows.microphone)
        assertEquals(Outcome.RECORD, model.accept(rows, proposal, decision, now, "proof1"))
        assertEquals(Outcome.EXISTING, model.accept(rows, proposal, decision, now, "proof2"))
        assertEquals(1, model.recordCount)
        assertEquals(Outcome.REJECT, model.accept(rows, proposal, decision, now, "proof2"))
        assertEquals(1, model.recordCount)
    }

    @Test fun alteredDisplayOrSourceCannotBorrowApprovalEvenAfterRestoringOriginal() {
        val a = rows.resources.first()
        for (changed in listOf(rows.copy(organization = "Other"), rows.copy(resources = rows.resources.reversed()),
            rows.copy(resources = listOf(a)), rows.copy(resources = listOf(a.copy(label = "B")) + rows.resources.last()),
            rows.copy(camera = true), rows.copy(microphone = true), rows.copy(camera = true, microphone = true),
            rows.copy(engineer = "other"), rows.copy(digest = "other"))) {
            val attempt = ExactConsent(proposal, decision)
            assertEquals(Outcome.REJECT, attempt.accept(changed, proposal, decision, now, "a"))
            assertClosed(attempt)
        }
    }

    @Test fun mutationExpiryAndChangedSemanticDecisionInvalidateReview() {
        for ((p, d, t) in listOf(Triple(proposal + " ", decision, now),
            Triple(proposal.replace("render", "publish"), decision, now),
            Triple(proposal.replace("grant_a", "grant_c"), decision, now),
            Triple(proposal, decision.replace("accept", "deny"), now),
            Triple(proposal, decision, 1799999999L), Triple(proposal, decision, 1800000300L))) {
            val attempt = ExactConsent(proposal, decision)
            assertEquals(Outcome.REJECT, attempt.accept(rows, p, d, t, "a"))
            assertClosed(attempt)
        }
    }

    @Test fun denialCancelLockRestartAndRevocationInvalidateBothPendingAndRetry() {
        for (event in StopReview.entries) for (recorded in listOf(false, true)) {
            val attempt = ExactConsent(proposal, decision)
            if (recorded) assertEquals(Outcome.RECORD, attempt.accept(rows, proposal, decision, now, "a"))
            attempt.invalidate(event)
            assertClosed(attempt, if (recorded) 1 else 0)
        }
    }

    @Test fun conflictingReceiptAndExpiryCannotCreateAnotherRecord() {
        val recorded = ExactConsent(proposal, decision, "HbWkokDAv3HORFXKSZ_KVuWGl-3p-jMeK_DqWLgJ_18")
        assertEquals(Outcome.EXISTING, recorded.accept(rows, proposal, decision, now, "retry"))
        val conflicting = ExactConsent(proposal, decision, "different-semantic-digest")
        assertEquals(Outcome.REJECT, conflicting.accept(rows, proposal, decision, now, "retry"))
        assertClosed(conflicting, 1)
        for (expired in listOf(false, true)) {
            val attempt = ExactConsent(proposal, decision)
            assertEquals(Outcome.RECORD, attempt.accept(rows, proposal, decision, now, "a"))
            val incoming = if (expired) decision else decision.replace("accept", "deny")
            assertEquals(Outcome.REJECT, attempt.accept(rows, proposal, incoming, if (expired) 1800000300 else now, "b"))
            assertClosed(attempt, 1)
        }
    }

    private fun assertClosed(attempt: ExactConsent, count: Int = 0) {
        assertEquals(Outcome.REJECT, attempt.accept(rows, proposal, decision, now, "fresh"))
        assertEquals(count, attempt.recordCount)
    }
}
