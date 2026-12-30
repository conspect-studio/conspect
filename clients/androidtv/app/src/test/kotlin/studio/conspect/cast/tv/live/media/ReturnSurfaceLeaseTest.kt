package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class ReturnSurfaceLeaseTest {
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
