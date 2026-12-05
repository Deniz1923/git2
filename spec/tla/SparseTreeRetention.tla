------------------------ MODULE SparseTreeRetention ------------------------
(* Formal model of sparse-index tree retention during reachability-verified GC.

   A retained view may contain sparse-directory (`sdir`) index entries. Each
   such entry names a tree (or subtree) that the view needs to expand its
   index again, so GC must never prune those trees while the view itself is
   retained. The Rust implementation records every Mode::DIR index entry as a
   tree root in `retention::index_roots`.

   Finite model:
     - Operations/views 1..3 with HEAD at view 2 (chain 1..2).
     - View 3 is pinned by an active pending record or a named tag.
     - SparseTrees(v) is the set of sdir-named trees referenced by view v.
     - GC publishes a horizon, deletes unreachable views, then may delete only
       trees that no still-retained view references, then unreachable CAS.
     - Crashes may interrupt any phase; resuming repeats only safe deletions.
*)

EXTENDS Integers, FiniteSets

Views == 1..3
Trees == 1..3
Cas == 1..3
HeadOp == 2

Parent(o) ==
    IF o \in 2..HeadOp THEN o - 1 ELSE 0

ChainFromHorizon(h) ==
    IF h = 0 THEN 1..HeadOp ELSE {o \in 1..HeadOp : o >= h}

PinnedViews == {3}

RetainedViews(h) == ChainFromHorizon(h) \cup PinnedViews

SparseTrees(view) == {view}

NeededTrees(h) ==
    UNION {SparseTrees(view) : view \in RetainedViews(h)}

Phases == {"Idle", "DeletingViews", "DeletingTrees", "DeletingCas"}

VARIABLES
    horizon,
    gc_phase,
    live_views,
    live_trees,
    live_cas

vars == <<horizon, gc_phase, live_views, live_trees, live_cas>>

TypeOK ==
    /\ horizon \in {0, 1, 2}
    /\ gc_phase \in Phases
    /\ live_views \subseteq Views
    /\ live_trees \subseteq Trees
    /\ live_cas \subseteq Cas

Init ==
    /\ horizon = 0
    /\ gc_phase = "Idle"
    /\ live_views = Views
    /\ live_trees = Trees
    /\ live_cas = Cas

PublishHorizon(h) ==
    /\ gc_phase = "Idle"
    /\ h \in {1, 2}
    /\ h >= horizon
    /\ horizon' = h
    /\ gc_phase' = "DeletingViews"
    /\ UNCHANGED <<live_views, live_trees, live_cas>>

DeleteUnreachableView(view) ==
    /\ gc_phase = "DeletingViews"
    /\ view \in (live_views \ RetainedViews(horizon))
    /\ live_views' = live_views \ {view}
    /\ UNCHANGED <<horizon, gc_phase, live_trees, live_cas>>

StartDeletingTrees ==
    /\ gc_phase = "DeletingViews"
    /\ (live_views \ RetainedViews(horizon)) = {}
    /\ gc_phase' = "DeletingTrees"
    /\ UNCHANGED <<horizon, live_views, live_trees, live_cas>>

(* A tree named by an sdir entry in any still-retained view is never pruned. *)
TreeNeededByLiveView(tree) ==
    \E view \in live_views : tree \in SparseTrees(view)

DeleteUnreachableTree(tree) ==
    /\ gc_phase = "DeletingTrees"
    /\ tree \in live_trees
    /\ ~TreeNeededByLiveView(tree)
    /\ live_trees' = live_trees \ {tree}
    /\ UNCHANGED <<horizon, gc_phase, live_views, live_cas>>

StartDeletingCas ==
    /\ gc_phase = "DeletingTrees"
    /\ \A tree \in live_trees : TreeNeededByLiveView(tree)
    /\ gc_phase' = "DeletingCas"
    /\ UNCHANGED <<horizon, live_views, live_trees, live_cas>>

CasNeededByLiveView(c) ==
    \E view \in live_views : c = view

DeleteUnreachableCas(c) ==
    /\ gc_phase = "DeletingCas"
    /\ c \in live_cas
    /\ ~CasNeededByLiveView(c)
    /\ live_cas' = live_cas \ {c}
    /\ UNCHANGED <<horizon, gc_phase, live_views, live_trees>>

FinishGc ==
    /\ gc_phase = "DeletingCas"
    /\ \A c \in live_cas : CasNeededByLiveView(c)
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_views, live_trees, live_cas>>

CrashAndRestart ==
    /\ gc_phase # "Idle"
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<horizon, live_views, live_trees, live_cas>>

ResumeFromHorizon ==
    /\ gc_phase = "Idle"
    /\ horizon # 0
    /\ gc_phase' = "DeletingViews"
    /\ UNCHANGED <<horizon, live_views, live_trees, live_cas>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ (\E h \in {1, 2} : PublishHorizon(h))
    \/ (\E view \in Views : DeleteUnreachableView(view))
    \/ StartDeletingTrees
    \/ (\E tree \in Trees : DeleteUnreachableTree(tree))
    \/ StartDeletingCas
    \/ (\E c \in Cas : DeleteUnreachableCas(c))
    \/ FinishGc
    \/ CrashAndRestart
    \/ ResumeFromHorizon
    \/ Stutter

Spec == Init /\ [][Next]_vars

(* No live view loses a tree named by one of its sparse-directory entries. *)
SparseTreesOfLiveViewsNeverPruned ==
    \A view \in live_views : SparseTrees(view) \subseteq live_trees

(* Trees needed by the retained (HEAD-chain + pinned) views survive every GC
   phase and every crash/restart. *)
NeverPrunesReachableSparseTree ==
    NeededTrees(horizon) \subseteq live_trees

(* A view is only deleted when the current horizon and pins no longer retain it. *)
DeletesOnlyUnreachableViews ==
    RetainedViews(horizon) \subseteq live_views

=============================================================================
