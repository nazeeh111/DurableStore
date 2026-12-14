# DurableStore design

Original single-writer embedded byte key/value store, MIT, copyright nazeeh111.

## Contract

Local Linux/macOS filesystem, Rust 1.89+. `put`/`delete` return success only after `sync_all` succeeds. Reopening recovers all acknowledged operations provided the filesystem honors synchronization. Process crashes are tested; sudden power loss and controller caches are not experimentally certified. Unacknowledged complete records may survive. One process owns an exclusive OS lock for all commands, including reads and inspection. No network filesystems or uncooperative external file mutation.

Versioned file header followed by length-delimited CRC32 records. Header CRC protects lengths before allocating. Each operation carries a monotonic sequence. Bounds: 1 MiB keys, 16 MiB values. Empty keys and values are valid; tombstones explicitly distinguish deletion. CRC detects accidental corruption, not malicious modification.

An incomplete terminal record is discarded only when its header is incomplete, or its complete validated header describes payload beyond EOF. Full records with bad CRC, invalid fields, or sequence violations are errors without modifying the log. A truncated payload cannot be distinguished from some external corruption; this is stated explicitly. Open returns recovered-tail bytes. In-memory values use a sorted BTreeMap. Memory scales with live data, startup with log size.

Compaction writes sorted live data into a temporary log, synchronizes it, atomically renames it, and synchronizes the directory. Lock file is separate and never renamed/unlinked. Temporary files are disposable on next open. Failure after rename poisons the handle so no appends can target the obsolete inode. New store creation synchronizes the file and its directory. Existing directory required, avoiding claims about recursive directory creation persistence.

## Interfaces

Library `Store::open`, `get`, `put`, `delete`, `write_batch`, `entries`, `scan_prefix`, `compact`, `stats`. The free functions `peek`, `inspect` and `log_health` work on closed stores.
CLI `durablestore <directory> init|put|get|peek|delete|batch|list|scan|inspect|health|compact`; byte arguments encoded as hex, consistent JSON results and errors. CLI get missing returns code 3. Inspector scans without changing files (including truncated tails) under lock.

## Atomic grouped writes

A batch holds up to 1,024 ordered mutations in one checksummed record with a 32 MiB payload limit. Encoding validates the entire input before appending; replay validates the entire payload before changing the index. One synchronization acknowledges the group. This avoids commit markers and a pending-transaction recovery state, at the cost of a bounded in-memory batch. Empty batches do not append. An error after persistence begins poisons the handle, including errors after the record may have reached disk.

The new record tag preserves old logs without an in-place format migration. Old readers reject batch records. Compaction emits the live state as ordinary puts. The CLI can guard a batch with an expected value or absence under the lock. Reader snapshots across calls and interactive transactions remain out of scope.

## Alternatives considered

An LSM tree offers disk-scale reads but adds sorted table/version lifetimes before this durability contract is established. SQLite bindings provide useful applications but do not show original persistence logic. A BTreeMap index plus append-only WAL keeps the first implementation inspectable and testable; no SQL/MVCC claims.

The read-only health scan shares recovery's record, batch, CRC and sequence validation but discards each validated payload instead of assembling a live index. It reports the valid prefix and the first incomplete/corrupt record. It does not claim live-key counts or protect against noncooperating modifications.

## Read one key before repairing a tail

The same record decoder feeds three consumers. Recovery and `inspect` apply
operations to the ordered index. `health` discards validated operations.
`peek` keeps only the last mutation of one key and its sequence number. It
checks each complete batch before examining its members in reverse order.
Every later record must validate even after a match. The file header,
sequence, checksum, length and batch rules therefore stay in one place.

An index on disk would need its own crash recovery and upgrade path. A
[SQLite backup](https://sqlite.org/backup.html) or
[RocksDB checkpoint](https://github.com/meta/rocksdb/wiki/Checkpoints)
can support many queries against a stable copy. Here the user wants a
single observation before recovery. One linear pass keeps that task bounded
in memory, avoids a second copy and holds the existing exclusive lock through
the read. A second invocation can observe a different journal.

[Buffered reads](https://doc.rust-lang.org/std/io/struct.BufReader.html)
group small header and payload reads. A compile-time 1 KiB table advances
the [IEEE CRC-32 recurrence](https://www.rfc-editor.org/rfc/rfc1952.html#section-8)
one byte at a time. The polynomial, file bytes and checksums are unchanged.
