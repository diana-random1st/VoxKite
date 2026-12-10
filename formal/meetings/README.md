# Meeting lifecycle model

`MeetingLifecycle.tla` models one meeting across the processes that share the
meeting store: recording, stop, crash recovery, the summary lease, the Drive
upload and `summarize`. Check it with TLC (tla2tools 1.8):

```sh
java -cp tla2tools.jar tlc2.TLC -config MC_current.cfg -deadlock MeetingLifecycle.tla
```

The code no longer makes summaries: the lease and `summarize` are gone. It
now takes only the model's path where the summary fails right after stop
(`FinalizeFails`) and never runs `SummarizeBegin`, so the model covers more
behaviours than the code and its safety results still apply.

`MC_current.cfg` is the code before that removal and must pass. The other configurations
are earlier versions of the code; each must fail:

| Config | Version | Fails |
|---|---|---|
| `MC_pre_owner.cfg` | close_stale closes live meetings | `LiveNeverInterrupted` |
| `MC_create.cfg` | every upload creates a file | `NoDuplicateUpload` |
| `MC_pre_upsert.cfg` | an existing file is skipped | `SyncedMeansFresh` |
| `MC_presync_rev.cfg` | synced_at without export revision | `SyncedMeansFresh` |
