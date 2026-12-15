package studio.conspect.cast.tv.link

enum class BackKind { PHONE, TV }
enum class StopReason { LOCAL_STOP, BACKGROUND, SCREEN_LOCK, FOCUS_LOST, REVOKED, FORGET }
enum class Refusal { WRONG_ORG, MALFORMED, NOT_GRANTED, UNAVAILABLE, DENIED, NOT_FOREGROUND, NOTHING_SELECTED, BUSY }

sealed interface LinkEvent {
    /** A future accepted web contract or a fixture delivered an approval. */
    data class OfferReceived(val offer: Offer) : LinkEvent
    data class ItemsRevealed(val items: Set<ReviewItem>) : LinkEvent
    data object Accept : LinkEvent
    data object Reject : LinkEvent
    data class Back(val kind: BackKind) : LinkEvent
    data class InventoryChanged(val inventory: Inventory) : LinkEvent
    data class Select(val key: SourceKey, val on: Boolean) : LinkEvent
    data class Start(val instanceId: String, val foreground: Boolean) : LinkEvent
    data class PermissionResult(val key: SourceKey, val granted: Boolean) : LinkEvent
    data class Stop(val reason: StopReason) : LinkEvent
    data class ClearDenial(val key: SourceKey) : LinkEvent
    data class Revoked(val instanceIds: Set<String>?) : LinkEvent // null = the whole organisation
    data object Booted : LinkEvent
    /** Local removal. Works offline; server removal is deferred. */
    data object Forget : LinkEvent
}

/** Requests for the platform; the machine never touches a sensor or the network itself. */
sealed interface LinkEffect {
    data class LeaveApproval(val kind: BackKind) : LinkEffect
    data class ReportAccepted(val approvalId: String) : LinkEffect
    data class ReportRejected(val approvalId: String) : LinkEffect
    data class StartCapture(val instanceId: String, val sources: Set<SourceKind>) : LinkEffect
    data class StopCapture(val reason: StopReason) : LinkEffect
    data object WipeLocal : LinkEffect
    data object DeferServerRemoval : LinkEffect
    data class Refused(val why: Refusal) : LinkEffect
}

data class Transition(val state: LinkState, val effects: List<LinkEffect> = emptyList())

/** Pure reducer: `(state, event) -> (state, effects)`. No clock, no I/O, no randomness. */
object LinkMachine {
    fun reduce(s: LinkState, e: LinkEvent): Transition = when (e) {
        is LinkEvent.OfferReceived -> offer(s, e.offer)
        is LinkEvent.ItemsRevealed -> {
            val o = s.offer
            if (o == null) Transition(s) else Transition(s.copy(reviewed = s.reviewed + (e.items intersect o.reviewItems().toSet())))
        }
        LinkEvent.Accept -> accept(s)
        LinkEvent.Reject -> {
            val o = s.offer
            if (o == null) Transition(s)
            else Transition(s.copy(offer = null, reviewed = emptySet()), listOf(LinkEffect.ReportRejected(o.approvalId)))
        }
        // Back never approves. The offer stays pending (TV: back to the pending card; phone: previous screen),
        // and the next visit must read every row again.
        is LinkEvent.Back ->
            if (s.offer == null) Transition(s)
            else Transition(s.copy(reviewed = emptySet()), listOf(LinkEffect.LeaveApproval(e.kind)))
        is LinkEvent.InventoryChanged -> inventory(s, e.inventory)
        is LinkEvent.Select -> select(s, e.key, e.on)
        is LinkEvent.Start -> start(s, e)
        is LinkEvent.PermissionResult -> permission(s, e)
        is LinkEvent.Stop -> stop(s, e.reason)
        is LinkEvent.ClearDenial -> Transition(s.copy(denied = s.denied - e.key))
        is LinkEvent.Revoked -> revoke(s, e.instanceIds)
        LinkEvent.Booted -> Transition(s.copy(active = null)) // no sensor, no resume, nothing started
        LinkEvent.Forget -> forget(s)
    }

    private fun offer(s: LinkState, o: Offer): Transition {
        if (!o.isWellFormed()) return Transition(s, listOf(LinkEffect.Refused(Refusal.MALFORMED)))
        val g = s.grant
        if (g != null && g.org != o.org) return Transition(s, listOf(LinkEffect.Refused(Refusal.WRONG_ORG)))
        return Transition(s.copy(offer = o, reviewed = emptySet()))
    }

    private fun accept(s: LinkState): Transition {
        val o = s.offer ?: return Transition(s)
        if (!s.canAccept) return Transition(s) // unread rights: Accept is not enabled
        val merged = LinkedHashMap<String, InstanceOffer>()
        s.grant?.instances?.forEach { merged[it.id] = it }
        for (i in o.instances) merged[i.id] = merged[i.id]?.let { it.copy(label = i.label, rights = it.rights + i.rights) } ?: i
        val grant = Grant(o.account, o.org, merged.values.toList())
        return Transition(s.copy(grant = grant, offer = null, reviewed = emptySet()), listOf(LinkEffect.ReportAccepted(o.approvalId)))
    }

    private fun inventory(s: LinkState, inv: Inventory): Transition {
        val gone = s.selected.filter { it.kind !in inv.sources }.toSet()
        val a = s.active
        val lostActive = a != null && a.sources.any { it !in inv.sources }
        val next = s.copy(inventory = inv, selected = s.selected - gone)
        return if (lostActive) stop(next, StopReason.FOCUS_LOST) else Transition(next)
    }

    private fun select(s: LinkState, key: SourceKey, on: Boolean): Transition {
        if (!on) {
            val next = s.copy(selected = s.selected - key)
            val a = s.active
            return if (a != null && a.instanceId == key.instanceId && key.kind in a.sources) {
                val left = a.sources - key.kind
                if (left.isEmpty()) stop(next, StopReason.LOCAL_STOP)
                else Transition(next.copy(active = a.copy(sources = left)), listOf(LinkEffect.StopCapture(StopReason.LOCAL_STOP)))
            } else Transition(next)
        }
        val g = s.grant
        return when {
            g == null || key.kind.right !in g.rightsOf(key.instanceId) -> refuse(s, Refusal.NOT_GRANTED)
            key in s.denied -> refuse(s, Refusal.DENIED)
            key.kind !in s.inventory.sources -> refuse(s, Refusal.UNAVAILABLE)
            else -> Transition(s.copy(selected = s.selected + key))
        }
    }

    private fun start(s: LinkState, e: LinkEvent.Start): Transition {
        val g = s.grant
        val chosen = s.selected.filter { it.instanceId == e.instanceId }.map { it.kind }.toSet()
        return when {
            s.active != null -> refuse(s, Refusal.BUSY)
            !e.foreground -> refuse(s, Refusal.NOT_FOREGROUND)
            g == null -> refuse(s, Refusal.NOT_GRANTED)
            chosen.isEmpty() -> refuse(s, Refusal.NOTHING_SELECTED)
            chosen.any { it.right !in g.rightsOf(e.instanceId) } -> refuse(s, Refusal.NOT_GRANTED)
            else -> Transition(s.copy(active = ActiveShare(e.instanceId, chosen)), listOf(LinkEffect.StartCapture(e.instanceId, chosen)))
        }
    }

    private fun permission(s: LinkState, e: LinkEvent.PermissionResult): Transition {
        val a = s.active ?: return Transition(s)
        if (a.instanceId != e.key.instanceId || e.key.kind !in a.sources || e.granted) return Transition(s)
        // A local denial is sticky until the person clears it in the app.
        val next = s.copy(selected = s.selected - e.key, denied = s.denied + e.key)
        val left = a.sources - e.key.kind
        return if (left.isEmpty()) stop(next, StopReason.LOCAL_STOP)
        else Transition(next.copy(active = a.copy(sources = left)), listOf(LinkEffect.StopCapture(StopReason.LOCAL_STOP)))
    }

    /** Stop always works, with or without a network or a server. */
    private fun stop(s: LinkState, reason: StopReason): Transition =
        if (s.active == null) Transition(s) else Transition(s.copy(active = null), listOf(LinkEffect.StopCapture(reason)))

    private fun revoke(s: LinkState, ids: Set<String>?): Transition {
        val g = s.grant ?: return Transition(s)
        if (ids == null) return forget(s, StopReason.REVOKED, wipe = true, defer = false)
        val left = g.instances.filter { it.id !in ids }
        if (left.isEmpty()) return forget(s, StopReason.REVOKED, wipe = true, defer = false)
        val next = s.copy(
            grant = g.copy(instances = left),
            selected = s.selected.filter { it.instanceId !in ids }.toSet(),
            denied = s.denied.filter { it.instanceId !in ids }.toSet(),
        )
        val a = s.active
        return if (a != null && a.instanceId in ids) stop(next, StopReason.REVOKED) else Transition(next)
    }

    private fun forget(s: LinkState, reason: StopReason = StopReason.FORGET, wipe: Boolean = true, defer: Boolean = true): Transition {
        val effects = buildList {
            if (s.active != null) add(LinkEffect.StopCapture(reason))
            if (wipe) add(LinkEffect.WipeLocal)
            if (defer) add(LinkEffect.DeferServerRemoval)
        }
        return Transition(LinkState(inventory = s.inventory), effects)
    }

    private fun refuse(s: LinkState, why: Refusal) = Transition(s, listOf(LinkEffect.Refused(why)))
}
