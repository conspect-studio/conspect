package studio.conspect.cast.tv.link

import java.security.MessageDigest
import java.util.Base64
import org.json.JSONObject

/** Offline oracle only for Web b721d8a9. It has no grant, session or capture API.
 * The pinned proposal is render-only. Neither source can be added locally.
 * Proof IDs simulate already verified distinct requests, not DPoP verification.
 * RECORD denotes one in-memory decision, never server authorization. */
internal enum class Outcome { RECORD, EXISTING, REJECT }
internal enum class StopReview { DENY, CANCEL, REVOKE, LOCK, RESTART, INVALID }
internal data class ResourceRow(val grant: String, val instance: String, val label: String, val direction: String)
internal data class ReviewRows(
    val organization: String, val organizationId: String, val engineer: String, val installation: String,
    val digest: String, val resources: List<ResourceRow>, val camera: Boolean = false, val microphone: Boolean = false,
)

internal class ExactConsent(private val proposal: String, private val decision: String, priorSemantic: String? = null) {
    private val offer = JSONObject(proposal)
    private val digest = sha(proposal)
    private val issued = offer.getLong("issued_at")
    private val expiry = offer.getLong("expires_at")
    private val seen = mutableSetOf<String>()
    private var terminal: StopReview? = null
    private var receipt: String? = priorSemantic
    val recordCount get() = if (receipt == null) 0 else 1

    init {
        require(digest == "k-V4iTsdxIQTPruEEWUdBQOxHdgDd7Jc9KVTrd1Kavc")
        require(sha(decision) == "HbWkokDAv3HORFXKSZ_KVuWGl-3p-jMeK_DqWLgJ_18")
        val response = JSONObject(decision)
        require(response.getString("proposal_digest") == digest && response.getString("decision") == "accept")
        for (field in listOf("pairing_id", "installation_id", "jkt", "expires_at", "v")) {
            require(response.get(field) == offer.get(field))
        }
    }

    // Never share the caller's mutable list with the comparison snapshot.
    val review: ReviewRows get() {
        val grants = offer.getJSONArray("grants")
        return ReviewRows(offer.getString("org_label"), offer.getString("org_id"), offer.getString("engineer_id"),
            offer.getString("installation_id"), digest, List(grants.length()) { index ->
                val grant = grants.getJSONObject(index)
                val directions = grant.getJSONArray("directions")
                require(directions.length() == 1 && directions.getString(0) == "render")
                ResourceRow(grant.getString("grant_id"), grant.getString("instance_id"),
                    grant.getString("instance_label"), directions.getString(0))
            })
    }

    fun invalidate(reason: StopReview) {
        if (terminal == null) terminal = reason
    }

    fun accept(displayed: ReviewRows, current: String, response: String, now: Long, proofId: String): Outcome {
        if (terminal != null || now !in issued until expiry || displayed != review || current != proposal ||
            proofId.isBlank() || seen.size >= 32 || !seen.add(proofId) || response != decision) {
            invalidate(StopReview.INVALID)
            return Outcome.REJECT
        }
        val semantic = sha(response)
        if (receipt == semantic) return Outcome.EXISTING
        if (receipt != null) {
            invalidate(StopReview.INVALID)
            return Outcome.REJECT
        }
        receipt = semantic
        return Outcome.RECORD
    }

    private fun sha(text: String) = Base64.getUrlEncoder().withoutPadding()
        .encodeToString(MessageDigest.getInstance("SHA-256").digest(text.toByteArray()))
}
