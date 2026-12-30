package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class ReturnSurfaceLeaseTest {
    @Test fun stopAfterHandoffBeforeGrantCallbackReturnsTheStaleTicketToTheNextPlayer() {
        val lease = ReturnSurfaceLease(Unit) {}
        val first = lease.borrow {}!!
        var delayed: ReturnSurfaceLease<Unit>.Ticket? = null
        val stopped = lease.borrow { delayed = it }!!
        first.giveBack()
        stopped.cancelWaiting() // Too late: the grant already owns the target.
        var attached = false
        val replacement = lease.borrow { attached = true }!!
        assertFalse(attached)
        delayed!!.giveBack()
        assertTrue(attached)
        replacement.giveBack()
    }

    @Test fun oldWithdrawalKeepsReplacementAndClosedObservationStopsUpdates() {
        val slot = ReturnSurfaceSlot<String>()
        val old = ReturnSurfaceLease("old") {}
        val next = ReturnSurfaceLease("new") {}
        slot.publish(old)
        val targets = mutableListOf<String?>()
        val observation = slot.observe { targets += it?.target }
        slot.publish(next)
        slot.withdraw(old)
        slot.withdraw(next)
        observation.close()
        slot.publish(next)
        assertEquals(listOf("old", "new", null), targets)
    }

    @Test fun retirementWaitsForCodecAndFreesExactlyOnce() {
        var freed = 0
        val lease = ReturnSurfaceLease(Unit) { freed++ }
        val holder = lease.borrow {}!!
        lease.borrow { fail("retirement must discard the waiter") }
        lease.retire()
        assertEquals(0, freed)
        assertNull(lease.borrow { fail("retired lease granted a ticket") })
        holder.giveBack()
        holder.giveBack()
        lease.retire()
        assertEquals(1, freed)
    }

    @Test fun onlyLatestWaiterGetsTheSurfaceAfterTeardown() {
        val lease = ReturnSurfaceLease(Unit) {}
        val holder = lease.borrow {}!!
        val grants = mutableListOf<String>()
        val obsolete = lease.borrow { grants += "obsolete" }!!
        val latest = lease.borrow { grants += "latest" }!!
        obsolete.cancelWaiting()
        assertTrue(grants.isEmpty())
        holder.giveBack()
        assertEquals(listOf("latest"), grants)
        latest.giveBack()
    }

    @Test fun canceledWaiterDoesNotGetTheSurface() {
        val lease = ReturnSurfaceLease(Unit) {}
        val holder = lease.borrow {}!!
        lease.borrow { fail("canceled waiter granted") }!!.cancelWaiting()
        holder.giveBack()
    }
}
