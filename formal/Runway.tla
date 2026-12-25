------------------------------- MODULE Runway -------------------------------
\* git-airfield's refs and the processes that change them.
\* Each action is one `git update-ref --stdin` transaction, or one read of the refs.
\* Elsewhere: stacks and batch order in Stack.tla, worktree leases in Lease.tla,
\* the culprit search in lean/Runway.lean. A conflict counts as bad work.
EXTENDS Naturals, FiniteSets

CONSTANTS
    Items,       \* item ids
    Agents,      \* agents that claim failures
    Drains,      \* drain processes that can exist at once
    Crashy,      \* drains that can be killed at any step
    MaxVersion,  \* submits per item
    MaxOutside,  \* commits put on the target behind the queue's back
    Push,        \* the config sets `push`
    PushGuard,   \* the drain rereads target and queue refs before it pushes
    ClaimGuard,  \* a claim transaction names the failure it read
    Recheck      \* the drain looks for work again after it unlocks

Versions  == 1..MaxVersion
Work      == Items \X Versions
Claimants == Agents \cup {"fixer"}
Tree      == [work : SUBSET Work, outside : 0..MaxOutside, red : BOOLEAN]
Tree0     == [work |-> {}, outside |-> 0, red |-> FALSE]

VARIABLES
    q,       \* refs/runway/q/<id>: the queued version, 0 for no ref
    failed,  \* refs/runway/failed/<id>
    claim,   \* refs/runway/claim/<id>: its owner
    lock,    \* refs/runway/drain: the drain that holds it
    paused,  \* refs/runway/paused
    target,  \* refs/heads/<target>
    green,   \* refs/runway/green: the last tree the gates passed on
    remote,  \* the target branch on the push remote
    pc,      \* where each drain process is
    snap,    \* what a drain read at the start of its cycle
    seen,    \* what a claimant read before its transaction
    count,   \* history: versions submitted per item
    bad,     \* history: work that fails a gate or conflicts
    gone,    \* history: work cancelled or replaced
    dropped  \* history: work cancelled or replaced before a push was under way

item  == <<q, failed, claim>>
trees == <<target, green, remote>>
hist  == <<count, bad, gone, dropped>>
vars  == <<item, lock, paused, trees, pc, snap, seen, hist>>

NoSnap == [ver |-> [i \in Items |-> 0], base |-> Tree0, baseGreen |-> FALSE,
           good |-> {}, culprit |-> "none"]
NoSeen == [item |-> "none", failed |-> 0, claim |-> "none"]

Queued         == {i \in Items : q[i] # 0}
Free           == IF lock = "none" THEN TRUE ELSE pc[lock] = "dead"
Ancestor(a, b) == a.work \subseteq b.work /\ a.outside <= b.outside
Published(w)   == w \in target.work \cup remote.work
\* A drain between its guard and its push: from here a cancel is too late.
Committed(w)   == \E d \in Drains : pc[d] = "push" /\ w[1] \in snap[d].good
                                    /\ snap[d].ver[w[1]] = w[2]
Tip(s)         == [s.base EXCEPT !.work = @ \cup {<<i, s.ver[i]>> : i \in s.good}]
Unchanged(s)   == target = s.base /\ \A i \in s.good : q[i] = s.ver[i]

\* `ensure_drain`: start a drain unless the queue is paused or a live one holds the lock.
Ensured(isPaused) ==
    IF ~isPaused /\ Free /\ \E d \in Drains : pc[d] = "off"
    THEN {[pc EXCEPT ![d] = "idle"] : d \in {x \in Drains : pc[x] = "off"}}
    ELSE {pc}

Leaves(i) ==
    /\ gone' = gone \cup {<<i, v>> : v \in {q[i], failed[i]} \ {0}}
    /\ dropped' = IF q[i] # 0 /\ ~Published(<<i, q[i]>>) /\ ~Committed(<<i, q[i]>>)
                  THEN dropped \cup {<<i, q[i]>>} ELSE dropped

Init ==
    /\ q = [i \in Items |-> 0] /\ failed = [i \in Items |-> 0]
    /\ claim = [i \in Items |-> "none"]
    /\ lock = "none" /\ paused = FALSE
    /\ target = Tree0 /\ green = {} /\ remote = Tree0
    /\ pc = [d \in Drains |-> "off"] /\ snap = [d \in Drains |-> NoSnap]
    /\ seen = [a \in Agents |-> NoSeen]
    /\ count = [i \in Items |-> 0] /\ bad = {} /\ gone = {} /\ dropped = {}

---------------------------------------------------------------------------
\* Commands. Each transaction names all three refs of its item, so it is atomic.

Submit(i, isBad) ==
    /\ count[i] < MaxVersion
    /\ LET v == count[i] + 1 IN
        /\ count' = [count EXCEPT ![i] = v]
        /\ q' = [q EXCEPT ![i] = v]
        /\ bad' = IF isBad THEN bad \cup {<<i, v>>} ELSE bad
    /\ failed' = [failed EXCEPT ![i] = 0]
    /\ claim' = [claim EXCEPT ![i] = "none"]
    /\ Leaves(i)
    /\ pc' \in Ensured(paused)
    /\ UNCHANGED <<lock, paused, trees, snap, seen>>

Cancel(i) ==
    /\ q[i] # 0 \/ failed[i] # 0 \/ claim[i] # "none"
    /\ q' = [q EXCEPT ![i] = 0]
    /\ failed' = [failed EXCEPT ![i] = 0]
    /\ claim' = [claim EXCEPT ![i] = "none"]
    /\ Leaves(i)
    /\ UNCHANGED <<lock, paused, trees, pc, snap, seen, count, bad>>

\* The same commits again: a new version that is as good or as bad as the failed one.
Retry(i) == failed[i] # 0 /\ Submit(i, <<i, failed[i]>> \in bad)

\* `claim` reads the refs, then writes; `fix` does the same for the fixer.
\* Any claim may have expired, so any can be taken.
Read(a, i) ==
    /\ seen[a].item = "none" /\ failed[i] # 0
    /\ seen' = [seen EXCEPT ![a] = [item |-> i, failed |-> failed[i], claim |-> claim[i]]]
    /\ UNCHANGED <<item, lock, paused, trees, pc, snap, hist>>

Take(a) ==
    /\ seen[a].item # "none"
    /\ LET s == seen[a] IN
        claim' = IF claim[s.item] = s.claim /\ (ClaimGuard => failed[s.item] = s.failed)
                 THEN [claim EXCEPT ![s.item] = a] ELSE claim
    /\ seen' = [seen EXCEPT ![a] = NoSeen]
    /\ UNCHANGED <<q, failed, lock, paused, trees, pc, snap, hist>>

Pause ==
    /\ ~paused /\ paused' = TRUE
    /\ UNCHANGED <<item, lock, trees, pc, snap, seen, hist>>

Resume ==
    /\ paused /\ paused' = FALSE
    /\ pc' \in Ensured(FALSE)
    /\ UNCHANGED <<item, lock, trees, snap, seen, hist>>

\* After a kill, the next poll of an agent in `wait` starts a drain.
Nudge ==
    /\ \E k \in Drains : pc[k] = "dead"
    /\ ~paused /\ Queued # {} /\ Free
    /\ \E d \in Drains : pc[d] = "off" /\ pc' = [pc EXCEPT ![d] = "idle"]
    /\ UNCHANGED <<item, lock, paused, trees, snap, seen, hist>>

\* A commit on the target that skipped the queue. It may break the target.
Outside(isRed) ==
    /\ target.outside < MaxOutside
    /\ target' = [target EXCEPT !.outside = @ + 1, !.red = isRed]
    /\ UNCHANGED <<item, lock, paused, green, remote, pc, snap, seen, hist>>

---------------------------------------------------------------------------
\* The drain.

At(d, to)   == pc' = [pc EXCEPT ![d] = to]
Forget(d)   == snap' = [snap EXCEPT ![d] = NoSnap]
Abort(d)    == At(d, "ready") /\ Forget(d)

Lock(d) ==
    /\ pc[d] = "idle"
    /\ IF Free THEN lock' = d /\ At(d, "ready") ELSE At(d, "off") /\ UNCHANGED lock
    /\ UNCHANGED <<item, paused, trees, snap, seen, hist>>

\* The top of a cycle: stop, follow the remote, or pick a batch and remember the refs.
Begin(d) ==
    /\ pc[d] = "ready"
    /\ IF paused \/ Queued = {} THEN
            /\ At(d, "unlock")
            /\ UNCHANGED <<item, lock, paused, trees, snap, seen, hist>>
       ELSE IF Push /\ ~Ancestor(remote, target) /\ ~Ancestor(target, remote) THEN
            /\ paused' = TRUE
            /\ UNCHANGED <<item, lock, trees, pc, snap, seen, hist>>
       ELSE \E batch \in (SUBSET Queued) \ {{}} :
            LET base == IF Push /\ ~Ancestor(remote, target) THEN remote ELSE target IN
            /\ target' = base
            /\ snap' = [snap EXCEPT ![d] =
                    [ver |-> [i \in Items |-> IF i \in batch THEN q[i] ELSE 0],
                     base |-> base, baseGreen |-> base \in green,
                     good |-> {}, culprit |-> "none"]]
            /\ At(d, "verify")
            /\ UNCHANGED <<item, lock, paused, green, remote, seen, hist>>

\* The gates and the culprit search, in any batch order: `good` is what passed ahead of the culprit.
Verdict(d) ==
    /\ pc[d] = "verify"
    /\ LET s == snap[d]
           batch == {i \in Items : s.ver[i] # 0}
           broken == {i \in batch : <<i, s.ver[i]>> \in bad}
           Found(passed, c) ==
               /\ snap' = [snap EXCEPT ![d].good = passed, ![d].culprit = c]
               /\ At(d, "guard") /\ UNCHANGED paused
       IN IF ~s.base.red /\ broken = {} THEN Found(batch, "none")
          ELSE IF s.base.red /\ ~s.baseGreen THEN paused' = TRUE /\ Abort(d)
          ELSE IF s.base.red THEN \E c \in batch : Found({}, c)
          ELSE \E c \in broken, passed \in SUBSET (batch \ broken) : Found(passed, c)
    /\ UNCHANGED <<item, lock, trees, seen, hist>>

Guard(d) ==
    /\ pc[d] = "guard"
    /\ LET s == snap[d] IN
        IF s.good = {} THEN At(d, "blame") /\ UNCHANGED snap
        ELSE IF ~Push THEN At(d, "land") /\ UNCHANGED snap
        ELSE IF PushGuard /\ ~Unchanged(s) THEN Abort(d)
        ELSE At(d, "push") /\ UNCHANGED snap
    /\ UNCHANGED <<item, lock, paused, trees, seen, hist>>

PushTip(d) ==
    /\ pc[d] = "push"
    /\ IF Ancestor(remote, Tip(snap[d]))
       THEN remote' = Tip(snap[d]) /\ At(d, "land") /\ UNCHANGED snap
       ELSE Abort(d) /\ UNCHANGED remote
    /\ UNCHANGED <<item, lock, paused, target, green, seen, hist>>

Land(d) ==
    /\ pc[d] = "land"
    /\ LET s == snap[d] IN
        IF Unchanged(s) THEN
            /\ target' = Tip(s) /\ green' = {Tip(s)}
            /\ q' = [i \in Items |-> IF i \in s.good THEN 0 ELSE q[i]]
            /\ At(d, "blame") /\ UNCHANGED snap
        ELSE Abort(d) /\ UNCHANGED <<q, target, green>>
    /\ UNCHANGED <<failed, claim, lock, paused, remote, seen, hist>>

Blame(d) ==
    /\ pc[d] = "blame"
    /\ LET s == snap[d] IN
        IF s.culprit # "none" /\ q[s.culprit] = s.ver[s.culprit] THEN
            /\ q' = [q EXCEPT ![s.culprit] = 0]
            /\ failed' = [failed EXCEPT ![s.culprit] = s.ver[s.culprit]]
            /\ At(d, "fixer") /\ UNCHANGED snap
        ELSE Abort(d) /\ UNCHANGED <<q, failed>>
    /\ UNCHANGED <<claim, lock, paused, trees, seen, hist>>

\* With a `fixer` in the config the drain claims the failure for it, or it does nothing.
Fixer(d) ==
    /\ pc[d] = "fixer"
    /\ LET c == snap[d].culprit IN
        \/ UNCHANGED claim
        \/ claim' = IF claim[c] = "none" /\ (ClaimGuard => failed[c] = snap[d].ver[c])
                    THEN [claim EXCEPT ![c] = "fixer"] ELSE claim
    /\ Abort(d)
    /\ UNCHANGED <<q, failed, lock, paused, trees, seen, hist>>

Unlock(d) ==
    /\ pc[d] = "unlock"
    /\ lock' = "none"
    /\ At(d, IF Recheck THEN "recheck" ELSE "off")
    /\ UNCHANGED <<item, paused, trees, snap, seen, hist>>

LookAgain(d) ==
    /\ pc[d] = "recheck"
    /\ At(d, IF ~paused /\ Queued # {} THEN "idle" ELSE "off")
    /\ UNCHANGED <<item, lock, paused, trees, snap, seen, hist>>

Kill(d) ==
    /\ d \in Crashy /\ pc[d] \notin {"off", "dead"}
    /\ At(d, "dead") /\ Forget(d)
    /\ UNCHANGED <<item, lock, paused, trees, seen, hist>>

Step(d) == \/ Lock(d) \/ Begin(d) \/ Verdict(d) \/ Guard(d) \/ PushTip(d) \/ Land(d)
           \/ Blame(d) \/ Fixer(d) \/ Unlock(d) \/ LookAgain(d)

Next ==
    \/ \E i \in Items : Cancel(i) \/ Retry(i) \/ \E isBad \in BOOLEAN : Submit(i, isBad)
    \/ \E a \in Agents : Take(a) \/ \E i \in Items : Read(a, i)
    \/ Pause \/ Resume \/ Nudge
    \/ \E isRed \in BOOLEAN : Outside(isRed)
    \/ \E d \in Drains : Step(d) \/ Kill(d)

\* A live drain keeps going (gates time out) and a waiting agent keeps polling.
Spec == Init /\ [][Next]_vars /\ WF_vars(Nudge) /\ \A d \in Drains : WF_vars(Step(d))

---------------------------------------------------------------------------
Working == {"ready", "verify", "guard", "push", "land", "blame", "fixer", "unlock"}

TypeOK ==
    /\ q \in [Items -> 0..MaxVersion] /\ failed \in [Items -> 0..MaxVersion]
    /\ claim \in [Items -> Claimants \cup {"none"}]
    /\ lock \in Drains \cup {"none"} /\ paused \in BOOLEAN
    /\ target \in Tree /\ remote \in Tree /\ green \subseteq Tree
    /\ pc \in [Drains -> Working \cup {"off", "idle", "recheck", "dead"}]

\* Only work the gates passed is on the target or the remote.
TargetGreen == \A w \in target.work \cup remote.work : w \notin bad
GreenIsGreen == \A t \in green : ~t.red

\* An item is blamed only for its own work, never for a target someone else broke.
NoFalseBlame == \A i \in Items : failed[i] # 0 => <<i, failed[i]>> \in bad

\* Every submitted version is queued, failed, landed, or was taken out by a command.
NoLostWork ==
    \A i \in Items : \A v \in 1..count[i] :
        q[i] = v \/ failed[i] = v \/ Published(<<i, v>>) \/ <<i, v>> \in gone

\* Work cancelled or replaced before a push was under way never lands.
NoDroppedLands == \A w \in dropped : ~Published(w)

OneState == \A i \in Items : q[i] = 0 \/ failed[i] = 0
ClaimOnFailure == \A i \in Items : claim[i] # "none" => failed[i] # 0
OneDrain == \A d \in Drains : pc[d] \in Working => lock = d

\* The queue never sits unpaused with work and nobody to verify it.
Settles == []<>(paused \/ Queued = {})
===========================================================================
