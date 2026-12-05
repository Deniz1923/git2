------------------------ MODULE ReftableStack ------------------------
(* Formal safety model of git2's reftable stack writer and auto-compaction
   (crates/git2-core/src/reftable.rs).

   The stack is a sequence of immutable tables. A table records reference
   values (with "absent" meaning "no record" and "delete" meaning a
   tombstone) and log entries. The logical ref/log map is the replay of the
   stack, exactly as read_stack computes it.

   A git2 journal ref action follows the spec's update transaction:
     Idle -> Locked -> TableWritten -> ListRenamed -> Done
   The new table exists but is invisible until ListRenamed appends it to
   the stack; a crash at any step returns to Idle with the in-flight table
   discarded. Resume follows git2's rule: logical == target -> done,
   logical == expected_before -> apply, otherwise divergence.

   A concurrent Git writer may append a table or compact the newest two
   tables into one. Compaction must keep the logical ref/log map unchanged.

   MaxStack = 2 keeps the model finite while still covering append,
   compaction, and every crash/resume interleaving.
*)

EXTENDS Integers, FiniteSets, Sequences

Refs == {"a", "b"}
Values == {"v1", "v2"}
Logs == {"l1"}
States == {"Idle", "Locked", "TableWritten", "ListRenamed", "Done", "Diverged"}
MaxStack == 2

ExpectedRefs == [r \in Refs |-> "none"]
TargetRefs == [r \in Refs |-> IF r = "a" THEN "v1" ELSE "v2"]
TargetLogs == {"l1"}

RefTable == [Refs -> Values \cup {"absent", "delete"}]
Table == [refs : RefTable, logs : SUBSET Logs]
TableSet == [refs : RefTable, logs : SUBSET Logs]
Logical == [Refs -> Values \cup {"none"}]

EmptyTable == [refs |-> [r \in Refs |-> "absent"], logs |-> {}]

ApplyOne(logical, table) ==
    [r \in Refs |->
        CASE table.refs[r] = "absent" -> logical[r]
          [] table.refs[r] = "delete" -> "none"
          [] OTHER -> table.refs[r]]

RECURSIVE ApplyRefs(_)
ApplyRefs(stack) ==
    IF Len(stack) = 0
    THEN [r \in Refs |-> "none"]
    ELSE ApplyOne(ApplyRefs(SubSeq(stack, 1, Len(stack) - 1)), stack[Len(stack)])

ApplyLogs(stack) ==
    {log \in Logs : \E index \in 1..Len(stack) : log \in stack[index].logs}

MergeTables(older, newer) ==
    [refs |-> [r \in Refs |->
                  IF newer.refs[r] = "absent" THEN older.refs[r] ELSE newer.refs[r]],
     logs |-> older.logs \cup newer.logs]

ChangeMap(target, before) ==
    [r \in Refs |->
        IF target[r] = before[r] THEN "absent"
        ELSE IF target[r] = "none" THEN "delete"
        ELSE target[r]]

GitTables ==
    { [refs |-> [r \in Refs |-> IF r = "a" THEN "v1" ELSE "absent"], logs |-> {}],
      [refs |-> [r \in Refs |-> IF r = "b" THEN "v2" ELSE "absent"], logs |-> {"l1"}] }

VARIABLES
    stack,
    logical_refs,
    logical_logs,
    state,
    pending

vars == <<stack, logical_refs, logical_logs, state, pending>>

TypeOK ==
    /\ stack \in Seq(TableSet)
    /\ Len(stack) <= MaxStack
    /\ logical_refs \in Logical
    /\ logical_logs \subseteq Logs
    /\ state \in States
    /\ pending \in TableSet

Init ==
    /\ stack = <<>>
    /\ logical_refs = ExpectedRefs
    /\ logical_logs = {}
    /\ state = "Idle"
    /\ pending = EmptyTable

Begin ==
    /\ state = "Idle"
    /\ logical_refs = ExpectedRefs
    /\ Len(stack) < MaxStack
    /\ state' = "Locked"
    /\ pending' = [refs |-> ChangeMap(TargetRefs, ExpectedRefs),
                   logs |-> TargetLogs \ logical_logs]
    /\ UNCHANGED <<stack, logical_refs, logical_logs>>

WriteTable ==
    /\ state = "Locked"
    /\ state' = "TableWritten"
    /\ UNCHANGED <<stack, logical_refs, logical_logs, pending>>

RenameList ==
    /\ state = "TableWritten"
    /\ logical_refs = ExpectedRefs
    /\ Len(stack) < MaxStack
    /\ stack' = Append(stack, pending)
    /\ logical_refs' = ApplyOne(logical_refs, pending)
    /\ logical_logs' = logical_logs \cup pending.logs
    /\ state' = "ListRenamed"
    /\ UNCHANGED pending

Finish ==
    /\ state = "ListRenamed"
    /\ state' = "Done"
    /\ UNCHANGED <<stack, logical_refs, logical_logs, pending>>

Crash ==
    /\ state \in {"Locked", "TableWritten", "ListRenamed"}
    /\ state' = "Idle"
    /\ pending' = EmptyTable
    /\ UNCHANGED <<stack, logical_refs, logical_logs>>

ResumeDone ==
    /\ state = "Idle"
    /\ logical_refs = TargetRefs
    /\ logical_logs = TargetLogs
    /\ state' = "Done"
    /\ UNCHANGED <<stack, logical_refs, logical_logs, pending>>

ResumeApply ==
    /\ state = "Idle"
    /\ logical_refs = ExpectedRefs
    /\ Len(stack) < MaxStack
    /\ stack' = Append(stack,
         [refs |-> ChangeMap(TargetRefs, ExpectedRefs),
          logs |-> TargetLogs \ logical_logs])
    /\ logical_refs' = TargetRefs
    /\ logical_logs' = TargetLogs
    /\ state' = "Done"
    /\ UNCHANGED pending

ResumeDiverge ==
    /\ state = "Idle"
    /\ logical_refs # TargetRefs
    /\ logical_refs # ExpectedRefs
    /\ state' = "Diverged"
    /\ UNCHANGED <<stack, logical_refs, logical_logs, pending>>

GitAppend(table) ==
    /\ state # "Done"
    /\ state # "Diverged"
    /\ Len(stack) < MaxStack
    /\ table \in GitTables
    /\ stack' = Append(stack, table)
    /\ logical_refs' = ApplyOne(logical_refs, table)
    /\ logical_logs' = logical_logs \cup table.logs
    /\ UNCHANGED <<state, pending>>

Compact ==
    /\ state # "Done"
    /\ state # "Diverged"
    /\ Len(stack) = 2
    /\ stack' = <<MergeTables(stack[1], stack[2])>>
    /\ UNCHANGED <<logical_refs, logical_logs, state, pending>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ Begin
    \/ WriteTable
    \/ RenameList
    \/ Finish
    \/ Crash
    \/ ResumeDone
    \/ ResumeApply
    \/ ResumeDiverge
    \/ (\E table \in GitTables : GitAppend(table))
    \/ Compact
    \/ Stutter

Spec == Init /\ [][Next]_vars

(* The logical map is always exactly the replay of the committed stack, so a
   partially written table outside the stack can never be observed. *)
LogicalMatchesStack ==
    /\ logical_refs = ApplyRefs(stack)
    /\ logical_logs = ApplyLogs(stack)

(* Appending a table changes the map by that whole table; compaction replaces
   two tables by their merge and therefore cannot change the replay. *)
CompactionNeverChangesLogical ==
    LogicalMatchesStack

(* While a table is being written it lives outside the stack; the logical map
   stays equal to the committed stack. *)
CrashNeverExposesPartial ==
    state \in {"Locked", "TableWritten"} => LogicalMatchesStack

(* An interrupted run resumes to the same logical state as an uninterrupted
   run, and only reports divergence when the stack matches neither the target
   nor the expected-before state. *)
ResumeReachesTarget ==
    state = "Done" =>
        /\ logical_refs = TargetRefs
        /\ logical_logs = TargetLogs

DivergedOnlyOnMismatch ==
    state = "Diverged" =>
        /\ logical_refs # TargetRefs
        /\ logical_refs # ExpectedRefs

=============================================================================
