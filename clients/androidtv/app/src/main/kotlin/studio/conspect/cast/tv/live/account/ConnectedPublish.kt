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
    /** The account that made this connection ([access] serves only it); null for lab and test wiring. */
    val owner: String? = null,
) {
    /** The account's access token, or why there is none. */
    sealed class AccessResult {
        data class Token(val value: String) : AccessResult()
        data object RefreshRefused : AccessResult()
        data object Unreachable : AccessResult()
    }

    @Volatile private var session: EngineSession? = null
    /** A lost or unreadable redemption reply can mean the engine displaced a previous selection. */
    @Volatile var openResultUnknown = false
        private set
    @Volatile var engineBaseUrl: String? = null
        private set

    /** The current engine session token for lease calls. Throws before [open] succeeded. */
    fun sessionToken(): String = checkNotNull(session) { "no engine session" }.token

    /** First connect: the same as a renewal, for the user's Go live. */
    fun open(): Pair<RenewOutcome, PersonReason?> = renew()

    /** Worker only, after open returns and only if the screen never handed this object to the live rig. */
    fun discardUnclaimed() {
        val unused = session ?: return
        val base = engineBaseUrl ?: return
        session = null
        engineBaseUrl = null
        runCatching { api.closeSession(base, unused) }
    }

    // OK with a person reason is a refusal, not a new session. A previous leg may still have a token.
    fun canEnterLive(outcome: RenewOutcome, person: PersonReason?): Boolean =
        outcome == RenewOutcome.OK && person == null && session != null

    fun renew(): Pair<RenewOutcome, PersonReason?> {
        openResultUnknown = false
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
            openResultUnknown = true
            val s = api.openSession(grant)
            openResultUnknown = false
            session = s
            engineBaseUrl = grant.engineBaseUrl
            RenewOutcome.OK to null
        } catch (e: AccountRefused) {
            if (e.status in 400..499 && e.status != 408) openResultUnknown = false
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

    /** Called lazily on the Return lease worker. Never substitute the publishing credential. */
    fun openReturn(output: String): Pair<String, EngineSession> {
        require(engine.returnFor(publish.id)?.id == output)
        val token = (access() as? AccessResult.Token)?.value ?: error("Return access unavailable")
        val grant = try {
            api.connect(token, engine.engineId, EngineJson.connectBody(engine.orgId, installationId, output,
                setOf(Operation.PLAY_RETURN), sessionHours, publishingObjectId = publish.id))
        } catch (e: AccountRefused) {
            if (e.status == 401) onAccessRejected(token)
            throw e
        }
        val play = api.openSession(grant)
        if (play.objectId != output || play.operations != listOf(Operation.PLAY_RETURN.wire) ||
            play.excludes?.contains(publish.id) != true) {
            val live = session
            if (play.sessionId != live?.sessionId && play.token != live?.token) {
                // Best effort, on the lease worker. Cleanup must not mask the validation failure.
                runCatching { api.closeSession(grant, play) }
            }
            throw IllegalArgumentException("Return session does not match the requested mix-minus")
        }
        return grant.engineBaseUrl to play
    }

    override fun toString() = "ConnectedPublish(engine=${engine.engineId}, object=${publish.id})"
}
