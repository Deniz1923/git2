-------------------------- MODULE ShallowRetention --------------------------
(* Formal model of shallow-graft-bounded object retention during recovery
   verification and horizon-bounded GC.

   A shallow repository omits ancestors strictly behindCommits named in a view's
   `shallow_oids` set, while still requiring every graft commit itself, its root
   tree, and every non-graft ancestor up to any graft boundary.

   Finite model:
     - Commits 1..4 with parent chain 4 -> 3 -> 2 -> 1 (1 has no parent).
     - Views 1..3:
       * View 1 (tip 3, shallow graft {2}): needs {3, 2}; commit 1 is behind
         the shallow boundary and omitted.
       * View 2 (tip 4, shallow graft {3}, HEAD=2): needs {4, 3}; commits 1..2
         are omitted under view 2's boundary, yet retained if view 1 is still
         live or retained.
       * View 3 (pinned unshallowed or shallower tip 4, graft {4}): needs {4}.
     - GC publishes a horizon, deletes unreachable views, then deletes only
       objects/commits outside the union of graft-bounded closures of still-
       retained views, then unreachable CAS.
     - Crashes may interrupt any phase; resuming repeats only safe deletions.
*)

EXTENDS Integers, FiniteSets

Views == 1..3
Commits == 1..4
Cas == 1..3
HeadOp == 2

ChainFromHorizon(h) ==
    IF h = 0 THEN 1..HeadOp ELSE {o \in 1..HeadOp : o >= h}

PinnedViews == {3}

RetainedViews(h) == ChainFromHorizon(h) \cup PinnedViews

ViewTip(view) ==
    IF view = 1 THEN 3 ELSE 4

ViewShallowGrafts(view) ==
    IF view = 1 THEN {2}
    ELSE IF view = 2 THEN {3}
    ELSE {4}

(* Graft-bounded closure: walk from tip and STOP at any commit in ViewShallowGrafts(view). *)
BoundedClosure(view) ==
    IF view = 1 THEN {3, 2}
    ELSE IF view = 2 THEN {4, 3}
    ELSE {4}

NeededCommits(h) ==
    UNION {BoundedClosure(view) : view \in RetainedViews(h)}

NeededByLive(live) ==
    UNION {BoundedClosure(view) : view \in live}

Phases == {"Idle", "DeletingViews", "DeletingObjects", "DeletingCas"}

VARIABLES
    horizon,
    gc_phase,
    live_views,
    live_commits,
    live_cas

vars == <<horizon, gc_phase, live_views, live_commits, live_cas>>

TypeOK ==
    /\ horizon \in {0, 1, 2}
    /\ gc_phase \in Phases
    /\ live_views \subseteq Views
    /\ live_commits \subseteq Commits
    /\ live_cas \subseteq Cas

Init ==
    /\ horizon = 0
    /\ gc_phase = "Idle"
    /\ live_views = Views
    /\ live_commits = Commits
    /\ live_cas = Cas

PublishHorizon(h) ==
    /\ gc_phase = "Idle"
    /\ h \in {1, 2}
    /\ h >= horizon
    /\ horizon' = h
    /\ gc_phase' = "DeletingViews"
    /\ UNCHANGED <<live_views, live_commits, live_cas>>

DeleteUnreachableView(view) ==
    /\ gc_phase = "DeletingViews"
    /\ view \in (live_views \ RetainedViews(horizon))
    /\ live_views' = live_views \ {view}
    /\ UNCHANGED <<horizon, gc_phase, live_commits, live_cas>>

StartDeletingObjects ==
    /\ gc_phase = "DeletingViews"
    /\ (live_views \ RetainedViews(horizon)) = {}
    /\ gc_phase' = "DeletingObjects"
    /\ UNCHANGED <<horizon, live_views, live_commits, live_cas>>

CommitNeededByLiveView(c) ==
    c \in NeededByLive(live_views)

DeleteUnreachableCommit(c) ==
    /\ gc_phase = "DeletingObjects"
    /\ c \in live_commits
    /\ ~CommitNeededByLiveView(c)
    /\ live_commits' = live_commits \ {c}
    /\ UNCHANGED <<horizon, gc_phase, live_views, live_cas>>

StartDeletingCas ==
    /\ gc_phase = "DeletingObjects"
    /\ \A c \in live_commits : CommitNeededByLiveView(c)
    /\ gc_phase' = "DeletingCas"
    /\ UNCHANGED <<horizon, live_views, live_commits, live_cas>>

CasNeededByLiveView(c) ==
    \E view \in live_views : c = view

DeleteUnreachableCas(c) ==
    /\ gc_phase = "DeletingCas"
    /\ c \in live_cas
    /\ ~CasNeededByLiveView(c)
    /\ live_cas' = live_cas \ {c}
    /\ UNCHANGED <<horizon, gc_phase, live_views, live_commits>>

FinishGc ==
    /\ gc_phase = "DeletingCas"
    /\ \A c \in live_cas : CasNeededByLiveView(c)
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_views, live_commits, live_cas>>

CrashAndRestart ==
    /\ gc_phase # "Idle"
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_views, live_commits, live_cas>>

ResumeFromHorizon ==
    /\ gc_phase = "Idle"
    /\ horizon # 0
    /\ gc_phase' = "DeletingViews"
    /\ UNCHANGED <<horizon, live_views, live_commits, live_cas>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ (\E h \in {1, 2} : PublishHorizon(h))
    \/ (\E view \in Views : DeleteUnreachableView(view))
    \/ StartDeletingObjects
    \/ (\E c \in Commits : DeleteUnreachableCommit(c))
    \/ StartDeletingCas
    \/ (\E c \in Cas : DeleteUnreachableCas(c))
    \/ FinishGc
    \/ CrashAndRestart
    \/ ResumeFromHorizon
    \/ Stutter

Spec == Init /\ [][Next]_vars

(* Every live view retains every commit in its graft-bounded closure, including
   every shallow graft commit itself. *)
ShallowBoundedObjectsOfLiveViewsNeverPruned ==
    \A view \in live_views :
        /\ BoundedClosure(view) \subseteq live_commits
        /\ ViewShallowGrafts(view) \subseteq live_commits

(* Objects needed by retained views survive every GC phase and crash/restart. *)
NeverPrunesShallowBoundedObject ==
    NeededCommits(horizon) \subseteq live_commits

(* A view is only deleted when the current horizon and pins no longer retain it. *)
DeletesOnlyUnreachableViews ==
    RetainedViews(horizon) \subseteq live_views

=============================================================================
