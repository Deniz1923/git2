------------------------ MODULE GcHorizon ------------------------
(* Formal safety specification of reachability-verified garbage collection
   and `.git/git2/horizon` publication (crates/git2-core/src/gc.rs).

   Finite model:
     - Operations 1 -> 2 -> 3 -> 4 (HEAD = 4), plus orphan op 5.
     - Each operation o references before_view(o) = o and after_view(o) = o,
       and view v references cas(v) = v.
     - Active pending views or named checkpoint tags (tags/) may pin an older
       view (e.g., pending_views = {2}, tag_views = {1}).
     - Deletion strictly runs in order:
       HorizonPublished -> DeletingOps -> DeletingViews -> DeletingCas -> Idle.
     - Crashes may interrupt at any point and resume cleanly without dangling refs.
*)

EXTENDS Integers, FiniteSets

Ops == 1..5
Views == 1..5
Cas == 1..5
HeadOp == 4

Parent(o) ==
    IF o \in 2..4 THEN o - 1 ELSE 0

ChainFromHorizon(h) ==
    IF h = 0 THEN {1, 2, 3, 4}
    ELSE {o \in 1..4 : o >= h}

PendingViews == {2}
TagViews == {1}

ReachableOps(h) == ChainFromHorizon(h)
ReachableViews(h) == ReachableOps(h) \cup PendingViews \cup TagViews
ReachableCas(h) == ReachableViews(h)

Phases == {"Idle", "HorizonPublished", "DeletingOps", "DeletingViews", "DeletingCas"}

VARIABLES
    horizon,
    gc_phase,
    live_ops,
    live_views,
    live_cas

vars == <<horizon, gc_phase, live_ops, live_views, live_cas>>

TypeOK ==
    /\ horizon \in {0, 2, 3, 4}
    /\ gc_phase \in Phases
    /\ live_ops \subseteq Ops
    /\ live_views \subseteq Views
    /\ live_cas \subseteq Cas

Init ==
    /\ horizon = 0
    /\ gc_phase = "Idle"
    /\ live_ops = Ops
    /\ live_views = Views
    /\ live_cas = Cas

PublishHorizon(h) ==
    /\ gc_phase = "Idle"
    /\ h \in {2, 3, 4}
    /\ h >= horizon
    /\ horizon' = h
    /\ gc_phase' = "HorizonPublished"
    /\ UNCHANGED <<live_ops, live_views, live_cas>>

StartDeletingOps ==
    /\ gc_phase = "HorizonPublished"
    /\ gc_phase' = "DeletingOps"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

DeleteUnreachableOp(o) ==
    /\ gc_phase = "DeletingOps"
    /\ o \in (live_ops \ ReachableOps(horizon))
    /\ live_ops' = live_ops \ {o}
    /\ UNCHANGED <<horizon, gc_phase, live_views, live_cas>>

StartDeletingViews ==
    /\ gc_phase = "DeletingOps"
    /\ (live_ops \ ReachableOps(horizon)) = {}
    /\ gc_phase' = "DeletingViews"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

DeleteUnreachableView(v) ==
    /\ gc_phase = "DeletingViews"
    /\ v \in (live_views \ ReachableViews(horizon))
    /\ live_views' = live_views \ {v}
    /\ UNCHANGED <<horizon, gc_phase, live_ops, live_cas>>

StartDeletingCas ==
    /\ gc_phase = "DeletingViews"
    /\ (live_views \ ReachableViews(horizon)) = {}
    /\ gc_phase' = "DeletingCas"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

DeleteUnreachableCas(c) ==
    /\ gc_phase = "DeletingCas"
    /\ c \in (live_cas \ ReachableCas(horizon))
    /\ live_cas' = live_cas \ {c}
    /\ UNCHANGED <<horizon, gc_phase, live_ops, live_views>>

FinishGc ==
    /\ gc_phase = "DeletingCas"
    /\ (live_cas \ ReachableCas(horizon)) = {}
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

CrashAndRestart ==
    /\ gc_phase # "Idle"
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

ResumeFromHorizon ==
    /\ gc_phase = "Idle"
    /\ horizon # 0
    /\ gc_phase' = "DeletingOps"
    /\ UNCHANGED <<horizon, live_ops, live_views, live_cas>>

IdleStutter ==
    /\ gc_phase = "Idle"
    /\ UNCHANGED vars

Next ==
    \/ (\E h \in {2, 3, 4} : PublishHorizon(h))
    \/ StartDeletingOps
    \/ (\E o \in Ops : DeleteUnreachableOp(o))
    \/ StartDeletingViews
    \/ (\E v \in Views : DeleteUnreachableView(v))
    \/ StartDeletingCas
    \/ (\E c \in Cas : DeleteUnreachableCas(c))
    \/ FinishGc
    \/ CrashAndRestart
    \/ ResumeFromHorizon
    \/ IdleStutter

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
NeverDeletesReachableRecord ==
    /\ ReachableOps(horizon) \subseteq live_ops
    /\ ReachableViews(horizon) \subseteq live_views
    /\ ReachableCas(horizon) \subseteq live_cas

HorizonOnHeadChain ==
    (horizon = 0) \/ (horizon \in 1..HeadOp)

NoDanglingKeptReference ==
    /\ \A o \in live_ops : o \in live_views
    /\ \A v \in live_views : v \in live_cas
    /\ \A p \in PendingViews : p \in live_views
    /\ \A t \in TagViews : t \in live_views

=============================================================================
