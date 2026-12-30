package studio.conspect.cast.tv.live.account

import studio.conspect.cast.tv.live.session.PersonReason
import studio.conspect.cast.tv.live.session.RenewOutcome

/**
 * The connected flow's side of one broadcast (#1070): connect to an engine for a publish object, open the engine
 * session, and keep its token in memory for the publisher's lease calls. On a SESSION hold the rig asks [renew]: a
 * fresh grant and session, the old session left to expire (never torn down while it may still be sending).
 *
 * - The OAuth access token comes from [access]; a refused refresh (invalid_grant) is [RenewOutcome.REFRESH_REFUSED],
 *   only a notice: nothing that is sending stops.
 * - A backend refusal that names a person (member removed, engine unlinked, ...) is reported as that person reason.
 * - Anything else (network, 5xx) is BACKEND_UNREACHABLE: the supervisor backs off and retries for ever.
 * Not thread-safe by itself: [open] and [renew] are called from one worker.
 */
internal class ConnectedPublish(
    private val api: AccountApi,
    private val access: () -> AccessResult,
    val engine: EngineEntry,
    val publish: PublishObject,
    private val installationId: String,
    private val sessionHours: Int = 12,
    private val onAccessRejected: (String) -> Unit = {},
) {
    /** The account's access token, or why there is none. */
    sealed class AccessResult {
        data class Token(val value: String) : AccessResult()
        data object RefreshRefused : AccessResult()
        data object Unreachable : AccessResult()
    }

    @Volatile private var session: EngineSession? = null
    @Volatile var engineBaseUrl: String? = null
        private set

    /** The current engine session token for lease calls. Throws before [open] succeeded. */
    fun sessionToken(): String = checkNotNull(session) { "no engine session" }.token

    /** First connect: the same as a renewal, for the user's Go live. */
    fun open(): Pair<RenewOutcome, PersonReason?> = renew()

    // OK with a person reason is a refusal, not a new session. A previous leg may still have a token.
    fun canEnterLive(outcome: RenewOutcome, person: PersonReason?): Boolean =
        outcome == RenewOutcome.OK && person == null && session != null

    fun renew(): Pair<RenewOutcome, PersonReason?> {
        val token = when (val a = access()) {
            is AccessResult.Token -> a.value
            AccessResult.RefreshRefused -> return RenewOutcome.REFRESH_REFUSED to null
            AccessResult.Unreachable -> return RenewOutcome.BACKEND_UNREACHABLE to null
        }
        val ops = buildSet {
            if (publish.camera) add(Operation.PUBLISH_CAMERA)
            if (publish.mic) add(Operation.PUBLISH_MIC)
        }
        return try {
            val grant = api.connect(token, engine.engineId,
                EngineJson.connectBody(engine.orgId, installationId, publish.id, ops, sessionHours))
            // Redeemed exactly once, whatever happens next.
            val s = api.openSession(grant)
            session = s
            engineBaseUrl = grant.engineBaseUrl
            RenewOutcome.OK to null
        } catch (e: AccountRefused) {
            val person = PersonReason.entries.firstOrNull { e.problem?.endsWith("/" + it.code) == true }
            when {
                person != null -> RenewOutcome.OK to person
                e.status == 401 -> {
                    onAccessRejected(token)
                    RenewOutcome.BACKEND_UNREACHABLE to null
                }
                else -> RenewOutcome.BACKEND_UNREACHABLE to null
            }
        } catch (e: Exception) {
            RenewOutcome.BACKEND_UNREACHABLE to null
        }
    }

    override fun toString() = "ConnectedPublish(engine=${engine.engineId}, object=${publish.id})"
}
