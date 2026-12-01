---
status: accepted
---

# Compact SQLite Ledger Storage: Chunked Binary Raw Samples and Surrogate Child Keys

BPMute v2 (`CURRENT_DB_SCHEMA_VERSION = 2`) replaces per-second `raw_samples` rows and redundant child-table UUIDs with 15-second `Epoch`-aligned binary `raw_sample_chunks` and internal integer `session_pk` foreign keys (`PRIMARY KEY (session_pk, seq) WITHOUT ROWID`) on both `session_epochs` and `raw_sample_chunks`, refining ADR-0001, ADR-0005, and ADR-0008. Top-level ledger entities (`wearables`, `sessions`, `session_feedback`, `calibration_boundaries`) retain UUIDv7 identifiers for idempotent cross-machine `Ledger Bundle` merges, while external interfaces (IPC, CLI, TUI, and `Ledger Bundle` v2) continue exposing `session_id` (UUIDv7) and lossless `1 Hz` sample counts/streams.

## Considered Options

- **Keep v1 row-per-sample schema and tighten default retention TTL only:** Avoids schema migration and binary encoding, but leaves ~278 bytes/sample across four B-tree structures (7.2 MiB table + 10.5 MiB across three indexes for 63,882 samples in 2 nights) and leaves indefinite `session_epochs` carrying two 36-byte UUID strings and three B-trees per 15 s row.
- **Row-level normalization only (drop `id`, add `WITHOUT ROWID`, keep 1 Hz rows):** Cuts index bloat roughly 3–4x without a binary codec, but still stores ~60,000+ SQLite rows per two nights with repeated `session_pk` and text/float columns.
- **External compression crate (`zstd` or `flate2`) on 60 s or session-end chunks:** Pulls C dependencies (`zstd`, conflicting with ADR-0001 static `musl` goals) or adds re-packing delete/rewrite churn on session close while offering minimal extra gain over delta+varint on small ~15-sample chunks.
- **15 s `Epoch`-aligned pure-Rust delta+varint `BLOB` chunks + integer `session_pk` `WITHOUT ROWID` child tables (chosen):** Matches `MonitoringContext`'s existing 15 s `EpochEmitted` flush cadence (plus session-end remainder flush) with zero new dependencies, preserves crash resilience, and collapses `raw_samples` + `session_epochs` footprint by an order of magnitude without losing any calibration or replay fidelity.

## Consequences

- `sessions` keeps its UUIDv7 `id` (`UNIQUE`) and adds an internal `INTEGER` surrogate key (`pk`) referenced by `session_epochs(session_pk, seq)` and `raw_sample_chunks(session_pk, seq)` as `WITHOUT ROWID` primary keys, eliminating child `id` UUID columns and secondary `(session_id, ts_ms)` / `id` B-trees.
- `raw_sample_chunks` stores `(session_pk, seq, start_ts_ms, end_ts_ms, sample_count, payload_blob)` encoded with a lossless pure-Rust binary codec (delta-varint `ts_ms`, lossless `bpm`, 2-bit `ContactStatus`, compact `rr_ms`). Retention pruning removes chunks only once `end_ts_ms < cutoff_ms`, and `StorageStats` / `sessions.raw_samples_count` continue reporting total `1 Hz` sample counts.
- Existing v1 SQLite databases migrate automatically on first RW open after an automatic `backup_pre_migration` snapshot, packing existing `raw_samples` into chunks, preserving all `sessions`, `session_epochs`, `session_feedback`, `wearables`, `calibration_boundaries`, `calibration_meta`, and `calibration_state`, and running `VACUUM` + WAL truncation to reclaim disk space immediately.
- `Ledger Bundle` advances to `CURRENT_BUNDLE_SCHEMA_VERSION = 2` (omitting child `id` UUIDs on `session_epochs` and `raw_samples`, while keeping `--include-raw` human-readable as unpacked `1 Hz` JSON packets) and preserves backwards-compatible `v1` bundle import by ignoring legacy child `id` strings and deduplicating via `(session_id, seq)`.
- Default retention policies (`raw_samples_days = 14`, `session_epochs_days = "unlimited"`) remain unchanged.
