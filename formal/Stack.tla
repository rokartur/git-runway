------------------------------- MODULE Stack -------------------------------
\* Stacked items: what submit records (src/cmd.rs) and which batch the plan picks (src/plan.rs).
\* A whole drain cycle is one step here: Runway.tla has the interleavings and the crashes.
\* A conflict counts as bad work.
EXTENDS Naturals

CONSTANTS
    Hold,        \* the plan keeps an item out of a batch while an item it is stacked on waits
    CancelStack  \* cancel also takes out the items stacked on the cancelled one

\* A stack of three branches: c was started from p, g from c.
Items == {"p", "c", "g"}
Base  == [i \in Items |-> CASE i = "p" -> "none" [] i = "c" -> "p" [] i = "g" -> "c"]

VARIABLES
    state,   \* "new", "queued", "failed", "landed", or "gone" for cancelled
    after,   \* Item.after: the waiting items this one was stacked on at its submit
    carry,   \* whose commits the item replays: its own and those of parents that were not waiting
    target,  \* whose commits are on the target
    bad      \* whose commits fail a gate

vars == <<state, after, carry, target, bad>>

Waiting(i) == state[i] \in {"queued", "failed"}
Queued     == {i \in Items : state[i] = "queued"}

RECURSIVE Above(_), Own(_), Stack(_)
Above(i) == IF Base[i] = "none" THEN {} ELSE {Base[i]} \cup Above(Base[i])
\* Item.cut: the replay stops at the head of the nearest waiting parent.
Own(i)   == {i} \cup (IF Base[i] = "none" \/ Waiting(Base[i]) THEN {} ELSE Own(Base[i]))
Stack(S) == LET more == S \cup {j \in Items : Waiting(j) /\ after[j] \cap S # {}}
            IN IF more = S THEN S ELSE Stack(more)

Init ==
    /\ state = [i \in Items |-> "new"]
    /\ after = [i \in Items |-> {}] /\ carry = [i \in Items |-> {}]
    /\ target = {} /\ bad = {}

\* A first submit, an amend, or a fix. Submit refuses work that is on the target already.
Submit(i, isBad) ==
    /\ i \notin target
    /\ state' = [state EXCEPT ![i] = "queued"]
    /\ after' = [after EXCEPT ![i] = {j \in Above(i) : Waiting(j)}]
    /\ carry' = [carry EXCEPT ![i] = Own(i)]
    /\ bad' = IF isBad THEN bad \cup {i} ELSE bad \ {i}
    /\ UNCHANGED target

Cancel(i) ==
    /\ Waiting(i)
    /\ LET out == IF CancelStack THEN Stack({i}) ELSE {i} IN
        state' = [j \in Items |-> IF j \in out THEN "gone" ELSE state[j]]
    /\ UNCHANGED <<after, carry, target, bad>>

Ready(i, batch) == after[i] \subseteq batch \cup {j \in Items : ~Waiting(j)}
Batches == {b \in (SUBSET Queued) \ {{}} : Hold => \A i \in b : Ready(i, b)}

\* One cycle: the batch in plan order, parents first. What passes ahead of the first
\* failure lands, the failure is quarantined, the rest stays queued.
Drain ==
    \E batch \in Batches, good \in SUBSET Queued :
        /\ good \subseteq batch
        /\ \A i \in good : carry[i] \cap bad = {}
        /\ Hold => \A i \in good : after[i] \cap batch \subseteq good
        /\ \/ /\ good = batch
              /\ state' = [i \in Items |-> IF i \in good THEN "landed" ELSE state[i]]
           \/ \E c \in batch \ good :
              /\ carry[c] \cap bad # {}
              /\ Hold => after[c] \cap batch \subseteq good
              /\ state' = [i \in Items |-> IF i \in good THEN "landed"
                                           ELSE IF i = c THEN "failed" ELSE state[i]]
        /\ target' = target \cup UNION {carry[i] : i \in good}
        /\ UNCHANGED <<after, carry, bad>>

Next == Drain \/ \E i \in Items : Cancel(i) \/ \E isBad \in BOOLEAN : Submit(i, isBad)
Spec == Init /\ [][Next]_vars

---------------------------------------------------------------------------
TypeOK ==
    /\ state \in [Items -> {"new", "queued", "failed", "landed", "gone"}]
    /\ after \in [Items -> SUBSET Items] /\ carry \in [Items -> SUBSET Items]
    /\ target \subseteq Items /\ bad \subseteq Items

TargetGreen == target \cap bad = {}

\* An item never lands without the work it was stacked on.
ParentFirst == \A i \in Items : state[i] = "landed" => after[i] \subseteq target

\* A waiting item never points at a parent that left the queue without landing.
StackWhole == \A i \in Items : Waiting(i) =>
    after[i] \subseteq target \cup {j \in Items : Waiting(j)}
===========================================================================
