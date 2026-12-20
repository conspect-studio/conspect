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
        assertEquals(1, kinds.count { it.kind == ReviewKind.DISCLOSURE })
    }

    @Test fun identityAndRightsWithoutTheDisclosureLeaveAcceptDisabledUntilItIsRead() {
        val noNote = offer.reviewItems().filter { it.kind != ReviewKind.DISCLOSURE }.toSet()
        var s = step(LinkFixtures.pending(), LinkEvent.ItemsRevealed(noNote)).state
        assertFalse(s.canAccept)
        assertTrue(step(s, LinkEvent.Accept).effects.isEmpty())
        s = step(s, LinkEvent.ItemsRevealed(setOf(ReviewItem(ReviewKind.DISCLOSURE, "")))).state
        assertTrue(s.canAccept)
        assertFalse(step(s, LinkEvent.ReviewReset).state.canAccept)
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
        assertEquals(Phase.PENDING, t.state.phase) // still an unapproved expansion; nothing granted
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

    @Test fun bootDropsPendingApprovalAndItsReadingEvidence() {
        val boot = step(LinkFixtures.reviewedAll(), LinkEvent.Booted)
        assertTrue(boot.effects.isEmpty())
        assertNull(boot.state.offer)
        assertTrue(boot.state.reviewed.isEmpty())
        assertFalse(boot.state.canAccept)
        val accept = step(boot.state, LinkEvent.Accept)
        assertTrue(accept.effects.isEmpty())
        assertNull(accept.state.grant)
    }

    @Test fun bootClearsSelectionsAndPresenceButKeepsDenialsAndRevocations() {
        val live = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val denied = step(live, LinkEvent.PermissionResult(mic, false)).state
        for (before in listOf(live, denied)) {
            val boot = step(before.copy(revokedApprovals = setOf("old")), LinkEvent.Booted)
            assertTrue(boot.effects.isEmpty())
            assertEquals(LinkState(grant = before.grant, denied = before.denied, revokedApprovals = setOf("old")), boot.state)
            val fresh = step(boot.state, LinkEvent.InventoryChanged(LinkFixtures.inventory)).state
            assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.NOTHING_SELECTED)),
                step(fresh, LinkEvent.Start("inst-a", true)).effects)
        }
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

    @Test fun partialDenialStopsAllCaptureAndReturnsToExplicitSetup() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.PermissionResult(camera, false))
        assertNull(t.state.active)
        assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(StopReason.LOCAL_STOP)), t.effects)
        assertEquals(setOf(mic), t.state.selected) // mic still chosen but NOT running; Start is a new tap
        assertTrue(t.effects.none { it is LinkEffect.StartCapture })
    }

    @Test fun deselectingAnActiveSourceStopsEverything() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.Select(camera, false))
        assertNull(t.state.active); assertEquals(setOf(mic), t.state.selected)
        assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(StopReason.LOCAL_STOP)), t.effects)
    }

    @Test fun selectionCannotChangeAddOnWhileActiveOrSpanInstances() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        assertEquals(Refusal.BUSY, (step(on, LinkEvent.Select(SourceKey("inst-a", SourceKind.CAMERA), true)).effects.single() as LinkEffect.Refused).why)
    }

    @Test fun deniedPermissionIsStickyUntilCleared() {
        val on = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
        val t = step(on, LinkEvent.PermissionResult(camera, false))
        assertTrue(camera in t.state.denied); assertFalse(camera in t.state.selected)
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

    @Test fun pendingExpansionOverAnExistingGrantIsReviewedAndGatedLikeAFirstLink() {
        val more = offer.copy(approvalId = "appr-9", instances = listOf(InstanceOffer("inst-c", "C", setOf(Right.CAMERA))))
        val s = step(LinkFixtures.linked(), LinkEvent.OfferReceived(more)).state
        assertEquals(Phase.PENDING, s.phase); assertFalse(s.canAccept)
        assertTrue(step(s, LinkEvent.Accept).effects.isEmpty())
        assertEquals(Phase.LINKED, step(step(s, LinkEvent.ItemsRevealed(more.reviewItems().toSet())).state, LinkEvent.Accept).state.phase)
    }

    @Test fun identitiesAreNeverTruncatedOrSilentlyCleaned() {
        val long = "x".repeat(MAX_IDENTITY + 1)
        assertEquals(Refusal.MALFORMED, (step(LinkState(), LinkEvent.OfferReceived(offer.copy(org = long))).effects.single() as LinkEffect.Refused).why)
        assertEquals(Refusal.MALFORMED, (step(LinkState(), LinkEvent.OfferReceived(offer.copy(account = "a\u202Eb"))).effects.single() as LinkEffect.Refused).why)
        val same = offer.copy(instances = listOf(InstanceOffer("id-1", "Studio", setOf(Right.SCREEN)), InstanceOffer("id-2", "Studio", setOf(Right.SCREEN))))
        assertEquals(4, same.reviewItems().count { it.kind == ReviewKind.INSTANCE || it.kind == ReviewKind.RIGHT })
        assertEquals(2, same.reviewItems().filter { it.kind == ReviewKind.INSTANCE }.map { it.key }.toSet().size)
    }

    @Test fun revokeVoidsAPendingApprovalWithoutAGrantAndStaleOfferCannotRegrant() {
        val pending = LinkFixtures.reviewedAll()
        val t = step(pending, LinkEvent.Revoked(setOf("inst-a")))
        assertEquals(Phase.UNLINKED, t.state.phase); assertNull(t.state.offer)
        val again = step(t.state, LinkEvent.OfferReceived(offer))
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.REVOKED)), again.effects)
        assertEquals(Phase.UNLINKED, again.state.phase)
        assertEquals(Phase.UNLINKED, step(again.state, LinkEvent.Accept).state.phase)
    }

    @Test fun revokeByApprovalIdBeforeOfferArrivesBlocksIt() {
        val s = step(LinkState(), LinkEvent.Revoked(null, setOf("appr-1"))).state
        assertEquals(Refusal.REVOKED, (step(s, LinkEvent.OfferReceived(offer)).effects.single() as LinkEffect.Refused).why)
    }

    @Test fun revokeWithAGrantAlsoVoidsThePendingExpansionAndSurvivesForget() {
        val more = offer.copy(approvalId = "appr-9", instances = listOf(InstanceOffer("inst-c", "C", setOf(Right.CAMERA))))
        var s = step(LinkFixtures.linked(), LinkEvent.OfferReceived(more)).state
        s = step(s, LinkEvent.Revoked(null, setOf("appr-9"))).state
        assertNull(s.offer); assertNull(s.grant)
        s = step(s, LinkEvent.Forget).state
        assertTrue("appr-9" in s.revokedApprovals)
        assertEquals(Refusal.REVOKED, (step(s, LinkEvent.OfferReceived(more)).effects.single() as LinkEffect.Refused).why)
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

    @Test fun cleanTextStripsControlsAndBidiButNeverShortens() {
        assertEquals("Studio A", cleanText("\u202EStudio\u0000 A\n"))
        assertEquals(500, cleanText("x".repeat(500)).length)
    }

    @Test fun selectionCannotSpanDestinations() {
        val two = offer.copy(instances = listOf(LinkFixtures.studioA, InstanceOffer("inst-c", "C", setOf(Right.CAMERA))))
        var s = step(LinkState(), LinkEvent.OfferReceived(two)).state
        s = step(s, LinkEvent.ItemsRevealed(two.reviewItems().toSet())).state
        s = step(step(s, LinkEvent.Accept).state, LinkEvent.InventoryChanged(LinkFixtures.inventory)).state
        s = step(s, LinkEvent.Select(camera, true)).state
        assertEquals(Refusal.OTHER_DESTINATION, (step(s, LinkEvent.Select(SourceKey("inst-c", SourceKind.CAMERA), true)).effects.single() as LinkEffect.Refused).why)
        assertEquals("inst-a", s.destination)
    }

    private fun sharing() = step(selectedBoth(), LinkEvent.Start("inst-a", true)).state
    private val more = offer.copy(approvalId = "appr-7", instances = listOf(InstanceOffer("inst-c", "C", setOf(Right.CAMERA))))

    @Test fun validOfferWhileSharingStopsEverythingInTheSameTransition() {
        val t = step(sharing(), LinkEvent.OfferReceived(more))
        assertNull(t.state.active); assertTrue(t.state.selected.isEmpty())
        assertEquals(Phase.PENDING, t.state.phase)
        assertEquals(listOf<LinkEffect>(LinkEffect.StopCapture(StopReason.NEW_OFFER)), t.effects)
    }

    @Test fun invalidOffersDoNotDisturbASharingSession() {
        val bad = more.copy(instances = emptyList())
        for (o in listOf(bad, more.copy(org = "Other Org"))) {
            val t = step(sharing(), LinkEvent.OfferReceived(o))
            assertTrue(t.state.active != null); assertTrue(t.effects.single() is LinkEffect.Refused)
        }
        val rev = step(step(sharing(), LinkEvent.Revoked(null, setOf("appr-7"))).state, LinkEvent.OfferReceived(more))
        assertEquals(Refusal.REVOKED, (rev.effects.single() as LinkEffect.Refused).why)
    }

    @Test fun delayedStartCannotShareBehindPendingExpansionOrBackCard() {
        val pending = step(selectedBoth(), LinkEvent.OfferReceived(more)).state
        val read = step(pending, LinkEvent.ItemsRevealed(more.reviewItems().toSet())).state
        val start = LinkEvent.Start("inst-a", true)
        for (state in listOf(pending, read, step(read, LinkEvent.Back(BackKind.TV)).state,
            step(read, LinkEvent.Back(BackKind.PHONE)).state)) {
            val blocked = step(state, start)
            assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.BUSY)), blocked.effects)
            assertEquals(state, blocked.state)
            assertNull(blocked.state.active)
        }
        for (decision in listOf(LinkEvent.Accept, LinkEvent.Reject)) {
            val resolved = step(read, decision)
            assertNull(resolved.state.active)
            assertTrue(resolved.effects.none { it is LinkEffect.StartCapture })
            assertEquals("inst-a", step(resolved.state, start).state.active?.instanceId)
        }
    }

    @Test fun backFromThatOfferDoesNotRestartSharing() {
        val pending = step(sharing(), LinkEvent.OfferReceived(more)).state
        val t = step(pending, LinkEvent.Back(BackKind.PHONE))
        assertNull(t.state.active); assertTrue(t.state.selected.isEmpty())
        assertTrue(t.effects.none { it is LinkEffect.StartCapture })
    }

    @Test fun reviewResetWithdrawsReading() {
        assertTrue(LinkFixtures.reviewedAll().canAccept)
        assertFalse(step(LinkFixtures.reviewedAll(), LinkEvent.ReviewReset).state.canAccept)
    }

    @Test fun startRequiresTheCameraAndMicIsOptionalBesideIt() {
        val micOnly = step(LinkFixtures.linked(), LinkEvent.Select(mic, true)).state
        assertEquals(listOf<LinkEffect>(LinkEffect.Refused(Refusal.CAMERA_REQUIRED)), step(micOnly, LinkEvent.Start("inst-a", true)).effects)
        val camOnly = step(LinkFixtures.linked(), LinkEvent.Select(LinkFixtures.camera, true)).state
        assertEquals(setOf(SourceKind.CAMERA), step(camOnly, LinkEvent.Start("inst-a", true)).state.active?.sources)
        val both = step(camOnly, LinkEvent.Select(mic, true)).state
        assertEquals(setOf(SourceKind.CAMERA, SourceKind.MICROPHONE), step(both, LinkEvent.Start("inst-a", true)).state.active?.sources)
    }

    @Test fun staleMicSelectionCannotStartEitherTrackOrSilentlyFallBackToCamera() {
        val chosen = LinkFixtures.linked().copy(selected = setOf(LinkFixtures.camera, mic))
        val denied = chosen.copy(denied = setOf(mic))
        val missing = chosen.copy(inventory = chosen.inventory.copy(sources = setOf(SourceKind.CAMERA)))
        for ((before, reason) in listOf(denied to Refusal.DENIED, missing to Refusal.UNAVAILABLE)) {
            val result = step(before, LinkEvent.Start("inst-a", true))
            assertEquals(listOf<LinkEffect>(LinkEffect.Refused(reason)), result.effects)
            assertEquals(before, result.state)
            val cameraOnly = step(before, LinkEvent.Select(mic, false)).state
            assertEquals(setOf(SourceKind.CAMERA), step(cameraOnly, LinkEvent.Start("inst-a", true)).state.active?.sources)
        }
    }

    @Test fun startIsRefusedWhenTheCameraIsBlockedOrAbsentEvenWithMicSelected() {
        val cam = LinkFixtures.camera
        val blocked = LinkFixtures.linked().copy(selected = setOf(cam, mic), denied = setOf(cam))
        assertTrue(step(blocked, LinkEvent.Start("inst-a", true)).effects.single() is LinkEffect.Refused)
        val absent = LinkFixtures.linked().copy(selected = setOf(cam, mic), inventory = Inventory(LinkFixtures.inventory.screens, setOf(SourceKind.MICROPHONE)))
        assertTrue(step(absent, LinkEvent.Start("inst-a", true)).effects.single() is LinkEffect.Refused)
        assertNull(step(absent, LinkEvent.Start("inst-a", true)).state.active)
    }
}
