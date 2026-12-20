# Subtitle feed retry fairness (#784, R3)

A full feed drains independently of the bake consumer. Visiting slot zero
first on every tick lets it claim every free position, indefinitely starving
other slots, including closes for cues already on screen. The same failure
can occur on generation resets. Advancing solely on elapsed ticks would
alias a periodic reader that frees a position every Nth tick.

Keep one cursor per output. In both the generation-close pass and ordinary
sampling pass, visit each slot once starting at the cursor, wrapping once.
Under pressure start the next pass after the **first** slot that successfully
sent anything. If nothing was accepted, keep priority for the next opportunity.
Reset to canonical order when caught up. For a reader freeing one position
before each service opportunity, every continuously pending slot gets service
within one rotation, even with long gaps. A reader racing the middle of a
pass may change the order of actual successes; there is no wall-clock SLA.

Keep the two existing passes ordered, preserve each slot's FIFO, protected
close, four-change cap and coalescing. Do not retry in a loop or add a
queue, lock, thread or timer. Confirm an output watermark only if every slot
has caught up. Other outputs still use their own feeds and cursors, borrowing
the same observation. Test 32 slots, a second unblocked output, periodic drain,
continued overload, repeated generation boundaries and final silence. Compare
actual serviced slot counts and exact cue boundaries, not elapsed host time.
Rollback is a code revert with no persisted state change.
