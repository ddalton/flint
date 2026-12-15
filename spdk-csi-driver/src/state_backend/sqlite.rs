//! Single-file SQLite [`StateBackend`] — the impl that ships in
//! production. Phase B.2 of `pnfs-production-readiness.md`.
//!
//! Every record put through this backend is durable across MDS
//! restarts: a reconnecting client gets back its existing clientid
//! (no `STALE_CLIENTID`), its in-flight stateids still validate (no
//! `BAD_STATEID`), and its layouts come back too (no `STALE_DEVICEID`,
//! no fresh-LAYOUTGET storm). Atomicity is via the SQLite WAL +
//! synchronous=NORMAL combination — crash-safe at the transaction
//! level (a power loss may lose the last commit but the DB never
//! corrupts).
//!
//! ## Why SQLite (not etcd, not Kubernetes ConfigMap)
//!
//! - The MDS is a single process. Adding etcd is operational weight
//!   users won't want for a perf-tier storage system.
//! - SQLite gives crash-safe atomic writes for free, with no daemon.
//! - Forensics: a `.db` file is `sqlite3 state.db 'SELECT * FROM
//!   clients'` away from inspection. Hard to beat for debugging.
//!
//! ## Concurrency model (F27 redesign, 2026-07-19)
//!
//! One dedicated writer THREAD owns the `Connection`; everything else
//! talks to it through an ordered channel. This replaced the original
//! `Arc<Mutex<Connection>>` + per-op `spawn_blocking` scheme, which
//! had three compounding problems under load: every row paid its own
//! serialized fsync (`synchronous=FULL` in production), every queued
//! persist parked a tokio blocking-pool thread while waiting on the
//! mutex, and the spawned persist tasks raced each other so a
//! put/delete pair for the same key could apply in reverse order and
//! resurrect the deleted row (the F27 ordering bug).
//!
//! The writer applies requests in channel order with **per-key
//! coalescing and group commit**: it drains whatever accumulated
//! while the previous transaction was committing, keeps only the
//! latest op per (table, key), applies the batch in one transaction,
//! then acks. Sequential callers see one commit per op (same latency
//! as before); concurrent bursts batch automatically, so throughput
//! scales with commit rate × batch size instead of being fsync-bound
//! per row. Reads and read-modify-write ops (`with_conn`) act as
//! barriers: the pending batch is flushed first, so read-your-writes
//! holds for every earlier call on this backend.
//!
//! Shutdown: dropping the backend closes the channel; the writer
//! flushes the remaining batch and exits, and `Drop` joins it. Ops
//! whose `enqueue_write` happened before the drop are therefore
//! committed (bounded loss only on abrupt process kill, where the
//! window is one in-flight batch — a few ms — strictly tighter than
//! the old unbounded spawn backlog).
//!
//! ## Type mapping
//!
//! - `u64` ↔ `INTEGER` via two's-complement reinterpret (`as i64`).
//!   Same on both directions; values that exceed `i64::MAX` round-trip
//!   correctly (the bit pattern is preserved).
//! - Fixed byte arrays (`[u8; 16]`, `[u8; 12]`) ↔ `BLOB` with a length
//!   check on read. A row with the wrong-sized blob is a serialization
//!   error, not a panic.
//! - Nested types (`Vec<LayoutSegmentRecord>`,
//!   `CachedCreateSessionResRecord`) ↔ JSON TEXT via `serde_json`.
//!   This is the right trade-off for B.2: the records are small (KBs
//!   not MBs), the schema is stable, and migrations are easier with
//!   JSON than with relational decomposition.
//! - Enums (`StateTypeRecord`, `IoModeRecord`) ↔ `INTEGER`.

use super::{
    CachedCreateSessionResRecord, ClientRecord, FhMappingRecord, IoModeRecord, LayoutRecord,
    LayoutSegmentRecord, LockRecord, PlacementRecord, SessionRecord, StateBackend,
    VolumeGeometryRecord,
    OpenOwnerRecord, StateBackendError, StateBackendResult, StateIdRecord, StateTypeRecord,
    WriteOp, WriteOpKey,
};
use async_trait::async_trait;
use crossbeam::channel::{unbounded, Receiver, Sender, TryRecvError};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use tokio::sync::oneshot;

/// Schema version persisted in the `schema_version` table.
/// Version history:
/// ONE schema, no migrations. flint is pre-release, so a database from
/// a different build is a stale dev artefact rather than operator state
/// to preserve: opening one is a hard error telling you to delete it,
/// not a stepwise ALTER chain.
///
/// This replaced nine incremental versions whose ALTER steps had, in
/// total, zero test coverage — every backend test builds a fresh schema
/// with `open_in_memory`, so the path that would run against real state
/// was the only one nobody exercised. Untested migration code is worse
/// than none: it reads as a guarantee.
///
/// Bump this whenever the schema below changes shape. The number's only
/// job now is to make a stale file fail loudly instead of being
/// misread — a dropped column reads as NULL, and a NULL that decodes to
/// a default is exactly the silent-wrong-answer class this codebase
/// keeps finding.
const SCHEMA_VERSION: i64 = 14;

/// One request to the writer thread.
enum Req {
    /// A coalescable point write. `None` ack = enqueue_write
    /// (fire-and-forget, errors logged by the writer); `Some` ack =
    /// an awaited trait method, resolved when the op's batch commits.
    Write(WriteOp, Option<oneshot::Sender<StateBackendResult<()>>>),
    /// Flush the pending batch, then run this closure on the
    /// connection (reads, counter read-modify-writes). The closure
    /// carries its own response channel.
    Barrier(Box<dyn FnOnce(&mut Connection) + Send>),
}

/// Max ops per transaction — bounds transaction size under a burst;
/// the writer flushes and keeps draining when a batch fills.
const MAX_BATCH: usize = 1024;

/// Single-file SQLite [`StateBackend`]. See the module docs for the
/// writer-thread concurrency model.
pub struct SqliteBackend {
    /// `Some` until Drop. Dropping the sender is the writer's
    /// shutdown signal, so Drop takes it before joining.
    tx: Option<Sender<Req>>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl SqliteBackend {
    /// Open or create the DB at `path`, applying the schema if the
    /// file is empty. Caller (B.4) typically points this at a path
    /// like `/var/lib/flint-pnfs/state.db`.
    ///
    /// Sets `journal_mode=WAL` and `synchronous=NORMAL` — the right
    /// combination for crash-safety with reasonable throughput on the
    /// write path. FULL is paranoid; OFF is unsafe; NORMAL+WAL is what
    /// almost every embedded SQLite deployment uses.
    pub fn open<P: AsRef<Path>>(path: P) -> StateBackendResult<Self> {
        let conn = Connection::open(path).map_err(|e| {
            StateBackendError::Storage(format!("open: {}", e))
        })?;
        Self::init(conn, false)
    }

    /// Like `open`, but with `synchronous=FULL`: every commit fsyncs the
    /// WAL before returning. Required when the DB lives on a volume whose
    /// backing device can be torn away without a clean unmount — the
    /// standalone NFS server's export-volume state DB is unstaged via a
    /// bounded umount that falls back to LAZY on a busy mount, after
    /// which the raid is deleted and any commit still in the page cache
    /// is gone (observed live, 2026-06-12). NORMAL's "durable at the
    /// checkpoint" promise assumes the filesystem outlives the process;
    /// here it may not. Group commit amortizes the per-commit fsync
    /// across every op in the batch, so FULL stays affordable under an
    /// OPEN/CLOSE storm.
    pub fn open_durable<P: AsRef<Path>>(path: P) -> StateBackendResult<Self> {
        let conn = Connection::open(path).map_err(|e| {
            StateBackendError::Storage(format!("open: {}", e))
        })?;
        Self::init(conn, true)
    }

    /// Open an in-memory DB. Useful for tests; the schema still gets
    /// applied so behaviour matches a real on-disk file. Production
    /// code should use `open` with a path.
    #[cfg(test)]
    pub fn open_in_memory() -> StateBackendResult<Self> {
        let conn = Connection::open_in_memory().map_err(|e| {
            StateBackendError::Storage(format!("open_in_memory: {}", e))
        })?;
        Self::init(conn, false)
    }

    fn init(conn: Connection, durable: bool) -> StateBackendResult<Self> {
        // WAL + NORMAL is the standard durability/throughput point.
        // execute_batch instead of pragma_update so we get a single
        // round-trip for the small bundle.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;",
        )
        .map_err(|e| StateBackendError::Storage(format!("pragmas: {}", e)))?;

        conn.execute_batch(SCHEMA_SQL)
            .map_err(|e| StateBackendError::Storage(format!("schema: {}", e)))?;

        // In-place column backfill: a step-2-era tier_dirty lacks
        // mark_seq (CREATE IF NOT EXISTS cannot add columns). DEFAULT 0
        // is safe — 0 predates every live mark, so a conditional clear
        // against a fresher observation simply no-ops.
        let has_mark_seq: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('tier_dirty') WHERE name='mark_seq'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StateBackendError::Storage(format!("tier_dirty introspect: {}", e)))?;
        if has_mark_seq == 0 {
            conn.execute_batch(
                "ALTER TABLE tier_dirty ADD COLUMN mark_seq INTEGER NOT NULL DEFAULT 0;",
            )
            .map_err(|e| StateBackendError::Storage(format!("tier_dirty mark_seq: {}", e)))?;
        }

        // Step 11's hydrating flag on eviction markers (NULL = not
        // hydrating). Backfill for step-10 databases.
        let has_hydrating: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('tier_evicted') WHERE name='hydrating_unix'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StateBackendError::Storage(format!("tier_evicted introspect: {}", e)))?;
        if has_hydrating == 0 {
            conn.execute_batch(
                "ALTER TABLE tier_evicted ADD COLUMN hydrating_unix INTEGER;",
            )
            .map_err(|e| StateBackendError::Storage(format!("tier_evicted hydrating: {}", e)))?;
        }

        // D2: an OPEN stateid's open-owner and share masks (NULL for
        // lock/delegation rows). Backfill for databases created before.
        let has_open_owner: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('stateids') WHERE name='open_owner'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StateBackendError::Storage(format!("stateids introspect: {}", e)))?;
        if has_open_owner == 0 {
            conn.execute_batch(
                "ALTER TABLE stateids ADD COLUMN open_owner BLOB;
                 ALTER TABLE stateids ADD COLUMN share_access INTEGER;
                 ALTER TABLE stateids ADD COLUMN share_deny INTEGER;",
            )
            .map_err(|e| StateBackendError::Storage(format!("stateids open_owner: {}", e)))?;
        }

        // SP4_MACH_CRED on client records. Backfill for databases created
        // before: 0 is SP4_NONE, which is what those clients negotiated.
        let has_mach_cred: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('clients') WHERE name='mach_cred'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StateBackendError::Storage(format!("clients introspect: {}", e)))?;
        if has_mach_cred == 0 {
            conn.execute_batch(
                "ALTER TABLE clients ADD COLUMN mach_cred INTEGER NOT NULL DEFAULT 0;",
            )
            .map_err(|e| StateBackendError::Storage(format!("clients mach_cred: {}", e)))?;
        }

        // Schema version: insert if first run, else verify match. This
        // is the operator-visible canary for "the DB is from an older
        // build" — better to fail open than silently misread rows.
        let existing: Option<i64> = conn
            .query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| StateBackendError::Storage(format!("schema_version read: {}", e)))?;

        match existing {
            None => {
                conn.execute(
                    "INSERT INTO schema_version (id, version) VALUES (1, ?1)",
                    params![SCHEMA_VERSION],
                )
                .map_err(|e| {
                    StateBackendError::Storage(format!("schema_version insert: {}", e))
                })?;
            }
            Some(v) if v == SCHEMA_VERSION => {}
            Some(v) => {
                // No migrations. flint is pre-1.0 and unreleased, so a
                // database written by a different build is not operator
                // state to preserve — it is a stale dev artefact, and
                // reading it with a schema that has since changed shape
                // is how you get a silent misread instead of a loud stop.
                //
                // The schema batch above is the WHOLE schema: one set of
                // CREATE TABLE IF NOT EXISTS statements, every column
                // present from the start. There is nothing to step
                // through.
                return Err(StateBackendError::Storage(format!(
                    "state database schema is {}, this build expects {} — \
                     flint has no migrations (pre-release); delete the state \
                     file and let the MDS rebuild it",
                    v, SCHEMA_VERSION
                )));
            }
        }

        // Ensure the singleton instance_counter row exists; INSERT OR
        // IGNORE so re-opens are a no-op. After this, the
        // increment/get paths assume row id=1 exists.
        conn.execute(
            "INSERT OR IGNORE INTO instance_counter (id, value) VALUES (1, 0)",
            [],
        )
        .map_err(|e| StateBackendError::Storage(format!("counter init: {}", e)))?;

        if durable {
            conn.execute_batch("PRAGMA synchronous=FULL;")
                .map_err(|e| StateBackendError::Storage(format!("synchronous=FULL: {}", e)))?;
        }

        // Schema is settled — hand the connection to its writer thread.
        let (tx, rx) = unbounded::<Req>();
        let writer = std::thread::Builder::new()
            .name("flint-state-writer".into())
            .spawn(move || writer_loop(conn, rx))
            .map_err(|e| StateBackendError::Storage(format!("writer thread: {}", e)))?;

        Ok(Self {
            tx: Some(tx),
            writer: Some(writer),
        })
    }

    fn sender(&self) -> &Sender<Req> {
        self.tx.as_ref().expect("sender present until Drop")
    }

    /// Awaited write: enqueue and resolve when the op's batch commits.
    async fn write(&self, op: WriteOp) -> StateBackendResult<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.sender()
            .send(Req::Write(op, Some(ack_tx)))
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))?;
        ack_rx
            .await
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))?
    }

    /// Run a closure on the connection, ordered AFTER everything
    /// already enqueued (the writer flushes its pending batch first) —
    /// so read-your-writes holds. Any rusqlite error maps to `Storage`.
    async fn with_conn<T, F>(&self, f: F) -> StateBackendResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let (res_tx, res_rx) = oneshot::channel();
        self.sender()
            .send(Req::Barrier(Box::new(move |conn: &mut Connection| {
                let _ = res_tx.send(f(conn));
            })))
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))?;
        res_rx
            .await
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))?
            .map_err(|e| StateBackendError::Storage(format!("sqlite: {}", e)))
    }

    /// Barrier no-op: resolves once everything enqueued before it is
    /// committed. For tests and graceful-shutdown call sites.
    pub async fn flush(&self) -> StateBackendResult<()> {
        self.with_conn(|_| Ok(())).await
    }

    /// `with_conn`, but the closure gets `&mut Connection` — for the
    /// extent allocator's explicit multi-statement transactions
    /// (`rusqlite::Connection::transaction` needs `&mut`). Same barrier
    /// ordering guarantees; the closure's own error type rides inside
    /// the oneshot untouched, so allocator verdicts survive the trip.
    async fn with_conn_mut<T, F>(&self, f: F) -> StateBackendResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> T + Send + 'static,
    {
        let (res_tx, res_rx) = oneshot::channel();
        self.sender()
            .send(Req::Barrier(Box::new(move |conn: &mut Connection| {
                let _ = res_tx.send(f(conn));
            })))
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))?;
        res_rx
            .await
            .map_err(|_| StateBackendError::Storage("state writer thread gone".into()))
    }
}

impl Drop for SqliteBackend {
    fn drop(&mut self) {
        // Close the channel (shutdown signal), then wait for the
        // writer's final flush so every op enqueued before this drop
        // reaches the DB.
        self.tx.take();
        if let Some(h) = self.writer.take() {
            let _ = h.join();
        }
    }
}

// ── Writer thread ─────────────────────────────────────────────────────

type PendingBatch = HashMap<WriteOpKey, (WriteOp, Vec<oneshot::Sender<StateBackendResult<()>>>)>;

/// Owns the connection for the backend's lifetime. Adaptive group
/// commit: whatever accumulates in the channel while a transaction is
/// committing forms the next batch — a lone sequential caller gets
/// one commit per op (no added latency), a concurrent burst batches
/// automatically. Barriers flush first, preserving order.
fn writer_loop(mut conn: Connection, rx: Receiver<Req>) {
    let mut batch: PendingBatch = HashMap::new();
    loop {
        // Block for the next request; channel closed = shutdown.
        let req = match rx.recv() {
            Ok(r) => r,
            Err(_) => break,
        };
        absorb(req, &mut conn, &mut batch);
        // Drain everything immediately available before committing.
        loop {
            if batch.len() >= MAX_BATCH {
                flush(&mut conn, &mut batch);
            }
            match rx.try_recv() {
                Ok(r) => absorb(r, &mut conn, &mut batch),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    flush(&mut conn, &mut batch);
                    return;
                }
            }
        }
        flush(&mut conn, &mut batch);
    }
    flush(&mut conn, &mut batch);
}

fn absorb(req: Req, conn: &mut Connection, batch: &mut PendingBatch) {
    match req {
        Req::Write(op, ack) => {
            let entry = batch.entry(op.key()).or_insert_with(|| (op.clone(), Vec::new()));
            // Later op for the same key wins (put-then-delete ⇒ delete,
            // put-then-put ⇒ last). Superseded acks stay attached: their
            // effect is subsumed by this batch's commit.
            entry.0 = op;
            if let Some(a) = ack {
                entry.1.push(a);
            }
        }
        Req::Barrier(f) => {
            flush(conn, batch);
            f(conn);
        }
    }
}

fn flush(conn: &mut Connection, batch: &mut PendingBatch) {
    if batch.is_empty() {
        return;
    }
    let ops: Vec<(WriteOp, Vec<oneshot::Sender<StateBackendResult<()>>>)> =
        batch.drain().map(|(_, v)| v).collect();

    let res: rusqlite::Result<()> = (|| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (op, _) in &ops {
            apply_write_op(&tx, op)?;
        }
        tx.commit()
    })();

    match res {
        Ok(()) => {
            for (_, acks) in ops {
                for a in acks {
                    let _ = a.send(Ok(()));
                }
            }
        }
        Err(e) => {
            // Batch failed as a unit (disk full, I/O error, …). Retry
            // each op in its own autocommit transaction so per-op error
            // semantics survive — one poisoned op shouldn't fail its
            // batch-mates.
            tracing::warn!(
                target: "state_persist",
                error = %e,
                ops = ops.len(),
                "group commit failed; retrying ops individually"
            );
            for (op, acks) in ops {
                let r: StateBackendResult<()> = apply_write_op(&conn, &op)
                    .map_err(|e2| StateBackendError::Storage(format!("sqlite: {}", e2)));
                if let Err(ref err) = r {
                    tracing::error!(
                        target: "state_persist",
                        label = op.label(),
                        error = %err,
                        "persist failed"
                    );
                }
                for a in acks {
                    let _ = a.send(r.clone());
                }
            }
        }
    }
}

/// Apply one point write. Runs inside the group-commit transaction
/// (or standalone autocommit on the retry path). `prepare_cached`
/// keeps the statement compile cost off the steady state.
fn apply_write_op(conn: &Connection, op: &WriteOp) -> rusqlite::Result<()> {
    match op {
        WriteOp::PutClient(c) => {
            // INSERT OR REPLACE = upsert, matches MemoryBackend
            // semantics. serde_json for the optional
            // CachedCreateSessionResRecord — small struct, stable
            // schema, easier to migrate than a sub-table.
            let cs_json = match &c.cs_cached_res {
                Some(v) => Some(
                    serde_json::to_string(v)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                ),
                None => None,
            };
            conn.prepare_cached(
                "INSERT OR REPLACE INTO clients
                 (client_id, owner, verifier, server_owner, server_scope,
                  sequence_id, flags, principal, confirmed,
                  last_cs_sequence, cs_cached_res, initial_cs_sequence,
                  reclaim_complete, mach_cred)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )?
            .execute(params![
                u64_to_i64(c.client_id),
                c.owner,
                u64_to_i64(c.verifier),
                c.server_owner,
                c.server_scope,
                c.sequence_id as i64,
                c.flags as i64,
                c.principal,
                bool_to_i64(c.confirmed),
                c.last_cs_sequence.map(|v| v as i64),
                cs_json,
                c.initial_cs_sequence as i64,
                bool_to_i64(c.reclaim_complete),
                bool_to_i64(c.mach_cred),
            ])?;
        }
        WriteOp::DeleteClient(id) => {
            conn.prepare_cached("DELETE FROM clients WHERE client_id = ?1")?
                .execute(params![u64_to_i64(*id)])?;
        }
        WriteOp::PutSession(s) => {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO sessions
                 (session_id, client_id, sequence, flags,
                  fore_chan_maxrequestsize, fore_chan_maxresponsesize,
                  fore_chan_maxresponsesize_cached, fore_chan_maxops,
                  fore_chan_maxrequests, cb_program)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                s.session_id.to_vec(),
                u64_to_i64(s.client_id),
                s.sequence as i64,
                s.flags as i64,
                s.fore_chan_maxrequestsize as i64,
                s.fore_chan_maxresponsesize as i64,
                s.fore_chan_maxresponsesize_cached as i64,
                s.fore_chan_maxops as i64,
                s.fore_chan_maxrequests as i64,
                s.cb_program as i64,
            ])?;
        }
        WriteOp::DeleteSession(id) => {
            conn.prepare_cached("DELETE FROM sessions WHERE session_id = ?1")?
                .execute(params![id.to_vec()])?;
        }
        WriteOp::PutStateid(s) => {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO stateids
                 (other, seqid, state_type, client_id, filehandle, revoked,
                  open_owner, share_access, share_deny)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                s.other.to_vec(),
                s.seqid as i64,
                state_type_to_i64(s.state_type),
                u64_to_i64(s.client_id),
                s.filehandle,
                bool_to_i64(s.revoked),
                s.open.as_ref().map(|o| o.owner.clone()),
                s.open.as_ref().map(|o| o.share_access as i64),
                s.open.as_ref().map(|o| o.share_deny as i64),
            ])?;
        }
        WriteOp::DeleteStateid(o) => {
            conn.prepare_cached("DELETE FROM stateids WHERE other = ?1")?
                .execute(params![o.to_vec()])?;
        }
        WriteOp::PutLock(l) => {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO locks
                 (other, seqid, client_id, owner, filehandle, lock_type, offset, length)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                l.other.to_vec(),
                l.seqid as i64,
                u64_to_i64(l.client_id),
                l.owner,
                l.filehandle,
                l.lock_type as i64,
                u64_to_i64(l.offset),
                u64_to_i64(l.length),
            ])?;
        }
        WriteOp::DeleteLock(o) => {
            conn.prepare_cached("DELETE FROM locks WHERE other = ?1")?
                .execute(params![o.to_vec()])?;
        }
        WriteOp::PutLayout(l) => {
            let segments_json = serde_json::to_string(&l.segments)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            conn.prepare_cached(
                "INSERT OR REPLACE INTO layouts
                 (other, stateid, owner_client_id, owner_session_id, owner_fsid,
                  filehandle, segments, iomode, return_on_close, file_ident)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                super::layout_other(&l.stateid).to_vec(),
                l.stateid.to_vec(),
                u64_to_i64(l.owner_client_id),
                l.owner_session_id.to_vec(),
                u64_to_i64(l.owner_fsid),
                l.filehandle,
                segments_json,
                iomode_to_i64(l.iomode),
                bool_to_i64(l.return_on_close),
                l.file_ident,
            ])?;
        }
        WriteOp::DeleteLayout(s) => {
            conn.prepare_cached("DELETE FROM layouts WHERE other = ?1")?
                .execute(params![super::layout_other(s).to_vec()])?;
        }
        WriteOp::PutPlacement(p) => {
            let device_ids_json = serde_json::to_string(&p.device_ids)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            conn.prepare_cached(
                "INSERT OR REPLACE INTO file_placement
                 (file_key, stripe_size, device_ids, file_id, truncate_pending,
                  truncate_since_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                p.file_key,
                u64_to_i64(p.stripe_size),
                device_ids_json,
                u64_to_i64(p.file_id),
                p.truncate_pending.map(u64_to_i64).unwrap_or(-1),
                p.truncate_since_unix.map(u64_to_i64).unwrap_or(-1),
            ])?;
        }
        WriteOp::DeletePlacement(k) => {
            conn.prepare_cached("DELETE FROM file_placement WHERE file_key = ?1")?
                .execute(params![k])?;
        }
        WriteOp::PutVolumeGeometry(g) => {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO volume_geometry
                   (volume, stripe_size, stripe_width, layout_class)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                g.volume,
                g.stripe_size as i64,
                g.stripe_width as i64,
                g.layout_class
            ])?;
        }
        WriteOp::DeleteVolumeGeometry(v) => {
            conn.prepare_cached("DELETE FROM volume_geometry WHERE volume = ?1")?
                .execute(params![v])?;
        }
        WriteOp::PutDeviceNotify(r) => {
            conn.prepare_cached(
                "INSERT INTO device_notify (volume, client_id, notify_mask, fetched_unix)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (volume, client_id)
                 DO UPDATE SET notify_mask = ?3, fetched_unix = ?4",
            )?
            .execute(params![
                r.volume,
                u64_to_i64(r.client_id),
                r.notify_mask as i64,
                r.fetched_unix
            ])?;
        }
        WriteOp::DeleteDeviceNotify(v, client) => match client {
            Some(c) => {
                conn.prepare_cached(
                    "DELETE FROM device_notify WHERE volume = ?1 AND client_id = ?2",
                )?
                .execute(params![v, u64_to_i64(*c)])?;
            }
            None => {
                conn.prepare_cached("DELETE FROM device_notify WHERE volume = ?1")?
                    .execute(params![v])?;
            }
        },
        WriteOp::PutFhMapping(m) => {
            conn.prepare_cached("INSERT OR REPLACE INTO fh_mappings (file_id, path) VALUES (?1, ?2)")?
                .execute(params![u64_to_i64(m.file_id), m.path])?;
        }
        WriteOp::DeleteFhMapping(id) => {
            conn.prepare_cached("DELETE FROM fh_mappings WHERE file_id = ?1")?
                .execute(params![u64_to_i64(*id)])?;
        }
    }
    Ok(())
}

// ── Type-mapping helpers ──────────────────────────────────────────────

/// Reinterpret a `u64` as `i64` for SQLite storage. The bit pattern
/// is preserved — values above `i64::MAX` come out negative on the
/// SQL side but `i64_to_u64` reverses the trick on read.
fn u64_to_i64(u: u64) -> i64 {
    u as i64
}

fn i64_to_u64(i: i64) -> u64 {
    i as u64
}

fn bool_to_i64(b: bool) -> i64 {
    if b { 1 } else { 0 }
}

fn i64_to_bool(i: i64) -> bool {
    i != 0
}

fn state_type_to_i64(t: StateTypeRecord) -> i64 {
    match t {
        StateTypeRecord::Open => 0,
        StateTypeRecord::Lock => 1,
        StateTypeRecord::Delegation => 2,
    }
}

fn i64_to_state_type(i: i64) -> StateBackendResult<StateTypeRecord> {
    match i {
        0 => Ok(StateTypeRecord::Open),
        1 => Ok(StateTypeRecord::Lock),
        2 => Ok(StateTypeRecord::Delegation),
        other => Err(StateBackendError::Serialization(format!(
            "unknown state_type discriminant: {}",
            other
        ))),
    }
}

fn iomode_to_i64(m: IoModeRecord) -> i64 {
    match m {
        IoModeRecord::Read => 0,
        IoModeRecord::ReadWrite => 1,
        IoModeRecord::Any => 2,
    }
}

fn i64_to_iomode(i: i64) -> StateBackendResult<IoModeRecord> {
    match i {
        0 => Ok(IoModeRecord::Read),
        1 => Ok(IoModeRecord::ReadWrite),
        2 => Ok(IoModeRecord::Any),
        other => Err(StateBackendError::Serialization(format!(
            "unknown iomode discriminant: {}",
            other
        ))),
    }
}

/// `[u8; N]` round-trip via BLOB with a length check on read. A row
/// with a mis-sized blob is a serialization error rather than a
/// silent truncation.
fn blob_to_array<const N: usize>(blob: Vec<u8>, field: &str) -> StateBackendResult<[u8; N]> {
    if blob.len() != N {
        return Err(StateBackendError::Serialization(format!(
            "{}: expected {} bytes, got {}",
            field,
            N,
            blob.len()
        )));
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&blob);
    Ok(out)
}

// ── Trait impl ────────────────────────────────────────────────────────

#[async_trait]
impl StateBackend for SqliteBackend {
    /// Fire-and-forget, ordered: the channel send happens at the call
    /// site, so channel order = call order (the F27 guarantee). Errors
    /// are logged by the writer under `state_persist`.
    fn enqueue_write(&self, op: WriteOp) {
        if self.sender().send(Req::Write(op, None)).is_err() {
            tracing::error!(
                target: "state_persist",
                "enqueue_write dropped: state writer thread gone"
            );
        }
    }

    // ── S3 tier (L2 step 2) ──────────────────────────────────────────
    // Awaited, transactional, and OUTSIDE the ordered write queue on
    // purpose: the tier tables are disjoint from every other table,
    // and A3's contract is durability BEFORE the client's ack — the
    // fire-and-forget lane is exactly what these must not use.

    async fn tier_mark_dirty(
        &self,
        entries: &[super::TierDirtyEntry],
    ) -> StateBackendResult<()> {
        let entries = entries.to_vec();
        self.with_conn_mut(move |conn| {
            let tx = conn.transaction()?;
            for e in &entries {
                tx.execute(
                    "INSERT INTO tier_dirty (dev, ino, path, dirtied_unix, mark_seq)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(dev, ino) DO UPDATE SET
                       path = COALESCE(excluded.path, tier_dirty.path),
                       mark_seq = excluded.mark_seq",
                    params![
                        u64_to_i64(e.dev),
                        u64_to_i64(e.ino),
                        e.path,
                        u64_to_i64(e.dirtied_unix),
                        u64_to_i64(e.mark_seq),
                    ],
                )?;
            }
            tx.commit()
        })
        .await?
        .map_err(|e| StateBackendError::Storage(e.to_string()))
    }

    async fn tier_list_dirty(&self) -> StateBackendResult<Vec<super::TierDirtyEntry>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT dev, ino, path, dirtied_unix, mark_seq FROM tier_dirty")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(super::TierDirtyEntry {
                        dev: i64_to_u64(r.get(0)?),
                        ino: i64_to_u64(r.get(1)?),
                        path: r.get(2)?,
                        dirtied_unix: i64_to_u64(r.get(3)?),
                        mark_seq: i64_to_u64(r.get(4)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn tier_repoint_dirty(
        &self,
        dev: u64,
        ino: u64,
        path: &str,
    ) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(dev), u64_to_i64(ino));
        let p = path.to_string();
        // One UPDATE, so the row is never briefly absent: a crash
        // between a DELETE and an INSERT would drop the durable dirty
        // bit and silently lose the write (A3). The WHERE clause makes
        // it a no-op when there is no row to repair.
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE tier_dirty SET path = ?3 WHERE dev = ?1 AND ino = ?2",
                params![d, i, p],
            )
        })
        .await
        .map(|_| ())
    }

    async fn tier_clear_dirty(&self, dev: u64, ino: u64) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(dev), u64_to_i64(ino));
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM tier_dirty WHERE dev = ?1 AND ino = ?2", params![d, i])
        })
        .await
        .map(|_| ())
    }

    async fn tier_clear_dirty_if_seq(
        &self,
        dev: u64,
        ino: u64,
        mark_seq: u64,
    ) -> StateBackendResult<bool> {
        let (d, i, s) = (u64_to_i64(dev), u64_to_i64(ino), u64_to_i64(mark_seq));
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM tier_dirty
                 WHERE dev = ?1 AND ino = ?2 AND mark_seq = ?3",
                params![d, i, s],
            )
        })
        .await
        .map(|n| n > 0)
    }

    async fn put_flush_intent(
        &self,
        i: &super::FlushIntentRecord,
    ) -> StateBackendResult<()> {
        let i = i.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO tier_flush_intent
                 (flush_uuid, path, from_gen, to_gen, mpu_id, base_etag, created_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    i.flush_uuid,
                    i.path,
                    i.from_gen.map(u64_to_i64).unwrap_or(-1),
                    u64_to_i64(i.to_gen),
                    i.mpu_id,
                    i.base_etag,
                    u64_to_i64(i.created_unix),
                ],
            )
        })
        .await
        .map(|_| ())
    }

    async fn list_flush_intents(
        &self,
    ) -> StateBackendResult<Vec<super::FlushIntentRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT flush_uuid, path, from_gen, to_gen, mpu_id, base_etag,
                        created_unix
                 FROM tier_flush_intent",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let from_gen: i64 = r.get(2)?;
                    Ok(super::FlushIntentRecord {
                        flush_uuid: r.get(0)?,
                        path: r.get(1)?,
                        from_gen: if from_gen < 0 {
                            None
                        } else {
                            Some(i64_to_u64(from_gen))
                        },
                        to_gen: i64_to_u64(r.get(3)?),
                        mpu_id: r.get(4)?,
                        base_etag: r.get(5)?,
                        created_unix: i64_to_u64(r.get(6)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn delete_flush_intent(&self, flush_uuid: &str) -> StateBackendResult<()> {
        let u = flush_uuid.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM tier_flush_intent WHERE flush_uuid = ?1", params![u])
        })
        .await
        .map(|_| ())
    }

    async fn tier_upsert_generation(
        &self,
        row: &super::TierGenerationRow,
    ) -> StateBackendResult<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO tier_generation
                 (dev, ino, key, generation, etag, crc64_b64, size, copy_allowed, updated_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    u64_to_i64(r.dev),
                    u64_to_i64(r.ino),
                    r.key,
                    u64_to_i64(r.generation),
                    r.etag,
                    r.crc64_b64,
                    u64_to_i64(r.size),
                    r.copy_allowed,
                    u64_to_i64(r.updated_unix),
                ],
            )
        })
        .await
        .map(|_| ())
    }

    async fn tier_list_generations(
        &self,
    ) -> StateBackendResult<Vec<super::TierGenerationRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT dev, ino, key, generation, etag, crc64_b64, size, copy_allowed,
                        updated_unix
                 FROM tier_generation",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(super::TierGenerationRow {
                        dev: i64_to_u64(r.get(0)?),
                        ino: i64_to_u64(r.get(1)?),
                        key: r.get(2)?,
                        generation: i64_to_u64(r.get(3)?),
                        etag: r.get(4)?,
                        crc64_b64: r.get(5)?,
                        size: i64_to_u64(r.get(6)?),
                        copy_allowed: r.get(7)?,
                        updated_unix: i64_to_u64(r.get(8)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn tier_delete_generation(&self, dev: u64, ino: u64) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(dev), u64_to_i64(ino));
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM tier_generation WHERE dev = ?1 AND ino = ?2",
                params![d, i],
            )
        })
        .await
        .map(|_| ())
    }

    async fn tier_put_tombstone(&self, t: &super::TierTombstone) -> StateBackendResult<()> {
        let t = t.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO tier_tombstone (key, etag, created_unix)
                 VALUES (?1, ?2, ?3)",
                params![t.key, t.etag, u64_to_i64(t.created_unix)],
            )
        })
        .await
        .map(|_| ())
    }

    async fn tier_list_tombstones(&self) -> StateBackendResult<Vec<super::TierTombstone>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT key, etag, created_unix FROM tier_tombstone")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(super::TierTombstone {
                        key: r.get(0)?,
                        etag: r.get(1)?,
                        created_unix: i64_to_u64(r.get(2)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn tier_delete_tombstone(&self, key: &str) -> StateBackendResult<()> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM tier_tombstone WHERE key = ?1", params![k])
        })
        .await
        .map(|_| ())
    }

    async fn tier_apply_rename(
        &self,
        moved: Option<(u64, u64)>,
        new_path: &str,
        mark_seq: u64,
        covered: Option<(u64, u64)>,
        now_unix: u64,
    ) -> StateBackendResult<()> {
        let new_path = new_path.to_string();
        self.with_conn_mut(move |conn| {
            let tx = conn.transaction()?;
            if let Some((cd, ci)) = covered {
                let (cd, ci) = (u64_to_i64(cd), u64_to_i64(ci));
                let gen_row: Option<(String, String)> = tx
                    .query_row(
                        "SELECT key, etag FROM tier_generation WHERE dev = ?1 AND ino = ?2",
                        params![cd, ci],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((key, etag)) = gen_row {
                    tx.execute(
                        "INSERT OR REPLACE INTO tier_tombstone (key, etag, created_unix)
                         VALUES (?1, ?2, ?3)",
                        params![key, etag, u64_to_i64(now_unix)],
                    )?;
                    tx.execute(
                        "DELETE FROM tier_generation WHERE dev = ?1 AND ino = ?2",
                        params![cd, ci],
                    )?;
                }
                tx.execute(
                    "DELETE FROM tier_dirty WHERE dev = ?1 AND ino = ?2",
                    params![cd, ci],
                )?;
                // A covered EVICTED file: its marker dies with the
                // inode (the tombstone above already owns the object).
                tx.execute(
                    "DELETE FROM tier_evicted WHERE dev = ?1 AND ino = ?2",
                    params![cd, ci],
                )?;
            }
            if let Some((md, mi)) = moved {
                // The moved file's bit: path OVERWRITES (a rename's
                // whole point), unlike tier_mark_dirty's COALESCE.
                tx.execute(
                    "INSERT INTO tier_dirty (dev, ino, path, dirtied_unix, mark_seq)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(dev, ino) DO UPDATE SET
                       path = excluded.path,
                       mark_seq = excluded.mark_seq",
                    params![
                        u64_to_i64(md),
                        u64_to_i64(mi),
                        new_path,
                        u64_to_i64(now_unix),
                        u64_to_i64(mark_seq),
                    ],
                )?;
                // A moved EVICTED file keeps its identity-keyed marker;
                // only the reconciler's path handle needs the new name.
                tx.execute(
                    "UPDATE tier_evicted SET path = ?3 WHERE dev = ?1 AND ino = ?2",
                    params![u64_to_i64(md), u64_to_i64(mi), new_path],
                )?;
            }
            tx.commit()
        })
        .await?
        .map_err(|e| StateBackendError::Storage(e.to_string()))
    }

    async fn tier_apply_remove(
        &self,
        ident: (u64, u64),
        now_unix: u64,
    ) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(ident.0), u64_to_i64(ident.1));
        self.with_conn_mut(move |conn| {
            let tx = conn.transaction()?;
            let gen_row: Option<(String, String)> = tx
                .query_row(
                    "SELECT key, etag FROM tier_generation WHERE dev = ?1 AND ino = ?2",
                    params![d, i],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((key, etag)) = gen_row {
                tx.execute(
                    "INSERT OR REPLACE INTO tier_tombstone (key, etag, created_unix)
                     VALUES (?1, ?2, ?3)",
                    params![key, etag, u64_to_i64(now_unix)],
                )?;
                tx.execute(
                    "DELETE FROM tier_generation WHERE dev = ?1 AND ino = ?2",
                    params![d, i],
                )?;
            }
            tx.execute("DELETE FROM tier_dirty WHERE dev = ?1 AND ino = ?2", params![d, i])?;
            tx.execute("DELETE FROM tier_evicted WHERE dev = ?1 AND ino = ?2", params![d, i])?;
            tx.commit()
        })
        .await?
        .map_err(|e| StateBackendError::Storage(e.to_string()))
    }

    async fn tier_put_evicted(&self, row: &super::TierEvictedRow) -> StateBackendResult<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO tier_evicted
                 (dev, ino, key, generation, etag, crc64_b64, size, path, evicted_unix,
                  hydrating_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    u64_to_i64(r.dev),
                    u64_to_i64(r.ino),
                    r.key,
                    u64_to_i64(r.generation),
                    r.etag,
                    r.crc64_b64,
                    u64_to_i64(r.size),
                    r.path,
                    u64_to_i64(r.evicted_unix),
                    r.hydrating_unix.map(u64_to_i64),
                ],
            )
        })
        .await
        .map(|_| ())
    }

    /// One Immediate transaction for the whole chunk.
    ///
    /// The per-row writes are barriers on the writer thread, so a
    /// 200k-object sweep would pay 400k round trips that cannot
    /// coalesce — while competing with live clients for that same
    /// writer, since the sweep runs behind the listener. This is one
    /// barrier and one fsync for the chunk.
    ///
    /// Immediate, not Deferred: the write lock is taken up front, so
    /// the transaction cannot fail partway with SQLITE_BUSY after
    /// having done half its work.
    async fn tier_ingest_batch(
        &self,
        rows: &[(super::TierEvictedRow, super::TierGenerationRow)],
    ) -> StateBackendResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let owned: Vec<(super::TierEvictedRow, super::TierGenerationRow)> = rows.to_vec();
        let res = self
            .with_conn_mut(move |conn| -> rusqlite::Result<()> {
                let tx = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                {
                    let mut ev = tx.prepare_cached(
                        "INSERT OR REPLACE INTO tier_evicted
                         (dev, ino, key, generation, etag, crc64_b64, size, path,
                          evicted_unix, hydrating_unix)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    )?;
                    let mut gen = tx.prepare_cached(
                        "INSERT OR REPLACE INTO tier_generation
                         (dev, ino, key, generation, etag, crc64_b64, size, copy_allowed,
                          updated_unix)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )?;
                    for (e, g) in &owned {
                        ev.execute(params![
                            u64_to_i64(e.dev),
                            u64_to_i64(e.ino),
                            e.key,
                            u64_to_i64(e.generation),
                            e.etag,
                            e.crc64_b64,
                            u64_to_i64(e.size),
                            e.path,
                            u64_to_i64(e.evicted_unix),
                            e.hydrating_unix.map(u64_to_i64),
                        ])?;
                        gen.execute(params![
                            u64_to_i64(g.dev),
                            u64_to_i64(g.ino),
                            g.key,
                            u64_to_i64(g.generation),
                            g.etag,
                            g.crc64_b64,
                            u64_to_i64(g.size),
                            g.copy_allowed,
                            u64_to_i64(g.updated_unix),
                        ])?;
                    }
                }
                tx.commit()
            })
            .await?;
        res.map_err(|e| StateBackendError::Storage(format!("sqlite: {}", e)))
    }

    async fn tier_list_evicted(&self) -> StateBackendResult<Vec<super::TierEvictedRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT dev, ino, key, generation, etag, crc64_b64, size, path, evicted_unix,
                        hydrating_unix
                 FROM tier_evicted",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(super::TierEvictedRow {
                        dev: i64_to_u64(r.get(0)?),
                        ino: i64_to_u64(r.get(1)?),
                        key: r.get(2)?,
                        generation: i64_to_u64(r.get(3)?),
                        etag: r.get(4)?,
                        crc64_b64: r.get(5)?,
                        size: i64_to_u64(r.get(6)?),
                        path: r.get(7)?,
                        evicted_unix: i64_to_u64(r.get(8)?),
                        hydrating_unix: r.get::<_, Option<i64>>(9)?.map(i64_to_u64),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn tier_set_hydrating(
        &self,
        dev: u64,
        ino: u64,
        hydrating_unix: Option<u64>,
    ) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(dev), u64_to_i64(ino));
        let h = hydrating_unix.map(u64_to_i64);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE tier_evicted SET hydrating_unix = ?3 WHERE dev = ?1 AND ino = ?2",
                params![d, i, h],
            )
        })
        .await
        .map(|_| ())
    }

    async fn tier_delete_evicted(&self, dev: u64, ino: u64) -> StateBackendResult<()> {
        let (d, i) = (u64_to_i64(dev), u64_to_i64(ino));
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM tier_evicted WHERE dev = ?1 AND ino = ?2",
                params![d, i],
            )
        })
        .await
        .map(|_| ())
    }

    async fn put_client(&self, c: &ClientRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutClient(c.clone())).await
    }

    async fn get_client(&self, client_id: u64) -> StateBackendResult<Option<ClientRecord>> {
        let id = u64_to_i64(client_id);
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT client_id, owner, verifier, server_owner, server_scope,
                            sequence_id, flags, principal, confirmed,
                            last_cs_sequence, cs_cached_res, initial_cs_sequence,
                            reclaim_complete, mach_cred
                     FROM clients WHERE client_id = ?1",
                    params![id],
                    decode_client_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_clients(&self) -> StateBackendResult<Vec<ClientRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT client_id, owner, verifier, server_owner, server_scope,
                            sequence_id, flags, principal, confirmed,
                            last_cs_sequence, cs_cached_res, initial_cs_sequence,
                            reclaim_complete, mach_cred
                     FROM clients",
                )?;
                let rows: rusqlite::Result<Vec<_>> = stmt
                    .query_map([], decode_client_row)?
                    .collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_client(&self, client_id: u64) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteClient(client_id)).await
    }

    async fn put_session(&self, s: &SessionRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutSession(s.clone())).await
    }

    async fn get_session(
        &self,
        session_id: &[u8; 16],
    ) -> StateBackendResult<Option<SessionRecord>> {
        let key = session_id.to_vec();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT session_id, client_id, sequence, flags,
                            fore_chan_maxrequestsize, fore_chan_maxresponsesize,
                            fore_chan_maxresponsesize_cached, fore_chan_maxops,
                            fore_chan_maxrequests, cb_program
                     FROM sessions WHERE session_id = ?1",
                    params![key],
                    decode_session_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_sessions(&self) -> StateBackendResult<Vec<SessionRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT session_id, client_id, sequence, flags,
                            fore_chan_maxrequestsize, fore_chan_maxresponsesize,
                            fore_chan_maxresponsesize_cached, fore_chan_maxops,
                            fore_chan_maxrequests, cb_program
                     FROM sessions",
                )?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_session_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_session(&self, session_id: &[u8; 16]) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteSession(*session_id)).await
    }

    async fn put_stateid(&self, s: &StateIdRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutStateid(s.clone())).await
    }

    async fn get_stateid(&self, other: &[u8; 12]) -> StateBackendResult<Option<StateIdRecord>> {
        let key = other.to_vec();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT other, seqid, state_type, client_id, filehandle, revoked,
                            open_owner, share_access, share_deny
                     FROM stateids WHERE other = ?1",
                    params![key],
                    decode_stateid_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_stateids(&self) -> StateBackendResult<Vec<StateIdRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT other, seqid, state_type, client_id, filehandle, revoked,
                            open_owner, share_access, share_deny
                     FROM stateids",
                )?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_stateid_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_stateid(&self, other: &[u8; 12]) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteStateid(*other)).await
    }

    async fn put_lock(&self, l: &LockRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutLock(l.clone())).await
    }

    async fn get_lock(&self, other: &[u8; 12]) -> StateBackendResult<Option<LockRecord>> {
        let key = other.to_vec();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT other, seqid, client_id, owner, filehandle, lock_type, offset, length
                     FROM locks WHERE other = ?1",
                    params![key],
                    decode_lock_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_locks(&self) -> StateBackendResult<Vec<LockRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT other, seqid, client_id, owner, filehandle, lock_type, offset, length
                     FROM locks",
                )?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_lock_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_lock(&self, other: &[u8; 12]) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteLock(*other)).await
    }

    async fn put_layout(&self, l: &LayoutRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutLayout(l.clone())).await
    }

    async fn get_layout(&self, stateid: &[u8; 16]) -> StateBackendResult<Option<LayoutRecord>> {
        let key = super::layout_other(stateid).to_vec();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT stateid, owner_client_id, owner_session_id, owner_fsid,
                            filehandle, segments, iomode, return_on_close, file_ident
                     FROM layouts WHERE other = ?1",
                    params![key],
                    decode_layout_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_layouts(&self) -> StateBackendResult<Vec<LayoutRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT stateid, owner_client_id, owner_session_id, owner_fsid,
                            filehandle, segments, iomode, return_on_close, file_ident
                     FROM layouts",
                )?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_layout_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_layout(&self, stateid: &[u8; 16]) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteLayout(*stateid)).await
    }

    async fn put_fh_mapping(&self, m: &FhMappingRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutFhMapping(m.clone())).await
    }

    async fn list_fh_mappings(&self) -> StateBackendResult<Vec<FhMappingRecord>> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare("SELECT file_id, path FROM fh_mappings")?;
            let rows = stmt.query_map([], |row| {
                Ok(FhMappingRecord {
                    file_id: i64_to_u64(row.get::<_, i64>(0)?),
                    path: row.get(1)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn delete_fh_mapping(&self, file_id: u64) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteFhMapping(file_id)).await
    }

    async fn put_placement(&self, p: &PlacementRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutPlacement(p.clone())).await
    }

    async fn get_placement(&self, file_key: &str) -> StateBackendResult<Option<PlacementRecord>> {
        let key = file_key.to_string();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT file_key, stripe_size, device_ids, file_id, truncate_pending,
                            truncate_since_unix
                     FROM file_placement WHERE file_key = ?1",
                    params![key],
                    decode_placement_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_placements(&self) -> StateBackendResult<Vec<PlacementRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT file_key, stripe_size, device_ids, file_id, truncate_pending,
                            truncate_since_unix FROM file_placement",
                )?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_placement_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn put_volume_geometry(&self, g: &VolumeGeometryRecord) -> StateBackendResult<()> {
        self.write(WriteOp::PutVolumeGeometry(g.clone())).await
    }

    async fn get_volume_geometry(
        &self,
        volume: &str,
    ) -> StateBackendResult<Option<VolumeGeometryRecord>> {
        let key = volume.to_string();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT volume, stripe_size, stripe_width, layout_class
                     FROM volume_geometry WHERE volume = ?1",
                    params![key],
                    decode_volume_geometry_row,
                )
                .optional()
            })
            .await?;
        row.transpose()
    }

    async fn list_volume_geometry(&self) -> StateBackendResult<Vec<VolumeGeometryRecord>> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt =
                    conn.prepare("SELECT volume, stripe_size, stripe_width, layout_class FROM volume_geometry")?;
                let rows: rusqlite::Result<Vec<_>> =
                    stmt.query_map([], decode_volume_geometry_row)?.collect();
                rows
            })
            .await?;
        rows.into_iter().collect()
    }

    async fn delete_volume_geometry(&self, volume: &str) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteVolumeGeometry(volume.to_string())).await
    }

    async fn device_notify_put(
        &self,
        rec: &crate::state_backend::DeviceNotifyRecord,
    ) -> StateBackendResult<()> {
        self.write(WriteOp::PutDeviceNotify(rec.clone())).await
    }

    async fn device_notify_list(&self, volume: &str) -> StateBackendResult<Vec<(u64, u32)>> {
        let v = volume.to_string();
        let rows: Vec<(i64, i64)> = self
            .with_conn(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT client_id, notify_mask FROM device_notify WHERE volume = ?1
                     ORDER BY client_id",
                )?;
                let out = stmt
                    .query_map(params![v], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(out)
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|(c, m)| (i64_to_u64(c), m as u32))
            .collect())
    }

    async fn device_notify_forget(
        &self,
        volume: &str,
        client_id: Option<u64>,
    ) -> StateBackendResult<()> {
        self.write(WriteOp::DeleteDeviceNotify(volume.to_string(), client_id))
            .await
    }

    async fn delete_placement(&self, file_key: &str) -> StateBackendResult<()> {
        self.write(WriteOp::DeletePlacement(file_key.to_string())).await
    }

    async fn increment_instance_counter(&self) -> StateBackendResult<u64> {
        // SQLite 3.35+ RETURNING gives us read-and-increment in a
        // single statement, so we don't need a BEGIN/COMMIT pair.
        // Two concurrent callers serialize on the connection mutex
        // so the values they observe are still distinct.
        let v: i64 = self
            .with_conn(|conn| {
                conn.query_row(
                    "UPDATE instance_counter SET value = value + 1 WHERE id = 1 RETURNING value",
                    [],
                    |r| r.get(0),
                )
            })
            .await?;
        Ok(i64_to_u64(v))
    }

    async fn get_instance_counter(&self) -> StateBackendResult<u64> {
        let v: i64 = self
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value FROM instance_counter WHERE id = 1",
                    [],
                    |r| r.get(0),
                )
            })
            .await?;
        Ok(i64_to_u64(v))
    }

    async fn get_or_init_server_id(&self) -> StateBackendResult<u64> {
        // INSERT-OR-IGNORE-then-SELECT pattern: if the singleton row
        // doesn't exist (first ever call), atomically inject one
        // with a random non-zero u64; otherwise the IGNORE branch
        // fires and the existing row's value is read on the SELECT.
        // Both happen on the same connection mutex so concurrent
        // first-callers serialise and observe the same value.
        let candidate = i64::from_ne_bytes((rand::random::<u64>() | 1).to_ne_bytes());
        let v: i64 = self
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO server_identity (id, server_id) VALUES (1, ?1)",
                    params![candidate],
                )?;
                conn.query_row(
                    "SELECT server_id FROM server_identity WHERE id = 1",
                    [],
                    |r| r.get(0),
                )
            })
            .await?;
        Ok(i64_to_u64(v))
    }

    // ── Extent allocator (state_backend::extent_alloc owns the
    // transaction semantics; these are barrier-ordered pass-throughs).
    // The inner Result is the allocator's verdict, untouched.

    async fn extent_register_volume(
        &self,
        volume: &str,
        size_ceiling: u64,
    ) -> StateBackendResult<Result<(), crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::register_volume(conn, &v, size_ceiling)
        })
        .await
    }

    async fn extent_expand_volume(
        &self,
        volume: &str,
        new_ceiling: u64,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::expand_volume(conn, &v, new_ceiling)
        })
        .await
    }

    async fn extent_volume_headroom(
        &self,
        volume: &str,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::volume_headroom(conn, &v)
        })
        .await
    }

    async fn extent_committed_end(
        &self,
        volume: &str,
        file_id: u64,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::committed_end(conn, &v, file_id)
        })
        .await
    }

    async fn extent_grant(
        &self,
        volume: &str,
        file_id: u64,
        client_id: u64,
        logical_offset: u64,
        length: u64,
        fresh_only: bool,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::GrantedExtent>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::grant(
                conn,
                &v,
                file_id,
                client_id,
                logical_offset,
                length,
                fresh_only,
            )
        })
        .await
    }

    async fn extent_commit(
        &self,
        volume: &str,
        file_id: u64,
        client_id: u64,
        logical_offset: u64,
        length: u64,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::commit_extents(
                conn,
                &v,
                file_id,
                client_id,
                logical_offset,
                length,
            )
        })
        .await
    }

    async fn extent_layout_return(
        &self,
        volume: &str,
        file_id: u64,
        client_id: u64,
        logical_offset: u64,
        length: u64,
    ) -> StateBackendResult<Result<usize, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::layout_return(
                conn,
                &v,
                file_id,
                client_id,
                logical_offset,
                length,
            )
        })
        .await
    }

    async fn extent_reclaim_snapshot(
        &self,
        volume: &str,
        file_id: u64,
        logical_offset: u64,
        length: u64,
    ) -> StateBackendResult<Result<Vec<u64>, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::reclaim_snapshot(
                conn,
                &v,
                file_id,
                logical_offset,
                length,
            )
        })
        .await
    }

    async fn extent_fence_client(
        &self,
        volume: &str,
        client_id: u64,
    ) -> StateBackendResult<Result<usize, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::fence_client(conn, &v, client_id)
        })
        .await
    }

    async fn extent_reclaim_complete(
        &self,
        volume: &str,
        file_id: u64,
        logical_offset: u64,
        length: u64,
        now_unix: i64,
    ) -> StateBackendResult<
        Result<
            crate::state_backend::extent_alloc::FreeOutcome,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::reclaim_complete(
                conn,
                &v,
                file_id,
                logical_offset,
                length,
                now_unix,
            )
        })
        .await
    }

    async fn extent_drop_volume(
        &self,
        volume: &str,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::drop_volume(conn, &v)
        })
        .await
    }

    async fn extent_grant_read(
        &self,
        volume: &str,
        file_id: u64,
        client_id: u64,
        logical_offset: u64,
        length: u64,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::GrantedExtent>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::grant_read(
                conn,
                &v,
                file_id,
                client_id,
                logical_offset,
                length,
            )
        })
        .await
    }

    async fn block_host_admit(
        &self,
        volume: &str,
        client_id: u64,
        host_nqn: &str,
        now_unix: i64,
    ) -> StateBackendResult<Result<Vec<String>, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        let h = host_nqn.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::host_admit(conn, &v, client_id, &h, now_unix)
        })
        .await
    }

    async fn block_host_evict(
        &self,
        volume: &str,
        client_id: u64,
    ) -> StateBackendResult<
        Result<(Vec<String>, Vec<String>), crate::state_backend::extent_alloc::ExtentAllocError>,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::host_evict(conn, &v, client_id)
        })
        .await
    }

    async fn block_hosts(
        &self,
        volume: &str,
    ) -> StateBackendResult<Result<Vec<String>, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::hosts_for_volume(conn, &v)
        })
        .await
    }

    async fn block_node_attach(
        &self,
        volume: &str,
        host_nqn: &str,
        node_name: &str,
        now_unix: i64,
    ) -> StateBackendResult<Result<Vec<String>, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        let h = host_nqn.to_string();
        let n = node_name.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::node_attach(conn, &v, &h, &n, now_unix)
        })
        .await
    }

    async fn block_node_detach(
        &self,
        volume: &str,
        host_nqn: &str,
    ) -> StateBackendResult<
        Result<(bool, Vec<String>), crate::state_backend::extent_alloc::ExtentAllocError>,
    > {
        let v = volume.to_string();
        let h = host_nqn.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::node_detach(conn, &v, &h)
        })
        .await
    }

    async fn block_initiators(
        &self,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::BlockInitiatorRow>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::list_initiators(conn))
            .await
    }

    async fn block_fence_record(
        &self,
        volume: &str,
        client_id: u64,
        now_unix: i64,
    ) -> StateBackendResult<Result<String, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::fence_record(conn, &v, client_id, now_unix)
        })
        .await
    }

    async fn block_is_fenced(
        &self,
        volume: &str,
        client_id: u64,
    ) -> StateBackendResult<Result<bool, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::is_fenced(conn, &v, client_id)
        })
        .await
    }

    async fn block_fenced_all(
        &self,
    ) -> StateBackendResult<
        Result<Vec<(String, u64)>, crate::state_backend::extent_alloc::ExtentAllocError>,
    > {
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::fenced_all(conn))
            .await
    }

    async fn block_fence_delivered(
        &self,
        volume: &str,
        client_id: u64,
        now_unix: i64,
    ) -> StateBackendResult<Result<bool, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::mark_fence_delivered(conn, &v, client_id, now_unix)
        })
        .await
    }

    async fn block_sweep_quarantine(
        &self,
        volume: &str,
    ) -> StateBackendResult<
        Result<(u64, u64), crate::state_backend::extent_alloc::ExtentAllocError>,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::sweep_quarantine_delivered(conn, &v)
        })
        .await
    }

    async fn block_grant_clients(
        &self,
    ) -> StateBackendResult<
        Result<Vec<(String, u64)>, crate::state_backend::extent_alloc::ExtentAllocError>,
    > {
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::grant_clients(conn))
            .await
    }

    async fn block_revoke_client(
        &self,
        volume: &str,
        client_id: u64,
    ) -> StateBackendResult<Result<u64, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::revoke_client(conn, &v, client_id)
        })
        .await
    }

    async fn block_unfence(
        &self,
        volume: &str,
        client_id: u64,
    ) -> StateBackendResult<Result<bool, crate::state_backend::extent_alloc::ExtentAllocError>>
    {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::unfence_record(conn, &v, client_id)
        })
        .await
    }

    async fn block_target_register(
        &self,
        target_id: &str,
        traddr: &str,
        trsvcid: u16,
        now_unix: i64,
    ) -> StateBackendResult<Result<(), crate::state_backend::extent_alloc::ExtentAllocError>> {
        let t = target_id.to_string();
        let a = traddr.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::target_register(conn, &t, &a, trsvcid, now_unix)
        })
        .await
    }

    async fn block_target_list(
        &self,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::BlockTargetRow>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        self.with_conn_mut(|conn: &mut rusqlite::Connection| {
            crate::state_backend::extent_alloc::target_list(conn)
        })
        .await
    }

    async fn block_seat_volume(
        &self,
        volume: &str,
        composer: &str,
        now_unix: i64,
        lease_expires_unix: i64,
    ) -> StateBackendResult<
        Result<
            crate::state_backend::extent_alloc::BlockSeat,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        let c = composer.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::seat_volume(
                conn,
                &v,
                &c,
                now_unix,
                lease_expires_unix,
            )
        })
        .await
    }

    async fn block_lease_grant(
        &self,
        volume: &str,
        epoch: i64,
        holder: &str,
        expires_unix: i64,
    ) -> StateBackendResult<
        Result<
            crate::state_backend::extent_alloc::BlockLease,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        let h = holder.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::lease_grant(conn, &v, epoch, &h, expires_unix)
        })
        .await
    }

    async fn block_lease_renew(
        &self,
        volume: &str,
        holder: &str,
        expires_unix: i64,
    ) -> StateBackendResult<
        Result<
            crate::state_backend::extent_alloc::BlockLease,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        let h = holder.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::lease_renew(conn, &v, &h, expires_unix)
        })
        .await
    }

    async fn block_lease(
        &self,
        volume: &str,
    ) -> StateBackendResult<
        Result<
            Option<crate::state_backend::extent_alloc::BlockLease>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::lease_get(conn, &v))
            .await
    }

    async fn block_leases_held(
        &self,
        holder: &str,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::BlockLease>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let h = holder.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::leases_held_by(conn, &h)
        })
        .await
    }

    async fn block_lease_drop(
        &self,
        volume: &str,
    ) -> StateBackendResult<Result<bool, crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::lease_drop(conn, &v))
            .await
    }

    async fn block_volume_seat(
        &self,
        volume: &str,
    ) -> StateBackendResult<
        Result<
            Option<crate::state_backend::extent_alloc::BlockSeat>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| crate::state_backend::extent_alloc::volume_seat(conn, &v))
            .await
    }

    async fn block_resolve_target(
        &self,
        volume: &str,
    ) -> StateBackendResult<
        Result<
            (
                crate::state_backend::extent_alloc::BlockSeat,
                crate::state_backend::extent_alloc::BlockTargetRow,
            ),
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::resolve_volume_target(conn, &v)
        })
        .await
    }

    async fn block_seat_list(
        &self,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::BlockSeat>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        self.with_conn_mut(|conn: &mut rusqlite::Connection| {
            crate::state_backend::extent_alloc::seat_list(conn)
        })
        .await
    }

    async fn block_promote(
        &self,
        volume: &str,
        expected_epoch: i64,
        expected_composer: &str,
        candidate: &str,
        now_unix: i64,
    ) -> StateBackendResult<
        Result<
            crate::state_backend::extent_alloc::BlockSeat,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        let e = expected_composer.to_string();
        let c = candidate.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::promote_volume(
                conn,
                &v,
                expected_epoch,
                &e,
                &c,
                now_unix,
            )
        })
        .await
    }

    async fn block_legs(
        &self,
        volume: &str,
    ) -> StateBackendResult<
        Result<
            Vec<crate::state_backend::extent_alloc::BlockLeg>,
            crate::state_backend::extent_alloc::ExtentAllocError,
        >,
    > {
        let v = volume.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::legs_for_volume(conn, &v)
        })
        .await
    }

    async fn block_leg_mark(
        &self,
        volume: &str,
        target_id: &str,
        sync_state: &str,
        now_unix: i64,
    ) -> StateBackendResult<Result<(), crate::state_backend::extent_alloc::ExtentAllocError>> {
        let v = volume.to_string();
        let t = target_id.to_string();
        let s = sync_state.to_string();
        self.with_conn_mut(move |conn| {
            crate::state_backend::extent_alloc::leg_mark(conn, &v, &t, &s, now_unix)
        })
        .await
    }
}

// ── Row decoders ──────────────────────────────────────────────────────
//
// Pulled out as free functions so they're reusable between `query_row`
// (single) and `query_map` (list). Each maps a rusqlite Row to either
// a record or a `Result<Record, StateBackendError>` depending on
// whether downstream serialization can fail.

fn decode_client_row(r: &rusqlite::Row) -> rusqlite::Result<StateBackendResult<ClientRecord>> {
    let client_id: i64 = r.get(0)?;
    let owner: Vec<u8> = r.get(1)?;
    let verifier: i64 = r.get(2)?;
    let server_owner: String = r.get(3)?;
    let server_scope: Vec<u8> = r.get(4)?;
    let sequence_id: i64 = r.get(5)?;
    let flags: i64 = r.get(6)?;
    let principal: Vec<u8> = r.get(7)?;
    let confirmed: i64 = r.get(8)?;
    let last_cs_sequence: Option<i64> = r.get(9)?;
    let cs_json: Option<String> = r.get(10)?;
    let initial_cs_sequence: i64 = r.get(11)?;
    let reclaim_complete: i64 = r.get(12)?;
    let mach_cred: i64 = r.get(13)?;

    Ok((|| -> StateBackendResult<ClientRecord> {
        let cs_cached_res = match cs_json {
            Some(j) => Some(serde_json::from_str::<CachedCreateSessionResRecord>(&j).map_err(
                |e| StateBackendError::Serialization(format!("cs_cached_res: {}", e)),
            )?),
            None => None,
        };
        Ok(ClientRecord {
            client_id: i64_to_u64(client_id),
            owner,
            verifier: i64_to_u64(verifier),
            server_owner,
            server_scope,
            sequence_id: sequence_id as u32,
            flags: flags as u32,
            principal,
            confirmed: i64_to_bool(confirmed),
            last_cs_sequence: last_cs_sequence.map(|v| v as u32),
            cs_cached_res,
            initial_cs_sequence: initial_cs_sequence as u32,
            reclaim_complete: i64_to_bool(reclaim_complete),
            mach_cred: i64_to_bool(mach_cred),
        })
    })())
}

fn decode_session_row(r: &rusqlite::Row) -> rusqlite::Result<StateBackendResult<SessionRecord>> {
    let session_id: Vec<u8> = r.get(0)?;
    let client_id: i64 = r.get(1)?;
    let sequence: i64 = r.get(2)?;
    let flags: i64 = r.get(3)?;
    let fmrs: i64 = r.get(4)?;
    let fmrespsize: i64 = r.get(5)?;
    let fmrespcached: i64 = r.get(6)?;
    let fmops: i64 = r.get(7)?;
    let fmreqs: i64 = r.get(8)?;
    let cb_program: i64 = r.get(9)?;

    Ok((|| -> StateBackendResult<SessionRecord> {
        Ok(SessionRecord {
            session_id: blob_to_array::<16>(session_id, "session_id")?,
            client_id: i64_to_u64(client_id),
            sequence: sequence as u32,
            flags: flags as u32,
            fore_chan_maxrequestsize: fmrs as u32,
            fore_chan_maxresponsesize: fmrespsize as u32,
            fore_chan_maxresponsesize_cached: fmrespcached as u32,
            fore_chan_maxops: fmops as u32,
            fore_chan_maxrequests: fmreqs as u32,
            cb_program: cb_program as u32,
        })
    })())
}

fn decode_stateid_row(r: &rusqlite::Row) -> rusqlite::Result<StateBackendResult<StateIdRecord>> {
    let other: Vec<u8> = r.get(0)?;
    let seqid: i64 = r.get(1)?;
    let state_type: i64 = r.get(2)?;
    let client_id: i64 = r.get(3)?;
    let filehandle: Option<Vec<u8>> = r.get(4)?;
    let revoked: i64 = r.get(5)?;
    let open_owner: Option<Vec<u8>> = r.get(6)?;
    let share_access: Option<i64> = r.get(7)?;
    let share_deny: Option<i64> = r.get(8)?;

    Ok((|| -> StateBackendResult<StateIdRecord> {
        Ok(StateIdRecord {
            other: blob_to_array::<12>(other, "stateid.other")?,
            seqid: seqid as u32,
            state_type: i64_to_state_type(state_type)?,
            client_id: i64_to_u64(client_id),
            filehandle,
            revoked: i64_to_bool(revoked),
            open: open_owner.map(|owner| OpenOwnerRecord {
                owner,
                share_access: share_access.unwrap_or(0) as u32,
                share_deny: share_deny.unwrap_or(0) as u32,
            }),
        })
    })())
}

fn decode_lock_row(r: &rusqlite::Row) -> rusqlite::Result<StateBackendResult<LockRecord>> {
    let other: Vec<u8> = r.get(0)?;
    let seqid: i64 = r.get(1)?;
    let client_id: i64 = r.get(2)?;
    let owner: Vec<u8> = r.get(3)?;
    let filehandle: Vec<u8> = r.get(4)?;
    let lock_type: i64 = r.get(5)?;
    let offset: i64 = r.get(6)?;
    let length: i64 = r.get(7)?;

    Ok((|| -> StateBackendResult<LockRecord> {
        Ok(LockRecord {
            other: blob_to_array::<12>(other, "lock.other")?,
            seqid: seqid as u32,
            client_id: i64_to_u64(client_id),
            owner,
            filehandle,
            lock_type: lock_type as u32,
            offset: i64_to_u64(offset),
            length: i64_to_u64(length),
        })
    })())
}

fn decode_layout_row(r: &rusqlite::Row) -> rusqlite::Result<StateBackendResult<LayoutRecord>> {
    let stateid: Vec<u8> = r.get(0)?;
    let owner_client_id: i64 = r.get(1)?;
    let owner_session_id: Vec<u8> = r.get(2)?;
    let owner_fsid: i64 = r.get(3)?;
    let filehandle: Vec<u8> = r.get(4)?;
    let segments_json: String = r.get(5)?;
    let iomode: i64 = r.get(6)?;
    let return_on_close: i64 = r.get(7)?;
    let file_ident: String = r.get(8)?;

    Ok((|| -> StateBackendResult<LayoutRecord> {
        let segments: Vec<LayoutSegmentRecord> = serde_json::from_str(&segments_json)
            .map_err(|e| StateBackendError::Serialization(format!("segments: {}", e)))?;
        Ok(LayoutRecord {
            stateid: blob_to_array::<16>(stateid, "layout.stateid")?,
            owner_client_id: i64_to_u64(owner_client_id),
            owner_session_id: blob_to_array::<16>(owner_session_id, "owner_session_id")?,
            owner_fsid: i64_to_u64(owner_fsid),
            filehandle,
            segments,
            iomode: i64_to_iomode(iomode)?,
            return_on_close: i64_to_bool(return_on_close),
            file_ident,
        })
    })())
}

fn decode_volume_geometry_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<StateBackendResult<VolumeGeometryRecord>> {
    Ok(Ok(VolumeGeometryRecord {
        volume: row.get(0)?,
        stripe_size: row.get::<_, i64>(1)? as u64,
        stripe_width: row.get::<_, i64>(2)? as u32,
        layout_class: row.get(3)?,
    }))
}

fn decode_placement_row(
    r: &rusqlite::Row,
) -> rusqlite::Result<StateBackendResult<PlacementRecord>> {
    let file_key: String = r.get(0)?;
    let stripe_size: i64 = r.get(1)?;
    let device_ids_json: String = r.get(2)?;
    let file_id: i64 = r.get(3)?;
    let truncate_pending: i64 = r.get(4)?;
    let truncate_since_unix: i64 = r.get(5)?;

    Ok((|| -> StateBackendResult<PlacementRecord> {
        let device_ids: Vec<String> = serde_json::from_str(&device_ids_json)
            .map_err(|e| StateBackendError::Serialization(format!("device_ids: {}", e)))?;
        Ok(PlacementRecord {
            truncate_pending: if truncate_pending < 0 {
                None
            } else {
                Some(i64_to_u64(truncate_pending))
            },
            truncate_since_unix: if truncate_since_unix < 0 {
                None
            } else {
                Some(i64_to_u64(truncate_since_unix))
            },
            file_key,
            stripe_size: i64_to_u64(stripe_size),
            device_ids,
            file_id: i64_to_u64(file_id),
        })
    })())
}

// ── Schema ────────────────────────────────────────────────────────────

pub(crate) const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS clients (
    client_id INTEGER PRIMARY KEY,
    owner BLOB NOT NULL,
    verifier INTEGER NOT NULL,
    server_owner TEXT NOT NULL,
    server_scope BLOB NOT NULL,
    sequence_id INTEGER NOT NULL,
    flags INTEGER NOT NULL,
    principal BLOB NOT NULL,
    confirmed INTEGER NOT NULL,
    last_cs_sequence INTEGER,
    cs_cached_res TEXT,
    initial_cs_sequence INTEGER NOT NULL,
    -- Set once RECLAIM_COMPLETE lands, so a restarted MDS returns
    -- NFS4ERR_COMPLETE_ALREADY on a second one instead of succeeding.
    reclaim_complete INTEGER NOT NULL DEFAULT 0,
    -- SP4_MACH_CRED state protection (ClientRecord::mach_cred).
    mach_cred INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id BLOB PRIMARY KEY,
    client_id INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    flags INTEGER NOT NULL,
    fore_chan_maxrequestsize INTEGER NOT NULL,
    fore_chan_maxresponsesize INTEGER NOT NULL,
    fore_chan_maxresponsesize_cached INTEGER NOT NULL,
    fore_chan_maxops INTEGER NOT NULL,
    fore_chan_maxrequests INTEGER NOT NULL,
    cb_program INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS stateids (
    other BLOB PRIMARY KEY,
    seqid INTEGER NOT NULL,
    state_type INTEGER NOT NULL,
    client_id INTEGER NOT NULL,
    filehandle BLOB,
    revoked INTEGER NOT NULL,
    open_owner BLOB,
    share_access INTEGER,
    share_deny INTEGER
);

-- Byte-range locks. Lock STATEIDS live in `stateids` (state_type=Lock),
-- but the lock substance needs its own table or a restart validates the
-- stateid while mutual exclusion is silently gone. Keyed by the
-- lock stateid's `other`, mirroring the in-memory LockManager table.
CREATE TABLE IF NOT EXISTS locks (
    other BLOB PRIMARY KEY,
    seqid INTEGER NOT NULL,
    client_id INTEGER NOT NULL,
    owner BLOB NOT NULL,
    filehandle BLOB NOT NULL,
    lock_type INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    length INTEGER NOT NULL
);

-- Keyed by the layout stateid's `other`, not the whole stateid: the
-- seqid moves on with every LAYOUTGET that extends the layout and every
-- recall, and a row keyed by it was left behind by each bump for an MDS
-- restart to load back as a layout nobody held. `stateid` is the whole
-- stateid as last handed out.
CREATE TABLE IF NOT EXISTS layouts (
    other BLOB PRIMARY KEY,
    stateid BLOB NOT NULL,
    owner_client_id INTEGER NOT NULL,
    owner_session_id BLOB NOT NULL,
    owner_fsid INTEGER NOT NULL,
    filehandle BLOB NOT NULL,
    segments TEXT NOT NULL,
    iomode INTEGER NOT NULL,
    return_on_close INTEGER NOT NULL,
    -- Which file this layout is for, as truncate_gate_key
    -- spells it. The truncate recall (F65) selects on this.
    file_ident TEXT NOT NULL DEFAULT ''
);

-- Per-file stripe placement (durable-DS plan Phase 0). Without it the
-- stripe map is recomputed from the live device registry and silently
-- re-maps existing data when the fleet changes.
-- device_ids is an ordered JSON array; order is load-bearing (it IS
-- the stripe map). Keyed by export-relative path.
CREATE TABLE IF NOT EXISTS volume_geometry (
    volume TEXT PRIMARY KEY,
    stripe_size INTEGER NOT NULL,
    stripe_width INTEGER NOT NULL DEFAULT 0,
    -- 'file' | 'scsi' (the pnfs-block class); closed set, refused on
    -- load if unknown. Stripe columns are meaningless for 'scsi'.
    layout_class TEXT NOT NULL DEFAULT 'file'
);

CREATE TABLE IF NOT EXISTS file_placement (
    file_key TEXT PRIMARY KEY,
    stripe_size INTEGER NOT NULL,
    device_ids TEXT NOT NULL,
    file_id INTEGER NOT NULL DEFAULT 0,
    -- The truncate-dirty gate, persisted so a restart during a parked
    -- truncate does not come back ungated with the DSes still holding
    -- the pre-truncate bytes. -1 = no cut pending.
    truncate_pending INTEGER NOT NULL DEFAULT -1,
    truncate_since_unix INTEGER NOT NULL DEFAULT -1
);

-- Who has cached a block volume's pNFS device, so an expand can tell
-- them it changed (CB_NOTIFY_DEVICEID). Keyed on the CLIENT, never the
-- session, and the difference is the whole reason this table exists:
-- startup deliberately drops persisted sessions so the kernel
-- re-CREATE_SESSIONs on BADSESSION, and the client comes back with a
-- NEW session id under its EXISTING clientid — while its cached
-- blocklayout device (whose LENGTH is snapshotted from the bdev at
-- parse time, fs/nfs/blocklayout/dev.c) survives untouched. A
-- session-keyed record would restore addresses that provably no longer
-- exist; the client id is what both sides still agree on. Measured
-- before it was built: without this, an expand after an MDS restart
-- notified nobody and the application got EIO on a volume that had the
-- space (`EXPAND=1 MDS_BOUNCE=1`).
--
-- notify_mask is the intersection the server GRANTED at GETDEVICEINFO
-- (never more than the client asked for). The session is resolved at
-- SEND time from live state — a back-channel cannot be persisted.
CREATE TABLE IF NOT EXISTS device_notify (
    volume TEXT NOT NULL,
    client_id INTEGER NOT NULL,
    notify_mask INTEGER NOT NULL,
    fetched_unix INTEGER NOT NULL,
    PRIMARY KEY (volume, client_id)
);

CREATE TABLE IF NOT EXISTS instance_counter (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    value INTEGER NOT NULL
);

-- id<->path mappings behind v2 (id-based) NFSv4 metadata filehandles.
-- Minted only for paths too long to embed in the 128-byte handle;
-- RENAME rewrites path in place (the id follows the file), REMOVE
-- deletes the row. A lost row = NFS4ERR_STALE = client re-walks.
CREATE TABLE IF NOT EXISTS fh_mappings (
    file_id INTEGER PRIMARY KEY,
    path TEXT NOT NULL
);

-- Persistent per-deployment server identifier. Generated
-- once on first start (random non-zero u64); reused for the lifetime
-- of the state.db. FileHandleManager stamps this into every NFSv4
-- file handle so cached FHs survive MDS restart.
CREATE TABLE IF NOT EXISTS server_identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    server_id INTEGER NOT NULL
);

-- S3 tier (L2 step 2, design review A3): the durable per-file dirty
-- BIT. A row = "this file has content mutations the bucket's current
-- generation does not". Set (awaited) before any mutating op is acked;
-- cleared only in the step that commits generation g+1. After a crash,
-- exactly these rows degrade to whole-file upload — the fallback the
-- in-memory interval log cannot anchor on its own (finding C1).
-- Keyed by file identity like the change counter; path is best-effort
-- until A7's identity rows (step 6). dirtied_unix = FIRST dirtying
-- mutation of the cycle.
-- mark_seq: capture's process-monotonic sequence of the NEWEST mark
-- folded into the row. The flusher's clean-clear deletes only at the
-- sequence it observed — a racing re-mark bumps it and the delete
-- no-ops (step 5's A3-safe clear). Added in step 5; init() backfills
-- the column into step-2-era databases.
CREATE TABLE IF NOT EXISTS tier_dirty (
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    path TEXT,
    dirtied_unix INTEGER NOT NULL,
    mark_seq INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (dev, ino)
);

-- S3 tier (L2 step 2, design review A6): durable flush intents.
-- Committed BEFORE CreateMultipartUpload/PUT so a crashed flush is
-- HEAD-arbitrable instead of masquerading as a foreign overwrite
-- (adopt own stamp at g+1 / abort+re-flush when ETag == base / only
-- anything else is genuinely foreign). from_gen = -1 and NULL
-- base_etag = a new object's first flush; mpu_id backfills when
-- CreateMultipartUpload returns.
CREATE TABLE IF NOT EXISTS tier_flush_intent (
    flush_uuid TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    from_gen INTEGER NOT NULL DEFAULT -1,
    to_gen INTEGER NOT NULL,
    mpu_id TEXT,
    base_etag TEXT,
    created_unix INTEGER NOT NULL
);

-- S3 tier (L2 step 6, design review A7): generation rows keyed by FILE
-- IDENTITY (the F67 binding); the bucket key is a MUTABLE attribute —
-- a renamed file's row keeps saying where the current generation
-- LIVES until the flusher's guarded re-key. Restart loads these
-- instead of HEAD-rediscovering the resident set.
CREATE TABLE IF NOT EXISTS tier_generation (
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    key TEXT NOT NULL,
    generation INTEGER NOT NULL,
    etag TEXT NOT NULL,
    crc64_b64 TEXT,
    size INTEGER NOT NULL,
    copy_allowed INTEGER NOT NULL,
    updated_unix INTEGER NOT NULL,
    PRIMARY KEY (dev, ino)
);

-- A7 tombstones: bucket keys whose objects must be DELETED at the next
-- flush barrier (REMOVE, rename-over's covered file, re-key's old
-- key). Import-refresh must never re-ingest a tombstoned key.
CREATE TABLE IF NOT EXISTS tier_tombstone (
    key TEXT PRIMARY KEY,
    etag TEXT,
    created_unix INTEGER NOT NULL
);

-- A5/C2 eviction markers (L2 step 10): committed BEFORE the local
-- truncate, so a crash between the two leaves a marker+full file the
-- startup reconciler finishes — never a bare 0-byte file. crc64_b64 is
-- NOT NULL here: only CRC-verified generations are eviction-eligible.
CREATE TABLE IF NOT EXISTS tier_evicted (
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    key TEXT NOT NULL,
    generation INTEGER NOT NULL,
    etag TEXT NOT NULL,
    crc64_b64 TEXT NOT NULL,
    size INTEGER NOT NULL,
    path TEXT NOT NULL,
    evicted_unix INTEGER NOT NULL,
    -- step 11: non-NULL while a hydration is restoring bytes into the
    -- stub. Disambiguates a crashed hydration (partial bytes ⇒
    -- truncate back) from the C2 eviction crash (full bytes ⇒ finish).
    hydrating_unix INTEGER,
    PRIMARY KEY (dev, ino)
);

-- ---------------------------------------------------------------------------
-- Block-layout extent allocator (pnfs-block design doc §8; FlintExtents.tla
-- is the machine-checked spec — see state_backend/extent_alloc.rs, which owns
-- every write to these tables). Allocation is per-volume, inside the volume's
-- own lvol; offsets/lengths are bytes.
--
-- THE PKs DO NOT POLICE OVERLAP: (…, logical_offset) admits overlapping
-- ranges as distinct rows, so every write path in extent_alloc.rs carries an
-- app-level disjointness assertion (verify_volume_invariants), unit-tested
-- against a deliberately corrupted table. sqlite will not catch range
-- aliasing for us, and aliasing is the allocator's silent-corruption class
-- (Inv_NoPhysicalAliasing in the model).
--
-- (§8's sketch keyed extents on (volume, logical_offset) alone — under-keyed:
-- logical offsets are file-relative, so two files in one volume collide at
-- offset 0. file_id joins every PK here.)

-- state: 'invalid' (provisional — allocated, never committed; reads before
-- a commit see zeros, never device bytes) | 'rw' (committed).
CREATE TABLE IF NOT EXISTS extents (
    volume TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    logical_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    physical_offset INTEGER NOT NULL,
    gen INTEGER NOT NULL,
    state TEXT NOT NULL,
    PRIMARY KEY (volume, file_id, logical_offset)
);

-- gen is gen-at-grant: LAYOUTCOMMIT validates it against extents.gen, which
-- is what makes a fenced client's CONTROL path fenced too (§8 — reservations
-- fence only the NVMe data path; an unvalidated commit would promote
-- invalid->rw on a reused extent, i.e. the new owner's data).
CREATE TABLE IF NOT EXISTS extent_grants (
    volume TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    logical_offset INTEGER NOT NULL,
    client_id INTEGER NOT NULL,
    mode TEXT NOT NULL,
    gen INTEGER NOT NULL,
    fenced INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (volume, file_id, logical_offset, client_id)
);

-- LAYOUTCOMMIT GRACE: which generation a client held for a range at the
-- moment it RETURNED the layout. Not holdership — nothing that decides
-- conflicts, reclaims or frees reads this table, so a grace row can
-- never block anything.
--
-- It exists because the Linux client LAYOUTRETURNs and only then
-- LAYOUTCOMMITs (rig-observed: 8 MiB written through 1 MiB grant windows,
-- return-then-commit on every window). Validating a commit against a
-- LIVE grant row therefore refused half the commits and left the client's
-- already-written bytes provisional FOREVER — the file was durably short.
-- The belt that keeps this safe is the generation, not the row's
-- liveness: after a free+reuse the block's gen has moved on, so a stale
-- grace row refuses exactly as a stale live grant would. That is also why
-- pruning here is hygiene rather than correctness.
CREATE TABLE IF NOT EXISTS extent_commit_grace (
    volume TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    logical_offset INTEGER NOT NULL,
    client_id INTEGER NOT NULL,
    gen INTEGER NOT NULL,
    PRIMARY KEY (volume, file_id, logical_offset, client_id)
);

-- extent_rows: the volume's live extents-table row count, maintained by
-- every minting/deleting/merging transaction (cross-checked against
-- COUNT(*) by the full verifier). O(1) budget enforcement — the stated
-- per-volume extent-count bound the design owes before phase 3; a
-- COUNT(*) at check time would itself be the O(rows) slope the windowed
-- verifier just removed.
CREATE TABLE IF NOT EXISTS volume_alloc (
    volume TEXT PRIMARY KEY,
    size_ceiling INTEGER NOT NULL,
    next_free INTEGER NOT NULL,
    extent_rows INTEGER NOT NULL DEFAULT 0
);

-- The windowed verifier's physical-neighbour probes need indexed access
-- by physical_offset on extents (extent_free/extent_quarantine already
-- key on it).
CREATE INDEX IF NOT EXISTS idx_extents_phys
    ON extents (volume, physical_offset);

-- The per-grant fenced-client check and fence_client's sweep filter on
-- (volume, client_id[, fenced]) — the grants PK leads with file_id and
-- cannot serve them, leaving a full-table scan per LAYOUTGET that the
-- bench measured as the residual O(rows) slope after the verify was
-- windowed.
CREATE INDEX IF NOT EXISTS idx_grants_client
    ON extent_grants (volume, client_id, fenced);

-- Free list with reuse-generation memory: re-allocation of a freed range
-- mints last_gen + 1, which is the stale-holder detector the whole model
-- rests on (zeros from a fresh extent are not stale content; bytes from a
-- previous owner are).
CREATE TABLE IF NOT EXISTS extent_free (
    volume TEXT NOT NULL,
    physical_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    last_gen INTEGER NOT NULL,
    PRIMARY KEY (volume, physical_offset)
);

-- Fenced-holder ranges are QUARANTINED — leaked, never reused — until the
-- phase-2 rig proves real preempt delivery (FenceReaches stays FALSE in the
-- model's shipped cfg; freeing on an unproven fence designs in the
-- corruption path). Metered; released only by the operator lever.
CREATE TABLE IF NOT EXISTS extent_quarantine (
    volume TEXT NOT NULL,
    physical_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    gen INTEGER NOT NULL,
    fenced_clients TEXT NOT NULL,
    quarantined_unix INTEGER NOT NULL,
    PRIMARY KEY (volume, physical_offset)
);

-- Desired NVMe host admissions for a block-class volume's subsystem
-- (design doc §5): which host NQNs the export's allow-list should hold.
-- DESIRED state, not observed — spdk-tgt's live allow-list is converged
-- onto this set by the block-export reconciler, so a tgt restart can be
-- repaired by replay instead of being remembered nowhere. Rows are keyed
-- by the NFS client that earned the admission, which is what lets a
-- fence name whose host to evict; two clients on one node share a
-- host_nqn and the DISTINCT list keeps it admitted until the last one
-- goes.
CREATE TABLE IF NOT EXISTS block_hosts (
    volume TEXT NOT NULL,
    client_id INTEGER NOT NULL,
    host_nqn TEXT NOT NULL,
    admitted_unix INTEGER NOT NULL,
    PRIMARY KEY (volume, client_id)
);

-- Node-level admissions (CSI ControllerPublish, design doc §5 "per-node
-- hostnqn registration"). block_hosts rows are keyed by NFS client_id,
-- which does not EXIST at attach time — the node's kernel client is
-- minted at its first EXCHANGE_ID, after the nvme session the admission
-- exists to permit. So attach records the NODE itself, keyed by its
-- host NQN, and the desired allow-list is the union of both tables.
-- The fence path deletes a fenced client's attach rows along with its
-- client rows (same transaction) — otherwise the attach row would keep
-- the fenced NQN on the allow-list, reopening the reconnect door the
-- durable eviction exists to close.
CREATE TABLE IF NOT EXISTS block_node_attach (
    volume TEXT NOT NULL,
    host_nqn TEXT NOT NULL,
    node_name TEXT NOT NULL,
    attached_unix INTEGER NOT NULL,
    PRIMARY KEY (volume, host_nqn)
);

-- fenced_clients: the durable, POSITIVE record of which clients are
-- fenced on which volume. Every other trace of a fence is fragile: the
-- fenced grant rows clear when a conforming client returns its layout
-- (return-after-fence), the block_hosts eviction is a row DELETION (an
-- absence, not a record), and the NVMe reservation lives target-side and
-- dies with the ptpl_file on a tgt restart. This table is the MDS-side
-- source of truth a restart re-establishes the fence from: it (a) stops
-- admit_block_host from re-admitting a fenced client, and (b) tells
-- startup which volumes still need their EA-RO reservation re-acquired
-- (the PTPL-loss recovery path). host_nqn is captured at fence time
-- (block_hosts is gone by the time anyone reads this) for the release
-- path and observability.
--
-- delivered_unix (the FreeRequiresDelivered belt, model-gated): nonzero
-- only after the reservation preempt was CONFIRMED at the target
-- (post-report: MDS key holds EA-RO, victim absent). The reclaim frees
-- a fenced holder's extents ONLY against a delivered fence; an
-- unconfirmed fence quarantines them, exactly as before the flip —
-- FlintExtentsLostFence.cfg is the machine-checked corruption that
-- freeing on an unconfirmed fence would be. NOT reset on re-fence: the
-- reservation it records persists (ptpl + startup re-establishment)
-- until UnfenceBlockClient releases it, which deletes this row whole.
CREATE TABLE IF NOT EXISTS fenced_clients (
    volume TEXT NOT NULL,
    client_id INTEGER NOT NULL,
    host_nqn TEXT NOT NULL,
    fenced_unix INTEGER NOT NULL,
    delivered_unix INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (volume, client_id)
);

-- block_targets: THE TARGET REGISTRY (design §12). Where each spdk-tgt
-- this MDS can reach answers its door. Self-registered — a target
-- announces its own coordinates every reconcile pass — so a listener
-- change in the chart converges without an operator, and a target that
-- comes back on a new address is the SAME target under the same id.
--
-- Its reason for existing is a machine-checked one: with the preempt
-- aimed at the reconciler's constructor-held address instead of at
-- whatever the record names, `FlintCompositionStaticTraddr.cfg` produces
-- a lasso in which every post-failover fence confirmation is dialed at a
-- dead node forever, `delivered_unix` never becomes nonzero, and every
-- range the quarantine sweep guards stays parked. The registry is the
-- indirection that mutation demands.
CREATE TABLE IF NOT EXISTS block_targets (
    target_id       TEXT PRIMARY KEY,
    traddr          TEXT NOT NULL,
    trsvcid         INTEGER NOT NULL,
    registered_unix INTEGER NOT NULL,
    updated_unix    INTEGER NOT NULL
);

-- block_volume_target: the volume's SERVING SEAT — FlintComposition's
-- [epoch, composer] record, one row per volume. Written once at
-- provision (INSERT-if-absent: moving a seat is promotion's job, never
-- the provisioner's) and read by every site that dials or advertises the
-- volume's target.
--
-- Two columns, deliberately not one table with the registry: coordinates
-- change without identity changing (a node returns on a new address),
-- while the composer changes only by promotion — which bumps the epoch,
-- and the epoch is what every belt in the model keys on. Conflated, a
-- re-addressed node would be indistinguishable from a failover.
--
-- `epoch` starts at 1 and nothing advances it yet: promotion is the
-- failover tranche. What ships here is the READ side, so the dial sites
-- are already record-driven and that tranche only has to CAS this row.
CREATE TABLE IF NOT EXISTS block_volume_target (
    volume      TEXT PRIMARY KEY,
    epoch       INTEGER NOT NULL,
    composer    TEXT NOT NULL,
    seated_unix INTEGER NOT NULL
);

-- block_volume_legs: which targets hold a copy of the volume, and
-- whether that copy is CURRENT. The promotion CAS's election gate reads
-- exactly this — `ElectInSync` in FlintComposition, whose mutation
-- (`FlintCompositionElectStale.cfg`) promotes the leg the record already
-- knows is stale and discards every acked solo write.
--
-- Today a volume has one leg, its composer's, marked in sync when the
-- volume is seated. Promotion therefore has no candidate and refuses,
-- which is the right answer for a single-copy volume rather than a gap:
-- there is nowhere to promote TO. Replication adds rows; nothing else
-- about the gate changes.
--
-- A stale mark is cleared by a completed rebuild and by NOTHING else —
-- in particular not by a converge pass or a re-seat. That rule is
-- `RecordRejoinOnly`, and its mutation is auto-examine declaring a stale
-- leg clean so the honest gate elects it in good faith.
CREATE TABLE IF NOT EXISTS block_volume_legs (
    volume      TEXT NOT NULL,
    target_id   TEXT NOT NULL,
    sync_state  TEXT NOT NULL,
    marked_unix INTEGER NOT NULL,
    PRIMARY KEY (volume, target_id)
);

-- block_leases: THE SERVING LEASE — the right to serve a volume's bytes,
-- held by one target, for ONE COMPOSITION, until a stated moment.
-- FlintComposition tranche 3's finding, whose two halves were each forced
-- by a counterexample:
--   (a) renewal is RECORD-CONDITIONED — a deposed composer that recovers
--       and re-arms its own lease leaves the eviction horizon forever in
--       the future and wedges promotion with every process healthy, so
--       the MDS refuses a deposed node's renewal however alive it is;
--   (b) ASSEMBLY IS THE LEASE GRANT — a node whose lease lapsed under an
--       EARLIER epoch and later composed leaseless gets deposed, and the
--       promoter reads that ancient lapse as an already-passed horizon
--       and assembles over a still-serving zombie.
--
-- Its own table, not columns on the seat, and the reason is (b): the CAS
-- moves the seat while the lease stays with the OLD epoch, expiring —
-- and that gap IS the eviction horizon. One row would collapse it.
--
-- The epoch column is what makes a lease specific to a composition: a
-- lease for epoch 1 licenses nothing at epoch 2, which is why an elected
-- composer cannot serve until assembly grants it one.
CREATE TABLE IF NOT EXISTS block_leases (
    volume       TEXT PRIMARY KEY,
    epoch        INTEGER NOT NULL,
    holder       TEXT NOT NULL,
    expires_unix INTEGER NOT NULL
);
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_backend::tests::{
        instance_counter_monotonic, layout_records_are_keyed_by_other, put_overwrites,
        round_trip_all, server_id_stable_and_nonzero,
    };
    use std::sync::Arc;

    /// S3 tier (L2 step 2): the dirty bit and flush intents round-trip
    /// and — the whole point of A3 — SURVIVE A REOPEN of the same db
    /// (the crash-restart shape). New tables need no schema-version
    /// bump: SCHEMA_SQL runs before the version check and every table
    /// is CREATE TABLE IF NOT EXISTS.
    #[tokio::test]
    async fn tier_dirty_and_intents_roundtrip_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tier.db");
        {
            let b = SqliteBackend::open(&path).unwrap();
            b.tier_mark_dirty(&[
                crate::state_backend::TierDirtyEntry {
                    dev: 7,
                    ino: 42,
                    path: None,
                    dirtied_unix: 1_700_000_000,
                    mark_seq: 10,
                },
                crate::state_backend::TierDirtyEntry {
                    dev: 7,
                    ino: 43,
                    path: Some("/exports/b.bin".into()),
                    dirtied_unix: 1_700_000_001,
                    mark_seq: 11,
                },
            ])
            .await
            .unwrap();
            // Re-mark: keeps first-dirty time, gains the path
            // (COALESCE), advances mark_seq to the newest.
            b.tier_mark_dirty(&[crate::state_backend::TierDirtyEntry {
                dev: 7,
                ino: 42,
                path: Some("/exports/a.bin".into()),
                dirtied_unix: 1_800_000_000,
                mark_seq: 12,
            }])
            .await
            .unwrap();
            // The A3-safe clear: a stale observation must no-op; the
            // current one deletes.
            assert!(
                !b.tier_clear_dirty_if_seq(7, 42, 10).await.unwrap(),
                "clear at a superseded mark_seq must refuse"
            );
            assert!(b.tier_clear_dirty_if_seq(7, 42, 12).await.unwrap());
            // Restore the row for the reopen half of the test.
            b.tier_mark_dirty(&[crate::state_backend::TierDirtyEntry {
                dev: 7,
                ino: 42,
                path: Some("/exports/a.bin".into()),
                dirtied_unix: 1_700_000_000,
                mark_seq: 12,
            }])
            .await
            .unwrap();
            b.put_flush_intent(&crate::state_backend::FlushIntentRecord {
                flush_uuid: "u-1".into(),
                path: "/exports/a.bin".into(),
                from_gen: None,
                to_gen: 1,
                mpu_id: None,
                base_etag: None,
                created_unix: 1_700_000_002,
            })
            .await
            .unwrap();
            // mpu_id backfill via INSERT OR REPLACE.
            b.put_flush_intent(&crate::state_backend::FlushIntentRecord {
                flush_uuid: "u-1".into(),
                path: "/exports/a.bin".into(),
                from_gen: None,
                to_gen: 1,
                mpu_id: Some("mpu-abc".into()),
                base_etag: None,
                created_unix: 1_700_000_002,
            })
            .await
            .unwrap();
        }
        // THE REOPEN — everything must still be there.
        let b = SqliteBackend::open(&path).unwrap();
        let mut dirty = b.tier_list_dirty().await.unwrap();
        dirty.sort_by_key(|e| e.ino);
        assert_eq!(dirty.len(), 2);
        assert_eq!(dirty[0].ino, 42);
        assert_eq!(dirty[0].path.as_deref(), Some("/exports/a.bin"));
        assert_eq!(
            dirty[0].dirtied_unix, 1_700_000_000,
            "re-mark must keep the FIRST dirty time"
        );
        let intents = b.list_flush_intents().await.unwrap();
        assert_eq!(intents.len(), 1);
        assert_eq!(intents[0].mpu_id.as_deref(), Some("mpu-abc"));
        assert_eq!(intents[0].from_gen, None);

        // Clears delete.
        b.tier_clear_dirty(7, 42).await.unwrap();
        assert_eq!(b.tier_list_dirty().await.unwrap().len(), 1);
        b.delete_flush_intent("u-1").await.unwrap();
        assert!(b.list_flush_intents().await.unwrap().is_empty());
    }

    /// flint has no migrations, so the ONE thing the version number has
    /// to do is make a database from a different build fail loudly.
    ///
    /// The failure mode this guards is not a crash — it is a SILENT
    /// MISREAD: SQLite is happy to open a file whose `file_placement`
    /// lacks `truncate_since_unix`, and the row decoder would then fail
    /// on a missing column, or worse, a future schema change that only
    /// REORDERS columns would decode fine and return the wrong field.
    #[tokio::test]
    async fn a_database_from_another_build_is_refused_not_misread() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");

        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                &format!(
                    "CREATE TABLE schema_version (id INTEGER PRIMARY KEY, version INTEGER NOT NULL);
                     INSERT INTO schema_version (id, version) VALUES (1, {});",
                    SCHEMA_VERSION + 1
                ),
            )
            .unwrap();
        }

        let err = SqliteBackend::open(&path)
            .err()
            .expect("a database from another build must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("schema is {}", SCHEMA_VERSION + 1))
                && msg.contains("delete the state file"),
            "the error has to tell an operator what to DO; got: {}",
            msg,
        );

        // And a fresh file opens, stamps the current version, and
        // round-trips the newest column — the whole schema is created in
        // one batch, so there is no partially-built state to reach.
        let fresh = dir.path().join("fresh.db");
        let b = SqliteBackend::open(&fresh).expect("a fresh database opens");
        let rec = PlacementRecord {
            file_key: "vol-1/f.bin".into(),
            stripe_size: 8 << 20,
            device_ids: vec!["ds-1".into(), "ds-2".into()],
            file_id: 42,
            truncate_pending: Some(4096),
            truncate_since_unix: Some(1_700_000_000),
        };
        b.put_placement(&rec).await.unwrap();
        assert_eq!(b.get_placement("vol-1/f.bin").await.unwrap(), Some(rec));

        // Re-opening one we wrote ourselves is fine.
        drop(b);
        SqliteBackend::open(&fresh).expect("re-open our own database");
    }

    /// A DB from before SP4_MACH_CRED (no `clients.mach_cred` column)
    /// opens: the column is backfilled, its clients read as SP4_NONE
    /// (what they negotiated), and the flag then round-trips.
    #[tokio::test]
    async fn a_db_written_before_mach_cred_gains_the_column() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let column = ",\n    -- SP4_MACH_CRED state protection (ClientRecord::mach_cred).\n    mach_cred INTEGER NOT NULL DEFAULT 0";
            assert!(SCHEMA_SQL.contains(column), "the test must remove the real column");
            conn.execute_batch(&SCHEMA_SQL.replace(column, "")).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO schema_version (id, version) VALUES (1, ?1)",
                rusqlite::params![SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO clients (client_id, owner, verifier, server_owner, server_scope,
                  sequence_id, flags, principal, confirmed, last_cs_sequence, cs_cached_res,
                  initial_cs_sequence, reclaim_complete)
                 VALUES (7, x'01', 1, 'flint-nfs', x'02', 0, 0, x'03', 1, NULL, NULL, 1, 0)",
                [],
            )
            .unwrap();
        }

        let b = SqliteBackend::open(&path).expect("a pre-mach_cred DB must still open");
        let mut c = b.get_client(7).await.unwrap().expect("the old row reads back");
        assert!(!c.mach_cred, "an old client was SP4_NONE");
        c.mach_cred = true;
        b.put_client(&c).await.unwrap();
        assert!(b.get_client(7).await.unwrap().unwrap().mach_cred);
    }

    /// The whole cost argument for putting geometry in the state backend
    /// rests on this: a NEW table needs no schema-version bump, because
    /// `execute_batch(SCHEMA_SQL)` runs BEFORE the version check and
    /// every table is `CREATE TABLE IF NOT EXISTS`. Open a DB written by
    /// a build that had no `volume_geometry` table and confirm it gains
    /// the table rather than failing the version canary.
    ///
    /// If this ever fails, adding a record type has become a fleet-wide
    /// migration and the design decision needs revisiting.
    #[tokio::test]
    async fn a_db_written_before_volume_geometry_existed_still_opens() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");

        // Simulate the older build: same schema, minus the new table.
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let older: String = SCHEMA_SQL
                .split("CREATE TABLE IF NOT EXISTS volume_geometry")
                .next()
                .unwrap()
                .to_string();
            conn.execute_batch(&older).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO schema_version (id, version) VALUES (1, ?1)",
                rusqlite::params![SCHEMA_VERSION],
            )
            .unwrap();
        }

        let b = SqliteBackend::open(&path).expect("a pre-geometry DB must still open");
        assert!(
            b.list_volume_geometry().await.unwrap().is_empty(),
            "the table should have been created empty"
        );
        b.put_volume_geometry(&VolumeGeometryRecord {
            volume: "v".into(),
            stripe_size: 1 << 20,
            stripe_width: 2,
            layout_class: "file".into(),
        })
        .await
        .unwrap();
        b.flush().await.unwrap();
        let got = b.get_volume_geometry("v").await.unwrap().expect("row must persist");
        assert_eq!(got.stripe_size, 1 << 20);
        assert_eq!(got.stripe_width, 2);
    }

    /// Geometry must survive reopening the same file — the whole point.
    #[tokio::test]
    async fn volume_geometry_survives_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        {
            let b = SqliteBackend::open(&path).unwrap();
            b.put_volume_geometry(&VolumeGeometryRecord {
                volume: "vol".into(),
                stripe_size: 4 << 20,
                stripe_width: 3,
                layout_class: "file".into(),
            })
            .await
            .unwrap();
            b.flush().await.unwrap();
        }
        let b = SqliteBackend::open(&path).unwrap();
        let all = b.list_volume_geometry().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].volume, "vol");
        assert_eq!(all[0].stripe_size, 4 << 20);
        assert_eq!(all[0].stripe_width, 3);

        b.delete_volume_geometry("vol").await.unwrap();
        b.flush().await.unwrap();
        assert!(b.get_volume_geometry("vol").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sqlite_round_trip_all_records() {
        let b = SqliteBackend::open_in_memory().unwrap();
        round_trip_all(&b).await;
    }

    #[tokio::test]
    async fn sqlite_instance_counter_monotonic() {
        let b = SqliteBackend::open_in_memory().unwrap();
        instance_counter_monotonic(&b).await;
    }

    #[tokio::test]
    async fn sqlite_put_is_upsert() {
        let b = SqliteBackend::open_in_memory().unwrap();
        put_overwrites(&b).await;
    }

    #[tokio::test]
    async fn sqlite_layout_records_are_keyed_by_other() {
        layout_records_are_keyed_by_other(&SqliteBackend::open_in_memory().unwrap()).await;
    }

    #[tokio::test]
    async fn sqlite_server_id_stable_within_lifetime() {
        let b = SqliteBackend::open_in_memory().unwrap();
        server_id_stable_and_nonzero(&b).await;
    }

    /// **The whole point of the FH-stability follow-up.** Generate
    /// a server id, drop the backend (closing the file), reopen
    /// over the same path, observe the same id. This is what makes
    /// `FileHandleManager::instance_id` survive an MDS pod roll —
    /// every NFSv4 file handle stamped with this id remains valid
    /// after restart, so the kernel's cached FHs don't error out
    /// with `NFS4ERR_BADHANDLE`.
    #[tokio::test]
    async fn sqlite_server_id_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");

        let id_before = {
            let b = SqliteBackend::open(&path).unwrap();
            b.get_or_init_server_id().await.unwrap()
        };
        assert_ne!(id_before, 0);

        // Reopen over the same file. New connection, new mutex, same
        // row in `server_identity`.
        let b2 = SqliteBackend::open(&path).unwrap();
        let id_after = b2.get_or_init_server_id().await.unwrap();
        assert_eq!(
            id_before, id_after,
            "server_id must survive a backend reopen — that's the point of B follow-up"
        );

        // Multiple subsequent calls also stay stable.
        assert_eq!(b2.get_or_init_server_id().await.unwrap(), id_before);
    }

    /// Concurrent first-callers race on the singleton row. SQLite +
    /// the connection mutex serialise the INSERT-OR-IGNORE so all
    /// callers observe one unique value. Catches the obvious bug
    /// where two threads each `INSERT` and end up reading different
    /// rows.
    #[tokio::test]
    async fn sqlite_server_id_atomic_under_concurrency() {
        let b = Arc::new(SqliteBackend::open_in_memory().unwrap());
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let b = Arc::clone(&b);
            tasks.push(tokio::spawn(async move {
                b.get_or_init_server_id().await.unwrap()
            }));
        }
        let mut seen = std::collections::HashSet::new();
        for t in tasks {
            seen.insert(t.await.unwrap());
        }
        assert_eq!(seen.len(), 1, "all callers must observe one stable id");
    }

    /// **The whole point of B.2.** Write records, drop the backend
    /// (closing the file), reopen over the same path, verify every
    /// record is still there byte-identically — including the
    /// instance counter and the JSON-encoded nested types.
    #[tokio::test]
    async fn sqlite_state_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");

        // Phase 1: write a representative blob of every record kind,
        // then drop the backend.
        {
            let b = SqliteBackend::open(&path).unwrap();
            let cs = CachedCreateSessionResRecord {
                session_id: [9u8; 16],
                sequence: 7,
                flags: 0x101,
                fore_max_request_size: 4096,
                fore_max_response_size: 4096,
                fore_max_response_size_cached: 1024,
                fore_max_operations: 16,
                fore_max_requests: 8,
                back_max_request_size: 4096,
                back_max_response_size: 4096,
                back_max_response_size_cached: 0,
                back_max_operations: 2,
                back_max_requests: 1,
            };
            let client = ClientRecord {
                client_id: 42,
                owner: b"owner".to_vec(),
                verifier: 0xdead_beef_0000_0000, // > i32::MAX, exercises u64 round-trip
                server_owner: "flint-pnfs".into(),
                server_scope: b"flint-pnfs-mds".to_vec(),
                sequence_id: 3,
                flags: 0x4000_0000,
                principal: b"alice@FLINT".to_vec(),
                confirmed: true,
                last_cs_sequence: Some(7),
                cs_cached_res: Some(cs.clone()),
                initial_cs_sequence: 1,
                reclaim_complete: true,
                mach_cred: true,
            };
            b.put_client(&client).await.unwrap();
            b.put_session(&SessionRecord {
                session_id: [9u8; 16],
                client_id: 42,
                sequence: 7,
                flags: 1,
                fore_chan_maxrequestsize: 4096,
                fore_chan_maxresponsesize: 4096,
                fore_chan_maxresponsesize_cached: 1024,
                fore_chan_maxops: 16,
                fore_chan_maxrequests: 8,
                cb_program: 0x4000_0001,
            })
            .await
            .unwrap();
            b.put_stateid(&StateIdRecord {
                other: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
                seqid: 5,
                state_type: StateTypeRecord::Open,
                client_id: 42,
                filehandle: Some(b"/foo/bar".to_vec()),
                revoked: false,
                open: None,
            })
            .await
            .unwrap();
            b.put_layout(&LayoutRecord {
                stateid: [7u8; 16],
                owner_client_id: 42,
                owner_session_id: [9u8; 16],
                owner_fsid: 100,
                filehandle: vec![0xCA, 0xFE, 0xBA, 0xBE],
                segments: vec![
                    LayoutSegmentRecord {
                        offset: 0,
                        length: 8 * 1024 * 1024,
                        iomode: IoModeRecord::ReadWrite,
                        device_id: "ds-1".into(),
                        stripe_index: 0,
                        pattern_offset: 0,
                    },
                    LayoutSegmentRecord {
                        offset: 8 * 1024 * 1024,
                        length: 8 * 1024 * 1024,
                        iomode: IoModeRecord::ReadWrite,
                        device_id: "ds-2".into(),
                        stripe_index: 1,
                        pattern_offset: 0,
                    },
                ],
                iomode: IoModeRecord::ReadWrite,
                return_on_close: true,
                file_ident: "id:00000000deadbeef".into(),
            })
            .await
            .unwrap();
            assert_eq!(b.increment_instance_counter().await.unwrap(), 1);
            assert_eq!(b.increment_instance_counter().await.unwrap(), 2);
            // Drop closes the connection; WAL is checkpointed on close.
        }

        // Phase 2: reopen the same file, verify every record is back.
        // This is what the production restart path does in B.4.
        let b = SqliteBackend::open(&path).unwrap();
        let client = b.get_client(42).await.unwrap().unwrap();
        assert_eq!(client.verifier, 0xdead_beef_0000_0000);
        assert!(client.confirmed);
        assert_eq!(client.last_cs_sequence, Some(7));
        assert_eq!(
            client.cs_cached_res.as_ref().unwrap().fore_max_response_size_cached,
            1024
        );

        let session = b.get_session(&[9u8; 16]).await.unwrap().unwrap();
        assert_eq!(session.cb_program, 0x4000_0001);

        let stateid = b
            .get_stateid(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stateid.state_type, StateTypeRecord::Open);
        assert_eq!(stateid.filehandle.as_deref(), Some(b"/foo/bar".as_slice()));

        let layout = b.get_layout(&[7u8; 16]).await.unwrap().unwrap();
        assert_eq!(layout.segments.len(), 2);
        assert_eq!(layout.segments[1].device_id, "ds-2");
        assert_eq!(layout.segments[1].length, 8 * 1024 * 1024);

        // Counter survived too. Next increment continues from 2 → 3,
        // not 0 → 1; this is the bedrock of B.4's "device IDs prefixed
        // with instance counter, never collide with pre-restart ids."
        assert_eq!(b.get_instance_counter().await.unwrap(), 2);
        assert_eq!(b.increment_instance_counter().await.unwrap(), 3);
    }

    /// Unsupported schema_version refuses to open. Operator-visible
    /// canary for "newer-build DB hit an older MDS" or "DB from
    /// the future". Supported migrations (e.g. v1→v2) succeed; only
    /// values outside the supported range error out.
    #[tokio::test]
    async fn sqlite_schema_version_mismatch_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        // Create the DB normally, then forge a future version that
        // current code can't downgrade from.
        {
            let _ = SqliteBackend::open(&path).unwrap();
        }
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE schema_version SET version = ?1 WHERE id = 1",
                params![SCHEMA_VERSION + 50],
            )
            .unwrap();
        }
        let err = SqliteBackend::open(&path)
            .err()
            .expect("open must reject unsupported schema version");
        match err {
            StateBackendError::Storage(msg) => {
                assert!(
                    msg.contains(&format!("schema is {}", SCHEMA_VERSION + 50))
                        && msg.contains("delete the state file"),
                    "got: {}",
                    msg,
                );
            }
            other => panic!("expected Storage variant, got {:?}", other),
        }
    }

    /// Concurrent counter increments produce distinct values. SQLite
    /// + the connection mutex serializes; we just sanity-check no
    /// dupes / no skips. Mirrors `MemoryBackend`'s atomic test.
    #[tokio::test]
    async fn sqlite_instance_counter_atomic() {
        let b = Arc::new(SqliteBackend::open_in_memory().unwrap());
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let b = Arc::clone(&b);
            tasks.push(tokio::spawn(async move {
                b.increment_instance_counter().await.unwrap()
            }));
        }
        let mut seen: Vec<u64> = Vec::new();
        for t in tasks {
            seen.push(t.await.unwrap());
        }
        seen.sort();
        assert_eq!(seen, (1..=16).collect::<Vec<u64>>());
        assert_eq!(b.get_instance_counter().await.unwrap(), 16);
    }

    // ── F27 writer tests ─────────────────────────────────────────────

    fn sid(i: u64, seqid: u32) -> StateIdRecord {
        let mut other = [0u8; 12];
        other[0..8].copy_from_slice(&i.to_be_bytes());
        StateIdRecord {
            other,
            seqid,
            state_type: StateTypeRecord::Open,
            client_id: 7,
            filehandle: Some(b"/fh".to_vec()),
            revoked: false,
            open: None,
        }
    }

    /// THE F27 ordering bug, as a regression test: put-then-delete for
    /// a key must end DELETED, and put-then-put must keep the LAST
    /// seqid — under a burst that exercises coalescing and group
    /// commit. Under the old spawn-per-op scheme the equivalent
    /// sequence raced and could resurrect the deleted row.
    #[tokio::test]
    async fn enqueue_write_order_and_coalescing() {
        let b = SqliteBackend::open_in_memory().unwrap();
        for i in 0..1000u64 {
            b.enqueue_write(WriteOp::PutStateid(sid(i, 1)));
            b.enqueue_write(WriteOp::PutStateid(sid(i, 2)));
            if i % 2 == 1 {
                b.enqueue_write(WriteOp::DeleteStateid(sid(i, 0).other));
            }
        }
        b.flush().await.unwrap();
        let all = b.list_stateids().await.unwrap();
        assert_eq!(all.len(), 500, "odd keys deleted, even keys live");
        for r in all {
            assert_eq!(r.seqid, 2, "put-then-put keeps the LAST write");
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&r.other[0..8]);
            assert_eq!(u64::from_be_bytes(buf) % 2, 0, "deleted key resurrected");
        }
    }

    /// Read-your-writes across the barrier: an awaited get placed
    /// after enqueue_writes must observe them (the barrier flushes the
    /// pending batch first).
    #[tokio::test]
    async fn barrier_read_sees_enqueued_writes() {
        let b = SqliteBackend::open_in_memory().unwrap();
        b.enqueue_write(WriteOp::PutStateid(sid(1, 5)));
        b.enqueue_write(WriteOp::PutStateid(sid(1, 6)));
        let got = b.get_stateid(&sid(1, 0).other).await.unwrap().unwrap();
        assert_eq!(got.seqid, 6);
    }

    /// D2's columns reach a database created before them: the backfill
    /// adds `open_owner` / `share_access` / `share_deny` in place, a row
    /// written by the older schema reads back with `open: None`, and a
    /// new OPEN row carries its owner and masks through a round trip.
    #[tokio::test]
    async fn stateids_gain_the_open_owner_columns_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE stateids (
                     other BLOB PRIMARY KEY,
                     seqid INTEGER NOT NULL,
                     state_type INTEGER NOT NULL,
                     client_id INTEGER NOT NULL,
                     filehandle BLOB,
                     revoked INTEGER NOT NULL
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO stateids VALUES (?1, 3, ?2, 7, ?3, 0)",
                params![
                    [1u8; 12].to_vec(),
                    state_type_to_i64(StateTypeRecord::Open),
                    b"fh".to_vec()
                ],
            )
            .unwrap();
        }
        let b = SqliteBackend::open(&path).unwrap();
        let old = b.get_stateid(&[1u8; 12]).await.unwrap().expect("old row survives");
        assert_eq!(old.seqid, 3);
        assert_eq!(old.open, None, "a pre-D2 row has no open-owner");

        let mut fresh = sid(2, 1);
        fresh.state_type = StateTypeRecord::Open;
        fresh.open = Some(OpenOwnerRecord {
            owner: b"owner-a".to_vec(),
            share_access: 3,
            share_deny: 2,
        });
        b.put_stateid(&fresh).await.unwrap();
        let got = b.get_stateid(&fresh.other).await.unwrap().unwrap();
        assert_eq!(got.open, fresh.open);
        assert_eq!(b.list_stateids().await.unwrap().len(), 2);
    }

    /// Dropping the backend closes the channel; the writer's final
    /// flush must commit every op enqueued before the drop — this is
    /// the graceful-shutdown loss-window guarantee.
    #[tokio::test]
    async fn drop_flushes_pending_writes() {
        let dir = std::env::temp_dir().join(format!("f27_drop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        {
            let b = SqliteBackend::open(&path).unwrap();
            for i in 0..100u64 {
                b.enqueue_write(WriteOp::PutStateid(sid(i, 1)));
            }
            // No flush — Drop must do it.
        }
        let b2 = SqliteBackend::open(&path).unwrap();
        assert_eq!(b2.list_stateids().await.unwrap().len(), 100);
        drop(b2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Awaited writes racing a same-key enqueue stream still resolve,
    /// and their acks reflect the committed batch (superseded ops ack
    /// on the batch that subsumed them).
    #[tokio::test]
    async fn awaited_write_acks_under_coalescing() {
        let b = Arc::new(SqliteBackend::open_in_memory().unwrap());
        let mut tasks = Vec::new();
        for i in 0..64u64 {
            let b = Arc::clone(&b);
            tasks.push(tokio::spawn(async move {
                b.put_stateid(&sid(i, 1)).await.unwrap();
                b.delete_stateid(&sid(i, 0).other).await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(b.list_stateids().await.unwrap().len(), 0);
    }

    /// F27 throughput gate (informational; run with --ignored):
    /// concurrent awaited put_stateid on a DURABLE (synchronous=FULL)
    /// on-disk DB. Group commit must take this far beyond the old
    /// one-fsync-per-row ceiling (~1k/s); the B2 plan gate is ≥10k/s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn f27_writer_throughput_bench() {
        let dir = std::env::temp_dir().join(format!("f27_bench_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = Arc::new(SqliteBackend::open_durable(dir.join("state.db")).unwrap());

        let n: u64 = 20_000;
        let start = std::time::Instant::now();
        let mut tasks = Vec::new();
        for i in 0..n {
            let b = Arc::clone(&b);
            tasks.push(tokio::spawn(async move {
                b.put_stateid(&sid(i, 1)).await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let elapsed = start.elapsed();
        let ops_s = n as f64 / elapsed.as_secs_f64();
        eprintln!(
            "F27 writer: {} awaited durable puts in {:.2?} = {:.0} ops/s",
            n, elapsed, ops_s
        );
        assert_eq!(b.list_stateids().await.unwrap().len() as u64, n);
        drop(b);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// S3 tier (L2 step 10, A5/C2): eviction markers survive a reopen;
    /// rename carries a moved marker (path updated) and deletes a
    /// covered one; remove deletes the marker in the same tx.
    #[tokio::test]
    async fn tier_evicted_rows_roundtrip_and_identity_semantics() {
        use crate::state_backend::TierEvictedRow;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tier-evict.db");
        let row = |ino: u64, p: &str| TierEvictedRow {
            dev: 7,
            ino,
            key: format!("t/{}", p),
            generation: 3,
            etag: "\"e\"".into(),
            crc64_b64: "rosUhgp5mIg=".into(),
            size: 1024,
            path: p.into(),
            evicted_unix: 11,
            hydrating_unix: None,
        };
        {
            let be = SqliteBackend::open(&path).unwrap();
            be.tier_put_evicted(&row(1, "/a/moved.bin")).await.unwrap();
            be.tier_put_evicted(&row(2, "/a/covered.bin")).await.unwrap();
        }
        let be = SqliteBackend::open(&path).unwrap();
        assert_eq!(be.tier_list_evicted().await.unwrap().len(), 2, "markers survive reopen");

        // Rename: moved marker's path follows; covered marker dies.
        be.tier_apply_rename(Some((7, 1)), "/b/renamed.bin", 5, Some((7, 2)), 12)
            .await
            .unwrap();
        let rows = be.tier_list_evicted().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ino, 1);
        assert_eq!(rows[0].path, "/b/renamed.bin");

        // Remove deletes the marker.
        be.tier_apply_remove((7, 1), 13).await.unwrap();
        assert!(be.tier_list_evicted().await.unwrap().is_empty());
        be.tier_delete_evicted(7, 99).await.unwrap(); // absent is fine
    }

    /// S3 tier (L2 step 6, A7): generation rows + tombstones survive a
    /// reopen, and the transactional rename/remove semantics hold —
    /// covered generation → tombstone atomically, moved bit re-pointed
    /// with the path OVERWRITTEN.
    #[tokio::test]
    async fn tier_identity_rows_roundtrip_and_apply_semantics() {
        use crate::state_backend::{TierGenerationRow, TierTombstone};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tier-a7.db");
        let row = |ino: u64, key: &str| TierGenerationRow {
            dev: 9,
            ino,
            key: key.into(),
            generation: 4,
            etag: format!("\"e-{}\"", ino),
            crc64_b64: Some("abc=".into()),
            size: 1234,
            copy_allowed: true,
            updated_unix: 7,
        };
        {
            let b = SqliteBackend::open(&path).unwrap();
            b.tier_upsert_generation(&row(50, "t/x")).await.unwrap();
            b.tier_upsert_generation(&row(51, "t/y")).await.unwrap();
            // Rename-over: (9,50) moves onto the file (9,51) occupied.
            b.tier_apply_rename(Some((9, 50)), "/exp/y", 42, Some((9, 51)), 99)
                .await
                .unwrap();
        }
        let b = SqliteBackend::open(&path).unwrap();
        let gens = b.tier_list_generations().await.unwrap();
        assert_eq!(gens.len(), 1, "the covered generation row must be gone");
        assert_eq!(gens[0].ino, 50);
        assert_eq!(gens[0].key, "t/x", "the moved row's key changes only at re-key flush");
        assert_eq!(gens[0].crc64_b64.as_deref(), Some("abc="));
        let tombs = b.tier_list_tombstones().await.unwrap();
        assert_eq!(tombs.len(), 1);
        assert_eq!(tombs[0].key, "t/y");
        assert_eq!(tombs[0].etag.as_deref(), Some("\"e-51\""));
        let dirty = b.tier_list_dirty().await.unwrap();
        let m = dirty.iter().find(|r| r.dev == 9 && r.ino == 50).unwrap();
        assert_eq!(m.path.as_deref(), Some("/exp/y"));
        assert_eq!(m.mark_seq, 42);

        // Remove: generation → tombstone, row + bit die together.
        b.tier_apply_remove((9, 50), 100).await.unwrap();
        assert!(b.tier_list_generations().await.unwrap().is_empty());
        assert!(b
            .tier_list_tombstones()
            .await
            .unwrap()
            .iter()
            .any(|t| t.key == "t/x"));
        assert!(b.tier_list_dirty().await.unwrap().iter().all(|r| r.ino != 50));
        b.tier_delete_tombstone("t/x").await.unwrap();
        b.tier_put_tombstone(&TierTombstone { key: "t/z".into(), etag: None, created_unix: 1 })
            .await
            .unwrap();
        assert_eq!(b.tier_list_tombstones().await.unwrap().len(), 2);
    }
}
