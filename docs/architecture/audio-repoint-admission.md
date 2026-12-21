# Audio take admission (#588, R3)

The command bus and the bake mailbox are two queues. Checking their depths
separately cannot reserve capacity. In particular, draining the first while
bake is stalled used to evict an older accepted take from the second. A plain
load/copy/store append could also republish an already drained batch.

Reserve one of 256 run-local audio credits on the control side before ledger
observation and bus publication. Share the same pool across sender clones and
automation. Couple the unique credit to the command envelope (not the cloneable
command or operation id). Move it into the resolved request until bake attempts
application. A held/unresolvable command, aborted batch or teardown must release
its credit. Release once explicitly after bake as well as on final drop because
immutable snapshots may outlive the batch. Other command classes need no credit.
No engine waiter or wakeup: one atomic admission decision, immediate typed Full/503,
no routing generation change, same idempotency key retryable after refusal.
Keyed audio HTTP submissions serialize the synchronous dedupe/submit/rollback
section on control alone so a concurrent retry cannot replay a refused take.

Use conditional RCU append against the actual replaced batch and reject at the
unchanged bound, never remove an accepted request. Atomic batch swap remains
sole-consumer. Keep command drain and bake independent: no new lock, await,
client callback or O(unbounded backlog) work. As for existing swap cells,
lock-free retry is not a hard real-time guarantee. Production has one command
publisher into this mailbox. Test concurrent publication and drain, retained
snapshots, a wedged bake with repeated command drains and resumption.

Consistent with #105's visible refusal rule, audio POST returns 202 plus the
operation ID for **admission**, not 200 applied or confirmation of playout.
The plan endpoint still classifies before taking. A target can disappear or be
unsupported after admission. No claim of a correlated bake outcome, no change
to gain/mute, track resolution, video or subtitle semantics. An old server's
200 is likewise not proof of audio playout.
