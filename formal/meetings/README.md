# Meeting lifecycle model

`MeetingLifecycle.tla` models one meeting across the processes that share the
meeting store: recording, stop, crash recovery, the summary lease, the Drive
upload and `summarize`. Check it with TLC (tla2tools 1.8):

```sh
java -cp tla2tools.jar tlc2.TLC -config MC_current.cfg -deadlock MeetingLifecycle.tla
```

`MC_current.cfg` is the current code and must pass. The other configurations
are earlier versions of the code; each must fail:

| Config | Version | Fails |
|---|---|---|
| `MC_pre_owner.cfg` | close_stale closes live meetings | `LiveNeverInterrupted` |
| `MC_create.cfg` | every upload creates a file | `NoDuplicateUpload` |
| `MC_pre_upsert.cfg` | an existing file is skipped | `SyncedMeansFresh` |
| `MC_presync_rev.cfg` | synced_at without export revision | `SyncedMeansFresh` |
