package studio.conspect.cast.tv.link

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.link.LinkFixtures.camera
import studio.conspect.cast.tv.link.LinkFixtures.mic
import studio.conspect.cast.tv.link.LinkFixtures.offer

class LinkMachineTest {
    private fun step(s: LinkState, e: LinkEvent) = LinkMachine.reduce(s, e)

    @Test fun startsUnlinkedWithNothingSelectedOrShared() {
        val s = LinkState()
        assertEquals(Phase.UNLINKED, s.phase)
        assertTrue(s.selected.isEmpty()); assertNull(s.active); assertFalse(s.canAccept)
    }

    @Test fun offerMakesPendingButGrantsNothing() {
        val s = LinkFixtures.pending()
        assertEquals(Phase.PENDING, s.phase); assertNull(s.grant); assertTrue(s.reviewed.isEmpty())
    }

    @Test fun acceptIsIgnoredUntilEveryRowWasRevealed() {
        val all = offer.reviewItems()
        var s = LinkFixtures.pending()
        s = step(s, LinkEvent.ItemsRevealed(all.dropLast(1).toSet())).state
        assertFalse(s.canAccept)
        val t = step(s, LinkEvent.Accept)
        assertEquals(Phase.PENDING, t.state.phase); assertTrue(t.effects.isEmpty())
        s = step(s, LinkEvent.ItemsRevealed(setOf(all.last()))).state
        assertTrue(s.canAccept)
    }

    @Test fun reviewCoversAccountOrgEveryInstanceAndEveryRight() {
        val kinds = offer.reviewItems()
        assertEquals(1, kinds.count { it.kind == ReviewKind.ACCOUNT })
        assertEquals(1, kinds.count { it.kind == ReviewKind.ORG })
        assertEquals(2, kinds.count { it.kind == ReviewKind.INSTANCE })
        assertEquals(4, kinds.count { it.kind == ReviewKind.RIGHT })
    }

    @Test fun revealingRowsOutsideTheOfferDoesNotCount() {
        val s = step(LinkFixtures.pending(), LinkEvent.ItemsRevealed(setOf(ReviewItem(ReviewKind.RIGHT, "x/CAMERA")))).state
        assertTrue(s.reviewed.isEmpty())
    }

    @Test fun acceptLinksWithExactRightsAndDefaultsEverythingOff() {
        val t = step(LinkFixtures.reviewedAll(), LinkEvent.Accept)
        assertEquals(Phase.LINKED, t.state.phase)
        assertEquals(setOf(Right.SCREEN), t.state.grant!!.rightsOf("inst-b"))
        assertTrue(t.state.selected.isEmpty()); assertNull(t.state.active)
        assertEquals(listOf<LinkEffect>(LinkEffect.ReportAccepted("appr-1")), t.effects)
        assertTrue(t.effects.none { it is LinkEffect.StartCapture })
    }

    @Test fun rejectReturnsToUnlinkedAndReports() {
        val t = step(LinkFixtures.reviewedAll(), LinkEvent.Reject)
        assertEquals(Phase.UNLINKED, t.state.phase)
        assertEquals(listOf<LinkEffect>(LinkEffect.ReportRejected("appr-1")), t.effects)
    }

    @Test fun tvBackLeavesUnapprovedStaysPendingAndRequiresRereading() {
        val t = step(LinkFixtures.reviewedAll(), LinkEvent.Back(BackKind.TV))
        assertEquals(Phase.PENDING, t.state.phase); assertNull(t.state.grant)
        assertTrue(t.state.reviewed.isEmpty()); assertFalse(t.state.canAccept)
        assertEquals(listOf<LinkEffect>(LinkEffect.LeaveApproval(BackKind.TV)), t.effects)
    }

    @Test fun phoneBackGrantsNoNewRights() {
        val before = LinkFixtures.linked()
        val extra = offer.copy(approvalId = "appr-2", instances = listOf(InstanceOffer("inst-c", "C", setOf(Right.CAMERA))))
        var s = step(before, LinkEvent.OfferReceived(extra)).state
        s = step(s, LinkEvent.ItemsRevealed(extra.reviewItems().toSet())).state
        val t = step(s, LinkEvent.Back(BackKind.PHONE))
        assertEquals(before.grant, t.state.grant)
        assertTrue(t.state.grant!!.rightsOf("inst-c").isEmpty())
        assertEquals(Phase.LINKED, t.state.phase)
    }

    @Test fun malformedOfferIsRefused() {
        val bad = offer.copy(instances = listOf(InstanceOffer("i", "I", emptySet())))
        val t = step(LinkState(), LinkEvent.OfferReceived(bad))
        assertEquals(Phase.UNLINKED, t.state.phase)
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.MALFORMED)), t.effects)
    }

    @Test fun anotherOrganisationCannotBeAddedWithoutUnlinking() {
        val t = step(LinkFixtures.linked(), LinkEvent.OfferReceived(offer.copy(org = "Other Org")))
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.WRONG_ORG)), t.effects)
        assertNull(t.state.offer)
    }

    @Test fun newRightsNeedFreshAcceptanceAndMergeWithoutDroppingOldOnes() {
        val more = offer.copy(approvalId = "appr-3", instances = listOf(InstanceOffer("inst-b", "Studio B", setOf(Right.CAMERA))))
        var s = step(LinkFixtures.linked(), LinkEvent.OfferReceived(more)).state
        assertEquals(setOf(Right.SCREEN), s.grant!!.rightsOf("inst-b"))
        s = step(s, LinkEvent.ItemsRevealed(more.reviewItems().toSet())).state
        s = step(s, LinkEvent.Accept).state
        assertEquals(setOf(Right.SCREEN, Right.CAMERA), s.grant!!.rightsOf("inst-b"))
    }

    @Test fun selectorsAreIndependentAndDefaultOff() {
        var s = LinkFixtures.linked()
        s = step(s, LinkEvent.Select(camera, true)).state
        assertEquals(setOf(camera), s.selected)
        s = step(s, LinkEvent.Select(mic, true)).state
        s = step(s, LinkEvent.Select(camera, false)).state
        assertEquals(setOf(mic), s.selected)
    }

    @Test fun cannotSelectUngrantedOrUnavailableSource() {
        val s = LinkFixtures.linked()
        val notGranted = step(s, LinkEvent.Select(SourceKey("inst-b", SourceKind.CAMERA), true))
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.NOT_GRANTED)), notGranted.effects)
        val noMic = step(s, LinkEvent.InventoryChanged(Inventory(sources = setOf(SourceKind.CAMERA)))).state
        val t = step(noMic, LinkEvent.Select(mic, true))
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.UNAVAILABLE)), t.effects)
    }

    @Test fun linkingBootAndInventoryNeverStartCapture() {
        val all = listOf(
            step(LinkFixtures.reviewedAll(), LinkEvent.Accept),
            step(LinkFixtures.linked(), LinkEvent.Booted),
            step(LinkFixtures.linked(), LinkEvent.InventoryChanged(LinkFixtures.inventory)),
        )
        for (t in all) { assertNull(t.state.active); assertTrue(t.effects.none { it is LinkEffect.StartCapture }) }
    }

    private fun selectedBoth(): LinkState {
        var s = LinkFixtures.linked()
        s = step(s, LinkEvent.Select(camera, true)).state
        return step(s, LinkEvent.Select(mic, true)).state
    }

    @Test fun startNeedsForegroundAndASelection() {
        val linked = LinkFixtures.linked()
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.NOTHING_SELECTED)),
            step(linked, LinkEvent.Start("inst-a", true)).effects)
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.NOT_FOREGROUND)),
            step(selectedBoth(), LinkEvent.Start("inst-a", false)).effects)
        val t = step(selectedBoth(), LinkEvent.Start("inst-a", true))
        assertEquals(listOf<LinkEffect>(LinkEffect.StartCapture("inst-a", setOf(SourceKind.CAMERA, SourceKind.MICROPHONE))), t.effects)
        assertEquals(ActiveShare("inst-a", setOf(SourceKind.CAMERA, SourceKind.MICROPHONE)), t.state.active)
    }

    @Test fun secondStartWhileActiveIsBusy() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.BUSY)), step(on, LinkEvent.Start("inst-a", true)).effects)
    }

    @Test fun everyForegroundLossReasonStopsCaptureAndKeepsSelectorsOff_NoAutoResume() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        for (r in listOf(StopReason.BACKGROUND, StopReason.SCREEN_LOCK, StopReason.FOCUS_LOST, StopReason.LOCAL_STOP)) {
            val t = step(on, LinkEvent.Stop(r))
            assertNull(t.state.active); assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(r)), t.effects)
            // Returning to the app with the old selection does not start anything by itself.
            assertTrue(step(t.state, LinkEvent.Booted).effects.isEmpty())
        }
        assertTrue(step(LinkFixtures.linked(), LinkEvent.Stop(StopReason.LOCAL_STOP)).effects.isEmpty())
    }

    @Test fun deniedPermissionIsStickyUntilClearedAndOtherSourceContinues() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.PermissionResult(camera, false))
        assertTrue(camera in t.state.denied); assertFalse(camera in t.state.selected)
        assertEquals(setOf(SourceKind.MICROPHONE), t.state.active!!.sources)
        val again = step(t.state, LinkEvent.Select(camera, true))
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.DENIED)), again.effects)
        val cleared = step(t.state, LinkEvent.ClearDenial(camera)).state
        assertTrue(camera !in cleared.denied)
        assertTrue(camera in step(cleared, LinkEvent.Select(camera, true)).state.selected)
    }

    @Test fun lastSourceDeniedEndsTheShare() {
        var s = step(LinkFixtures.linked(), LinkEvent.Select(camera, true)).state
        s = step(s, LinkEvent.Start("inst-a", true)).state
        val t = step(s, LinkEvent.PermissionResult(camera, false))
        assertNull(t.state.active)
        assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(StopReason.LOCAL_STOP)), t.effects)
    }

    @Test fun losingASourceInInventoryStopsItsShare() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.InventoryChanged(Inventory(sources = setOf(SourceKind.CAMERA))))
        assertNull(t.state.active); assertTrue(mic !in t.state.selected)
        assertTrue(t.effects.any { it is LinkEffect.StopCapture })
    }

    @Test fun revokingAnInstanceStopsItsShareAndDropsItsSelection_NeverStartsAnything() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.Revoked(setOf("inst-a")))
        assertNull(t.state.active); assertTrue(t.state.selected.isEmpty())
        assertEquals(setOf("inst-b"), t.state.grant!!.instances.map { it.id }.toSet())
        assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(StopReason.REVOKED)), t.effects)
    }

    @Test fun revokingEverythingUnlinksAndWipes() {
        val t = step(LinkFixtures.linked(), LinkEvent.Revoked(null))
        assertEquals(Phase.UNLINKED, t.state.phase); assertTrue(LinkEffect.WipeLocal in t.effects)
        val all = step(LinkFixtures.linked(), LinkEvent.Revoked(setOf("inst-a", "inst-b")))
        assertEquals(Phase.UNLINKED, all.state.phase)
    }

    @Test fun forgetWorksOfflineStopsSharingWipesLocalAndDefersServerRemoval() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.Forget)
        assertEquals(Phase.UNLINKED, t.state.phase)
        assertTrue(t.state.selected.isEmpty() && t.state.denied.isEmpty() && t.state.grant == null && t.state.active == null)
        assertEquals(listOf(LinkEffect.StopCapture(StopReason.FORGET), LinkEffect.WipeLocal, LinkEffect.DeferServerRemoval), t.effects)
    }

    @Test fun forgetClearsLocalDenials() {
        var s = step(LinkFixtures.linked(), LinkEvent.Select(camera, true)).state
        s = step(step(s, LinkEvent.Start("inst-a", true)).state, LinkEvent.PermissionResult(camera, false)).state
        assertTrue(s.denied.isNotEmpty())
        assertTrue(step(s, LinkEvent.Forget).state.denied.isEmpty())
    }

    @Test fun displayTextStripsControlsAndBidiOverridesAndBounds() {
        assertEquals("Studio A", displayText("\u202EStudio\u0000 A\n"))
        assertEquals(80, displayText("x".repeat(500)).length)
    }
}
