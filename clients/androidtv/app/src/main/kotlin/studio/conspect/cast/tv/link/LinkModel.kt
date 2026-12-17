package studio.conspect.cast.tv.link

/** What an approving organisation may do with this install, per instance. Camera and microphone are separate rights. */
enum class Right { SCREEN, CAMERA, MICROPHONE }

/** A local capture source. Always its own right, selector and denial. */
enum class SourceKind(val right: Right) { CAMERA(Right.CAMERA), MICROPHONE(Right.MICROPHONE) }

/** One instance and the exact rights the approver granted on it. */
data class InstanceOffer(val id: String, val label: String, val rights: Set<Right>)

/**
 * An approval waiting for local acceptance (ADR-0115 step 3). Built only from a future, accepted web contract
 * (conspect-studio/web#580) or from test fixtures; nothing in the release runtime constructs one.
 */
data class Offer(
    val approvalId: String,
    val account: String,
    val org: String,
    val instances: List<InstanceOffer>,
) {
    /** Everything the person must see before Accept: who approved, which org, each instance and each right. */
    fun reviewItems(): List<ReviewItem> = buildList {
        add(ReviewItem(ReviewKind.ACCOUNT, ""))
        add(ReviewItem(ReviewKind.ORG, ""))
        for (i in instances) {
            add(ReviewItem(ReviewKind.INSTANCE, i.id))
            for (r in Right.values()) if (r in i.rights) add(ReviewItem(ReviewKind.RIGHT, "${i.id}/${r.name}"))
        }
        add(ReviewItem(ReviewKind.DISCLOSURE, ""))
    }

    /** False for an offer the machine must ignore: blank identity, no instance, duplicate id or a right-less instance. */
    fun isWellFormed(): Boolean =
        approvalId.isNotBlank() && isShowable(account) && isShowable(org) && instances.isNotEmpty() &&
            instances.all { isShowable(it.id) && isShowable(it.label) && it.rights.isNotEmpty() } &&
            instances.map { it.id }.toSet().size == instances.size
}

/** DISCLOSURE: the default-off safety note. It is required evidence like every other row. */
enum class ReviewKind { ACCOUNT, ORG, INSTANCE, RIGHT, DISCLOSURE }

data class ReviewItem(val kind: ReviewKind, val key: String)

/** Approved, local record: the exact org and per-instance rights the person accepted. */
data class Grant(val account: String, val org: String, val instances: List<InstanceOffer>) {
    fun rightsOf(instanceId: String): Set<Right> = instances.firstOrNull { it.id == instanceId }?.rights ?: emptySet()
}

data class SourceKey(val instanceId: String, val kind: SourceKind)

enum class Availability { AVAILABLE, UNAVAILABLE }

/** An independently routable display of this device. Mirrored displays arrive as one entry (ADR-0115). */
data class LocalScreen(val id: String, val label: String, val availability: Availability)

/**
 * What this device can do locally, reported by the platform. [sources] absent = unknown, never assumed available.
 * Nothing probes a sensor to fill this in; a camera or microphone is only opened by an explicit Start.
 */
data class Inventory(val screens: List<LocalScreen> = emptyList(), val sources: Set<SourceKind> = emptySet())

/** A live, locally started share to one destination instance. Never survives process death or lost foreground. */
data class ActiveShare(val instanceId: String, val sources: Set<SourceKind>)

enum class Phase { UNLINKED, PENDING, LINKED }

/** The whole local pairing/consent state. The default is unlinked, nothing selected, nothing shared. */
data class LinkState(
    val grant: Grant? = null,
    val offer: Offer? = null,
    val reviewed: Set<ReviewItem> = emptySet(),
    val inventory: Inventory = Inventory(),
    val selected: Set<SourceKey> = emptySet(),
    val denied: Set<SourceKey> = emptySet(),
    val active: ActiveShare? = null,
    /** Approvals the server revoked; a later offer carrying one of these ids is stale and refused. */
    val revokedApprovals: Set<String> = emptySet(),
) {
    /** The one instance the current selection would share to; selections never span instances. */
    val destination: String? get() = selected.firstOrNull()?.instanceId

    val phase: Phase
        get() = when {
            offer != null -> Phase.PENDING // an expansion over an existing grant is reviewed like a first link
            grant != null -> Phase.LINKED
            else -> Phase.UNLINKED
        }

    /** Accept is enabled only after every account, org, instance and right row of the offer was shown. */
    val canAccept: Boolean
        get() = offer != null && reviewed.containsAll(offer.reviewItems())
}

/** Untrusted text with controls and bidi overrides removed. Never shortened: an identity must be shown whole. */
fun cleanText(raw: String): String = raw.filter { c ->
    !c.isISOControl() && c !in '\u202A'..'\u202E' && c !in '\u2066'..'\u2069' && c != '\u200E' && c != '\u200F'
}.trim()

const val MAX_IDENTITY = 256

/** Shown whole or not at all: non-blank, already clean and bounded. Anything else makes the offer malformed. */
fun isShowable(raw: String): Boolean = raw.isNotBlank() && raw == cleanText(raw) && raw.length <= MAX_IDENTITY
