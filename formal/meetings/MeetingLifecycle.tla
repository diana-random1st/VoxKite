--------------------------- MODULE MeetingLifecycle ---------------------------
(***************************************************************************)
(* One VoxKite meeting, seen by its recording process (the owner) and by   *)
(* every other process that opens the same store: a second MCP host        *)
(* process, the CLI, the gateway. Models crates/meeting-capture:           *)
(*   store.rs  close_stale, finish, summary lease, export_rev, mark_synced *)
(*   lib.rs    stop + finalize thread, recover_one, summarize (on demand)  *)
(*   sync.rs   sync_pending, GwsDrive.upload                               *)
(*                                                                         *)
(* Constants select historical and proposed versions of the code:          *)
(*   StaleCloses  close_stale closes live meetings too (before 30967c9)    *)
(*   DriveMode    "create": always a new file; "skip": no-op if the name   *)
(*                exists (before the upsert); "upsert": replace content    *)
(*   SyncRev      synced means "this export revision was uploaded",        *)
(*                not "something was uploaded once" (store.rs export_rev)  *)
(*                                                                         *)
(* Not modelled: an upload is one atomic step, and at most one runs at a   *)
(* time. sync_pending serializes uploads only inside one process, so two   *)
(* processes syncing at once can still both create the Drive file.        *)
(*                                                                         *)
(* MC_current.cfg is the shipped code and must pass. Each other MC_*.cfg   *)
(* is an earlier version and must fail with the invariant its name hints.  *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS StaleCloses, DriveMode, SyncRev

VARIABLES
    status,      \* "none" | "running" | "finished" | "interrupted"
    ownerAlive,  \* the recording process exists
    exported,    \* the Markdown export exists, export_path is set
    lease,       \* summary lease: "none" | "held" | "expired"
    finalizing,  \* a finalize thread (owner) or recovery runs the LLM
    onDemand,    \* summarize(id) is running the LLM
    sawSynced,   \* what summarize(id) read from synced_at before the LLM
    driveFiles,  \* files with the export's name in the Drive folder
    driveFresh,  \* the Drive file has the current export content
    uploading,   \* sync_pending uploaded, has not marked synced yet
    staleUpload, \* the export changed after that upload read it
    synced       \* synced_at is set

vars == <<status, ownerAlive, exported, lease, finalizing, onDemand, sawSynced,
          driveFiles, driveFresh, uploading, staleUpload, synced>>

Init ==
    /\ status = "none"  /\ ownerAlive = TRUE  /\ exported = FALSE
    /\ lease = "none"   /\ finalizing = FALSE /\ onDemand = FALSE /\ sawSynced = FALSE
    /\ driveFiles = 0   /\ driveFresh = FALSE /\ uploading = FALSE /\ staleUpload = FALSE
    /\ synced = FALSE

Start ==
    /\ status = "none"
    /\ status' = "running"
    /\ UNCHANGED <<ownerAlive, exported, lease, finalizing, onDemand, sawSynced,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

\* The owner dies at any moment (crash, host app restart); its finalize thread with it.
OwnerDies ==
    /\ ownerAlive
    /\ ownerAlive' = FALSE
    /\ finalizing' = FALSE
    /\ UNCHANGED <<status, exported, lease, onDemand, sawSynced,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

\* Another process opens the store.
CloseStale ==
    /\ status = "running"
    /\ StaleCloses \/ ~ownerAlive
    /\ status' = "interrupted"
    /\ UNCHANGED <<ownerAlive, exported, lease, finalizing, onDemand, sawSynced,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

\* meeting_stop: finish, take the lease, export, start the finalize thread.
Stop ==
    /\ ownerAlive /\ ~exported
    /\ \/ status = "running"
       \/ (~StaleCloses /\ status = "interrupted")   \* finish accepts its own meeting
    /\ status' = "finished"
    /\ exported' = TRUE
    /\ lease' = "held"
    /\ finalizing' = TRUE
    /\ UNCHANGED <<ownerAlive, onDemand, sawSynced, driveFiles, driveFresh,
                   uploading, staleUpload, synced>>

\* recover_one, any process: an interrupted meeting of a dead owner, no export yet.
Recover ==
    /\ status = "interrupted" /\ ~ownerAlive /\ ~exported
    /\ exported' = TRUE
    /\ lease' = "held"
    /\ finalizing' = TRUE
    /\ UNCHANGED <<status, ownerAlive, onDemand, sawSynced, driveFiles, driveFresh,
                   uploading, staleUpload, synced>>

\* The export is rewritten with a summary. With SyncRev the rewrite also
\* makes the export pending again; without it only summarize(id) does, and
\* only if it saw synced_at set before the LLM ran.
Rewritten(unsync) ==
    /\ driveFresh' = FALSE
    /\ staleUpload' = uploading
    /\ synced' = IF SyncRev \/ unsync THEN FALSE ELSE synced

\* summarize_into_export finished in the finalize thread or recovery; release.
FinalizeDone ==
    /\ finalizing
    /\ Rewritten(FALSE)
    /\ finalizing' = FALSE
    /\ lease' = "none"
    /\ UNCHANGED <<status, ownerAlive, exported, onDemand, sawSynced, driveFiles, uploading>>

\* The LLM failed or is down: release, the export goes up without a summary.
FinalizeFails ==
    /\ finalizing
    /\ finalizing' = FALSE
    /\ lease' = "none"
    /\ UNCHANGED <<status, ownerAlive, exported, onDemand, sawSynced,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

\* lease_until passes while the LLM still runs, or after its process died.
LeaseExpires ==
    /\ lease = "held"
    /\ lease' = "expired"
    /\ UNCHANGED <<status, ownerAlive, exported, finalizing, onDemand, sawSynced,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

\* summarize(id): reads the meeting, then runs the LLM (minutes, no lease).
SummarizeBegin ==
    /\ exported /\ status /= "running" /\ ~onDemand
    /\ onDemand' = TRUE
    /\ sawSynced' = synced
    /\ UNCHANGED <<status, ownerAlive, exported, lease, finalizing,
                   driveFiles, driveFresh, uploading, staleUpload, synced>>

SummarizeEnd ==
    /\ onDemand
    /\ Rewritten(sawSynced)
    /\ onDemand' = FALSE
    /\ UNCHANGED <<status, ownerAlive, exported, lease, finalizing, sawSynced,
                   driveFiles, uploading>>

\* sync_pending, any process: pending = exported, not synced, no live lease.
Upload ==
    /\ exported /\ ~synced /\ lease /= "held" /\ ~uploading
    /\ driveFiles' = CASE DriveMode = "create" -> driveFiles + 1
                       [] OTHER                -> 1
    /\ driveFresh' = IF DriveMode = "skip" /\ driveFiles > 0 THEN driveFresh ELSE TRUE
    /\ uploading' = TRUE
    /\ staleUpload' = FALSE
    /\ UNCHANGED <<status, ownerAlive, exported, lease, finalizing, onDemand, sawSynced, synced>>

\* mark_synced. With SyncRev it records the revision the upload read, so a
\* rewrite during the upload leaves the export pending.
MarkSynced ==
    /\ uploading
    /\ synced' = IF SyncRev THEN ~staleUpload ELSE TRUE
    /\ uploading' = FALSE
    /\ UNCHANGED <<status, ownerAlive, exported, lease, finalizing, onDemand, sawSynced,
                   driveFiles, driveFresh, staleUpload>>

\* The syncing process dies between upload and mark_synced.
SyncDies ==
    /\ uploading
    /\ uploading' = FALSE
    /\ UNCHANGED <<status, ownerAlive, exported, lease, finalizing, onDemand, sawSynced,
                   driveFiles, driveFresh, staleUpload, synced>>

Next ==
    \/ Start \/ OwnerDies \/ CloseStale \/ Stop \/ Recover
    \/ FinalizeDone \/ FinalizeFails \/ LeaseExpires
    \/ SummarizeBegin \/ SummarizeEnd
    \/ Upload \/ MarkSynced \/ SyncDies

\* Background work is fair. The owner may live forever and never stop the
\* meeting; nobody has to call summarize(id).
Spec == Init /\ [][Next]_vars
        /\ WF_vars(CloseStale) /\ WF_vars(Recover) /\ WF_vars(Upload)
        /\ WF_vars(FinalizeDone \/ FinalizeFails) /\ WF_vars(LeaseExpires)
        /\ WF_vars(SummarizeEnd) /\ SF_vars(MarkSynced)

StateBound == driveFiles <= 2

TypeOK ==
    /\ status \in {"none", "running", "finished", "interrupted"}
    /\ lease \in {"none", "held", "expired"}
    /\ driveFiles \in 0..2

\* No process closes a meeting whose owner is alive.
LiveNeverInterrupted == status = "interrupted" => ~ownerAlive

\* Drive never holds two copies of one export.
NoDuplicateUpload == driveFiles <= 1

\* A meeting marked synced has its current export on Drive, so nothing
\* will upload it again.
SyncedMeansFresh == synced => driveFresh

\* A meeting cut off by a crash still gets an export.
InterruptedGetsExported == status = "interrupted" ~> exported

\* Every export ends up on Drive in its current version, once nobody keeps
\* calling summarize(id).
ExportReachesDrive == <>[][~SummarizeBegin]_vars => (exported ~> (synced /\ driveFresh))
=============================================================================
