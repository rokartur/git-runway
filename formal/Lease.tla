------------------------------- MODULE Lease -------------------------------
\* Worktree leases: refs/runway/wt/<slot> and the task branch checked out there (src/wt.rs).
\* Not modelled: uncommitted files, and two agents that start the same task at once (git lets
\* one of them create the branch). Busy and free are one step, as in the code: free deletes
\* the branch only at the commit that the check saw.
EXTENDS Naturals

CONSTANTS
    Tasks,
    Slots,
    MaxCommits,
    LeaseGuard,  \* start writes wt/<slot> only where no ref is
    BusyGuard    \* a worktree is cleaned only when its branch has nothing the target lacks

VARIABLES
    lease,    \* refs/runway/wt/<slot>: the task, "none" for no ref
    home,     \* the slot start gave the task, "none" before and "done" after
    look,     \* a start between its read and its write: the slot it saw free
    tip,      \* commits on the task branch
    queued,   \* refs/runway/q/<task>: the head, 0 for no ref
    landed,   \* commits of the task on the target
    kept,     \* refs/runway/kept/<task>
    cleanup,  \* the head a drain landed and has not cleaned up after, 0 for none
    lost      \* history: tasks with deleted commits that no ref holds

vars == <<lease, home, look, tip, queued, landed, kept, cleanup, lost>>

Holds(t) == {s \in Slots : lease[s] = t}
Busy(t)  == tip[t] > landed[t]

Init ==
    /\ lease = [s \in Slots |-> "none"]
    /\ home = [t \in Tasks |-> "none"] /\ look = [t \in Tasks |-> "none"]
    /\ tip = [t \in Tasks |-> 0] /\ queued = [t \in Tasks |-> 0]
    /\ landed = [t \in Tasks |-> 0] /\ kept = [t \in Tasks |-> 0]
    /\ cleanup = [t \in Tasks |-> 0] /\ lost = {}

Look(t, s) ==
    /\ home[t] = "none" /\ look[t] = "none" /\ lease[s] = "none"
    /\ look' = [look EXCEPT ![t] = s]
    /\ UNCHANGED <<lease, home, tip, queued, landed, kept, cleanup, lost>>

Take(t) ==
    /\ look[t] # "none"
    /\ look' = [look EXCEPT ![t] = "none"]
    /\ IF LeaseGuard => lease[look[t]] = "none"
       THEN lease' = [lease EXCEPT ![look[t]] = t] /\ home' = [home EXCEPT ![t] = look[t]]
       ELSE UNCHANGED <<lease, home>>
    /\ UNCHANGED <<tip, queued, landed, kept, cleanup, lost>>

Commit(t) ==
    /\ home[t] \in Slots /\ tip[t] < MaxCommits
    /\ tip' = [tip EXCEPT ![t] = @ + 1]
    /\ UNCHANGED <<lease, home, look, queued, landed, kept, cleanup, lost>>

Submit(t) ==
    /\ home[t] \in Slots /\ Busy(t)
    /\ queued' = [queued EXCEPT ![t] = tip[t]]
    /\ UNCHANGED <<lease, home, look, tip, landed, kept, cleanup, lost>>

Land(t) ==
    /\ queued[t] # 0 /\ cleanup[t] = 0
    /\ landed' = [landed EXCEPT ![t] = queued[t]]
    /\ cleanup' = [cleanup EXCEPT ![t] = queued[t]]
    /\ queued' = [queued EXCEPT ![t] = 0]
    /\ UNCHANGED <<lease, home, look, tip, kept, lost>>

\* The worktree goes back to the pool and the task branch is deleted.
Free(t, keptNow) ==
    /\ lease' = [s \in Slots |-> IF lease[s] = t THEN "none" ELSE lease[s]]
    /\ home' = [home EXCEPT ![t] = "done"]
    /\ tip' = [tip EXCEPT ![t] = 0]
    /\ lost' = IF tip[t] > landed[t] /\ tip[t] > queued[t] /\ tip[t] > keptNow
               THEN lost \cup {t} ELSE lost

Recycle(t) ==
    /\ cleanup[t] # 0
    /\ cleanup' = [cleanup EXCEPT ![t] = 0]
    /\ IF Holds(t) # {} /\ (BusyGuard => ~Busy(t))
       THEN Free(t, kept[t])
       ELSE UNCHANGED <<lease, home, tip, lost>>
    /\ UNCHANGED <<look, queued, landed, kept>>

Release(t, force) ==
    /\ Holds(t) # {} /\ (Busy(t) => force)
    /\ kept' = IF Busy(t) THEN [kept EXCEPT ![t] = tip[t]] ELSE kept
    /\ Free(t, kept'[t])
    /\ UNCHANGED <<look, queued, landed, cleanup>>

Next == \E t \in Tasks :
    \/ Take(t) \/ Commit(t) \/ Submit(t) \/ Land(t) \/ Recycle(t)
    \/ \E s \in Slots : Look(t, s)
    \/ \E force \in BOOLEAN : Release(t, force)
Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ lease \in [Slots -> Tasks \cup {"none"}]
    /\ home \in [Tasks -> Slots \cup {"none", "done"}]
    /\ look \in [Tasks -> Slots \cup {"none"}]
    /\ tip \in [Tasks -> 0..MaxCommits] /\ queued \in [Tasks -> 0..MaxCommits]
    /\ landed \in [Tasks -> 0..MaxCommits] /\ kept \in [Tasks -> 0..MaxCommits]
    /\ cleanup \in [Tasks -> 0..MaxCommits] /\ lost \subseteq Tasks

\* The worktree an agent works in is leased to its task and to no other.
SlotIsMine == \A t \in Tasks : home[t] \in Slots => lease[home[t]] = t
OneSlotEach == \A s, r \in Slots : lease[s] # "none" /\ lease[s] = lease[r] => s = r

\* Cleaning a worktree never deletes commits that are not landed, queued or kept.
NoLostWork == lost = {}
===========================================================================
