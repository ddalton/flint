// NFSv4 COMPOUND Dispatcher
//
// This module ties everything together by:
// 1. Processing COMPOUND requests
// 2. Dispatching operations to appropriate handlers
// 3. Managing COMPOUND context (current/saved filehandles)
// 4. Building COMPOUND responses
//
// Architecture:
// - CompoundDispatcher: Main entry point for COMPOUND requests
// - Operation handlers: Session, File, I/O, Performance, Locking
// - Context tracking: Current FH, saved FH, minor version
// - Error handling: Stop on first error in COMPOUND
//
// Zero-Copy Design:
// - Operations use Arc for shared state (no copying)
// - Bytes for data transfer (reference-counted)
// - Handlers access shared managers without cloning

use crate::nfs::v4::protocol::*;
use crate::nfs::v4::compound::{CompoundRequest, CompoundResponse, CompoundContext, Operation, OperationResult, ExchangeIdResult, CreateSessionResult, SequenceResult};
use crate::nfs::v4::state::{StateManager, StateType};
use crate::nfs::v4::filehandle::FileHandleManager;
use crate::nfs::v4::operations::*;
use bytes::Bytes;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// COMPOUND dispatcher - processes COMPOUND requests
/// The MDS-local stub a fallback op resolved to (F66): `file_key` is the
/// export-relative key the pNFS handler pins placements under, `path`
/// the local stub file — the SIZE authority for proxied reads' hole
/// resolution and the set_len target after extending proxied writes.
struct StubTarget {
    file_key: String,
    path: std::path::PathBuf,
}

pub struct CompoundDispatcher {
    /// State manager (clients, sessions, stateids, leases)
    state_mgr: Arc<StateManager>,

    /// Operation handlers
    session_handler: SessionOperationHandler,
    file_handler: FileOperationHandler,
    io_handler: IoOperationHandler,
    perf_handler: PerfOperationHandler,
    lock_handler: LockOperationHandler,
    /// Held alongside `lock_handler` so the dispatcher can drive
    /// courtesy-release of expired clients' locks at COMPOUND entry
    /// (RFC 8881 §8.4.2.4). The handler keeps its own `Arc` clone
    /// for the LOCK / LOCKU / LOCKT op paths.
    lock_mgr: Arc<LockManager>,
    
    /// Optional pNFS handler (only set for pNFS MDS mode)
    /// When None: pNFS operations return NFS4ERR_NOTSUPP
    /// When Some: pNFS operations are delegated to this handler
    pnfs_handler: Option<Arc<dyn crate::pnfs::PnfsOperations>>,

    /// F68a data-path meter, cached from the pNFS handler at
    /// construction. None ⇔ not an MDS ⇔ nothing to meter.
    f68a: Option<Arc<crate::pnfs::mds::f68a_meter::DataPathMeter>>,
    /// Per-session back-channel writer registry. Populated by
    /// `BIND_CONN_TO_SESSION` (RFC 8881 §18.34) when a client opts
    /// the connection in as a callback path. Read by the callback
    /// fan-out (CB_LAYOUTRECALL on DS death, CB_RECALL on
    /// delegation timeout).
    back_channels: Arc<dashmap::DashMap<
        crate::nfs::v4::protocol::SessionId,
        Vec<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
    >>,

    /// Which TCP connections are bound to which session (RFC 8881 §2.10.3.1).
    /// The per-connection `BackChannelWriter` Arc doubles as the connection's
    /// identity (one writer per connection, held alive by the connection
    /// handler); Weak refs keep dead connections from pinning memory or
    /// recycling pointer identity while still registered. Bound at
    /// CREATE_SESSION / SEQUENCE (implicit under SP4_NONE) /
    /// BIND_CONN_TO_SESSION; checked by DESTROY_SESSION, which must reject
    /// unbound connections with NFS4ERR_CONN_NOT_BOUND_TO_SESSION (§18.37.3).
    session_bound_conns: dashmap::DashMap<
        crate::nfs::v4::protocol::SessionId,
        Vec<std::sync::Weak<crate::nfs::v4::back_channel::BackChannelWriter>>,
    >,

    /// F70: the export is read-only. Every mutating operation answers
    /// NFS4ERR_ROFS at the top of dispatch, before any handler, stateid
    /// or filesystem is consulted, and ACCESS never grants a write bit.
    ///
    /// This is the ONLY place a ROX guarantee can live. The client-side
    /// `ro` mount option is kubelet's `readonly` bit forwarded — a pod
    /// that omits `readOnly: true`, a hand mount against the Service, or
    /// a client in another cluster all reach the export read-write
    /// without it. `NfsConfig.read_only` was carried from the CSI
    /// controller to this process's config and then never read; the
    /// export was read-write for every client for as long as ROX existed.
    read_only: bool,

    /// The export's `access:` list (`nfs::export_access`): which networks
    /// may reach the export and whether read-write or read-only. Decided
    /// per connection by `peer_policy`; the answer rides in
    /// `CompoundContext::peer`. Empty = every client, read-write.
    access: crate::nfs::export_access::ExportAccess,

    /// Run `courtesy_release_expired` at the top of every COMPOUND (the
    /// default; a hub's conflict checks rely on it). The NFS proxy turns
    /// it off and reaps on a timer: it holds no locks or opens, and the
    /// scan walks every lease, once per operation, across every client
    /// node it fronts.
    reap_on_compound: bool,

    /// Refuse an EXCHANGE_ID that does not ask for SP4_MACH_CRED
    /// (`FLINT_NFS_REQUIRE_MACH_CRED`, chart `nfs.kerberos.requireMachCred`).
    /// Without it such a client gets SP4_NONE, and its session ids, in the
    /// clear under krb5i, work for any allowed principal on any connection.
    require_mach_cred: bool,

    /// pNFS Kerberos, Phase 1: a files-class LAYOUTGET from an
    /// RPCSEC_GSS call answers NFS4ERR_LAYOUTUNAVAIL, so a Kerberos
    /// client's I/O goes through the MDS under Kerberos. Our DSes do no
    /// GSS, and the Linux client then sends DS I/O as AUTH_SYS, silently
    /// (`pnfs::mds::krb5`). Off unless the MDS has a keytab.
    withhold_gss_layouts: bool,
    /// Phase 4: sign the data server filehandles of files layouts
    /// (`pnfs::ds_fh`), bound to the asking session's node. `None`: v2
    /// handles, unsigned.
    ds_fh_keys: Option<Arc<crate::pnfs::ds_fh::FhKeys>>,
}

/// One pnfs_scsi_layout4 extent as encoded on the wire (RFC 8154
/// §2.3.2). States: READ_WRITE_DATA=0, READ_DATA=1, INVALID_DATA=2,
/// NONE_DATA=3.
struct ScsiSegment {
    file_offset: u64,
    length: u64,
    storage_offset: u64,
    state: u32,
}

/// The bytes a scsi READ layout covers at least, from its offset and up
/// to EOF: `FLINT_PNFS_SCSI_READ_WINDOW`, default 1 GiB (the grant cap).
fn scsi_read_window() -> u64 {
    static WINDOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        std::env::var("FLINT_PNFS_SCSI_READ_WINDOW")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1 << 30)
    })
}

impl CompoundDispatcher {
    /// Create a new COMPOUND dispatcher (standalone NFS mode)
    pub fn new(
        fh_mgr: Arc<FileHandleManager>,
        state_mgr: Arc<StateManager>,
        lock_mgr: Arc<LockManager>,
    ) -> Self {
        Self::new_with_pnfs(fh_mgr, state_mgr, lock_mgr, None)
    }

    /// The io handler's open-fd view — the tier's writable-open probe
    /// (step 10/11: open-hot files are non-evictable).
    pub fn open_file_view(&self) -> crate::nfs::v4::operations::ioops::OpenFileView {
        self.io_handler.open_file_view()
    }

    /// F70: make the export read-only. See `read_only_refusal` for the
    /// operations this refuses; the read path is untouched.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Whether the top of every COMPOUND reaps expired clients. Off only
    /// where something else drives `courtesy_release_expired` on a timer
    /// and no conflict check needs the reap at once (the NFS proxy).
    pub fn with_reap_on_compound(mut self, on: bool) -> Self {
        self.reap_on_compound = on;
        self
    }

    pub fn reaps_on_compound(&self) -> bool {
        self.reap_on_compound
    }

    /// Make every client ask for SP4_MACH_CRED: an EXCHANGE_ID with
    /// SP4_NONE gets NFS4ERR_ACCESS (see the EXCHANGE_ID arm of
    /// `dispatch_operation_inner`). SP4_MACH_CRED is granted only under
    /// krb5i or krb5p, so with this on every client is made under
    /// integrity, by a principal that then alone may bind connections to
    /// its sessions.
    pub fn with_require_mach_cred(mut self, on: bool) -> Self {
        self.require_mach_cred = on;
        self
    }

    /// Give RPCSEC_GSS callers no files layouts (`withhold_gss_layouts`;
    /// the MDS sets it from `pnfs::mds::krb5::MdsSecEnv`). AUTH_SYS
    /// callers are untouched.
    pub fn with_gss_layouts_withheld(mut self, on: bool) -> Self {
        self.withhold_gss_layouts = on;
        self
    }

    /// Sign the data server filehandles of every files layout with `keys`
    /// (Phase 4, `pnfs::ds_fh`); a legacy pin (no file id), which can
    /// only carry the MDS's own handle, then gets no layout.
    pub fn with_ds_fh_keys(mut self, keys: Option<crate::pnfs::ds_fh::FhKeys>) -> Self {
        self.ds_fh_keys = keys.map(Arc::new);
        self
    }

    /// Whether this call's files layout is withheld: Kerberos on the MDS
    /// and the COMPOUND came under RPCSEC_GSS (its principal is
    /// `gss:<name>`, `server_v4::handle_compound`; `gss:<handle>` before
    /// the name is known). Decided per call, by the call's own flavor:
    /// a node's AUTH_SYS and Kerberos mounts of one MDS share a client.
    fn gss_layout_withheld(&self, context: &CompoundContext) -> bool {
        self.withhold_gss_layouts && context.principal.starts_with(b"gss:")
    }

    /// Whether this dispatcher refuses mutating operations (F70).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Install the export's `access:` list. Builder-style like
    /// `with_read_only`; the MDS calls it from `ExportConfig::access_policy`.
    pub fn with_export_access(mut self, access: crate::nfs::export_access::ExportAccess) -> Self {
        self.access = access;
        self
    }

    pub fn export_access(&self) -> &crate::nfs::export_access::ExportAccess {
        &self.access
    }

    /// What a connection from `peer` may do: the `access:` list's answer,
    /// with the export-wide `ro` folded in. Called once per accepted
    /// connection (`server_v4::handle_tcp_connection`) and handed to
    /// `dispatch_compound_with_cred` for every COMPOUND on it.
    pub fn peer_policy(&self, peer: std::net::IpAddr) -> crate::nfs::export_access::PeerPolicy {
        let mut p = self.access.decide(peer);
        p.read_only |= self.read_only;
        p
    }
    
    /// Create a new COMPOUND dispatcher with optional pNFS support
    pub fn new_with_pnfs(
        fh_mgr: Arc<FileHandleManager>,
        state_mgr: Arc<StateManager>,
        lock_mgr: Arc<LockManager>,
        pnfs_handler: Option<Arc<dyn crate::pnfs::PnfsOperations>>,
    ) -> Self {
        // Create operation handlers. The io handler comes first so the
        // file handler can share its open-fd view (F17b: GETATTR serves
        // renamed-over-but-open files via fstat instead of STALE).
        let pnfs_enabled = pnfs_handler.is_some();
        let session_handler = SessionOperationHandler::new(state_mgr.clone())
            .with_lock_manager(lock_mgr.clone());
        let io_handler = IoOperationHandler::new(state_mgr.clone(), fh_mgr.clone());
        let file_handler = FileOperationHandler::new(fh_mgr.clone(), pnfs_enabled)
            .with_pnfs_handler(pnfs_handler.clone())
            .with_open_files(io_handler.open_file_view())
            .with_state_mgr(state_mgr.clone());
        let perf_handler = PerfOperationHandler::new_with_pnfs(
            state_mgr.clone(),
            fh_mgr.clone(),
            pnfs_handler.clone(),
        );
        let lock_handler = LockOperationHandler::new(state_mgr.clone(), lock_mgr.clone())
            .with_fh_mgr(fh_mgr.clone());

        let this = Self {
            state_mgr,
            session_handler,
            file_handler,
            io_handler,
            perf_handler,
            lock_handler,
            lock_mgr,
            f68a: pnfs_handler.as_ref().and_then(|p| p.f68a_meter()),
            pnfs_handler,
            back_channels: Arc::new(dashmap::DashMap::new()),
            session_bound_conns: dashmap::DashMap::new(),
            read_only: false,
            access: Default::default(),
            reap_on_compound: true,
            require_mach_cred: false,
            withhold_gss_layouts: false,
            ds_fh_keys: None,
        };
        // The grant path's callback_ready (rule 7) and the MDS
        // posture refusal both live on StateManager; hand it the
        // listener-side facts it cannot know at its own construction.
        this.state_mgr
            .install_back_channels(Arc::clone(&this.back_channels));
        if let Some(pnfs) = this.pnfs_handler.as_ref() {
            this.state_mgr.set_pnfs_posture();
            // Grant rule 6's oracle rides with the posture: the two are
            // one wiring step so a posture without its rule cannot be
            // constructed (the rule fails closed without it, and a
            // silently-refusing grant path is the shape this feature
            // was inert in for a whole slice).
            let probe = Arc::clone(pnfs);
            this.state_mgr.install_layout_probe(Arc::new(move |file_key: &str| {
                probe.write_layout_holders(file_key)
            }));
        }
        this
    }

    /// Record that the compound's connection is bound to `sid`. No-op for
    /// call sites without a connection writer (unit tests, GSS init).
    fn bind_conn_to_session(
        &self,
        sid: crate::nfs::v4::protocol::SessionId,
        ctx: &CompoundContext,
    ) {
        let Some(bcw) = ctx.back_channel.as_ref() else { return };
        let mut entry = self.session_bound_conns.entry(sid).or_default();
        entry.retain(|w| w.strong_count() > 0);
        if !entry.iter().any(|w| w.as_ptr() == Arc::as_ptr(bcw)) {
            entry.push(Arc::downgrade(bcw));
        }
    }

    /// Whether the compound's connection is bound to `sid`. Compounds with
    /// no connection writer (unit tests, GSS init) are treated as bound.
    fn conn_bound_to_session(
        &self,
        sid: &crate::nfs::v4::protocol::SessionId,
        ctx: &CompoundContext,
    ) -> bool {
        let Some(bcw) = ctx.back_channel.as_ref() else { return true };
        self.session_bound_conns
            .get(sid)
            .map(|v| v.iter().any(|w| w.as_ptr() == Arc::as_ptr(bcw)))
            .unwrap_or(false)
    }

    /// SP4_MACH_CRED (RFC 8881 §18.35): `client_id`'s must_enforce ops
    /// (BIND_CONN_TO_SESSION, CREATE_SESSION, DESTROY_SESSION,
    /// DESTROY_CLIENTID) need the principal that made it. `true` when this
    /// call's principal may not send them: NFS4ERR_WRONG_CRED.
    fn wrong_mach_cred(&self, client_id: u64, ctx: &CompoundContext) -> bool {
        self.state_mgr
            .clients
            .mach_cred_principal(client_id)
            .is_some_and(|p| p != ctx.principal)
    }

    /// The client a session belongs to.
    fn session_client(&self, sid: &crate::nfs::v4::protocol::SessionId) -> Option<u64> {
        self.state_mgr.sessions.session_limits(sid).map(|s| s.client_id)
    }

    /// Read-only handle to the back-channel registry. Callers (the
    /// pNFS `CallbackManager`, future delegation recall paths) look
    /// up `Arc<BackChannelWriter>` by session id and emit callback
    /// frames. Returning the `Arc` keeps the lifetime decoupled from
    /// `&self` and lets long-lived background tasks cache it.
    /// Register one more back-channel writer for a session,
    /// idempotently. Returns true iff this writer was NOT already
    /// registered — the caller uses that to distinguish a real rebind
    /// (a reconnect after the old writer was reaped) from the same
    /// connection re-announcing itself, which is not an event and must
    /// not lower CB_PATH_DOWN.
    fn bind_back_channel(
        map: &Arc<dashmap::DashMap<
            crate::nfs::v4::protocol::SessionId,
            Vec<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
        >>,
        session: crate::nfs::v4::protocol::SessionId,
        bcw: &Arc<crate::nfs::v4::back_channel::BackChannelWriter>,
    ) -> bool {
        bcw.mark_back_channel();
        let mut entry = map.entry(session).or_default();
        if entry.iter().any(|w| Arc::ptr_eq(w, bcw)) {
            return false;
        }
        entry.push(Arc::clone(bcw));
        true
    }

    pub fn back_channels(
        &self,
    ) -> Arc<dashmap::DashMap<
        crate::nfs::v4::protocol::SessionId,
        Vec<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
    >> {
        Arc::clone(&self.back_channels)
    }

    /// Can the server actually deliver a callback to this CLIENT right
    /// now? Rule 7 of the delegation grant gate
    /// (docs/plans/nfs-delegations-design.md §4): true iff the client
    /// has at least one session with
    ///   (a) a callback program (`cb_program != 0`),
    ///   (b) a live bound back-channel writer,
    ///   (c) a credential the server can emit — AUTH_SYS or AUTH_NONE;
    ///       a GSS-only cb_sec is recognised-but-unemittable, so a
    ///       client granted state on its strength could NEVER be
    ///       recalled, and
    ///   (d) back-channel ca_maxoperations >= 2 — CB_SEQUENCE+CB_RECALL
    ///       is a two-op compound, and a channel bound at 1 (legal)
    ///       may refuse the second op with NFS4ERR_RESOURCE; refusing
    ///       the grant here beats granting and revoking at the first
    ///       conflict.
    ///
    /// In v4.1 the bound session backchannel IS the RFC-sanctioned
    /// verification (CREATE_SESSION CONN_BACK_CHAN, audit C9) — no
    /// CB_NULL probe; a channel that later lies is the recall ladder's
    /// problem. Built as ONE shared predicate deliberately: this is
    /// the same test `handle_layoutget` has never made (the known
    /// layout soft spot — the warnings at callback.rs / session.rs);
    /// wiring it in there is a ~5-line follow-up kept out of the
    /// delegation change's blast radius.
    pub fn callback_ready(&self, client_id: u64) -> bool {
        // Body moved to StateManager (the grant path in the OPEN
        // handler consults it there); the registry is installed at
        // construction.
        self.state_mgr.callback_ready(client_id)
    }

    /// Check if an opcode is a pNFS operation
    #[allow(dead_code)]
    fn is_pnfs_opcode(opcode: u32) -> bool {
        matches!(opcode,
            opcode::GETDEVICEINFO |   // 47
            opcode::GETDEVICELIST |   // 48
            opcode::LAYOUTCOMMIT |    // 49
            opcode::LAYOUTGET |       // 50
            opcode::LAYOUTRETURN      // 51
        )
    }

    /// Store an encoded COMPOUND reply against a session slot for future
    /// replay matching (RFC 8881 §15.1.10.4 exactly-once semantics).
    ///
    /// The RPC layer calls this after encoding finishes, with the exact bytes
    /// it is about to send to the client. A subsequent SEQUENCE for the same
    /// (session, slot, seqid) returns these bytes verbatim instead of
    /// re-executing the operations. The cache is per-slot; bytes are
    /// dropped on the next forward-progress SEQUENCE on the slot.
    pub fn cache_slot_reply(&self, session_id: &SessionId, slot_id: u32, bytes: Bytes) {
        let _ = self.state_mgr.sessions.get_session_mut(session_id, |s| {
            s.cache_response(slot_id, bytes.to_vec())
        });
    }

    /// Process a COMPOUND request.
    ///
    /// `principal` is the RPC-level identity of the caller (see
    /// `nfs::rpc::Auth::principal()`); EXCHANGE_ID needs it to apply the
    /// RFC 8881 §18.35.5 state machine.
    /// Convenience wrapper used by call sites that don't have a back-
    /// channel writer (unit tests, RPCSEC_GSS init paths). Equivalent
    /// to `dispatch_compound_with_back_channel(.., None)`.
    pub async fn dispatch_compound(&self, request: CompoundRequest, principal: Vec<u8>) -> CompoundResponse {
        self.dispatch_compound_with_back_channel(request, principal, None).await
    }

    /// `dispatch_compound_with_back_channel` plus the caller's AUTH_SYS
    /// (uid, gid) so file-creating ops can stamp ownership. The plain
    /// entries pass None — identical to pre-cred behavior (files owned by
    /// the server process).
    pub async fn dispatch_compound_with_cred(
        &self,
        request: CompoundRequest,
        principal: Vec<u8>,
        unix_cred: Option<(u32, u32)>,
        unix_gids: Vec<u32>,
        back_channel: Option<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
        may_splice: bool,
        peer: crate::nfs::export_access::PeerPolicy,
        gss_protected: bool,
    ) -> CompoundResponse {
        self.dispatch_compound_inner(request, principal, unix_cred, unix_gids, back_channel, may_splice, peer, gss_protected)
            .await
    }

    /// Same as `dispatch_compound` but threads the connection's writer
    /// into `CompoundContext::back_channel`. The `BIND_CONN_TO_SESSION`
    /// op pulls it out and registers it in the dispatcher's per-session
    /// back-channel registry, where the callback fan-out can find it
    /// later.
    pub async fn dispatch_compound_with_back_channel(
        &self,
        request: CompoundRequest,
        principal: Vec<u8>,
        back_channel: Option<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
    ) -> CompoundResponse {
        // `may_splice: false` — see `CompoundContext::can_splice`. Only
        // the plain-TCP reply path may splice; every other entry, this
        // one included, is safe by default rather than by a guard.
        self.dispatch_compound_inner(request, principal, None, Vec::new(), back_channel, false, Default::default(), false)
            .await
    }

    /// RFC 8881 §8.4.2.4 courtesy-release: drop every expired client's
    /// locks, then run the `StateManager` cascade that retires its
    /// sessions, stateids, delegations and the lease record itself.
    /// Returns how many clients were retired.
    ///
    /// This must be driven from TWO places, and the second one is the
    /// whole point:
    ///
    /// 1. the top of every COMPOUND, so conflict checks (LOCK,
    ///    share-deny, EXCLUSIVE4 retry) are self-healing; and
    /// 2. the periodic lease sweep, because (1) is inbound-driven and
    ///    therefore cannot reap the one case that matters — a volume
    ///    whose ONLY client is gone or partitioned. No compound ever
    ///    arrives to trigger it, so its lease sat in the map forever
    ///    and `nfs.activeLeases` never decayed. Measured on a real
    ///    cluster: 1 lease held for 770s against a 90s lease time,
    ///    dropping to 0 the instant a single compound arrived. With
    ///    `suspendWithSessions: false` that pins the share awake for
    ///    good.
    ///
    /// ONE reading of the expired set, and the record dies BEFORE the locks
    /// are stripped. Both halves of that sentence are load-bearing, and both
    /// were wrong; TLC found each as its own counterexample.
    ///
    /// ONE READING (`formal/FlintClientIdentityLeaseSilent.cfg`). This used
    /// to call `cleanup_expired()`, which re-read `get_expired_clients()` and
    /// made a SECOND, independent decision about who was expired — after
    /// this loop had already stripped locks based on the first. `renew_lease`
    /// is lock-free, so a SEQUENCE arriving in between renews the lease and
    /// the second reading no longer sees the client: locks gone, session and
    /// stateids intact, and `status_flags` hardcoded 0 so nothing told it.
    ///
    /// RECORD FIRST (`formal/FlintClientIdentityLeaseOrphan.cfg`). Stripping
    /// locks first leaves a window in which a lock can still be GRANTED to a
    /// client this sweep is about to destroy. Once it is destroyed that lock
    /// has no client, no lease, and no reaper — `remove_client_locks` is
    /// reached only by iterating expired LEASES, and this id no longer has
    /// one. The row is persisted and re-seeded at startup, so the range is
    /// denied to everyone, permanently. That is the CascadeLocks defect's
    /// failure mode reached by a second route, which is the argument for
    /// fixing the sweep rather than the site. Retiring the record first
    /// closes the window: with the client and its sessions gone, no further
    /// LOCK can be granted to that id, so nothing can arrive after the strip.
    ///
    /// Neither counterexample is reachable with one client. Both need a
    /// SECOND agent, because this runs at the top of every COMPOUND and reaps
    /// EVERY expired client rather than the caller's — with several clusters
    /// on one hub, it is the other cluster's traffic that releases this
    /// cluster's locks.
    pub fn courtesy_release_expired(&self) -> usize {
        let expired = self.state_mgr.leases.get_expired_clients();
        if expired.is_empty() {
            return 0;
        }
        self.state_mgr.cleanup_expired_ids(&expired);
        for cid in &expired {
            self.lock_mgr.remove_client_locks(*cid);
        }
        expired.len()
    }

    async fn dispatch_compound_inner(
        &self,
        request: CompoundRequest,
        principal: Vec<u8>,
        unix_cred: Option<(u32, u32)>,
        unix_gids: Vec<u32>,
        back_channel: Option<Arc<crate::nfs::v4::back_channel::BackChannelWriter>>,
        may_splice: bool,
        peer: crate::nfs::export_access::PeerPolicy,
        gss_protected: bool,
    ) -> CompoundResponse {
        debug!("COMPOUND: tag={}, operations={}", request.tag, request.operations.len());

        // RFC 8881 §8.4.2.4 courtesy-release. Run a quick lease-
        // expiration sweep at the top of every COMPOUND so that any
        // dead client's locks / share-reservations / open-state are
        // gone before this compound's gates evaluate. Conflict checks
        // (LOCK, share-deny, EXCLUSIVE4 retry, etc.) become
        // self-healing instead of leaking a dead client's state
        // forever. Cost is one O(n_clients) pass on `leases.iter()`
        // per COMPOUND — negligible at typical client counts.
        //
        // The state managers live in two places: `StateManager`
        // (clients / sessions / stateids / delegations / leases) has
        // its own `cleanup_expired()` cascade; `LockManager` is owned
        // by the dispatcher, so we drive its lock-release pass from
        // here using the same expired-client list before the
        // StateManager cascade nukes the lease records.
        //
        // Not where the caller reaps on a timer instead (`reap_on_compound`).
        if self.reap_on_compound {
            self.courtesy_release_expired();
        }

        // RFC 5661 §15.1.6 / RFC 7530 §15.1.6: reject unrecognised minor
        // versions before doing any work. Only 0 (v4.0), 1 (v4.1) and 2 (v4.2)
        // are defined; anything else MUST return NFS4ERR_MINOR_VERS_MISMATCH
        // with an empty result array.
        if request.minor_version > NFS_V4_MINOR_VERSION_2 {
            warn!("COMPOUND: rejecting unknown minor version {}", request.minor_version);
            return CompoundResponse {
                status: Nfs4Status::MinorVersMismatch,
                tag: request.tag,
                results: Vec::new(),
                raw_reply: None,
                cache_slot: None,
            };
        }

        // RFC 5661 §3.2: tag is utf8str_cs. Non-UTF-8 → NFS4ERR_INVAL with an
        // empty result array. Decode is lenient (so we can produce this clean
        // error) but the dispatcher enforces it here.
        if !request.tag_valid {
            warn!("COMPOUND: tag is not valid UTF-8");
            return CompoundResponse {
                status: Nfs4Status::Inval,
                tag: request.tag,
                results: Vec::new(),
                raw_reply: None,
                cache_slot: None,
            };
        }

        // RFC 8881 §2.10.6.1 — session-establishment / teardown operations
        // (EXCHANGE_ID, CREATE_SESSION, DESTROY_SESSION, DESTROY_CLIENTID,
        // BIND_CONN_TO_SESSION) cannot be bundled with arbitrary ops. They
        // are still permitted alongside SEQUENCE itself (a session-bound
        // compound legitimately routes them to an existing session — for
        // example, EXCHANGE_ID for a *different* client owner inside an
        // existing session, which pynfs EID1b exercises).
        //
        // The rule we enforce: if any sole-op operation is present and any
        // other op exists that is NOT a SEQUENCE, return NFS4ERR_NOT_ONLY_OP.
        fn requires_sole_op(op: &Operation) -> bool {
            matches!(op,
                Operation::ExchangeId { .. }
                | Operation::CreateSession { .. }
                | Operation::DestroySession(_)
                | Operation::DestroyClientId(_)
                | Operation::BindConnToSession { .. }
            )
        }
        let has_sole = request.operations.iter().any(requires_sole_op);
        let has_non_sequence_companion = request.operations.iter().any(
            |o| !matches!(o, Operation::Sequence { .. }) && !requires_sole_op(o),
        );
        if has_sole && (has_non_sequence_companion || request.operations.len() > 2) {
            // The "len > 2" guard catches malformed bundles like [SEQUENCE,
            // EXCHANGE_ID, CREATE_SESSION] — two sole-op ops together is
            // also a violation regardless of what else is present.
            // We don't catch single-sole + other ops where len==2 with both
            // being sole-class; rare enough to ignore for now.
            warn!("COMPOUND: session-establishment op bundled with non-SEQUENCE companions");
            return CompoundResponse {
                status: Nfs4Status::NotOnlyOp,
                tag: request.tag,
                results: Vec::new(),
                raw_reply: None,
                cache_slot: None,
            };
        }

        // RFC 8881 §2.10.6.1 / §15.1.1.1: in v4.1+, SEQUENCE (or one of the
        // sole-op ops handled above) MUST be the first op of a COMPOUND, and
        // there MUST be at most one SEQUENCE per COMPOUND. Validate up front
        // so the per-op responses encode `NFS4ERR_SEQUENCE_POS` /
        // `NFS4ERR_OP_NOT_IN_SESSION` where pynfs expects them.
        //
        // Skip this check entirely if the COMPOUND contains an
        // Operation::BadXdr or Operation::Unsupported — those carry their
        // own RFC-mandated error replies (BADXDR, OP_ILLEGAL, NOTSUPP) that
        // the per-op encoder needs to surface, and the malformed op might
        // have been *intended* to be a SEQUENCE (it just didn't decode).
        let has_decode_error = request.operations.iter().any(|o| {
            matches!(o, Operation::BadXdr(_) | Operation::Unsupported(_))
        });
        // When a compound starts with a valid SEQUENCE but repeats one
        // later, the ops BEFORE the misplaced SEQUENCE must still run and
        // produce per-op results — clients read resarray[0] for the leading
        // SEQUENCE's result (pynfs SEQ2 crashes on an empty resarray). The
        // misplaced op itself gets the SEQUENCE_POS error in the main loop.
        let mut sequence_pos_at: Option<usize> = None;
        if request.minor_version >= NFS_V4_MINOR_VERSION_1 && !has_sole && !has_decode_error {
            let mut sequence_seen = false;
            let mut first_misplaced_seq: Option<usize> = None;
            let mut op_not_in_session = false;
            for (idx, op) in request.operations.iter().enumerate() {
                let is_seq = matches!(op, Operation::Sequence { .. });
                if is_seq {
                    if idx != 0 || sequence_seen {
                        first_misplaced_seq.get_or_insert(idx);
                    }
                    sequence_seen = true;
                } else if !sequence_seen {
                    // A non-SEQUENCE op with no preceding SEQUENCE in a
                    // v4.1 compound is OP_NOT_IN_SESSION.
                    op_not_in_session = true;
                }
            }
            if let Some(idx) = first_misplaced_seq {
                if op_not_in_session {
                    // No valid leading SEQUENCE either — nothing may run
                    // outside a session, so keep the results-less reply.
                    warn!("COMPOUND: SEQUENCE not first → SEQUENCE_POS");
                    return CompoundResponse {
                        status: Nfs4Status::SequencePos,
                        tag: request.tag,
                        results: Vec::new(),
                        raw_reply: None,
                        cache_slot: None,
                    };
                }
                warn!("COMPOUND: duplicated SEQUENCE at op {} → SEQUENCE_POS", idx);
                sequence_pos_at = Some(idx);
            } else if op_not_in_session && !request.operations.is_empty() {
                warn!("COMPOUND: op without preceding SEQUENCE → OP_NOT_IN_SESSION");
                return CompoundResponse {
                    status: Nfs4Status::OpNotInSession,
                    tag: request.tag,
                    results: Vec::new(),
                    raw_reply: None,
                    cache_slot: None,
                };
            }
        }

        // Create context, seeding with the RPC-level principal.
        let mut context = CompoundContext::with_principal(request.minor_version, principal);
        context.can_splice = may_splice;
        context.unix_cred = unix_cred;
        context.unix_gids = unix_gids;
        // Stash the connection's back-channel writer so the
        // BIND_CONN_TO_SESSION arm can register it later in the
        // dispatcher's per-session back-channel table.
        context.back_channel = back_channel;
        // What this connection's peer may do to the export (decided once
        // per connection; see `peer_policy`).
        context.peer = peer;
        context.gss_protected = gss_protected;

        // Process operations sequentially
        let mut results = Vec::new();
        let mut final_status = Nfs4Status::Ok;

        // RFC 8881 §18.36.4 ca_maxoperations enforcement. We can only check
        // it after the SEQUENCE op identifies the session, but the spec
        // says the violation is reported on the *first* op past the limit
        // (typically GETATTR / PUTROOTFH following the SEQUENCE). We snapshot
        // the limit when we see SEQUENCE and short-circuit the loop if the
        // total op count is over.
        let total_ops = request.operations.len();
        // Snapshot the original wire size for §18.46.4 REQ_TOO_BIG
        // checking after SEQUENCE binds the session below.
        let request_wire_size = request.wire_size;

        // The idle signal. One scan of the op list per COMPOUND, before
        // the list is consumed by the loop below — a bare SEQUENCE
        // renewal or an attribute poll leaves the clock untouched, so a
        // mounted-but-unused volume can still go idle. See
        // `crate::nfs::activity` for what counts and why.
        crate::nfs::activity::note_compound(&request.operations);

        for (i, operation) in request.operations.into_iter().enumerate() {
            debug!("COMPOUND[{}]: Processing operation: {:?}", i, operation);

            // Misplaced SEQUENCE (validated above): emit its per-op error
            // WITHOUT dispatching — running it would corrupt the slot's
            // replay cache — and stop the compound here.
            if sequence_pos_at == Some(i) {
                final_status = Nfs4Status::SequencePos;
                results.push(OperationResult::Sequence(Nfs4Status::SequencePos, None));
                break;
            }

            // Log pNFS operations with high visibility
            match &operation {
                Operation::LayoutGet { .. } => {
                    debug!("🔴🔴🔴 ABOUT TO DISPATCH LAYOUTGET OPERATION 🔴🔴🔴");
                }
                Operation::GetDeviceInfo { .. } => {
                    debug!("🔴🔴🔴 ABOUT TO DISPATCH GETDEVICEINFO OPERATION 🔴🔴🔴");
                }
                _ => {}
            }

            // Dispatch operation
            let result = self.dispatch_operation(operation, &mut context).await;

            // RFC 8881 §18.36.4 + §18.46.4: per-session limits the client
            // negotiated at CREATE_SESSION. Both fire only after SEQUENCE
            // has bound a session.
            //
            //   * `ca_maxoperations` (TOO_MANY_OPS) — first op past the
            //     limit emits the sentinel.
            //   * `ca_maxrequestsize` (REQ_TOO_BIG) — total wire size of
            //     this COMPOUND's args > what the session said it could
            //     accept. `wire_size == 0` means the caller didn't plumb
            //     the length (older test fixtures); skip the check then.
            if let Some(sid) = context.session_id {
                if let Some(s) = self.state_mgr.sessions.session_limits(&sid) {
                    if total_ops as u32 > s.fore_chan_maxops && i + 1 > s.fore_chan_maxops as usize {
                        warn!("COMPOUND: total_ops {} > ca_maxoperations {} → TOO_MANY_OPS",
                              total_ops, s.fore_chan_maxops);
                        final_status = Nfs4Status::TooManyOps;
                        results.push(OperationResult::Unsupported {
                            opcode: 0,
                            status: Nfs4Status::TooManyOps,
                        });
                        break;
                    }
                    if request_wire_size > 0
                        && request_wire_size > s.fore_chan_maxrequestsize as usize
                    {
                        warn!(
                            "COMPOUND: wire_size {} > ca_maxrequestsize {} → REQ_TOO_BIG",
                            request_wire_size, s.fore_chan_maxrequestsize,
                        );
                        // Push the just-dispatched result first so the
                        // SEQUENCE op's own result lands at results[0]
                        // (clients index by op position to read SEQUENCE's
                        // sr_status). Then push the REQ_TOO_BIG sentinel.
                        results.push(result);
                        results.push(OperationResult::Unsupported {
                            opcode: 0,
                            status: Nfs4Status::ReqTooBig,
                        });
                        final_status = Nfs4Status::ReqTooBig;
                        return CompoundResponse {
                            status: final_status,
                            tag: request.tag,
                            results,
                            raw_reply: None,
                            cache_slot: context.cache_slot,
                        };
                    }
                }
            }

            // RFC 8881 §2.10.6.2 exactly-once: SEQUENCE detected an exact
            // resend with a cached reply on the slot. Stop touching state and
            // hand the cached bytes back verbatim. context.replay_reply was
            // populated by the SEQUENCE handler before it returned.
            if context.replay_reply.is_some() {
                debug!("COMPOUND[{}]: SEQUENCE replay short-circuit", i);
                return CompoundResponse {
                    status: Nfs4Status::Ok,
                    tag: request.tag,
                    results: Vec::new(),
                    // A cached replay is one exact buffer by definition.
                    raw_reply: context.replay_reply.take().map(|b| vec![b.into()]),
                    cache_slot: None,
                };
            }

            // Check status
            let status = result.status();
            if status != Nfs4Status::Ok {
                debug!("COMPOUND[{}]: Operation failed with status {:?}", i, status);
                final_status = status;
                results.push(result);
                break; // Stop on first error
            }

            results.push(result);
        }

        // RFC 8881 §18.46.4: enforce the session's ca_maxresponsesize.
        // We measure the actual encoded reply (cheap — one extra
        // encode pass and only on the rare oversize path) rather than
        // estimating per-op result sizes. If oversize, we replace
        // raw_reply with the encoded form of a stripped-down response
        // (status=REP_TOO_BIG plus a single REP_TOO_BIG sentinel
        // result). Linux clients honour this and re-issue with
        // smaller bs / fewer ops; pynfs's CSESS26 negotiates a
        // 400-byte cap to exercise the gate.
        // RFC 8881 §18.46.4: enforce ca_maxresponsesize. Encode-then-
        // measure is one extra encode pass on the rare oversize case;
        // estimating per-op result sizes up-front would be brittle for
        // a small win.
        if let Some(sid) = context.session_id {
            if let Some(s) = self.state_mgr.sessions.session_limits(&sid) {
                let max = s.fore_chan_maxresponsesize as usize;
                if max > 0 {
                    let cache_slot = context.cache_slot;
                    // The oversize path below rebuilds a stripped reply
                    // from the FIRST result only — the SEQUENCE result,
                    // kept so the client can still read sr_status. So
                    // capture just that one and MOVE the rest into the
                    // trial rather than cloning the whole vector.
                    //
                    // `context.session_id` is set in exactly one place
                    // (the SEQUENCE arm), so reaching here means op 0 was
                    // a successful SEQUENCE and `first` is its result.
                    // Matching on the variant rather than taking
                    // `results[0]` blindly keeps that assumption checked:
                    // a payload-bearing result must never be duplicated
                    // here, and a future pipe-backed READ payload could
                    // not be cloned at all.
                    let first = match results.first() {
                        Some(OperationResult::Sequence(st, sr)) => {
                            Some(OperationResult::Sequence(*st, sr.clone()))
                        }
                        _ => None,
                    };
                    let trial = CompoundResponse {
                        status: final_status,
                        tag: request.tag.clone(),
                        results,
                        raw_reply: None,
                        cache_slot,
                    };
                    // Measured via the SEGMENTED encoder, which produces
                    // byte-identical output (asserted by
                    // `segments_match_the_flattened_encoding`) and
                    // therefore an identical length — but leaves a READ
                    // payload as the `Bytes` the I/O layer produced
                    // instead of memcpy-ing it into a buffer that exists
                    // only to be measured and dropped.
                    //
                    // THIS is where every reply is encoded. The bytes
                    // are carried out as `raw_reply` below, so the RPC
                    // layer's own encode short-circuits to them — which
                    // is why segmenting only the RPC layer achieved
                    // exactly nothing (measured 0.989x, i.e. noise):
                    // `encode_segments` there saw `raw_reply: Some(..)`
                    // and handed back the already-flattened buffer.
                    //
                    // A profile (2026-08-28, lima, 997 Hz cpu-clock) put
                    // this call at 2.96% of the whole system while the
                    // server ran at 40% of it — the largest single
                    // `memcpy` caller in the process.
                    let measured = trial.encode_segments();
                    let measured_len: usize = measured.iter().map(|b| b.len()).sum();
                    if measured_len > max {
                        warn!(
                            "COMPOUND: encoded reply {} > ca_maxresponsesize {} → REP_TOO_BIG",
                            measured_len, max,
                        );
                        // Keep the SEQUENCE result first so the client
                        // can still read sr_status (pynfs CSESS26 indexes
                        // by op position). Replace everything after with
                        // a single REP_TOO_BIG sentinel.
                        let mut stripped_results = Vec::new();
                        if let Some(f) = first {
                            stripped_results.push(f);
                        }
                        stripped_results.push(OperationResult::Unsupported {
                            opcode: 0,
                            status: Nfs4Status::RepTooBig,
                        });
                        let stripped = CompoundResponse {
                            status: Nfs4Status::RepTooBig,
                            tag: request.tag.clone(),
                            results: stripped_results,
                            raw_reply: None,
                            cache_slot,
                        };
                        let stripped_bytes = stripped.encode();
                        return CompoundResponse {
                            status: Nfs4Status::RepTooBig,
                            tag: request.tag,
                            results: Vec::new(),
                            raw_reply: Some(vec![stripped_bytes.into()]),
                            cache_slot,
                        };
                    }
                    return CompoundResponse {
                        status: final_status,
                        tag: request.tag,
                        results: Vec::new(),
                        raw_reply: Some(measured),
                        cache_slot,
                    };
                }
            }
        }
        CompoundResponse {
            status: final_status,
            tag: request.tag,
            results,
            raw_reply: None,
            cache_slot: context.cache_slot,
        }
    }

    /// Dispatch a single operation, then honor the tier's pre-ack
    /// contract (L2 step 2, design review A3 / finding C1): if the op
    /// queued dirty marks, they must be DURABLE before its reply
    /// exists. On a failed durable write the successful result is
    /// doctored to an error — a stable ack whose dirty bit could
    /// vanish in a crash is exactly the data-loss path C1 confirmed.
    ///
    /// The drain runs even when the op itself failed (SETATTR applies
    /// attrs partially: the size may have landed before a later attr
    /// errored) — only the doctoring is conditional on success.
    async fn dispatch_operation(
        &self,
        operation: Operation,
        context: &mut CompoundContext,
    ) -> OperationResult {
        let result = self.dispatch_operation_inner(operation, context).await;
        if crate::tier::capture::enabled()
            && (crate::tier::capture::has_pending() || crate::tier::identity::has_pending())
        {
            if let Err(e) =
                crate::tier::durable::drain_pending(&self.state_mgr.backend()).await
            {
                if result.status() == Nfs4Status::Ok {
                    error!(
                        "tier: durable dirty mark FAILED — refusing the ack (A3): {}",
                        e
                    );
                    return Self::tier_unacked(result);
                }
                warn!("tier: durable dirty mark failed on an already-failed op (retries next op): {}", e);
            }
        }
        result
    }

    /// The error form of each result whose operation can queue tier
    /// marks. The namespace arms are NOT hypothetical: CREATE queues
    /// `capture::note_path` for the regular files it makes, and
    /// REMOVE/RENAME queue identity tombstones — this function's old
    /// comment claimed "the queue only fills from the arms below" while
    /// those three fell through `other` unchanged, so a failed durable
    /// drain still let their NFS4_OK escape. An ACKed CREATE with no
    /// dirty row is never flushed (absent from every manifest and
    /// restore); an ACKed REMOVE/RENAME with a lost tombstone can
    /// resurrect the deleted generation on a later import — precisely
    /// the silent-divergence class the A3 pre-ack contract exists to
    /// kill. LINK carries no mark today but is doctored defensively:
    /// it mutates the namespace, and the cost of a spurious IO on a
    /// drain failure is nothing next to the cost of this list going
    /// stale a second time.
    fn tier_unacked(result: OperationResult) -> OperationResult {
        match result {
            OperationResult::Write(..) => OperationResult::Write(Nfs4Status::Io, None),
            OperationResult::SetAttr(..) => OperationResult::SetAttr(Nfs4Status::Io, vec![]),
            OperationResult::Open(..) => OperationResult::Open(Nfs4Status::Io, None),
            OperationResult::Allocate(_) => OperationResult::Allocate(Nfs4Status::Io),
            OperationResult::Deallocate(_) => OperationResult::Deallocate(Nfs4Status::Io),
            OperationResult::Copy(..) => OperationResult::Copy(Nfs4Status::Io, None),
            OperationResult::Clone(_) => OperationResult::Clone(Nfs4Status::Io),
            OperationResult::Create(..) => OperationResult::Create(Nfs4Status::Io, None, vec![]),
            OperationResult::Remove(..) => OperationResult::Remove(Nfs4Status::Io, None),
            OperationResult::Rename(..) => OperationResult::Rename(Nfs4Status::Io, None, None),
            OperationResult::Link(..) => OperationResult::Link(Nfs4Status::Io, None),
            other => other,
        }
    }

    /// Dispatch a single operation to the appropriate handler
    async fn dispatch_operation_inner(
        &self,
        operation: Operation,
        context: &mut CompoundContext,
    ) -> OperationResult {
        // An operation that does not exist in the negotiated minor version
        // is illegal, not merely unimplemented (RFC 8881 §2.6, §15.2).
        //
        // Without this the server routes NFSv4.2 opcodes purely by opcode
        // NUMBER: compound.rs decodes them unconditionally, the match below
        // dispatches them, and the only minor-version check in this file
        // rejects `> 2`. So the pNFS MDS mount's `minorversion=1` (set in
        // main.rs, with no StorageClass override) was protecting the 4.2
        // handlers only by CLIENT CONVENTION — one hand-mount against the
        // MDS Service port reached every one of them. This makes it a
        // server property.
        if context.minor_version < NFS_V4_MINOR_VERSION_2 {
            if let Some(opcode) = minor_version_2_opcode(&operation) {
                warn!(
                    "NFSv4.2 opcode {} arrived in a minorversion={} COMPOUND → OP_ILLEGAL",
                    opcode, context.minor_version
                );
                return OperationResult::Unsupported {
                    opcode,
                    status: Nfs4Status::OpIllegal,
                };
            }
        }

        // A peer outside every network of the export's `access:` list has
        // no access to the export (`nfs::export_access`): the operations
        // that introduce a filehandle answer NFS4ERR_ACCESS, and without a
        // current filehandle nothing downstream can reach a file. Session
        // operations are served as before — the session is the server's;
        // the export is what is refused, as with knfsd.
        if context.peer.denied {
            if let Some((name, refused)) = denied_peer_refusal(&operation) {
                debug!("peer outside the export's access list: {} refused with NFS4ERR_ACCESS", name);
                return refused;
            }
        }

        // F70: a read-only export refuses every mutating operation here,
        // ahead of the handlers, so no stateid, share reservation, tier
        // mark or filesystem call is ever made on its behalf. Read-only is
        // the export's `ro` (every client) OR this connection's network's
        // `permissions: ro`.
        if self.read_only || context.peer.read_only {
            if let Some((name, refused)) = read_only_refusal(&operation) {
                debug!("read-only export: {} refused with NFS4ERR_ROFS", name);
                return refused;
            }
        }

        // Only the nodes the volume is attached to may make or use its
        // clients and sessions (`nfs::node_authz`, off by default).
        if let Some(nodes) = crate::nfs::node_authz::global() {
            if let Some(refused) = self.unattached_refusal(nodes, &operation, context) {
                return refused;
            }
        }
        // On a pNFS MDS, each volume only to the nodes it is attached to:
        // a name looked up, opened, made, removed, renamed or linked at
        // the export root is a volume (`nfs::node_authz::VolumeNodes`).
        // PUTFH and RESTOREFH are checked in their arms below.
        if let Some(volumes) = crate::nfs::node_authz::volumes() {
            if let Some(refused) = self.unattached_volume_refusal(volumes, &operation, context) {
                return refused;
            }
        }

        match operation {
            // Session operations (NFSv4.1)
            Operation::ExchangeId { clientowner, flags, state_protect, sp4_must_allow, impl_id } => {
                // FLINT_NFS_REQUIRE_MACH_CRED: no SP4_NONE clients. An
                // SP4_NONE session is bound to whatever connection uses it
                // first (RFC 8881 §2.10.3.1), so its id, seen on the wire,
                // is the session. The Linux client asks for SP4_MACH_CRED
                // whenever rpc.gssd runs; one that does not (no gssd, a
                // downgraded or another client) is refused here. One that
                // asks without integrity gets INVAL from the handler, falls
                // back to SP4_NONE, and is refused then. SP4_SSV keeps its
                // own answer (ENCR_ALG_UNSUPP).
                //
                // NFS4ERR_ACCESS: RFC 8881 has no error for "state
                // protection required" (§15.2 lists neither ACCESS nor
                // PERM for EXCHANGE_ID; §18.35.5 uses PERM for an
                // unauthorized principal's update). ACCESS is what this
                // server already answers an EXCHANGE_ID it will not serve
                // (an unattached node, `unattached_refusal`), and the Linux
                // client fails the mount with it. INVAL would be wrong: to a
                // client that asked for SP4_MACH_CRED it means "try
                // SP4_NONE".
                if self.require_mach_cred && state_protect == 0 {
                    warn!(
                        "EXCHANGE_ID refused: {} asked for SP4_NONE, and SP4_MACH_CRED is required \
                         ({})",
                        String::from_utf8_lossy(&context.principal),
                        crate::nfs::v4::operations::session::REQUIRE_MACH_CRED_ENV,
                    );
                    return OperationResult::ExchangeId(Nfs4Status::Access, None);
                }
                // Parse impl_id into ClientImplId struct
                // impl_id is optional client implementation details (domain, name, date)
                // For now, we leave it as None since it's purely informational
                // Proper implementation would require XDR decoding of the impl_id bytes
                let client_impl_id = if impl_id.is_empty() {
                    None
                } else {
                    // TODO: Implement proper XDR decoding of impl_id
                    // For now, just log that we received it but don't parse it
                    debug!("Received client impl_id ({} bytes), but parsing not yet implemented", impl_id.len());
                    None
                };

                let op = ExchangeIdOp {
                    client_owner: clientowner.id,
                    verifier: clientowner.verifier,
                    flags,
                    state_protect,
                    sp4_must_allow,
                    client_impl_id,
                };
                let res = self.session_handler.handle_exchange_id(op, context);
                if res.status == Nfs4Status::Ok {
                    // A pNFS-enabled dispatcher IS the MDS, so advertise the
                    // MDS role (RFC 8881 §18.35.3) — without EXCHGID4_FLAG_
                    // USE_PNFS_MDS the client never asks for a layout and
                    // every read/write goes through the metadata server.
                    //
                    // This lives here rather than in the MDS's RPC layer
                    // because it was the ONLY behavioural difference between
                    // that layer and the standalone one; keeping it here is
                    // what lets both share a single serving path.
                    let flags = if self.pnfs_handler.is_some() {
                        crate::pnfs::exchange_id::set_pnfs_mds_flags(res.flags)
                    } else {
                        res.flags
                    };
                    OperationResult::ExchangeId(res.status, Some(ExchangeIdResult {
                        clientid: res.clientid,
                        sequenceid: res.sequenceid,
                        flags,
                        mach_cred: res.mach_cred,
                        server_owner: res.server_owner,
                        server_scope: res.server_scope,
                    }))
                } else {
                    OperationResult::ExchangeId(res.status, None)
                }
            }

            Operation::CreateSession { clientid, sequence, flags, fore_chan_attrs, back_chan_attrs, cb_program, cb_sec } => {
                if self.wrong_mach_cred(clientid, context) {
                    warn!("CREATE_SESSION: client {clientid} is SP4_MACH_CRED and this is not its principal → WRONG_CRED");
                    return OperationResult::CreateSession(Nfs4Status::WrongCred, None);
                }
                let op = CreateSessionOp {
                    clientid,
                    sequence,
                    flags,
                    fore_chan_attrs: fore_chan_attrs.clone(),
                    back_chan_attrs: back_chan_attrs.clone(),
                    cb_program,
                    cb_sec: cb_sec.clone(),
                };
                let res = self.session_handler.handle_create_session(op, context);
                if res.status == Nfs4Status::Ok {
                    // RFC 8881 §18.36.3: if the client set
                    // `CREATE_SESSION4_FLAG_CONN_BACK_CHAN` in
                    // csa_flags, the same TCP connection acts as the
                    // session's back-channel — equivalent to a
                    // BIND_CONN_TO_SESSION(BACK) on the current
                    // connection. Linux's NFSv4.1 client uses this
                    // path on every fresh mount and never sends a
                    // separate BIND_CONN_TO_SESSION, so this is the
                    // only place the binding is ever established.
                    //
                    // C9: register the writer iff the reply ECHOED the
                    // flag (`back_chan_bound`), not merely because the
                    // client asked. Registering without echoing was the
                    // whole defect: the server queued callbacks on a
                    // connection the client had never been told was a
                    // back channel, so every CB_LAYOUTRECALL came back
                    // BADSESSION at CB_SEQUENCE. Reading the decision
                    // off `res` keeps the promise and the plumbing from
                    // ever disagreeing again.
                    if res.back_chan_bound {
                        if let Some(bcw) = context.back_channel.as_ref() {
                            if Self::bind_back_channel(&self.back_channels, res.sessionid, bcw) {
                                self.state_mgr.note_back_channel_bound(&res.sessionid);
                            }
                            info!(
                                "CREATE_SESSION: back channel ACCEPTED for session {:?} — \
                                 csr_flags echoes CONN_BACK_CHAN, callbacks will use this connection",
                                res.sessionid,
                            );
                        }
                    } else if flags & 0x0000_0002 != 0 {
                        // Asked for, not granted: the only way here is a
                        // dispatch with no writer (unit test / in-process).
                        // Worth a line, because a client in this state will
                        // never receive a layout recall.
                        warn!(
                            "CREATE_SESSION: client requested CONN_BACK_CHAN but no back-channel \
                             writer is available for session {:?} — recalls cannot be delivered",
                            res.sessionid,
                        );
                    }
                    // CREATE_SESSION binds its connection to the new
                    // session (RFC 8881 §18.36.3).
                    self.bind_conn_to_session(res.sessionid, context);
                    OperationResult::CreateSession(res.status, Some(CreateSessionResult {
                        sessionid: res.sessionid,
                        sequenceid: res.sequence,
                        flags: res.flags,
                        fore_chan_attrs: res.fore_chan_attrs,
                        back_chan_attrs: res.back_chan_attrs,
                    }))
                } else {
                    OperationResult::CreateSession(res.status, None)
                }
            }

            Operation::Sequence { sessionid, sequenceid, slotid, highest_slotid, cachethis } => {
                // Session binding. An SP4_MACH_CRED client's sessions are
                // used only on connections bound to them (by
                // CREATE_SESSION, or by BIND_CONN_TO_SESSION, which needs
                // its machine credential), as knfsd: a session id seen on
                // the wire is no use from another connection. The client
                // answers by binding the connection. Checked before the
                // slot, so a refused call changes nothing.
                if let Some(cid) = self.session_client(&sessionid) {
                    if self.state_mgr.clients.mach_cred_principal(cid).is_some()
                        && !self.conn_bound_to_session(&sessionid, context)
                    {
                        warn!(
                            "SEQUENCE: session {:?} is SP4_MACH_CRED and not bound to this \
                             connection → CONN_NOT_BOUND_TO_SESSION",
                            sessionid,
                        );
                        return OperationResult::Sequence(Nfs4Status::ConnNotBoundToSession, None);
                    }
                }
                let op = SequenceOp {
                    sessionid,
                    sequenceid,
                    slotid,
                    highest_slotid,
                    cache_this: cachethis,
                };
                let res = self.session_handler.handle_sequence(op, context);
                if res.status == Nfs4Status::Ok {
                    // Store session_id in context for subsequent operations
                    context.session_id = Some(res.sessionid);
                    // A successful SEQUENCE implicitly binds the connection
                    // to the session (RFC 8881 §2.10.3.1, SP4_NONE).
                    self.bind_conn_to_session(res.sessionid, context);

                    // sr_status_flags: the client's pending SEQ4_STATUS_*
                    // bits (RFC 8881 §18.46.3). This was hardcoded 0 —
                    // which is how a lease sweep once stripped a client's
                    // locks with the client never told (the LeaseSilent
                    // counterexample), and would have made every future
                    // delegation revocation silent: a revoked holder
                    // sends no I/O RPCs, so its lease-renewal SEQUENCE
                    // is the ONLY place the news can ride.
                    let status_flags = match self
                        .state_mgr
                        .sessions
                        .session_limits(&res.sessionid)
                    {
                        Some(s) => {
                            // Holder-evidence delivery bookkeeping
                            // (design §6): this NEW SEQUENCE both
                            // carries the pre-armed bit and, by
                            // advancing its slot, acknowledges the
                            // earlier reply that carried it.
                            if res.status == Nfs4Status::Ok {
                                self.state_mgr.note_seq4_delivery(
                                    s.client_id,
                                    res.sessionid,
                                    res.slotid,
                                    res.sequenceid,
                                );
                            }
                            self.state_mgr.seq_flags(s.client_id)
                        }
                        None => 0,
                    };
                    OperationResult::Sequence(res.status, Some(SequenceResult {
                        sessionid: res.sessionid,
                        sequenceid: res.sequenceid,
                        slotid: res.slotid,
                        highest_slotid: res.highest_slotid,
                        target_highest_slotid: res.target_highest_slotid,
                        status_flags,
                    }))
                } else {
                    OperationResult::Sequence(res.status, None)
                }
            }

            Operation::DestroySession(sessionid) => {
                if self.session_client(&sessionid).is_some_and(|c| self.wrong_mach_cred(c, context)) {
                    warn!("DESTROY_SESSION: SP4_MACH_CRED session, not its principal → WRONG_CRED");
                    return OperationResult::DestroySession(Nfs4Status::WrongCred);
                }
                // RFC 8881 §18.37.3: DESTROY_SESSION must arrive on a
                // connection bound to the session (pynfs DSESS9001). Only
                // gate sessions that exist — unknown ids stay BADSESSION.
                if self.state_mgr.sessions.has_session(&sessionid)
                    && !self.conn_bound_to_session(&sessionid, context)
                {
                    warn!(
                        "DESTROY_SESSION: connection not bound to session {:?} → CONN_NOT_BOUND_TO_SESSION",
                        sessionid,
                    );
                    return OperationResult::DestroySession(
                        Nfs4Status::ConnNotBoundToSession,
                    );
                }
                let op = DestroySessionOp { sessionid };
                let res = self.session_handler.handle_destroy_session(op);
                if res.status == Nfs4Status::Ok {
                    self.session_bound_conns.remove(&sessionid);
                }
                OperationResult::DestroySession(res.status)
            }

            Operation::BindConnToSession { sessionid, dir, use_conn_in_rdma_mode } => {
                info!("BIND_CONN_TO_SESSION: sessionid={:?}, dir={}", sessionid, dir);
                if self.session_client(&sessionid).is_some_and(|c| self.wrong_mach_cred(c, context)) {
                    warn!("BIND_CONN_TO_SESSION: SP4_MACH_CRED session, not its principal → WRONG_CRED");
                    return OperationResult::BindConnToSession(
                        Nfs4Status::WrongCred,
                        None,
                        dir,
                        use_conn_in_rdma_mode,
                    );
                }
                if self.state_mgr.sessions.has_session(&sessionid) {
                    info!("BIND_CONN_TO_SESSION: Session found, binding connection");
                    self.bind_conn_to_session(sessionid, context);
                    // RFC 5661 §2.10.3.1 conn_dir values:
                    //   1 = FORE (forward only — default if BCTS isn't called)
                    //   2 = BACK (the new bit we care about: server may
                    //       send callbacks on this connection)
                    //   3 = BOTH (forward + back on the same connection)
                    // Linux's NFS client uses BOTH for v4.1 mounts so a
                    // single TCP can carry both directions. We register
                    // the writer for BACK and BOTH; FORE leaves the
                    // existing registration alone.
                    const CDFC_BACK: u32 = 2;
                    const CDFC_BOTH: u32 = 3;
                    if dir == CDFC_BACK || dir == CDFC_BOTH {
                        if let Some(bcw) = context.back_channel.as_ref() {
                            if Self::bind_back_channel(&self.back_channels, sessionid, bcw) {
                                self.state_mgr.note_back_channel_bound(&sessionid);
                            }
                            info!(
                                "BIND_CONN_TO_SESSION: registered back-channel writer for session {:?}",
                                sessionid,
                            );
                        } else {
                            warn!(
                                "BIND_CONN_TO_SESSION: dir={} requested back-channel but no writer is plumbed for this connection — callbacks will silently fail",
                                dir,
                            );
                        }
                    }
                    OperationResult::BindConnToSession(
                        Nfs4Status::Ok,
                        Some(sessionid),
                        dir,
                        use_conn_in_rdma_mode,
                    )
                } else {
                    warn!("BIND_CONN_TO_SESSION: Session {:?} not found", sessionid);
                    OperationResult::BindConnToSession(
                        Nfs4Status::BadSession,
                        None,
                        dir,
                        use_conn_in_rdma_mode,
                    )
                }
            }

            Operation::DestroyClientId(clientid) => {
                // RFC 5661 §18.50: DESTROY_CLIENTID has two error paths.
                //   * clientid does not exist → NFS4ERR_STALE_CLIENTID
                //   * clientid exists but has live sessions → NFS4ERR_CLIENTID_BUSY
                // The op is intended only to destroy *unused* client records.
                if self.state_mgr.clients.get_client(clientid).is_none() {
                    warn!("DESTROY_CLIENTID: unknown clientid {}", clientid);
                    return OperationResult::DestroyClientId(Nfs4Status::StaleClientId);
                }
                if self.wrong_mach_cred(clientid, context) {
                    warn!("DESTROY_CLIENTID: client {clientid} is SP4_MACH_CRED, not its principal → WRONG_CRED");
                    return OperationResult::DestroyClientId(Nfs4Status::WrongCred);
                }
                // §18.50.3 says "any state", not "any session". The gate
                // checked sessions alone, and `remove_client` reaches only
                // what ClientManager owns — the record, the owner index,
                // the lease, the persisted row. So a client with no
                // session but live opens, locks or delegations was
                // destroyed and every one of those rows orphaned: a lock
                // denying its range to everyone, naming a clientid the
                // server can no longer resolve, whose holder cannot
                // release it because its stateid went too.
                //
                // Counted rather than cascaded on purpose. DESTROY_CLIENTID
                // is defined to destroy an UNUSED client record; a client
                // with state is a client whose peer should be doing this
                // properly, and answering BUSY tells it so. Silently
                // reaping the state here would make the op a remote
                // "discard this client's locks" primitive.
                let active_sessions = self.state_mgr.sessions.get_client_sessions(clientid);
                if !active_sessions.is_empty() {
                    warn!("DESTROY_CLIENTID: clientid {} has {} active session(s) → CLIENTID_BUSY",
                          clientid, active_sessions.len());
                    return OperationResult::DestroyClientId(Nfs4Status::ClientIdBusy);
                }
                let stateids = self.state_mgr.stateids.count_for_client(clientid);
                let locks = self.lock_mgr.lock_count_for_client(clientid);
                let delegations = self.state_mgr.delegations.count_for_client(clientid);
                if stateids > 0 || locks > 0 || delegations > 0 {
                    warn!(
                        "DESTROY_CLIENTID: clientid {} still holds {} stateid(s), {} lock(s), \
                         {} delegation(s) → CLIENTID_BUSY",
                        clientid, stateids, locks, delegations
                    );
                    return OperationResult::DestroyClientId(Nfs4Status::ClientIdBusy);
                }
                self.state_mgr.clients.remove_client(clientid);
                info!("DESTROY_CLIENTID: clientid={} destroyed", clientid);
                OperationResult::DestroyClientId(Nfs4Status::Ok)
            }

            Operation::TestStateId(stateids) => {
                // TEST_STATEID tests if stateids are valid
                // Per RFC 5661 Section 18.48
                debug!("TEST_STATEID: testing {} stateids", stateids.len());
                let mut statuses = Vec::with_capacity(stateids.len());
                for stateid in stateids {
                    // A revoked delegation answers its own name
                    // (design §5.4): DELEG_REVOKED tells the client to
                    // FREE_STATEID it, where BAD_STATEID would only
                    // say "never heard of it".
                    if let Some(snap) = self.state_mgr.delegations.snapshot(&stateid) {
                        if snap.state == crate::nfs::v4::state::DelegState::Revoked {
                            statuses.push(Nfs4Status::DelegRevoked);
                            continue;
                        }
                    }
                    match self.state_mgr.stateids.validate(&stateid) {
                        Ok(()) => {
                            debug!("TEST_STATEID: {:?} is valid", stateid);
                            statuses.push(Nfs4Status::Ok);
                        }
                        Err(e) => {
                            debug!("TEST_STATEID: {:?} is invalid: {}", stateid, e);
                            statuses.push(Nfs4Status::BadStateId);
                        }
                    }
                }
                OperationResult::TestStateId(Nfs4Status::Ok, Some(statuses))
            }

            // File handle operations. RFC 8881 §16.2.3.1.2: any operation
            // that changes the current filehandle invalidates the COMPOUND's
            // "current stateid" — a subsequent op that uses the
            // (seqid=1, other=00…00) sentinel after a CFH change MUST fail
            // with NFS4ERR_BAD_STATEID. Clear it whenever we replace CFH.
            Operation::PutRootFh => {
                context.current_stateid = None;
                let res = self.file_handler.handle_putrootfh(PutRootFhOp, context);
                OperationResult::PutRootFh(res.status)
            }

            Operation::PutFh(filehandle) => {
                context.current_stateid = None;
                let op = PutFhOp { filehandle };
                let res = self.file_handler.handle_putfh(op, context);
                if res.status == Nfs4Status::Ok && self.current_fh_out_of_reach("PUTFH", context) {
                    return OperationResult::PutFh(Nfs4Status::Access);
                }
                OperationResult::PutFh(res.status)
            }

            Operation::GetFh => {
                let res = self.file_handler.handle_getfh(GetFhOp, context);
                if let Some(ref fh) = res.filehandle {
                    debug!("GETFH returning filehandle: {} bytes", fh.data.len());
                } else {
                    warn!("GETFH returning None (no current filehandle!)");
                }
                OperationResult::GetFh(res.status, res.filehandle)
            }

            Operation::SaveFh => {
                // RFC 8881 §16.2.3.1.2: the current stateid is bound to the
                // CFH, so SAVEFH copies the stateid alongside.
                context.saved_stateid = context.current_stateid;
                let res = self.file_handler.handle_savefh(SaveFhOp, context);
                OperationResult::SaveFh(res.status)
            }

            Operation::RestoreFh => {
                // Restore the CFH first; then bring the saved stateid back as
                // the current stateid so a follow-up CLOSE(current_stateid)
                // (after intervening LOOKUPs etc.) still works.
                let res = self.file_handler.handle_restorefh(RestoreFhOp, context);
                if res.status == Nfs4Status::Ok && self.current_fh_out_of_reach("RESTOREFH", context) {
                    context.current_stateid = None;
                    return OperationResult::RestoreFh(Nfs4Status::Access);
                }
                if res.status == Nfs4Status::Ok {
                    context.current_stateid = context.saved_stateid;
                } else {
                    context.current_stateid = None;
                }
                OperationResult::RestoreFh(res.status)
            }

            Operation::Lookup(component) => {
                context.current_stateid = None;
                let op = LookupOp { component };
                let res = self.file_handler.handle_lookup(op, context).await;
                OperationResult::Lookup(res.status)
            }

            Operation::LookupP => {
                context.current_stateid = None;
                let res = self.file_handler.handle_lookupp(LookupPOp, context).await;
                OperationResult::LookupP(res.status)
            }

            Operation::Access(access) => {
                let op = AccessOp { access };
                let res = self.file_handler.handle_access(op, context).await;
                // ACCESS response has TWO fields: supported and access (what's granted)
                // F70: a read-only export supports the write bits (the
                // client asked about them) but never GRANTS one, the way
                // knfsd answers ACCESS on an `ro` export. Linux consults
                // ACCESS before OPEN, so this turns the refusal into an
                // EROFS at open(2) instead of a surprise on the wire.
                let granted = if self.read_only || context.peer.read_only {
                    res.access & !READ_ONLY_EXPORT_DENIED_ACCESS_BITS
                } else {
                    res.access
                };
                OperationResult::Access(res.status, Some((res.supported, granted)))
            }

            Operation::GetAttr(attr_request) => {
                let op = GetAttrOp { attr_request: attr_request.clone() };
                let res = self.file_handler.handle_getattr(op, context).await;
                if res.status == Nfs4Status::Ok {
                    // Encode Fattr4 properly: bitmap + values
                    let attrs_bytes = if let Some(fattr) = res.obj_attributes {
                        use bytes::{BytesMut, BufMut};
                        let mut buf = BytesMut::new();
                        
                        debug!("🔍 Encoding GETATTR response:");
                        debug!("   Requested attrs: {:?}", attr_request);
                        debug!("   Returned bitmap: {:?}", fattr.attrmask);
                        debug!("   Attr values: {} bytes", fattr.attr_vals.len());
                        
                        // Log first few attribute values to verify TYPE, FSID, etc.
                        if fattr.attr_vals.len() >= 4 {
                            let type_val = u32::from_be_bytes([
                                fattr.attr_vals[0], fattr.attr_vals[1],
                                fattr.attr_vals[2], fattr.attr_vals[3]
                            ]);
                            debug!("   🏷️  First attr (likely TYPE): value={} (2=dir, 1=file)", type_val);
                        }
                        
                        debug!("   📦 Full attr_vals hex dump:");
                        for (i, chunk) in fattr.attr_vals.chunks(16).enumerate() {
                            debug!("      [{:3}] {:02x?}", i * 16, chunk);
                        }
                        
                        // Encode attribute bitmap first (required by NFSv4!)
                        // Bitmap is array of u32 values
                        buf.put_u32(fattr.attrmask.len() as u32);
                        for &bitmap_word in &fattr.attrmask {
                            buf.put_u32(bitmap_word);
                        }
                        
                        // Then encode attribute values as XDR opaque
                        // Per XDR spec: length + data + padding to 4-byte boundary
                        let attr_vals_len = fattr.attr_vals.len();
                        buf.put_u32(attr_vals_len as u32); // Length of attr_vals
                        buf.put_slice(&fattr.attr_vals);
                        
                        // XDR padding: pad to 4-byte boundary
                        let padding = (4 - (attr_vals_len % 4)) % 4;
                        for _ in 0..padding {
                            buf.put_u8(0);
                        }
                        debug!("   📤 XDR: attr_vals {} bytes + {} padding bytes", attr_vals_len, padding);
                        
                        debug!("   📤 Total encoded fattr4: {} bytes", buf.len());
                        debug!("   📤 Complete fattr4 hex (first 96 bytes): {:02x?}", &buf[..std::cmp::min(96, buf.len())]);
                        
                        bytes::Bytes::from(buf)
                    } else {
                        bytes::Bytes::new()
                    };
                    OperationResult::GetAttr(res.status, Some(attrs_bytes))
                } else {
                    OperationResult::GetAttr(res.status, None)
                }
            }

            Operation::Verify { attrs } => {
                self.handle_verify(attrs, false, context).await
            }
            Operation::Nverify { attrs } => {
                self.handle_verify(attrs, true, context).await
            }

            Operation::SetAttr { stateid, attrs } => {
                // The decode arm repacked the fattr4 as
                // [bitmap_len][words...][attrlen][values...]; split it back
                // into bitmap words + raw values for the handler. (Reading
                // the blob head as an attr value is exactly the bug that
                // made every chmod over NFS set mode 0o002 — the bitmap
                // length word.)
                let unpack = || -> Option<crate::nfs::v4::operations::fileops::Fattr4> {
                    let b = attrs.as_ref();
                    let word_count = u32::from_be_bytes(b.get(0..4)?.try_into().ok()?) as usize;
                    // Cap: bitmap4 words beyond attr 95 are unused by any
                    // client; a huge count is a malformed request.
                    if word_count > 8 {
                        return None;
                    }
                    let mut attrmask = Vec::with_capacity(word_count);
                    for i in 0..word_count {
                        let off = 4 + i * 4;
                        attrmask.push(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?));
                    }
                    let len_off = 4 + word_count * 4;
                    let attr_len =
                        u32::from_be_bytes(b.get(len_off..len_off + 4)?.try_into().ok()?) as usize;
                    let vals = b.get(len_off + 4..len_off + 4 + attr_len)?;
                    Some(crate::nfs::v4::operations::fileops::Fattr4 {
                        attrmask,
                        attr_vals: vals.to_vec(),
                    })
                };
                match unpack() {
                    Some(fattr) => {
                        // A size-set on a striped file must reach the
                        // DS stripe files too — capture the requested
                        // size before the handler consumes the attrs.
                        let requested_size = crate::nfs::v4::operations::fileops::decode_settable_attrs(
                            &fattr.attrmask,
                            &fattr.attr_vals,
                        )
                        .ok()
                        .and_then(|d| d.size);
                        let op = SetAttrOp {
                            stateid,
                            obj_attributes: fattr,
                        };
                        let res = self.file_handler.handle_setattr(op, context).await;
                        // Gate on the APPLIED bitmap, not the status: a
                        // compound that set size then failed on times
                        // still truncated the stub (RFC 8881 §18.30.4
                        // reports it in attrsset) — the stripes must
                        // follow regardless.
                        const FATTR4_SIZE_BIT: u32 = 1 << 4; // fattr4 attr 4, word 0
                        let size_applied = res
                            .attrsset
                            .first()
                            .is_some_and(|w| w & FATTR4_SIZE_BIT != 0);
                        if size_applied {
                            if let (Some(pnfs), Some(size)) = (&self.pnfs_handler, requested_size) {
                                if let Some(key) = self.pnfs_current_fh_key(context) {
                                    let ino = self.ino_for_key(&key);
                                    pnfs.note_truncate(&key, size, ino).await;
                                }
                            }
                        }
                        OperationResult::SetAttr(res.status, res.attrsset)
                    }
                    None => OperationResult::SetAttr(Nfs4Status::BadXdr, vec![]),
                }
            }

            Operation::ReadDir { cookie, cookieverf, dircount, maxcount, attr_request } => {
                // Convert [u8; 8] to u64
                let cookieverf_u64 = u64::from_be_bytes(cookieverf);
                let op = ReadDirOp {
                    cookie,
                    cookieverf: cookieverf_u64,
                    dircount,
                    maxcount,
                    attr_request,
                };
                let res = self.file_handler.handle_readdir(op, context).await;
                if res.status == Nfs4Status::Ok {
                    use crate::nfs::v4::compound::ReadDirResult;
                    // Entries are already pre-encoded with attrs as Bytes
                    OperationResult::ReadDir(res.status, Some(ReadDirResult {
                        entries: res.entries,
                        eof: res.eof,
                        cookieverf: res.cookieverf,
                    }))
                } else {
                    OperationResult::ReadDir(res.status, None)
                }
            }

            // I/O operations
            Operation::Open { seqid, share_access, share_deny, owner, openhow, claim } => {
                // Convert compound::OpenHow to ioops::OpenHow
                let converted_openhow = match openhow.createmode {
                    0 => {
                        // UNCHECKED4
                        if let Some(attrs) = openhow.attrs {
                            crate::nfs::v4::operations::ioops::OpenHow::Create(
                                crate::nfs::v4::operations::fileops::Fattr4 {
                                    attrmask: openhow.attrmask.clone(),
                                    attr_vals: attrs.to_vec(),
                                }
                            )
                        } else {
                            crate::nfs::v4::operations::ioops::OpenHow::NoCreate
                        }
                    }
                    1 => {
                        // GUARDED4
                        let attrs = openhow.attrs.unwrap_or_default();
                        crate::nfs::v4::operations::ioops::OpenHow::Create(
                            crate::nfs::v4::operations::fileops::Fattr4 {
                                attrmask: openhow.attrmask.clone(),
                                attr_vals: attrs.to_vec(),
                            }
                        )
                    }
                    2 => {
                        // EXCLUSIVE4 - verifier in first 8 bytes of attrs
                        let verifier = if let Some(attrs) = openhow.attrs {
                            if attrs.len() >= 8 {
                                u64::from_be_bytes([
                                    attrs[0], attrs[1], attrs[2], attrs[3],
                                    attrs[4], attrs[5], attrs[6], attrs[7],
                                ])
                            } else {
                                0
                            }
                        } else {
                            0
                        };
                        crate::nfs::v4::operations::ioops::OpenHow::Exclusive(verifier)
                    }
                    3 => {
                        // EXCLUSIVE4_1 (NFSv4.1)
                        let (verifier, attrs) = if let Some(attrs_bytes) = openhow.attrs {
                            let verifier = if attrs_bytes.len() >= 8 {
                                u64::from_be_bytes([
                                    attrs_bytes[0], attrs_bytes[1], attrs_bytes[2], attrs_bytes[3],
                                    attrs_bytes[4], attrs_bytes[5], attrs_bytes[6], attrs_bytes[7],
                                ])
                            } else {
                                0
                            };
                            let remaining = if attrs_bytes.len() > 8 {
                                attrs_bytes.slice(8..).to_vec()
                            } else {
                                Vec::new()
                            };
                            (verifier, crate::nfs::v4::operations::fileops::Fattr4 {
                                attrmask: openhow.attrmask.clone(),
                                attr_vals: remaining,
                            })
                        } else {
                            (0, crate::nfs::v4::operations::fileops::Fattr4 {
                                attrmask: Vec::new(),
                                attr_vals: Vec::new(),
                            })
                        };
                        crate::nfs::v4::operations::ioops::OpenHow::Exclusive4_1 { verifier, attrs }
                    }
                    _ => crate::nfs::v4::operations::ioops::OpenHow::NoCreate,
                };

                // Grace-period gating, RFC 8881 §18.16.3 + §18.51:
                //
                //   * Reclaim OPENs (CLAIM_PREVIOUS=1, CLAIM_DELEGATE_PREV=3,
                //     CLAIM_DELEG_PREV_FH=6) are only valid during the
                //     post-restart grace window AND before the client has
                //     issued RECLAIM_COMPLETE. Either condition violated
                //     → NFS4ERR_NO_GRACE.
                //
                //   * Non-reclaim OPENs from a client that hasn't yet
                //     issued RECLAIM_COMPLETE while the SERVER is still
                //     in its grace window → NFS4ERR_GRACE. The client is
                //     told to keep reclaiming first; once it sends
                //     RECLAIM_COMPLETE(rca_one_fs=FALSE), normal opens go
                //     through. (After grace expires, no client can
                //     reclaim, so non-reclaim OPENs are unrestricted
                //     regardless of whether the bit was ever flipped.)
                //
                // Linux kernel clients reliably RECLAIM_COMPLETE on every
                // mount, so the GRACE gate doesn't fire for them in
                // steady state. pynfs's RECC suite + the §18.51.3
                // wording is what we're protecting.
                // CLAIM_DELEGATE_PREV (3) / CLAIM_DELEG_PREV_FH (6):
                // deliberate non-support, in and out of grace. They only
                // apply when a server retains delegations across CLIENT
                // reboot/lease-expiry, which this server never does (the
                // lease cascade destroys them), and Linux clients do not
                // use them. NOTSUPP matches knfsd. Before this arm they
                // collapsed to a plain CLAIM_FH open — for claim 3 the
                // CFH is the PARENT DIRECTORY and the decoded filename
                // was discarded, so the open landed on the wrong object
                // entirely.
                if matches!(claim.claim_type, 3 | 6) {
                    return OperationResult::Open(Nfs4Status::NotSupp, None);
                }

                let is_reclaim_claim = claim.claim_type == 1;
                let client_id = context
                    .session_id
                    .and_then(|sid| self.state_mgr.sessions.session_limits(&sid))
                    .map(|s| s.client_id);
                let in_grace = self.state_mgr.leases.in_grace_period();
                let already_complete = client_id
                    .map(|cid| self.state_mgr.clients.is_reclaim_complete(cid))
                    .unwrap_or(false);
                if is_reclaim_claim {
                    if !in_grace || already_complete {
                        warn!(
                            "OPEN claim_type={} rejected: in_grace={}, reclaim_complete={}",
                            claim.claim_type, in_grace, already_complete,
                        );
                        return OperationResult::Open(Nfs4Status::NoGrace, None);
                    }
                } else if in_grace
                    && !already_complete
                    && (client_id.is_some()
                        || self.state_mgr.leases.anything_reclaimable())
                {
                    // Two different callers reach this branch and they
                    // need different answers.
                    //
                    // A 4.1 client with a session is gated on grace
                    // unconditionally: RFC 8881 §18.51.3 requires
                    // NFS4ERR_GRACE for a non-reclaim OPEN before its
                    // RECLAIM_COMPLETE, whether or not this server
                    // happens to hold reclaimable records (pynfs RECC3).
                    //
                    // A caller with NO session is the hub's own file API,
                    // dispatching minor_version 0 in-process. It cannot
                    // reclaim — RECLAIM_COMPLETE does not exist in 4.0
                    // and it has no client record — so holding it for the
                    // whole window buys nothing WHEN there is nothing to
                    // reclaim, and costs the hibernate-wake outage where
                    // reads serve and every write is refused. When
                    // something IS reclaimable it must still wait, or it
                    // could write over a range an NFS client is about to
                    // reclaim a lock on.
                    //
                    // Hence: session ⇒ always gated; no session ⇒ gated
                    // only while `anything_reclaimable`.
                    warn!(
                        "OPEN claim_type={} rejected: server in grace, client hasn't done RECLAIM_COMPLETE",
                        claim.claim_type,
                    );
                    return OperationResult::Open(Nfs4Status::Grace, None);
                }

                // Convert compound::OpenClaim to ioops::OpenClaim. Claims
                // 3/6 returned NOTSUPP above; anything else out of range
                // never decoded. The old `_ => Fh` default silently
                // collapsed every delegation claim onto the CFH with its
                // stateid/delegate_type dropped.
                let converted_claim = match claim.claim_type {
                    0 => crate::nfs::v4::operations::ioops::OpenClaim::Null(claim.file),
                    1 => crate::nfs::v4::operations::ioops::OpenClaim::Previous {
                        delegate_type: claim.delegate_type.unwrap_or(0),
                    },
                    2 | 5 => {
                        let Some(stateid) = claim.delegate_stateid else {
                            // Decoder always populates it for 2/5; a miss
                            // is a server-side inconsistency, not a client
                            // error worth inventing a status for.
                            warn!("OPEN claim_type={} without a decoded delegation stateid", claim.claim_type);
                            return OperationResult::Open(Nfs4Status::BadXdr, None);
                        };
                        crate::nfs::v4::operations::ioops::OpenClaim::DelegCur {
                            stateid,
                            file: if claim.claim_type == 2 { Some(claim.file) } else { None },
                        }
                    }
                    _ => crate::nfs::v4::operations::ioops::OpenClaim::Fh,
                };

                // A size createattr (O_CREAT|O_TRUNC) that lands on an
                // existing striped file must reach the DS stripe files
                // too — capture the requested size for the post-success
                // hook below.
                let requested_size = match &converted_openhow {
                    crate::nfs::v4::operations::ioops::OpenHow::Create(a)
                    | crate::nfs::v4::operations::ioops::OpenHow::Exclusive4_1 { attrs: a, .. } => {
                        crate::nfs::v4::operations::fileops::decode_settable_attrs(
                            &a.attrmask,
                            &a.attr_vals,
                        )
                        .ok()
                        .and_then(|d| d.size)
                    }
                    _ => None,
                };
                let op = OpenOp {
                    seqid,
                    share_access,
                    share_deny,
                    owner,
                    openhow: converted_openhow,
                    claim: converted_claim,
                };
                let res = self.io_handler.handle_open(op, context).await;
                {
                    // OPEN set the current FH to the opened file; a
                    // fresh create has no pin and no-ops inside. Gate
                    // on the APPLIED attrset bit (an OPEN that failed
                    // after truncating couldn't have — the size is the
                    // only attr applied on the existing-file path —
                    // but the bitmap is the authoritative record).
                    const FATTR4_SIZE_BIT: u32 = 1 << 4; // fattr4 attr 4, word 0
                    let size_applied = res
                        .attrset
                        .first()
                        .is_some_and(|w| w & FATTR4_SIZE_BIT != 0);
                    if res.status == Nfs4Status::Ok && size_applied {
                        if let (Some(pnfs), Some(size)) = (&self.pnfs_handler, requested_size) {
                            if let Some(key) = self.pnfs_current_fh_key(context) {
                                let ino = self.ino_for_key(&key);
                                pnfs.note_truncate(&key, size, ino).await;
                            }
                        }
                    }
                }
                if res.status == Nfs4Status::Ok {
                    use crate::nfs::v4::compound::{OpenResult, ChangeInfo};
                    // RFC 8881 §16.2.3.1.2: a successful state-changing op
                    // (OPEN, LOCK, LOCKU, OPEN_DOWNGRADE) populates the
                    // "current stateid" so a subsequent op in the same
                    // COMPOUND can refer to it via the magic
                    // (seqid=1, other=00…00) sentinel.
                    if let Some(sid) = res.stateid {
                        context.current_stateid = Some(sid);
                    }
                    // Convert result if we have stateid and change_info
                    if let (Some(stateid), Some(change_info)) = (res.stateid, res.change_info) {
                        OperationResult::Open(res.status, Some(OpenResult {
                            stateid,
                            change_info: ChangeInfo {
                                atomic: change_info.atomic,
                                before: change_info.before,
                                after: change_info.after,
                            },
                            result_flags: res.result_flags,
                            attrset: res.attrset,
                            // The delegation arm rides the OPEN reply
                            // (design §4 wire delivery), already in
                            // wire shape — a granted READ delegation,
                            // or NONE_EXT with the reason the client
                            // asked for.
                            delegation: res.delegation,
                        }))
                    } else {
                        OperationResult::Open(res.status, None)
                    }
                } else {
                    OperationResult::Open(res.status, None)
                }
            }

            Operation::Close { seqid, stateid } => {
                // Resolve the "current stateid" sentinel (RFC 8881 §16.2.3.1.2).
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::Close(Nfs4Status::BadStateId, None),
                };
                let op = CloseOp {
                    seqid,
                    stateid,
                };
                let res = self.io_handler.handle_close(op, context);
                OperationResult::Close(res.status, res.stateid)
            }

            Operation::OpenDowngrade { stateid, seqid: _, share_access, share_deny } => {
                // Resolve the "current stateid" sentinel (RFC 8881 §16.2.3.1.2).
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::OpenDowngrade(Nfs4Status::BadStateId, None),
                };
                match self.state_mgr.stateids.downgrade_open(&stateid, share_access, share_deny) {
                    Ok(refreshed) => {
                        // §16.2.3.1.2: a successful state-changing op
                        // populates the current stateid.
                        context.current_stateid = Some(refreshed);
                        OperationResult::OpenDowngrade(Nfs4Status::Ok, Some(refreshed))
                    }
                    Err(status) => {
                        warn!(
                            "OPEN_DOWNGRADE failed: {:?} (access={:#x}, deny={:#x})",
                            status, share_access, share_deny
                        );
                        OperationResult::OpenDowngrade(status, None)
                    }
                }
            }

            Operation::Read { stateid, offset, count } => {
                // MDS-mode guard: a striped file's bytes live on the
                // DSes; the local file is a sparse size-only stub, and
                // serving it returns silent zeros. The kernel client
                // falls back to READ-through-MDS whenever a DS is
                // unreachable (observed live on runn 2026-07-06: an
                // empty per-DS Service fails fast with ECONNREFUSED and
                // the client immediately read the stub — wrong data, no
                // error). Bounded escalation: DELAY only while a pinned
                // DS is down and recently so; IO once the fleet is
                // healthy again (or the outage exceeds the ceiling) —
                // the fallback loop never re-drives the client's layout
                // path, so a fatal completion is the only way it ever
                // recovers (kernel-verified; see the runbook's
                // "DELAY livelock" section).
                let (disp, stub) =
                    self.stub_io_disposition(context, "READ", &stateid, false);
                match disp {
                    crate::pnfs::FallbackIoDisposition::Serve => {}
                    crate::pnfs::FallbackIoDisposition::Delay => {
                        return OperationResult::Read(Nfs4Status::Delay, None);
                    }
                    crate::pnfs::FallbackIoDisposition::FailFast => {
                        // Block class, at or past the committed size:
                        // that is EOF, not an error (block_read_eof).
                        if self.block_read_eof(&stub, offset).await {
                            use crate::nfs::v4::compound::ReadResult;
                            return OperationResult::Read(
                                Nfs4Status::Ok,
                                Some(ReadResult { eof: true, data: Bytes::new().into() }),
                            );
                        }
                        return OperationResult::Read(Nfs4Status::Io, None);
                    }
                    // F66: healthy fleet — serve the fallback read FROM
                    // THE STRIPES via the DsControl proxy. On transient
                    // proxy failure answer DELAY: the client retries,
                    // and a genuinely dead DS stops heartbeating within
                    // the interval, after which the ordinary bounded
                    // Delay→FailFast ladder owns the file.
                    crate::pnfs::FallbackIoDisposition::Proxy => {
                        if context.resolve_stateid(stateid).is_none() {
                            return OperationResult::Read(Nfs4Status::BadStateId, None);
                        }
                        let (pnfs, t) = match (&self.pnfs_handler, stub) {
                            (Some(p), Some(t)) => (p, t),
                            _ => return OperationResult::Read(Nfs4Status::Io, None),
                        };
                        let stub_size =
                            std::fs::metadata(&t.path).map(|m| m.len()).unwrap_or(0);
                        return match pnfs
                            .proxy_fallback_read(&t.file_key, offset, count, stub_size)
                            .await
                        {
                            Ok((data, eof)) => {
                                if let Some(m) = &self.f68a {
                                    m.proxy_read(data.len() as u64);
                                }
                                use crate::nfs::v4::compound::ReadResult;
                                OperationResult::Read(
                                    Nfs4Status::Ok,
                                    Some(ReadResult { eof, data: Bytes::from(data).into() }),
                                )
                            }
                            Err(e) => {
                                warn!("🔁 fallback READ proxy for '{}' failed (DELAY): {}", t.file_key, e);
                                OperationResult::Read(Nfs4Status::Delay, None)
                            }
                        };
                    }
                }
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::Read(Nfs4Status::BadStateId, None),
                };
                let op = ReadOp { stateid, offset, count };
                let res = self.io_handler.handle_read(op, context).await;
                if res.status == Nfs4Status::Ok {
                    // F68a: on an MDS, a locally-served READ is client
                    // data crossing the MDS — the silent lane the
                    // runbg F68c flip rode. Meter it.
                    if let Some(m) = &self.f68a {
                        m.served_read(res.data.len() as u64);
                    }
                    use crate::nfs::v4::compound::ReadResult;
                    OperationResult::Read(res.status, Some(ReadResult {
                        eof: res.eof,
                        data: res.data,
                    }))
                } else {
                    OperationResult::Read(res.status, None)
                }
            }

            Operation::Write { stateid, offset, stable, data } => {
                // Same MDS-mode guard as READ — a fallback WRITE into
                // the sparse stub would silently diverge from the DS
                // stripes (worse than the read case: persistent, not
                // transient). Same bounded escalation.
                let (disp, stub) =
                    self.stub_io_disposition(context, "WRITE", &stateid, true);
                match disp {
                    crate::pnfs::FallbackIoDisposition::Serve => {}
                    crate::pnfs::FallbackIoDisposition::Delay => {
                        return OperationResult::Write(Nfs4Status::Delay, None);
                    }
                    crate::pnfs::FallbackIoDisposition::FailFast => {
                        // EIO unless the block arena is out of space, in
                        // which case ENOSPC is the truthful errno.
                        let status = self.block_write_failfast_status(&stub).await;
                        return OperationResult::Write(status, None);
                    }
                    // F66: apply the fallback write TO THE STRIPES. The
                    // DS fdatasyncs before answering, so FILE_SYNC is
                    // honest — and the stub is extended in this same
                    // dispatch, which is what LAYOUTCOMMIT would have
                    // done for a DS-path write (without it, stat serves
                    // the stale stub size).
                    crate::pnfs::FallbackIoDisposition::Proxy => {
                        if context.resolve_stateid(stateid).is_none() {
                            return OperationResult::Write(Nfs4Status::BadStateId, None);
                        }
                        let (pnfs, t) = match (&self.pnfs_handler, stub) {
                            (Some(p), Some(t)) => (p, t),
                            _ => return OperationResult::Write(Nfs4Status::Io, None),
                        };
                        // Conflict site 6 for the MDS lane (design
                        // §5.2, slice 5): this WRITE never reaches
                        // ioops, so it carries its own fence. Held
                        // across the proxied write and the stub
                        // extension.
                        let _deleg_guard = match self.deleg_fence_stub_path(
                            &t.path,
                            context,
                            "write_proxy",
                        ) {
                            Ok(g) => g,
                            Err(status) => return OperationResult::Write(status, None),
                        };
                        let len = data.len() as u64;
                        return match pnfs
                            .proxy_fallback_write(&t.file_key, offset, data)
                            .await
                        {
                            Ok(()) => {
                                if let Some(m) = &self.f68a {
                                    m.proxy_write(len);
                                }
                                let end = offset.saturating_add(len);
                                let cur =
                                    std::fs::metadata(&t.path).map(|m| m.len()).unwrap_or(0);
                                if end > cur {
                                    if let Err(e) = crate::nfs::v4::open_beneath::open(
                                        std::fs::OpenOptions::new().write(true),
                                        &t.path,
                                    )
                                    .and_then(|f| f.set_len(end))
                                    {
                                        // The stripes hold the bytes but the
                                        // size authority failed to advance —
                                        // surfacing an error beats lying
                                        // about durability of the SIZE.
                                        warn!(
                                            "🔁 proxied WRITE landed but stub set_len({}) on {:?} failed: {}",
                                            end, t.path, e
                                        );
                                        return OperationResult::Write(Nfs4Status::Io, None);
                                    }
                                }
                                // The bytes changed on the DS; the stub is
                                // the only place mtime/CHANGE can come
                                // from, and set_len above runs only on
                                // extension. Same contract as
                                // LAYOUTCOMMIT's bump: without it the
                                // attr cache (and every client's cached
                                // CHANGE) survives the write.
                                if let Ok(f) = crate::nfs::v4::open_beneath::open(
                                    std::fs::OpenOptions::new().write(true),
                                    &t.path,
                                ) {
                                    let _ = f.set_times(
                                        std::fs::FileTimes::new()
                                            .set_modified(std::time::SystemTime::now()),
                                    );
                                }
                                crate::nfs::v4::change_counter::bump_path(&t.path);
                                use crate::nfs::v4::compound::WriteResult;
                                OperationResult::Write(
                                    Nfs4Status::Ok,
                                    Some(WriteResult {
                                        count: len as u32,
                                        committed: 2, // FILE_SYNC4 — data fdatasync'd on the DS, size advanced here
                                        verifier: self.io_handler.write_verifier().to_be_bytes(),
                                    }),
                                )
                            }
                            Err(e) => {
                                warn!("🔁 fallback WRITE proxy for '{}' failed (DELAY): {}", t.file_key, e);
                                OperationResult::Write(Nfs4Status::Delay, None)
                            }
                        };
                    }
                }
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::Write(Nfs4Status::BadStateId, None),
                };
                let op = WriteOp {
                    stateid,
                    offset,
                    stable,
                    data,
                };
                let res = self.io_handler.handle_write(op, context).await;
                if res.status == Nfs4Status::Ok {
                    // F68a: locally-landed WRITE on an MDS = client
                    // data crossing the MDS (and a stub going dense).
                    if let Some(m) = &self.f68a {
                        m.served_write(res.count as u64);
                    }
                    use crate::nfs::v4::compound::WriteResult;
                    OperationResult::Write(res.status, Some(WriteResult {
                        count: res.count,
                        committed: res.committed,
                        verifier: res.writeverf.to_be_bytes(),
                    }))
                } else {
                    OperationResult::Write(res.status, None)
                }
            }

            Operation::Commit { offset, count } => {
                let op = CommitOp {
                    offset,
                    count,
                };
                let res = self.io_handler.handle_commit(op, context).await;
                if res.status == Nfs4Status::Ok {
                    OperationResult::Commit(res.status, Some(res.writeverf.to_be_bytes()))
                } else {
                    OperationResult::Commit(res.status, None)
                }
            }

            // NFSv4.2 performance operations
            Operation::Copy {
                src_stateid, dst_stateid, src_offset, dst_offset, count,
                consecutive: _, synchronous, source_server_count,
            } => {
                // A non-empty ca_source_server is an INTER-server copy:
                // "pull these bytes from that other server". flint has no
                // COPY_NOTIFY, no inter-server auth, and no client for a
                // remote read. Performing a local copy and reporting OK
                // would answer a question nobody asked — the F15 class.
                if source_server_count > 0 {
                    warn!(
                        "⛔ COPY names {} source server(s) — inter-server copy is not implemented; NFS4ERR_NOTSUPP rather than a silent local copy",
                        source_server_count
                    );
                    return OperationResult::Copy(Nfs4Status::NotSupp, None);
                }
                let op = CopyOp {
                    src_stateid,
                    dst_stateid,
                    src_offset,
                    dst_offset,
                    count,
                    sync: synchronous,
                };
                let res = self.perf_handler.handle_copy(op, context).await;
                if res.status == Nfs4Status::Ok {
                    use crate::nfs::v4::compound::CopyResult;
                    OperationResult::Copy(res.status, Some(CopyResult {
                        count: res.count,
                        consecutive: true,  // Assume consecutive for simplicity
                        synchronous: res.sync,
                        // Must be the SAME verifier COMMIT reports — the
                        // client compares them within one compound.
                        verifier: self.io_handler.write_verifier(),
                    }))
                } else {
                    OperationResult::Copy(res.status, None)
                }
            }

            Operation::Clone { src_stateid, dst_stateid, src_offset, dst_offset, count } => {
                let op = CloneOp {
                    src_stateid,
                    dst_stateid,
                    src_offset,
                    dst_offset,
                    count,
                };
                let res = self.perf_handler.handle_clone(op, context).await;
                OperationResult::Clone(res.status)
            }

            // ALLOCATE / DEALLOCATE / SEEK operate on the CURRENT
            // filehandle, and their handlers read `ctx.current_fh` to
            // resolve it — so a guard keyed on `pnfs_current_fh_key` reads
            // bit-identically what the handler will read. (COPY and CLONE
            // are guarded inside perfops instead: their source is SAVED_FH
            // and they never touch the context. See
            // PerfOperationHandler::is_striped.)
            //
            // For a striped file the MDS's local file is a sparse size-only
            // stub, so: ALLOCATE reserves space on the wrong node and
            // reports the file extended; DEALLOCATE punches a hole in a
            // stub that is already all holes, a structural no-op reported
            // as success while the DS bytes survive; SEEK walks the stub
            // and answers "the entire file is one hole", which is the
            // fake-sparse shape F15 was raised for.
            Operation::Allocate { stateid, offset, length } => {
                if let Some(res) = self.refuse_if_striped("ALLOCATE", context) {
                    return OperationResult::Allocate(res);
                }
                let op = AllocateOp { stateid, offset, length };
                let res = self.perf_handler.handle_allocate(op, context).await;
                OperationResult::Allocate(res.status)
            }

            Operation::Deallocate { stateid, offset, length } => {
                if let Some(res) = self.refuse_if_striped("DEALLOCATE", context) {
                    return OperationResult::Deallocate(res);
                }
                let op = DeallocateOp { stateid, offset, length };
                let res = self.perf_handler.handle_deallocate(op, context).await;
                OperationResult::Deallocate(res.status)
            }

            Operation::Seek { stateid, offset, what } => {
                if let Some(res) = self.refuse_if_striped("SEEK", context) {
                    return OperationResult::Seek(res, None);
                }
                // data_content4 (RFC 7862 §15.11.1) has exactly two arms:
                // NFS4_CONTENT_DATA = 0, NFS4_CONTENT_HOLE = 1. This used
                // to be `if what == 0 { Data } else { Hole }`, which
                // answers a question the client did not ask for every
                // other value — and RFC 7862 §11.1.1.1 defines a code for
                // precisely this case: "the server supports the given
                // operation, [but] it does not support the selected arm of
                // the discriminated union".
                let what = match what {
                    0 => SeekType::Data,
                    1 => SeekType::Hole,
                    other => {
                        warn!("SEEK: unsupported data_content4 arm {} → UNION_NOTSUPP", other);
                        return OperationResult::Seek(Nfs4Status::UnionNotsupp, None);
                    }
                };
                let op = SeekOp { stateid, offset, what };
                let res = self.perf_handler.handle_seek(op, context).await;
                if res.status == Nfs4Status::Ok {
                    use crate::nfs::v4::compound::SeekResult;
                    OperationResult::Seek(res.status, Some(SeekResult {
                        eof: res.eof,
                        offset: res.offset,
                    }))
                } else {
                    OperationResult::Seek(res.status, None)
                }
            }

            Operation::ReadPlus { stateid, offset, count } => {
                let op = ReadPlusOp { stateid, offset, count };
                let res = self.perf_handler.handle_read_plus(op, context).await;
                if res.status == Nfs4Status::Ok {
                    use crate::nfs::v4::compound::{ReadPlusResult, ReadPlusSegment};
                    // Convert perfops::ReadPlusSegment to compound::ReadPlusSegment
                    let segments = res.segments.into_iter().map(|seg| {
                        match seg {
                            crate::nfs::v4::operations::perfops::ReadPlusSegment::Data { offset, data } => {
                                ReadPlusSegment::Data { offset, data }
                            }
                            crate::nfs::v4::operations::perfops::ReadPlusSegment::Hole { offset, length } => {
                                ReadPlusSegment::Hole { offset, length }
                            }
                        }
                    }).collect();

                    OperationResult::ReadPlus(res.status, Some(ReadPlusResult {
                        eof: res.eof,
                        segments,
                    }))
                } else {
                    OperationResult::ReadPlus(res.status, None)
                }
            }

            // Locking operations
            Operation::Lock { locktype, reclaim, offset, length, stateid, owner, new_lock_owner } => {
                // Per-class refusal (libflint design §3): byte-range
                // locks are NOTSUPP on scsi-class volumes, refused HERE
                // where the volume identity is known (lockops has none)
                // — the honest contract, instead of granting locks the
                // server's own lease machinery silently drops. LOCKU is
                // deliberately not gated: releases must always work.
                if self.scsi_class_cfh(context) {
                    return OperationResult::Lock(Nfs4Status::NotSupp, None, None);
                }
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::Lock(Nfs4Status::BadStateId, None, None),
                };
                // READ_LT=1 / READW_LT=3 are read locks; WRITE_LT=2 /
                // WRITEW_LT=4 are write locks. The W variants only add
                // "willing to wait" — mapping READW to Write (as this
                // did) turned every blocking read lock into an exclusive
                // one.
                let lock_type = if locktype == 1 || locktype == 3 {
                    LockType::Read
                } else {
                    LockType::Write
                };
                let op = LockOp {
                    locktype: lock_type,
                    reclaim,
                    offset,
                    length,
                    stateid,
                    owner,
                    new_lock_owner,
                    open_seqid: Some(0),
                };
                let res = self.lock_handler.handle_lock(op, context);
                if res.status == Nfs4Status::Ok {
                    if let Some(sid) = res.stateid {
                        context.current_stateid = Some(sid);
                    }
                }
                OperationResult::Lock(res.status, res.stateid, res.denied)
            }

            Operation::LockT { locktype, offset, length, owner } => {
                if self.scsi_class_cfh(context) {
                    return OperationResult::LockT(Nfs4Status::NotSupp, None);
                }
                // Convert u32 to LockType
                let lock_type = if locktype == 1 {
                    LockType::Read
                } else {
                    LockType::Write
                };
                let op = LockTOp {
                    locktype: lock_type,
                    offset,
                    length,
                    owner,
                };
                let res = self.lock_handler.handle_lockt(op, context);
                OperationResult::LockT(res.status, res.denied)
            }

            Operation::LockU { locktype, seqid, stateid, offset, length } => {
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::LockU(Nfs4Status::BadStateId, None),
                };
                // Convert u32 to LockType
                let lock_type = if locktype == 1 {
                    LockType::Read
                } else {
                    LockType::Write
                };
                let op = LockUOp {
                    locktype: lock_type,
                    seqid,
                    stateid,
                    offset,
                    length,
                };
                let res = self.lock_handler.handle_locku(op, context);
                if res.status == Nfs4Status::Ok {
                    if let Some(sid) = res.stateid {
                        context.current_stateid = Some(sid);
                    }
                }
                OperationResult::LockU(res.status, res.stateid)
            }

            Operation::FreeStateId(stateid) => {
                // Resolve the "current stateid" sentinel and check the
                // stateid type. RFC 8881 §18.38.3:
                //  * lock stateid with locks held → NFS4ERR_LOCKS_HELD
                //  * open stateid (any) → server MAY return LOCKS_HELD;
                //    pynfs CSID9 expects this to indicate the stateid is
                //    not freeable while held open.
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::FreeStateId(Nfs4Status::BadStateId),
                };
                use crate::nfs::v4::state::StateType;
                let entry = self.state_mgr.stateids.get_state(&stateid);
                match entry {
                    // Unknown stateid → Ok, not BadStateId. FREE_STATEID is
                    // how the client DISPOSES of state after TEST_STATEID
                    // said "not found" — refusing the free leaves the client
                    // retesting the same dead stateid every recovery cycle,
                    // forever (F20: the non-converging TEST_STATEID churn
                    // behind the periodic RWX connect stalls). Freeing
                    // already-forgotten state is idempotent success.
                    None => OperationResult::FreeStateId(Nfs4Status::Ok),
                    // Revoked state exists precisely so the client can learn
                    // of the revocation and then free it — this must succeed.
                    Some(e) if e.revoked => {
                        if e.state_type == StateType::Delegation {
                            // A revoked delegation tombstone: drop it
                            // from the delegation table (the re-grant
                            // barrier lifts), and lower the SEQ4 bit
                            // once the client's LAST tombstone is gone
                            // — the flag is level-triggered (design
                            // §5.4).
                            let client = e.client_id;
                            self.state_mgr.delegations.free_revoked(&stateid);
                            self.state_mgr.stateids.close_open_state(&stateid.other);
                            if !self.state_mgr.delegations.client_has_revoked(client) {
                                self.state_mgr.lower_seq_flags(
                                    client,
                                    crate::nfs::v4::protocol::seq4_status::RECALLABLE_STATE_REVOKED,
                                );
                            }
                            return OperationResult::FreeStateId(Nfs4Status::Ok);
                        }
                        self.state_mgr.stateids.close_open_state(&stateid.other);
                        OperationResult::FreeStateId(Nfs4Status::Ok)
                    }
                    Some(e) => match e.state_type {
                        StateType::Open => {
                            // RFC 8881 §18.38.3: an open is itself a lock,
                            // so an open stateid is not freeable while
                            // open. Pynfs's CSID9 exercises this
                            // immediately after OPEN.
                            OperationResult::FreeStateId(Nfs4Status::LocksHeld)
                        }
                        StateType::Lock => {
                            // LOCKS_HELD only while the owner still holds
                            // a range. Linux frees right after its last
                            // LOCKU; refusing that leaked the stateid and
                            // wedged DESTROY_CLIENTID (D1).
                            if self.lock_mgr.release_owner_stateid(&stateid.other) {
                                self.state_mgr.stateids.remove(&stateid);
                                OperationResult::FreeStateId(Nfs4Status::Ok)
                            } else {
                                OperationResult::FreeStateId(Nfs4Status::LocksHeld)
                            }
                        }
                        _ => {
                            let _ = self.state_mgr.stateids.revoke(&stateid);
                            OperationResult::FreeStateId(Nfs4Status::Ok)
                        }
                    },
                }
            }

            // File modification operations
            Operation::Create { objtype, objname, linkdata, createattrs } => {
                use crate::nfs::v4::operations::fileops::CreateOp;
                let op = CreateOp {
                    objtype,
                    objname,
                    linkdata,  // Pass linkdata for symlinks
                    // The client's requested attributes, carried from the
                    // wire. This used to be hardcoded empty while the
                    // decoder threw the bytes away, so CREATE silently
                    // ignored every createattr — a `mkdir(0700)` came back
                    // 0755 (world-readable) and an application that checks
                    // its own directory permissions, like initdb, refuses
                    // to run. `handle_create` already applies these and
                    // reports them in `attrset`.
                    createattrs,
                };
                let res = self.file_handler.handle_create(op, context).await;
                OperationResult::Create(res.status, res.change_info, res.attrset)
            }

            Operation::Remove(name) => {
                use crate::nfs::v4::operations::fileops::RemoveOp;
                // Resolve the victim's pNFS key AND its inode BEFORE the
                // fs remove — the extent tables key on the inode, and it
                // is unrecoverable after the unlink.
                let removed_key = self.pnfs_file_key(context.current_fh.as_ref(), &name);
                let removed_ino = removed_key.as_deref().map(|k| self.ino_for_key(k)).unwrap_or(0);
                let op = RemoveOp { target: name };
                let res = self.file_handler.handle_remove(op, context).await;
                if res.status == Nfs4Status::Ok {
                    // Forget the pin + enqueue DS stripe cleanup, so a
                    // future same-name file gets a fresh placement and
                    // can never read this file's stripes.
                    if let (Some(pnfs), Some(key)) = (&self.pnfs_handler, removed_key) {
                        pnfs.note_remove(&key, removed_ino);
                    }
                }
                OperationResult::Remove(res.status, res.change_info)
            }

            Operation::Rename { oldname, newname } => {
                use crate::nfs::v4::operations::fileops::RenameOp;
                // RFC 8881 §18.26: SAVED FH = source dir, CURRENT FH =
                // target dir.
                let old_key = self.pnfs_file_key(context.saved_fh.as_ref(), &oldname);
                let new_key = self.pnfs_file_key(context.current_fh.as_ref(), &newname);
                if let (Some(pnfs), Some(old)) = (&self.pnfs_handler, old_key.as_deref()) {
                    if !pnfs.rename_preserves_data(old) {
                        // Legacy path-keyed striped file: its DS
                        // stripes are keyed by this path; renaming
                        // would silently serve zeros to fresh readers.
                        // Refuse loudly instead (files pinned by this
                        // MDS version are identity-keyed and rename
                        // fine — only pre-upgrade stripes hit this).
                        warn!(
                            "⛔ RENAME '{}' refused: legacy path-keyed striped file — copy to a new name instead",
                            old
                        );
                        return OperationResult::Rename(Nfs4Status::NotSupp, None, None);
                    }
                }
                let op = RenameOp { oldname, newname };
                let res = self.file_handler.handle_rename(op, context).await;
                if res.status == Nfs4Status::Ok {
                    if let (Some(pnfs), Some(old), Some(new)) =
                        (&self.pnfs_handler, old_key.as_deref(), new_key.as_deref())
                    {
                        pnfs.note_rename(old, new);
                    }
                }
                OperationResult::Rename(res.status, res.source_cinfo, res.target_cinfo)
            }

            Operation::Link(newname) => {
                use crate::nfs::v4::operations::fileops::LinkOp;
                // A7 (v1): the S3 tier keys objects by single-path
                // identity — a hard link gives one inode two names,
                // and eviction/hydration through the second name would
                // corrupt. Refused while the tier is on (same posture
                // as the striped-file refusal below).
                if crate::tier::capture::enabled() {
                    warn!(
                        "⛔ LINK '{}' refused: the S3 tier does not round-trip hard \
                         links (A7, v1)",
                        newname
                    );
                    return OperationResult::Link(Nfs4Status::NotSupp, None);
                }
                // LINK target = SAVED FH (the existing file). A hard
                // link to a striped file would give it a second,
                // UNPINNED name — reads via the link would serve the
                // sparse stub as silent zeros. Refuse for pinned files.
                if let Some(pnfs) = &self.pnfs_handler {
                    if let Some(target_key) = self.pnfs_saved_fh_key(context) {
                        if !pnfs.link_allowed(&target_key) {
                            warn!("⛔ LINK to striped file '{}' refused (pin is path-keyed)", target_key);
                            return OperationResult::Link(Nfs4Status::NotSupp, None);
                        }
                    }
                }
                let op = LinkOp { newname };
                let res = self.file_handler.handle_link(op, context).await;
                OperationResult::Link(res.status, res.change_info)
            }

            Operation::ReadLink => {
                use crate::nfs::v4::operations::fileops::ReadLinkOp;
                let op = ReadLinkOp;
                let res = self.file_handler.handle_readlink(op, context).await;
                OperationResult::ReadLink(res.status, res.link)
            }

            Operation::PutPubFh => {
                context.current_stateid = None;
                use crate::nfs::v4::operations::fileops::PutPubFhOp;
                let op = PutPubFhOp;
                let res = self.file_handler.handle_putpubfh(op, context);
                OperationResult::PutPubFh(res.status)
            }

            // Recovery operations
            Operation::ReclaimComplete(one_fs) => {
                // RFC 8881 §18.51: marks the client as having finished
                // reclaiming pre-restart state. Two scopes:
                //   * `rca_one_fs == FALSE` (whole-client) is the
                //     scope that flips the client's "exited grace
                //     mode" bit. A second whole-client RECLAIM_COMPLETE
                //     returns NFS4ERR_COMPLETE_ALREADY (§18.51.4).
                //   * `rca_one_fs == TRUE` (per-filesystem) is a
                //     filesystem-scoped completion that does not
                //     affect the global "is reclaiming?" state — it
                //     can be repeated per-fs and never bumps to
                //     COMPLETE_ALREADY. We currently don't track
                //     per-fs reclaim state because we serve a single
                //     fsid; just always return OK for this case.
                //   * Session refers to an unknown client → that
                //     would be BADSESSION at the SEQUENCE arm,
                //     so a missing client here is "should never
                //     happen" but we map it to STALE_CLIENTID for
                //     defense-in-depth.
                info!("RECLAIM_COMPLETE: one_fs={}", one_fs);
                let client_id = match context.session_id
                    .and_then(|sid| self.state_mgr.sessions.session_limits(&sid))
                    .map(|s| s.client_id)
                {
                    Some(cid) => cid,
                    None => {
                        warn!("RECLAIM_COMPLETE without preceding SEQUENCE");
                        return OperationResult::ReclaimComplete(Nfs4Status::OpNotInSession);
                    }
                };
                if one_fs {
                    // Per-fs scope: no state mutation, just OK.
                    debug!("RECLAIM_COMPLETE(one_fs=TRUE) on client {} — no-op (single fsid)", client_id);
                    return OperationResult::ReclaimComplete(Nfs4Status::Ok);
                }
                use crate::nfs::v4::state::client::ReclaimCompleteOutcome;
                match self.state_mgr.clients.mark_reclaim_complete(client_id) {
                    ReclaimCompleteOutcome::Set => {
                        info!("RECLAIM_COMPLETE: client {} now exited grace mode", client_id);
                        OperationResult::ReclaimComplete(Nfs4Status::Ok)
                    }
                    ReclaimCompleteOutcome::AlreadyComplete => {
                        warn!("RECLAIM_COMPLETE: client {} already complete", client_id);
                        OperationResult::ReclaimComplete(Nfs4Status::CompleteAlready)
                    }
                    ReclaimCompleteOutcome::NoSuchClient => {
                        warn!("RECLAIM_COMPLETE: client {} not found", client_id);
                        OperationResult::ReclaimComplete(Nfs4Status::StaleClientId)
                    }
                }
            }

            // Security operations
            //
            // RFC 5661 §2.6.3.1.1.8: after SECINFO and SECINFO_NO_NAME the
            // current filehandle is left "unset", so a following GETFH must
            // fail with NFS4ERR_NOFILEHANDLE. We clear CFH on Ok.
            Operation::SecInfo(component) => {
                info!("SECINFO: name={:?}", component);
                let cfh = match &context.current_fh {
                    Some(fh) => fh.clone(),
                    None => return OperationResult::SecInfo(Nfs4Status::NoFileHandle),
                };
                // Resolve CFH → directory path; verify it's a dir and the
                // child exists (NFS4ERR_NOTDIR / NFS4ERR_NOENT otherwise).
                let parent_path = match self.file_handler.fh_manager().resolve_handle(&cfh) {
                    Ok(p) => p,
                    Err(_) => return OperationResult::SecInfo(Nfs4Status::Stale),
                };
                match tokio::fs::metadata(&parent_path).await {
                    Ok(m) if !m.is_dir() => return OperationResult::SecInfo(Nfs4Status::NotDir),
                    Err(_) => return OperationResult::SecInfo(Nfs4Status::Stale),
                    _ => {}
                }
                let child = parent_path.join(&component);
                match tokio::fs::symlink_metadata(&child).await {
                    Ok(_) => {
                        context.clear_current_fh();
                        OperationResult::SecInfo(Nfs4Status::Ok)
                    }
                    Err(_) => OperationResult::SecInfo(Nfs4Status::NoEnt),
                }
            }
            Operation::SecInfoNoName(style) => {
                // SECINFO_NO_NAME (RFC 5661 §18.45). style:
                //   SECINFO_STYLE4_CURRENT_FH = 0  → flavors for CFH
                //   SECINFO_STYLE4_PARENT     = 1  → flavors for CFH's parent
                info!("SECINFO_NO_NAME: style={}", style);
                let cfh = match &context.current_fh {
                    Some(fh) => fh.clone(),
                    None => return OperationResult::SecInfoNoName(Nfs4Status::NoFileHandle),
                };
                if style == 1 {
                    // SECINFO_STYLE4_PARENT of the served root has no NFS-
                    // visible parent → NOENT (pynfs SECNN3). Two roots can
                    // appear here: the pseudo-FS root marker, and (under
                    // single-export "Option B" PUTROOTFH) the export root
                    // itself. Compare CFH's resolved path to the export
                    // root's path to catch both shapes.
                    let mgr = self.file_handler.fh_manager();
                    let is_root = mgr.is_pseudo_root(&cfh)
                        || mgr.resolve_handle(&cfh)
                            .map(|p| p == mgr.get_export_path())
                            .unwrap_or(false);
                    if is_root {
                        return OperationResult::SecInfoNoName(Nfs4Status::NoEnt);
                    }
                }
                context.clear_current_fh();
                OperationResult::SecInfoNoName(Nfs4Status::Ok)
            }

            // pNFS operations
            Operation::LayoutGet { signal_layout_avail, layout_type, iomode, offset, length, minlength, stateid, maxcount } => {
                debug!("🚨🚨🚨 LAYOUTGET OPERATION DISPATCHED IN DISPATCHER.RS 🚨🚨🚨");
                debug!("   offset={}, length={}, iomode={}, layout_type={}", offset, length, iomode, layout_type);
                self.handle_layoutget(signal_layout_avail, layout_type, iomode, offset, length, minlength, stateid, maxcount, context).await
            }
            
            Operation::GetDeviceInfo { device_id, layout_type, maxcount, notify_types } => {
                self.handle_getdeviceinfo(device_id, layout_type, maxcount, notify_types, context)
            }
            
            Operation::LayoutReturn { reclaim, layout_type, iomode, return_body } => {
                self.handle_layoutreturn(reclaim, layout_type, iomode, return_body, context).await
            }

            Operation::LayoutCommit {
                offset, length, reclaim, stateid,
                last_write_offset, time_modify,
                layout_type, layoutupdate,
            } => {
                self.handle_layoutcommit(
                    offset, length, reclaim, stateid,
                    last_write_offset, time_modify,
                    layout_type, layoutupdate, context,
                )
                .await
            }

            // Unsupported operations — RFC 5661 §15.2 distinguishes:
            //   * "illegal" opcodes (reserved 0/1/2 or out of range) MUST be
            //     reported with sentinel resop OP_ILLEGAL and status
            //     NFS4ERR_OP_ILLEGAL;
            //   * "valid but unimplemented" opcodes echo the request opcode
            //     with status NFS4ERR_NOTSUPP.
            // The COMPOUND-level (top-of-reply) status is set from the result's
            // status() and aborts the chain, so the choice has to be made here
            // rather than at encode time.
            Operation::DelegPurge { clientid } => {
                // Deliberate non-support (matches knfsd): DELEGPURGE only
                // means something for a server that retains delegations
                // across CLIENT restart (CLAIM_DELEGATE_PREV), which this
                // server never does. The args are DECODED so the ops
                // behind it in the compound survive — the old default-arm
                // path truncated the whole tail.
                debug!("DELEGPURGE clientid={:#x} -> NOTSUPP", clientid);
                OperationResult::DelegPurge(Nfs4Status::NotSupp)
            }

            Operation::BackchannelCtl { cb_program, cb_sec } => {
                // RFC 8881 §18.33: applies to the session the compound is
                // running on, so it requires a preceding SEQUENCE.
                let Some(sid) = context.session_id else {
                    warn!("BACKCHANNEL_CTL outside a session");
                    return OperationResult::BackchannelCtl(
                        Nfs4Status::OpNotInSession,
                    );
                };
                let cred = crate::nfs::v4::compound::pick_cb_cred(&cb_sec);
                info!(
                    "BACKCHANNEL_CTL: session {:?} cb_program {} → {},                      client offered {} credential(s): {:?} → selected {:?}",
                    sid,
                    self.state_mgr
                        .sessions
                        .get_session(&sid)
                        .map(|s| s.cb_program)
                        .unwrap_or(0),
                    cb_program,
                    cb_sec.len(),
                    cb_sec,
                    cred,
                );
                if self
                    .state_mgr
                    .sessions
                    .set_back_channel(&sid, cb_program, cred)
                {
                    OperationResult::BackchannelCtl(Nfs4Status::Ok)
                } else {
                    OperationResult::BackchannelCtl(Nfs4Status::BadSession)
                }
            }

            Operation::DelegReturn { stateid } => {
                // Resolve the "current stateid" sentinel (RFC 8881
                // §16.2.3.1.2) like every other stateid-carrying op.
                let stateid = match context.resolve_stateid(stateid) {
                    Some(s) => s,
                    None => return OperationResult::DelegReturn(Nfs4Status::BadStateId),
                };
                let res = self.io_handler.handle_delegreturn(stateid, context);
                OperationResult::DelegReturn(res.status)
            }

            Operation::Unsupported(opcode) => {
                let is_illegal = opcode < 3 || opcode > opcode::CLONE;
                let status = if is_illegal {
                    Nfs4Status::OpIllegal
                } else {
                    Nfs4Status::NotSupp
                };
                warn!("Unsupported operation: opcode={} -> {:?}", opcode, status);
                OperationResult::Unsupported { opcode, status }
            }

            // The opcode was recognised but its arguments did not parse.
            // RFC 5661 §15: reply with NFS4ERR_BADXDR, echoing the request
            // opcode in the result so the client can correlate.
            Operation::BadXdr(opcode) => {
                warn!("BADXDR for opcode={}", opcode);
                OperationResult::Unsupported { opcode, status: Nfs4Status::BadXdr }
            }

            // A component name failed utf8str_cs validation (RFC 8881 §14.4).
            Operation::InvalidName(opcode) => {
                warn!("invalid utf8str_cs name for opcode={} → INVAL", opcode);
                OperationResult::Unsupported { opcode, status: Nfs4Status::Inval }
            }

            // Catch-all for any unhandled operations (e.g. an Operation variant
            // that was decoded but the dispatcher hasn't been wired to handle).
            // No opcode available here, so we surface NOTSUPP and let the
            // encoder substitute OP_ILLEGAL.
            _ => {
                warn!("Unhandled operation in dispatcher - returning NotSupp");
                OperationResult::Unsupported { opcode: 0, status: Nfs4Status::OpIllegal }
            }
        }
    }

    /// Get statistics about the server state
    pub fn get_stats(&self) -> ServerStats {
        ServerStats {
            active_clients: self.state_mgr.clients.active_count(),
            active_sessions: self.state_mgr.sessions.active_count(),
            active_stateids: self.state_mgr.stateids.active_count(),
            open_stateids: self.state_mgr.stateids.count_by_type(StateType::Open),
            lock_stateids: self.state_mgr.stateids.count_by_type(StateType::Lock),
        }
    }
    
    // pNFS operation handlers

    /// Export-relative pNFS placement key for `name` inside the
    /// directory `dir_fh` resolves to. None when there's no pnfs
    /// handler, no FH, or the FH doesn't resolve — callers treat None
    /// as "not pNFS-relevant".
    fn pnfs_file_key(&self, dir_fh: Option<&Nfs4FileHandle>, name: &str) -> Option<String> {
        self.pnfs_handler.as_ref()?;
        let dir = self.file_handler.fh_manager().resolve_handle(dir_fh?).ok()?;
        let full = dir.join(name);
        let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
        let key = full
            .strip_prefix(&export)
            .unwrap_or(&full)
            .to_string_lossy()
            .into_owned();
        if key.is_empty() { None } else { Some(key) }
    }

    /// Export-relative key of the file the SAVED FH names (LINK's
    /// target).
    fn pnfs_saved_fh_key(&self, context: &CompoundContext) -> Option<String> {
        let fh = context.saved_fh.as_ref()?;
        let path = self.file_handler.fh_manager().resolve_handle(fh).ok()?;
        let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
        let key = path
            .strip_prefix(&export)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if key.is_empty() { None } else { Some(key) }
    }

    /// The fence consult for the dispatcher-level MDS lanes, which
    /// have a stub PATH rather than the fh-derived identity ioops
    /// works from. Stats the stub for its (dev,ino); an unstattable
    /// stub is a file that is gone, and there is nothing to fence.
    /// `Err(DELAY)` when a recall is in flight.
    fn deleg_fence_stub_path(
        &self,
        path: &std::path::Path,
        context: &CompoundContext,
        site: &'static str,
    ) -> Result<Option<crate::nfs::v4::state::MutationGuard>, Nfs4Status> {
        if !crate::nfs::v4::state::delegations_enabled() {
            return Ok(None);
        }
        use std::os::unix::fs::MetadataExt;
        let Some(ident) = crate::nfs::v4::stat_cache::stat(path)
            .ok()
            .map(|m| (m.dev(), m.ino()))
        else {
            return Ok(None);
        };
        let mutator = context
            .session_id
            .as_ref()
            .and_then(|sid| self.state_mgr.sessions.get_session(sid))
            .map(|s| s.client_id);
        match self.state_mgr.deleg_fence(ident, mutator, false, site) {
            crate::nfs::v4::state::FenceVerdict::Proceed(g) => Ok(g),
            crate::nfs::v4::state::FenceVerdict::Delay => {
                info!("{}: delegation recall in flight → DELAY", site);
                Err(Nfs4Status::Delay)
            }
        }
    }

    /// Export-relative key of the file the CURRENT FH names (SETATTR's
    /// and OPEN's target). None when there's no pnfs handler, no FH, or
    /// the FH doesn't resolve — callers treat None as "not
    /// pNFS-relevant".
    fn pnfs_current_fh_key(&self, context: &CompoundContext) -> Option<String> {
        self.pnfs_handler.as_ref()?;
        let fh = context.current_fh.as_ref()?;
        let path = self.file_handler.fh_manager().resolve_handle(fh).ok()?;
        let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
        let key = path
            .strip_prefix(&export)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if key.is_empty() { None } else { Some(key) }
    }

    /// The inode of `key`'s stub — the identity the extent tables key
    /// on. 0 = unresolvable (already removed): the hooks treat that as
    /// "leak to the sweep, loudly".
    fn ino_for_key(&self, key: &str) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
        std::fs::metadata(export.join(key)).map(|m| m.ino()).unwrap_or(0)
    }

    /// Whether the CURRENT filehandle lives on a scsi-class
    /// (pnfs-block) volume. False when there is no pNFS handler, no
    /// CFH, or the key does not resolve — every "don't know" answers
    /// File, which keeps the historical path untouched.
    fn scsi_class_cfh(&self, context: &CompoundContext) -> bool {
        match (self.pnfs_handler.as_ref(), self.pnfs_current_fh_key(context)) {
            (Some(p), Some(key)) => {
                p.layout_class_for(&key) == crate::pnfs::mds::layout::LayoutClass::Scsi
            }
            _ => false,
        }
    }

    /// NFS4ERR_NOTSUPP when the CURRENT filehandle names a striped file,
    /// else None (proceed). For the space-management ops whose whole
    /// premise is that the local file holds the data.
    ///
    /// NOTSUPP rather than a hard error: it is what this server already
    /// answers for the operations it declines on a striped file (LINK,
    /// RENAME) and for READ_PLUS, whose fallback to plain READ was
    /// observed live during F15. What NOTSUPP costs on these three ops is
    /// NOT established — in particular whether a Linux client clears the
    /// capability mount-wide or re-asks per call — and ALLOCATE is the one
    /// op with prior wire evidence of arriving at all (PG16's
    /// posix_fallocate, captured per-op on runw).
    fn refuse_if_striped(&self, op: &str, context: &CompoundContext) -> Option<Nfs4Status> {
        let pnfs = self.pnfs_handler.as_ref()?;
        let key = self.pnfs_current_fh_key(context)?;
        if !pnfs.is_pnfs_managed(&key) {
            return None;
        }
        warn!(
            "⛔ {} refused for striped file '{}' — its bytes live on the DSes and the MDS file is a sparse size-only stub, so this would report success against data that is not here (NFS4ERR_NOTSUPP)",
            op, key
        );
        Some(Nfs4Status::NotSupp)
    }

    /// Disposition for READ/WRITE through the MDS when the current
    /// filehandle names a striped (placement-pinned) file. Such a
    /// file's data is NOT here — the local file is a sparse stub — so
    /// the op is either parked (NFS4ERR_DELAY, while a pinned DS is
    /// down within the bounded window) or failed (NFS4ERR_IO, once the
    /// fleet is healthy or the outage exceeds the ceiling — the only
    /// completion that springs the kernel client's MDS-fallback loop).
    /// Standalone and DS roles have no pnfs_handler and serve
    /// everything; files the MDS holds that were never layouted stay
    /// fully accessible.
    ///
    /// Returns the resolved [`StubTarget`] alongside the disposition so
    /// the F66 Proxy arm doesn't re-resolve: the stub is the size
    /// authority for hole resolution on proxied reads and the set_len
    /// target after extending proxied writes.
    fn stub_io_disposition(
        &self,
        context: &CompoundContext,
        op: &str,
        stateid: &StateId,
        want_writable: bool,
    ) -> (crate::pnfs::FallbackIoDisposition, Option<StubTarget>) {
        use crate::pnfs::FallbackIoDisposition as D;
        // No pNFS handler = not an MDS = no striped files exist here,
        // so a local serve is the only correct answer and cannot
        // substitute a stub for stripes. The one fail-open that is
        // safe by construction rather than by argument.
        let pnfs = match &self.pnfs_handler {
            Some(p) => p,
            None => return (D::Serve, None),
        };
        // No CFH: the op names no file, so it cannot produce bytes —
        // the io handler answers NFS4ERR_NOFILEHANDLE below.
        let fh = match &context.current_fh {
            Some(fh) => fh,
            None => return (D::Serve, None),
        };

        // THE COMPLETENESS ARGUMENT (F68 correctness fix).
        //
        // The io handler can produce bytes from exactly two places: a
        // path `resolve_handle` gives it, or — when that fails — the
        // open fd its own `stale_open_fallback` finds by stateid /
        // embedded path / ino. This gate used to ask about the FIRST
        // only and answer Serve when it was unavailable, so an
        // unresolvable handle skipped the striped-file check while
        // READ went right on serving the cached fd. On an MDS that fd
        // is the file's SPARSE STUB: zeros returned with NFS4_OK, no
        // error, no short read, DS logs clean — and the WRITE mirror
        // lands client bytes in the stub where no layout reader will
        // ever see them (silent write loss, the same trigger).
        //
        // Both routes are consulted here, so every path that can
        // produce bytes is covered. When NEITHER yields a path the
        // io handler cannot serve either — it answers STALE — so
        // Serve is safe there by the same argument.
        // The stateid is NOT optional, deliberately. `stale_open_fallback`
        // tries three keys — the stateid's cache entry, then the handle's
        // embedded path, then its ino — and the last two are INDEPENDENT
        // lookups that succeed with no stateid hit at all. So a caller
        // that passed "no stateid" would skip this gate's fallback consult
        // while the io handler's own fallback still found an fd and served
        // it: a hole of exactly the shape this fix closes. Requiring the
        // stateid makes that unrepresentable rather than merely absent.
        let resolved = self.file_handler.fh_manager().resolve_handle(fh).ok();
        let via_fallback = resolved.is_none();
        let path = match resolved.or_else(|| {
            self.io_handler
                .fallback_serve_path(fh, &stateid.other, want_writable)
        }) {
            Some(p) => p,
            None => return (D::Serve, None),
        };

        let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
        let file_key = path
            .strip_prefix(&export)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        // The export root itself: a READ/WRITE of a directory, which
        // the io handler refuses. No file, nothing to substitute.
        if file_key.is_empty() {
            return (D::Serve, None);
        }
        let disp = match pnfs.fallback_io_disposition(&file_key) {
            D::Serve => D::Serve,
            D::Delay => {
                warn!(
                    "⛔ {} through MDS refused for striped file '{}' — data lives on the DSes, the local file is a sparse stub. NFS4ERR_DELAY (pinned DS down, within the bounded window)",
                    op, file_key
                );
                D::Delay
            }
            D::FailFast => {
                warn!(
                    "⛔ {} through MDS failed fast for striped file '{}' — pinned DSes down past the ceiling, or the fallback proxy is off/unconfigured; NFS4ERR_IO is the client's recovery signal (runbook: the DELAY livelock)",
                    op, file_key
                );
                D::FailFast
            }
            // F66: healthy fleet — apply the I/O to the stripes through
            // the DsControl proxy instead of refusing a legal fallback
            // (the straggler-EIO fsx failure). The stub path rides
            // along: it is the size authority for hole resolution and
            // the set_len target for extending writes.
            D::Proxy => {
                // Per-op line at debug only: the proxy lane runs at
                // full RPC rate (runbg: ~3000 ops/s), and the F68a
                // meter + reporter carry the signal at INFO/WARN.
                debug!("🔁 {} through MDS for striped '{}' → fallback proxy", op, file_key);
                D::Proxy
            }
        };
        // A striped file that only the FALLBACK route could name is
        // the corruption trigger itself: before this gate covered it,
        // this exact op served the stub. Say so at WARN — the defect
        // shipped in v1.43.0 and its whole cost was silence.
        if via_fallback && !matches!(disp, D::Serve) {
            warn!(
                "🚨 {} on striped '{}' reached the MDS lane with an UNRESOLVABLE filehandle — \
                 the pre-fix build served this file's sparse stub here (zeros with NFS4_OK on \
                 READ, lost bytes on WRITE). Refusing per the disposition above.",
                op, file_key
            );
        }
        (disp, Some(StubTarget { file_key, path }))
    }

    /// Refine the block lane's blanket NFS4ERR_IO for a WRITE that fell
    /// back to the MDS (design doc §12, "capacity semantics become
    /// real").
    ///
    /// The belt says FailFast for every scsi-class file because the MDS
    /// holds no bytes for one — true, but it collapses two very
    /// different situations into one errno. When the arena still has
    /// headroom, the client is here because of a layout problem and EIO
    /// is the honest, recoverable answer. When the arena is EXHAUSTED,
    /// the client is here because LAYOUTGET answered LAYOUTUNAVAIL over
    /// `NoSpace` — the volume is full, and the app deserves the errno
    /// that says so. ENOSPC is also the one an application can act on:
    /// EIO on a full filesystem reads as data loss.
    ///
    /// Read-side callers do NOT use this: a read is never out of space.
    async fn block_write_failfast_status(
        &self,
        stub: &Option<StubTarget>,
    ) -> Nfs4Status {
        let (Some(pnfs), Some(t)) = (&self.pnfs_handler, stub.as_ref()) else {
            return Nfs4Status::Io;
        };
        if pnfs.layout_class_for(&t.file_key) != crate::pnfs::mds::layout::LayoutClass::Scsi {
            return Nfs4Status::Io;
        }
        let Some(backend) = pnfs.extent_backend() else {
            return Nfs4Status::Io;
        };
        let Some(volume) = t.file_key.split('/').find(|c| !c.is_empty()) else {
            return Nfs4Status::Io;
        };
        // Any failure to ASK stays EIO — an unknown capacity state must
        // not be reported as a definite "disk full".
        match backend.extent_volume_headroom(volume).await {
            Ok(Ok(0)) => {
                tracing::error!(
                    "🈵 WRITE through MDS for block volume '{}' with an EXHAUSTED extent \
                     arena — NFS4ERR_NOSPC (the app sees ENOSPC). Expand the PVC to raise \
                     the allocation ceiling.",
                    volume
                );
                Nfs4Status::NoSpc
            }
            _ => Nfs4Status::Io,
        }
    }

    /// Past-EOF READ on a block-class file: 0 bytes with `eof`, not EIO.
    ///
    /// Rig-found (the frozen-VM zombie drill, 2026-08-11): a probing
    /// O_DIRECT read past the end of the file gets no layout for a range
    /// that has no extents, falls to the MDS lane, and collects the
    /// block belt's blanket EIO — which is wrong, and noisy enough to
    /// look like a failure on a passing drill. RFC 5661 §12.5.4 makes
    /// the server's committed size authoritative for readers (that is
    /// what LAYOUTCOMMIT is for), so at or past that size the correct
    /// answer is a short read with eof set.
    ///
    /// Deliberately narrow, and narrower than the first cut: only
    /// at-or-past the stub's size, only for the scsi class, and only
    /// when THE EXTENT MAP AGREES the file ends there.
    ///
    /// That last condition is not paranoia — the first version shipped
    /// without it and the zombie drill caught it the same day. The
    /// stub's length only advances at LAYOUTCOMMIT, so between a
    /// client's write and its commit the extent map covers bytes the
    /// stub does not; answering "EOF" for those turns a loud, retryable
    /// refusal into a SILENT SHORT READ, which is the same family of
    /// failure as serving zeros. When committed extents reach past the
    /// stub, the stub is what is stale — so the belt's EIO stands and
    /// the reader retries into the truth.
    async fn block_read_eof(&self, stub: &Option<StubTarget>, offset: u64) -> bool {
        let (Some(pnfs), Some(t)) = (&self.pnfs_handler, stub.as_ref()) else {
            return false;
        };
        if pnfs.layout_class_for(&t.file_key) != crate::pnfs::mds::layout::LayoutClass::Scsi {
            return false;
        }
        let Ok(meta) = std::fs::metadata(&t.path) else {
            return false;
        };
        let size = meta.len();
        if offset < size {
            return false;
        }
        let (Some(backend), Some(volume)) = (
            pnfs.extent_backend(),
            t.file_key.split('/').find(|c| !c.is_empty()),
        ) else {
            return false;
        };
        use std::os::unix::fs::MetadataExt;
        match backend.extent_committed_end(volume, meta.ino()).await {
            // Committed bytes past the stub's idea of the end: the SIZE
            // is stale, not the read. Fall through to the loud answer.
            Ok(Ok(end)) => end <= size,
            // Cannot ask ⇒ do not claim EOF.
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Map a wire `layout_type` onto the one layout type this server
    /// actually serves, for the operations that *emit* a layout-typed
    /// body: LAYOUTGET and GETDEVICEINFO.
    ///
    /// We advertise `[LAYOUT4_NFSV4_1_FILES]` and nothing else — both
    /// `FATTR4_FS_LAYOUT_TYPES` encoder arms in `operations/fileops.rs`
    /// call the shared `encode_fs_layout_types`, which emits the
    /// one-element array `[1]` — and both replies are encoded
    /// as files-layout structures (`nfsv4_1_file_layout4`,
    /// `nfsv4_1_file_layout_ds_addr4`).
    ///
    /// So anything other than type 1 must be refused *here*. Accepting
    /// it and then encoding a files-layout body is worse than refusing:
    /// the client is told NFS4_OK and handed a structure that is not
    /// the one it asked for. Type 4 (FFLv4, RFC 8435) was accepted this
    /// way — LAYOUTGET answered it with a body tagged type 1, and
    /// GETDEVICEINFO echoed type 4 back over a files-layout device
    /// address. Latent only because nothing advertises type 4; one flag
    /// away from a client acting on a mislabelled body.
    ///
    /// RFC 8881 §18.43.3 (LAYOUTGET) and §18.40.3 (GETDEVICEINFO):
    /// NFS4ERR_UNKNOWN_LAYOUTTYPE is the error for a layout type the
    /// server does not support. NFS4ERR_NOTSUPP, which this used to
    /// return for types 2 and 3, is the generic "op not supported" and
    /// says nothing about *why*.
    ///
    /// LAYOUTRETURN deliberately does not use this — see the note there.
    /// (Since the pnfs-block class: type 5, LAYOUT4_SCSI, is also in
    /// the served set — but only for scsi-class VOLUMES. This function
    /// answers "does this server speak the type at all"; the per-volume
    /// policing — a files volume refuses 5, a scsi volume refuses 1 —
    /// happens in the handlers, where the file's class is known.)
    fn layout_type_served(
        layout_type: u32,
    ) -> Result<crate::pnfs::mds::layout::LayoutType, Nfs4Status> {
        match layout_type {
            1 => Ok(crate::pnfs::mds::layout::LayoutType::NfsV4_1Files),
            5 => Ok(crate::pnfs::mds::layout::LayoutType::Scsi),
            _ => Err(Nfs4Status::UnknownLayoutType),
        }
    }

    async fn handle_layoutget(
        &self,
        _signal_layout_avail: bool,
        layout_type: u32,
        iomode: u32,
        offset: u64,
        length: u64,
        _minlength: u64,
        stateid: StateId,
        _maxcount: u32,
        context: &CompoundContext,
    ) -> OperationResult {
        use crate::pnfs::mds::operations::LayoutGetArgs;
        use crate::pnfs::mds::layout::{LayoutOwner, IoMode};
        use crate::nfs::xdr::XdrEncoder;
        
        // Check if pNFS handler is available
        let pnfs = match &self.pnfs_handler {
            Some(handler) => handler,
            None => {
                warn!("❌ LAYOUTGET requested but pNFS not configured");
                return OperationResult::LayoutGet(Nfs4Status::NotSupp, None);
            }
        };
        
        debug!("📥📥📥 LAYOUTGET RECEIVED 📥📥📥");
        debug!("📥 LAYOUTGET: offset={}, length={}, iomode={}, layout_type={}", offset, length, iomode, layout_type);

        // A layout is granted READ or RW. LAYOUTIOMODE4_ANY is for
        // LAYOUTRETURN and CB_LAYOUTRECALL, and a LAYOUTGET asking for it
        // "MUST return NFS4ERR_BADIOMODE" (RFC 8881 §18.43.3), as one
        // asking for anything that is not an iomode does. Ahead of the
        // delegation fence and the scsi path, so it starts no recall and
        // reaches no grant.
        if !matches!(iomode, 1 | 2) {
            warn!("❌ LAYOUTGET for iomode {} — only READ (1) and RW (2) are granted → BADIOMODE", iomode);
            return OperationResult::LayoutGet(Nfs4Status::BadIoMode, None);
        }
        
        // Get current filehandle
        let (filehandle, file_key, fs_path) = match context.current_fh {
            Some(ref fh) => {
                // Export-relative path — the stable identity that keys
                // the file's pinned stripe placement. Raw FH bytes
                // won't do: they embed the server instance id.
                let path = match self.file_handler.fh_manager().resolve_handle(fh) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("❌ LAYOUTGET: stale/invalid CFH: {}", e);
                        return OperationResult::LayoutGet(Nfs4Status::Stale, None);
                    }
                };
                let export = self.file_handler.fh_manager().get_export_path().to_path_buf();
                let mut file_key = path
                    .strip_prefix(&export)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                if file_key.is_empty() {
                    // LAYOUTGET on the export root itself (kernel
                    // probes it at mount time) — keep the key non-empty
                    // so the placement table stays unambiguous.
                    file_key = "/".to_string();
                }
                (fh.data.clone(), file_key, path)
            }
            None => {
                warn!("❌ LAYOUTGET: No current filehandle");
                return OperationResult::LayoutGet(Nfs4Status::NoFileHandle, None);
            }
        };

        // Resolve the calling client and session from the COMPOUND
        // context — RFC 8881 §12.5 ties every layout to the issuing
        // (clientid, sessionid) so CB_LAYOUTRECALL can find the
        // backchannel and LAYOUTRETURN ALL/FSID can filter by client.
        let (owner_client_id, owner_session_id) = match context.session_id {
            Some(sid) => {
                let cid = self.state_mgr.sessions
                    .session_limits(&sid)
                    .map(|s| s.client_id)
                    .unwrap_or(0);
                (cid, sid.0)
            }
            None => {
                warn!("❌ LAYOUTGET without preceding SEQUENCE — no session context");
                return OperationResult::LayoutGet(Nfs4Status::OpNotInSession, None);
            }
        };
        // The fsid lives on the FH; we don't extract it yet (the FH
        // manager only stores paths). Until that's wired, treat every
        // layout as living in fsid=1 — it doesn't change recall routing,
        // just makes LAYOUTRETURN FSID degenerate to LAYOUTRETURN ALL.
        let owner = LayoutOwner {
            client_id: owner_client_id,
            session_id: owner_session_id,
            fsid: 1,
        };

        // pNFS Kerberos, Phase 1: no files layout for a Kerberos caller
        // (`withhold_gss_layouts`). LAYOUTUNAVAIL is the answer the
        // client already treats as "do this file's I/O through the MDS".
        // Ahead of the delegation fence below (no recall for a layout
        // that will not be granted) and of any placement mint, so the
        // file stays MDS-native. F67: a stub with bytes is never pinned
        // later, so a file a Kerberos client writes stays on the MDS.
        // The scsi class is not withheld: its data goes over NVMe-oF,
        // not NFS, and the MDS lane cannot serve it.
        if self.gss_layout_withheld(context)
            && pnfs.layout_class_for(&file_key) != crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            if let Some(m) = &self.f68a {
                m.layoutget_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            debug!(
                "LAYOUTGET '{}' iomode {}: RPCSEC_GSS caller, layouts withheld \
                 (FLINT_PNFS_LAYOUTS_FOR_GSS off) → LAYOUTUNAVAIL",
                file_key, iomode
            );
            return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
        }
        // Layouts granted to Kerberos callers, but only while every data
        // server does Kerberos AND refuses AUTH_SYS. A Linux client that
        // cannot get a GSS context with a DS sends it the data as AUTH_SYS
        // (plan, Phase 0 E1); only the DS's floor stops that, and then the
        // client falls back to the MDS (Phase 3, arm G). A DS without a
        // keytab or a floor (arm H: a misconfiguration, or a DS from
        // before the posture was reported) would take the data
        // unauthenticated, so no Kerberos caller gets a layout while one
        // is registered.
        if context.principal.starts_with(b"gss:")
            && pnfs.layout_class_for(&file_key) != crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            let unready = pnfs.gss_unready_data_servers();
            if !unready.is_empty() {
                if let Some(m) = &self.f68a {
                    m.layoutget_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                debug!(
                    "LAYOUTGET '{}' iomode {}: RPCSEC_GSS caller, but data servers {:?} lack Kerberos or a floor → LAYOUTUNAVAIL",
                    file_key, iomode, unready
                );
                return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
            }
        }

        // Conflict site 9 (design §5.2, slice 5): an RW layout on a file
        // some other client holds a READ delegation on. The
        // holder's cache would go stale with no RPC ever crossing the
        // MDS, so recall first and answer LAYOUTTRYLATER: the same
        // "come back once the stripes are consistent" the truncate-
        // dirty gate answers, and Linux retries it for ~2 lease times
        // before falling back to MDS I/O — whose WRITE lane is fenced
        // too, so both paths converge on the recall. The guard rides
        // across the grant so rule 6's index sees the layout before
        // any grant can re-check. Both classes: a scsi RW layout is a
        // block-level writer the MDS sees even less of.
        let _deleg_guard = if iomode == 2 {
            match self.deleg_fence_stub_path(&fs_path, context, "layoutget_rw") {
                Ok(g) => g,
                Err(_) => {
                    info!(
                        "LAYOUTGET '{}' iomode {}: delegation recall in flight → LAYOUTTRYLATER",
                        file_key, iomode
                    );
                    return OperationResult::LayoutGet(Nfs4Status::LayoutTrylater, None);
                }
            }
        } else {
            None
        };

        // Per-volume class dispatch (design doc §5): the scsi grant
        // path. The allocator's grant rows are the authority on what
        // the client holds; the layout state machine entry minted here
        // is the RECALL HANDLE (stateid ↔ owner/file), so nothing is
        // ever granted that CB_LAYOUTRECALL cannot find.
        if pnfs.layout_class_for(&file_key) == crate::pnfs::mds::layout::LayoutClass::Scsi {
            if layout_type != 5 {
                warn!(
                    "❌ LAYOUTGET type {} on scsi-class volume (file '{}') — serves 5 only",
                    layout_type, file_key
                );
                return OperationResult::LayoutGet(Nfs4Status::UnknownLayoutType, None);
            }
            return self
                .handle_layoutget_scsi(
                    pnfs, &file_key, &fs_path, filehandle, iomode, offset, length,
                    _minlength, &stateid, context,
                )
                .await;
        }

        // The converse policing: a files-class volume serves type 1
        // only. Refusing here keeps the status honest
        // (UNKNOWN_LAYOUTTYPE, not a mapped-away LAYOUTUNAVAILABLE).
        if layout_type == 5 {
            warn!(
                "❌ LAYOUTGET type 5 on files-class volume (file '{}') — serves 1 only",
                file_key
            );
            return OperationResult::LayoutGet(Nfs4Status::UnknownLayoutType, None);
        }

        // Convert arguments
        let args = LayoutGetArgs {
            signal_layout_avail: _signal_layout_avail,
            layout_type: match Self::layout_type_served(layout_type) {
                Ok(lt) => lt,
                Err(status) => {
                    warn!("❌ LAYOUTGET for layout type {} — we serve FILES (1) only",
                          layout_type);
                    return OperationResult::LayoutGet(status, None);
                }
            },
            iomode: match iomode {
                1 => IoMode::Read,
                2 => IoMode::ReadWrite,
                // Refused above.
                _ => return OperationResult::LayoutGet(Nfs4Status::BadIoMode, None),
            },
            offset,
            length,
            minlength: _minlength,
            stateid: {
                let mut sid = [0u8; 16];
                sid[0..4].copy_from_slice(&stateid.seqid.to_be_bytes());
                sid[4..16].copy_from_slice(&stateid.other);
                sid
            },
            maxcount: _maxcount,
            filehandle: filehandle.clone(),
            file_key,
            owner,
        };
        
        // F68a: layout grants/refusals are THE discriminator for a
        // fallback flip — they show whether a client doing MDS I/O
        // stopped asking for layouts (client-side latch) or was
        // refused them (server-side). Low-rate (per open), so INFO.
        let lg_file = args.file_key.clone();
        let lg_iomode = args.iomode;

        // Call pNFS handler
        match pnfs.layoutget(args) {
            Ok(result) => {
                if let Some(m) = &self.f68a {
                    m.layoutget_granted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                info!(
                    "📄 LAYOUTGET granted: '{}' iomode {:?} ({} layout(s))",
                    lg_file, lg_iomode, result.layouts.len()
                );
                debug!("   Available data servers: {}", result.layouts.len());
                
                // Encode result
                let mut encoder = XdrEncoder::new();
                encoder.encode_bool(result.return_on_close);
                // Encode stateid (16 bytes fixed, NO length prefix per RFC 5661)
                // CRITICAL: stateid is a fixed structure, not variable-length opaque
                // Use encode_fixed_opaque which writes bytes + padding but NO length prefix
                encoder.encode_fixed_opaque(&result.stateid);
                
                // Encode layouts array - one layout per request
                // Each layout may contain multiple segments for striping
                encoder.encode_u32(result.layouts.len() as u32);
                for layout in &result.layouts {
                    // layout4 = { offset, length, iomode, layout_content4 }
                    encoder.encode_u64(layout.offset);
                    encoder.encode_u64(layout.length);
                    encoder.encode_u32(iomode);

                    // Use NFSv4.1 FILE layout (RFC 5661 §13). FFLv4 (RFC 8435)
                    // is more flexible but has subtle ff_layout4 framing
                    // requirements that the Linux kernel parses very strictly;
                    // FILE layout is the most widely tested path. Smoke-test
                    // observation: the kernel was issuing LAYOUTGET in FFLv4
                    // mode but never following up with GETDEVICEINFO — the
                    // body parsed cleanly, the kernel just couldn't find a
                    // path to actual I/O and fell back to MDS-direct.
                    const LAYOUT_TYPE_NFSV4_1_FILES: u32 = 1;
                    encoder.encode_u32(LAYOUT_TYPE_NFSV4_1_FILES);

                    if layout.segments.is_empty() {
                        warn!("❌ Layout has no segments!");
                        return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
                    }

                    debug!("   📤 Encoding FILE layout (RFC 5661 §13.3) with {} segments",
                          layout.segments.len());

                    // Stripe unit + composite deviceid come from the
                    // file's pinned placement (carried on the Layout),
                    // NOT the live config/registry — they must match
                    // what GETDEVICEINFO will resolve for this group.
                    // Phase 4: the DS handles signed for this session's
                    // node. A legacy pin carries the MDS's own handle,
                    // which a DS enforcing signed handles refuses: no
                    // layout, so the I/O goes through the MDS.
                    let node = self
                        .ds_fh_keys
                        .as_ref()
                        .map(|_| crate::pnfs::ds_fh::node_of(&self.session_client_principal(context).unwrap_or_default()));
                    if let Some(n) = &node {
                        // Info: a DS refusal names the file, and this line
                        // the node its handles were signed for.
                        info!("LAYOUTGET '{}': file {} data server handles signed for node {:?}", lg_file, layout.file_id, String::from_utf8_lossy(n));
                    }
                    if self.ds_fh_keys.is_some() && layout.file_id == 0 {
                        warn!("LAYOUTGET '{}': a legacy pin cannot carry a signed data server handle → LAYOUTUNAVAIL", lg_file);
                        return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
                    }
                    // Phase 4b: and for the file's volume (the first
                    // component of its export path), so a DS with the
                    // per-volume map stops serving them at a detach.
                    let volume = crate::pnfs::ds_fh::volume_tag(
                        &crate::nfs::node_authz::volume_of(std::path::Path::new(&lg_file)).unwrap_or_default(),
                    );
                    let layout_content = Self::encode_file_layout_striped(
                        &layout.segments,
                        &filehandle,
                        layout.stripe_unit,
                        layout.device_id_bin,
                        layout.file_id,
                        layout.stripe_width,
                        self.ds_fh_keys.as_deref().zip(node.as_deref()).map(|(k, n)| (k, n, volume)),
                    );

                    debug!("   📤 FILE layout content encoded: {} bytes", layout_content.len());
                    encoder.encode_opaque(&layout_content);
                }
                
                let final_response = encoder.finish();
                debug!("✅ LAYOUTGET successful: {} layouts returned", result.layouts.len());
                debug!("✅ Total LAYOUTGET response: {} bytes", final_response.len());
                debug!("✅ Response hex (first 128 bytes): {:02x?}", &final_response[..final_response.len().min(128)]);
                OperationResult::LayoutGet(Nfs4Status::Ok, Some(final_response))
            }
            Err(e) => {
                if let Some(m) = &self.f68a {
                    m.layoutget_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                warn!(
                    "❌ LAYOUTGET refused: '{}' iomode {:?} → {:?}",
                    lg_file, lg_iomode, e
                );
                let status = match e {
                    // Truncate-dirty gate: transient — the client
                    // retries (or falls back to MDS I/O, which parks on
                    // the same gate) until the DS stripe truncation is
                    // confirmed.
                    crate::pnfs::mds::operations::LayoutGetError::TryLater => {
                        Nfs4Status::LayoutTrylater
                    }
                    // A layout stateid that cannot be extended: Linux
                    // drops its layout for the file and asks again with
                    // its OPEN stateid.
                    crate::pnfs::mds::operations::LayoutGetError::BadStateId => {
                        Nfs4Status::BadStateId
                    }
                    _ => Nfs4Status::LayoutUnavail,
                };
                OperationResult::LayoutGet(status, None)
            }
        }
    }
    
    /// The scsi layout body (RFC 8154 §2.4, `pnfs_scsi_layout4`): the
    /// extent list, each extent carrying the volume deviceid, the
    /// file/storage offsets, and its state — INVALID_DATA until the
    /// client's LAYOUTCOMMIT promotes it (reads of INVALID extents are
    /// zeros client-side, which is what makes an uncommitted grant
    /// unobservable).
    fn encode_scsi_layout(
        segments: &[ScsiSegment],
        device_id: &[u8; 16],
    ) -> bytes::Bytes {
        use crate::nfs::xdr::XdrEncoder;
        let mut e = XdrEncoder::new();
        e.encode_u32(segments.len() as u32);
        for s in segments {
            e.encode_fixed_opaque(device_id); // se_vol_id (deviceid4, fixed 16)
            e.encode_u64(s.file_offset); // se_file_offset
            e.encode_u64(s.length); // se_length
            e.encode_u64(s.storage_offset); // se_storage_offset
            e.encode_u32(s.state); // pnfs_scsi_extent_state4
        }
        e.finish()
    }

    /// Build a READ layout's segment list: committed extents as
    /// READ_DATA, every gap — leading, interior, trailing — as NONE_DATA
    /// (reads as zeros client-side). Kernel-verified constraints
    /// (`verify_extent`, v6.14/v7.0): a read layout REFUSES
    /// RW_DATA/INVALID_DATA outright, and extents must tile the layout
    /// range contiguously from its offset — which is why the holes must
    /// be filled rather than skipped.
    fn scsi_read_segments(
        extents: &[crate::state_backend::extent_alloc::GrantedExtent],
        offset: u64,
        length: u64,
    ) -> Vec<ScsiSegment> {
        const READ_DATA: u32 = 1;
        const NONE_DATA: u32 = 3;
        let end = offset.saturating_add(length);
        let mut segs = Vec::new();
        let mut cursor = offset;
        for x in extents {
            // Clip to the requested window; the allocator returns whole
            // extents, which may start before `offset` or run past `end`.
            let x_start = x.logical_offset.max(offset);
            let x_end = (x.logical_offset + x.length).min(end);
            if x_end <= x_start {
                continue;
            }
            if x_start > cursor {
                segs.push(ScsiSegment {
                    file_offset: cursor,
                    length: x_start - cursor,
                    storage_offset: 0,
                    state: NONE_DATA,
                });
            }
            segs.push(ScsiSegment {
                file_offset: x_start,
                length: x_end - x_start,
                storage_offset: x.physical_offset + (x_start - x.logical_offset),
                state: READ_DATA,
            });
            cursor = x_end;
        }
        if cursor < end {
            segs.push(ScsiSegment {
                file_offset: cursor,
                length: end - cursor,
                storage_offset: 0,
                state: NONE_DATA,
            });
        }
        segs
    }

    /// The scsi-class LAYOUTGET: allocate extents (fresh space only —
    /// reuse stays locked until the MDS initiator can write_zeroes,
    /// per GrantedExtent::needs_scrub), record the grant in the recall
    /// handle — the layout the client presented, extended, or a fresh
    /// one for an OPEN stateid (RFC 8881 §12.5.3) — and encode
    /// pnfs_scsi_layout4. READ iomode takes the non-allocating query
    /// and the READ_DATA/NONE_DATA presentation instead.
    #[allow(clippy::too_many_arguments)]
    async fn handle_layoutget_scsi(
        &self,
        pnfs: &std::sync::Arc<dyn crate::pnfs::PnfsOperations>,
        file_key: &str,
        fs_path: &std::path::Path,
        filehandle: Vec<u8>,
        iomode: u32,
        offset: u64,
        length: u64,
        minlength: u64,
        stateid: &StateId,
        context: &CompoundContext,
    ) -> OperationResult {
        use crate::nfs::xdr::XdrEncoder;
        use crate::pnfs::mds::layout::{IoMode, LayoutOwner};

        let refused = |m: &Option<std::sync::Arc<crate::pnfs::mds::f68a_meter::DataPathMeter>>| {
            if let Some(m) = m {
                m.layoutget_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        };

        let im = match iomode {
            1 => IoMode::Read,
            2 => IoMode::ReadWrite,
            // ANY is a LAYOUTRETURN concept; a grant must pick.
            _ => return OperationResult::LayoutGet(Nfs4Status::BadIoMode, None),
        };
        let Some(backend) = pnfs.extent_backend() else {
            refused(&self.f68a);
            warn!("❌ LAYOUTGET (scsi) '{}': handler has no extent backend", file_key);
            return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
        };
        let Some(volume) = file_key.split('/').find(|c| !c.is_empty()).map(str::to_string)
        else {
            return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
        };
        let (client_id, session_id) = match context.session_id {
            Some(sid) => (
                self.state_mgr.sessions.session_limits(&sid).map(|s| s.client_id).unwrap_or(0),
                sid.0,
            ),
            None => return OperationResult::LayoutGet(Nfs4Status::OpNotInSession, None),
        };
        if client_id == 0 {
            return OperationResult::LayoutGet(Nfs4Status::OpNotInSession, None);
        }
        // file_id = the stub's inode — the identity the fileid attr
        // reports and the extent tables key on.
        use std::os::unix::fs::MetadataExt;
        let (file_id, file_size) = match std::fs::metadata(fs_path) {
            Ok(m) => (m.ino(), m.len()),
            Err(e) => {
                warn!("❌ LAYOUTGET (scsi): stat {:?}: {}", fs_path, e);
                return OperationResult::LayoutGet(Nfs4Status::Stale, None);
            }
        };
        // Grant window: the desired length capped at 1 GiB per grant
        // (to-EOF requests would otherwise allocate the whole arena),
        // floored at minlength (RFC: the server must satisfy at least
        // that), clamped into the allocator's i64 domain. NoSpace past
        // the ceiling is the allocator's honest answer.
        let i64_room = (i64::MAX as u64).saturating_sub(offset);
        let want = length.min(1 << 30).max(minlength).min(i64_room);
        // A READ grant covers at least the read window, clamped to EOF.
        // Linux asks for exactly the I/O's range on an O_DIRECT read
        // (`nfs_dreq_bytes_left`), so a layout of only that range costs
        // every next read its own LAYOUTGET, one at a time. EOF bounds
        // it so the NONE_DATA filler stays inside the file.
        let want = if im == IoMode::Read {
            want.max(scsi_read_window().min(file_size.saturating_sub(offset))).min(i64_room)
        } else {
            want
        };
        if want == 0 {
            return OperationResult::LayoutGet(Nfs4Status::Inval, None);
        }

        // Host admission BEFORE the grant transaction (design doc §5:
        // the grant lifecycle drives the export allow-list). Ordered
        // this way so a failed admission leaves no grant behind — the
        // client simply retries. A client whose NVMe identity we cannot
        // derive can never reach the device, so granting it extents
        // would be theater: LAYOUTUNAVAIL is the honest refusal.
        let Some(host_nqn) = self
            .state_mgr
            .clients
            .get_client(client_id)
            .and_then(|c| Self::hostnqn_from_co_ownerid(&c.owner))
        else {
            refused(&self.f68a);
            warn!(
                "❌ LAYOUTGET (scsi) '{}': cannot derive an NVMe host identity for \
                 client {} — expected the Linux uniform co_ownerid shape",
                file_key, client_id
            );
            return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
        };
        if let Err(e) = pnfs.admit_block_host(&volume, client_id, &host_nqn).await {
            refused(&self.f68a);
            warn!(
                "❌ LAYOUTGET (scsi) '{}': host admission of {} did not converge: {} — \
                 TRYLATER",
                file_key, host_nqn, e
            );
            return OperationResult::LayoutGet(Nfs4Status::LayoutTrylater, None);
        }

        // One grant or return of this client's layout on this file at a
        // time, from the allocator transaction to the handle commit (see
        // `LayoutManager::scsi_serial`): the rows and the handle are two
        // stores, and a LAYOUTRETURN deciding the handle's fate between
        // this grant's rows and its commit would leave one without the
        // other.
        let _serial = pnfs.serialize_scsi_layout(client_id, file_id).await;

        // Not while the file's extents are being reclaimed: the reclaim
        // recalls every layout on the file and fences whoever still holds
        // rows when it is done, so a grant now would make this client one
        // of those (`LayoutManager::begin_scsi_reclaim`). Held to the
        // handle commit, which a reclaim starting meanwhile waits for.
        let Ok(_grant) = pnfs.enter_scsi_grant(&volume, file_id) else {
            refused(&self.f68a);
            info!(
                "LAYOUTGET (scsi) '{}': extents being reclaimed → RECALLCONFLICT",
                file_key
            );
            return OperationResult::LayoutGet(Nfs4Status::RecallConflict, None);
        };

        // Which layout this grant belongs to, asked BEFORE the allocator
        // runs so a refusal allocates nothing (RFC 8881 §12.5.3: a client
        // holding a layout presents its stateid; anything else here is
        // the OPEN stateid of a first LAYOUTGET).
        let presented = {
            let mut sid = [0u8; 16];
            sid[0..4].copy_from_slice(&stateid.seqid.to_be_bytes());
            sid[4..16].copy_from_slice(&stateid.other);
            sid
        };
        let extend = match pnfs.check_scsi_layout_stateid(&presented, client_id, file_key) {
            Ok(extend) => extend,
            Err(why) => {
                refused(&self.f68a);
                warn!(
                    "❌ LAYOUTGET (scsi) '{}': presented layout stateid refused ({:?}) — \
                     BAD_STATEID, the client starts over from its open stateid",
                    file_key, why
                );
                return OperationResult::LayoutGet(Nfs4Status::BadStateId, None);
            }
        };

        // The two iomodes take different allocator paths on purpose: a
        // WRITE grant allocates fresh space; a READ grant must never
        // allocate (a kernel's big-window LAYOUTGET on a small file
        // would mint arena for zeros) and must present committed bytes
        // only — the kernel refuses RW/INVALID states in read layouts.
        let grant_result = if im == IoMode::Read {
            backend.extent_grant_read(&volume, file_id, client_id, offset, want).await
        } else {
            backend.extent_grant(&volume, file_id, client_id, offset, want, true).await
        };
        match grant_result {
            Ok(Ok(extents)) => {
                if extents.iter().any(|x| x.needs_scrub) {
                    // fresh_only=true makes this unreachable; if it ever
                    // fires, refusing beats shipping a prior owner's
                    // bytes (BlindProvision, in the flesh).
                    tracing::error!(
                        "LAYOUTGET (scsi) '{}': fresh_only grant returned needs_scrub \
                         extents — refusing",
                        file_key
                    );
                    refused(&self.f68a);
                    return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
                }
                let owner = LayoutOwner { client_id, session_id, fsid: 1 };
                let stateid = match pnfs
                    .grant_scsi_layout(&presented, extend, owner, filehandle, file_key, im)
                {
                    Some(Ok(sid)) => sid,
                    Some(Err(why)) => {
                        // Revoked or swept while the allocator ran. The
                        // rows just recorded are the reclaim's to see —
                        // see `LayoutManager::grant_scsi_layout`.
                        refused(&self.f68a);
                        warn!(
                            "❌ LAYOUTGET (scsi) '{}': layout stateid {:?} at commit — \
                             BAD_STATEID",
                            file_key, why
                        );
                        return OperationResult::LayoutGet(Nfs4Status::BadStateId, None);
                    }
                    None => {
                        refused(&self.f68a);
                        return OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None);
                    }
                };
                if let Some(m) = &self.f68a {
                    m.layoutget_granted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let (lo_offset, lo_length, segments) = if im == IoMode::Read {
                    // The read layout covers the grant window (the read
                    // window up to EOF, or what was asked if more);
                    // holes read as zeros via NONE_DATA fillers.
                    (offset, want, Self::scsi_read_segments(&extents, offset, want))
                } else {
                    let span_start =
                        extents.iter().map(|x| x.logical_offset).min().unwrap_or(offset);
                    let span_end = extents
                        .iter()
                        .map(|x| x.logical_offset + x.length)
                        .max()
                        .unwrap_or(offset + want);
                    let segs = extents
                        .iter()
                        .map(|x| ScsiSegment {
                            file_offset: x.logical_offset,
                            length: x.length,
                            storage_offset: x.physical_offset,
                            // READ_WRITE_DATA = 0, INVALID_DATA = 2
                            state: if x.committed { 0 } else { 2 },
                        })
                        .collect();
                    (span_start, span_end - span_start, segs)
                };
                info!(
                    "📄 LAYOUTGET (scsi) granted: '{}' {:?} [{}, {}) {} segment(s), client {}",
                    file_key,
                    im,
                    lo_offset,
                    lo_offset + lo_length,
                    segments.len(),
                    client_id
                );
                let device_id = crate::nvmeof_export::scsi_device_id(&volume);
                let mut e = XdrEncoder::new();
                e.encode_bool(true); // return_on_close (matches the handle)
                e.encode_fixed_opaque(&stateid);
                e.encode_u32(1); // one layout4
                e.encode_u64(lo_offset);
                e.encode_u64(lo_length);
                e.encode_u32(iomode);
                e.encode_u32(5); // LAYOUT4_SCSI
                e.encode_opaque(&Self::encode_scsi_layout(&segments, &device_id));
                OperationResult::LayoutGet(Nfs4Status::Ok, Some(e.finish()))
            }
            Ok(Err(verdict)) => {
                refused(&self.f68a);
                use crate::state_backend::extent_alloc::ExtentAllocError as E;
                warn!("❌ LAYOUTGET (scsi) refused: '{}': {}", file_key, verdict);
                let status = match verdict {
                    // Held by another client: transient once the recall
                    // machinery drives conflicting holders; the client
                    // retries or falls back to MDS I/O meanwhile.
                    E::Conflict { .. } | E::NotQuiescent { .. } | E::FencedClient => {
                        Nfs4Status::LayoutTrylater
                    }
                    // Arena full: not transient — fall back to MDS I/O,
                    // which reports ENOSPC with a real errno. RowBudget
                    // is its fragmentation sibling (§8's stated
                    // extent-count bound): rows ran out, not bytes —
                    // returns/merges may reopen it, but the client must
                    // not spin on TRYLATER against a bound that may
                    // never move.
                    E::NoSpace { .. } | E::RowBudget { .. } => Nfs4Status::LayoutUnavail,
                    E::InvalidRange(_) => Nfs4Status::Inval,
                    // Never produced by a grant — revoke_client is the
                    // lease sweep's transaction, not a wire op, and the
                    // seat resolution belongs to the dial sites (CSI
                    // attach, the fence lane), which a LAYOUTGET does
                    // not go through: the client already has its nvme
                    // session by the time it asks for a layout.
                    E::UnconfirmedFence
                    | E::UnseatedVolume
                    | E::UnknownComposer { .. }
                    | E::PromotionRaced { .. }
                    | E::NotInSync { .. }
                    | E::SelfPromotion { .. }
                    | E::LeaseRefused { .. }
                    | E::CommitRejected(_)
                    | E::Corruption(_)
                    | E::Sql(_) => Nfs4Status::ServerFault,
                };
                OperationResult::LayoutGet(status, None)
            }
            Err(e) => {
                refused(&self.f68a);
                warn!("❌ LAYOUTGET (scsi) backend error: '{}': {}", file_key, e);
                OperationResult::LayoutGet(Nfs4Status::ServerFault, None)
            }
        }
    }

    /// Derive the client node's flint host NQN from its NFSv4.1+
    /// co_ownerid. The kernel's uniform client string (verified against
    /// v6.11 fs/nfs/nfs4proc.c, `nfs4_init_uniform_client_string`) is
    /// `"Linux NFSv4.<minor> <nodename>"`, or with `nfs.nfs4_unique_id`
    /// set `"Linux NFSv4.<minor> <uniquifier>/<nodename>"` — the
    /// nodename is always the LAST '/'-component. flint's fleet
    /// discipline closes the loop: node name == kernel hostname, and
    /// every flint initiator connects as `flint_host_nqn(node name)`
    /// (csi-node and the rig both), so the MDS can derive the NVMe
    /// identity with zero registration protocol. Anything else — v4.0's
    /// nonuniform shape, pynfs's custom owners, non-Linux clients —
    /// refuses (`None`): no admission is safer than a guessed one.
    fn hostnqn_from_co_ownerid(owner: &[u8]) -> Option<String> {
        let s = std::str::from_utf8(owner).ok()?;
        let rest = s
            .strip_prefix("Linux NFSv4.1 ")
            .or_else(|| s.strip_prefix("Linux NFSv4.2 "))?;
        let nodename = rest.rsplit('/').next()?.trim();
        if nodename.is_empty() {
            return None;
        }
        Some(crate::nvmeof_export::flint_host_nqn(nodename))
    }

    /// Frame a GETDEVICEINFO success body, honouring `maxcount`: the
    /// client's declared ceiling for the WHOLE res body. Ignoring it —
    /// the historical behaviour — was harmless while the files device
    /// address was tiny; scsi volume-topology bodies made TOOSMALL
    /// handling real (design doc §5). TOOSMALL replies carry
    /// gdir_mincount so the client can retry sized right.
    /// `notify_mask` is the `gdir_notification` bitmap4 we COMMIT to
    /// sending for this device: 0 encodes an empty bitmap ("expect no
    /// notifications"), non-zero encodes one word. Promising a
    /// notification we never send is worse than promising none — the
    /// client would trust its cache indefinitely — so callers pass only
    /// what they will actually deliver.
    fn frame_getdeviceinfo_reply(
        layout_type: u32,
        dev_addr_encoded: &[u8],
        maxcount: u32,
        notify_mask: u32,
    ) -> OperationResult {
        use crate::nfs::xdr::XdrEncoder;
        let padded = (dev_addr_encoded.len() + 3) & !3;
        // type + opaque<len,body> + bitmap4 (count, plus one word when
        // we advertise anything).
        let bitmap_len = if notify_mask == 0 { 4 } else { 8 };
        let total = 4 + 4 + padded + bitmap_len;
        if maxcount > 0 && total as u64 > maxcount as u64 {
            let mut e = XdrEncoder::new();
            e.encode_u32(total as u32); // gdir_mincount
            return OperationResult::GetDeviceInfo(Nfs4Status::TooSmall, Some(e.finish()));
        }
        let mut e = XdrEncoder::new();
        e.encode_u32(layout_type);
        e.encode_opaque(dev_addr_encoded);
        if notify_mask == 0 {
            e.encode_u32(0); // empty notification bitmap
        } else {
            e.encode_u32(1); // one bitmap word
            e.encode_u32(notify_mask);
        }
        OperationResult::GetDeviceInfo(Nfs4Status::Ok, Some(e.finish()))
    }

    /// The scsi-class device address (RFC 8154 §2.2.2, NVMe designators
    /// per RFC 9561 §2.1): one BASE volume whose designator is the
    /// volume's NGUID in EUI64 form — the same 16 bytes the namespace
    /// carries on `nvmf_subsystem_add_ns`, so the kernel's device
    /// matching succeeds by construction. `pr_key` is the caller's
    /// reservation key (per-client, RFC 8154: GETDEVICEINFO is the key
    /// distribution channel).
    fn encode_scsi_device_addr(nguid: &[u8; 16], pr_key: u64) -> bytes::Bytes {
        use crate::nfs::xdr::XdrEncoder;
        let mut e = XdrEncoder::new();
        e.encode_u32(1); // sda_volumes<>: one entry
        e.encode_u32(4); // PNFS_SCSI_VOLUME_BASE
        e.encode_u32(1); // sd_code_set = PS_CODE_SET_BINARY
        e.encode_u32(2); // sd_designator_type = PS_DESIGNATOR_EUI64
        e.encode_opaque(nguid); // sd_designator<>: 16 octets = NGUID form
        e.encode_u64(pr_key); // sbv_pr_key
        e.finish()
    }

    fn handle_getdeviceinfo(
        &self,
        device_id: Vec<u8>,
        layout_type: u32,
        _maxcount: u32,
        _notify_types: Vec<u32>,
        context: &CompoundContext,
    ) -> OperationResult {
        use crate::pnfs::mds::operations::GetDeviceInfoArgs;
        use crate::pnfs::mds::device::DeviceId;
        
        // Check if pNFS handler is available
        let pnfs = match &self.pnfs_handler {
            Some(handler) => handler,
            None => {
                warn!("❌ GETDEVICEINFO requested but pNFS not configured");
                return OperationResult::GetDeviceInfo(Nfs4Status::NotSupp, None);
            }
        };
        
        debug!("🔥🔥🔥 GETDEVICEINFO RECEIVED! 🔥🔥🔥");
        debug!("📥 GETDEVICEINFO: device_id len={}, layout_type={}", device_id.len(), layout_type);
        debug!("📥 Device ID bytes: {:02x?}", device_id);
        
        // Convert device_id to [u8; 16]
        let mut dev_id: DeviceId = [0; 16];
        if device_id.len() >= 16 {
            dev_id.copy_from_slice(&device_id[0..16]);
        } else {
            warn!("❌ Invalid device_id length: {}", device_id.len());
            return OperationResult::GetDeviceInfo(Nfs4Status::NoEnt, None);
        }

        // scsi-class branch: the deviceid IS the volume's NGUID, so it
        // resolves by geometry scan — nothing remembered, restart-proof.
        // The pr_key handed out is the caller's client id: stable,
        // unique per client (server-minted, non-zero), and exactly what
        // the phase-2 reservation machinery will register and preempt.
        if layout_type == 5 {
            let Some(volume) = pnfs.scsi_volume_for_deviceid(&dev_id) else {
                warn!("❌ GETDEVICEINFO (scsi): unknown deviceid {:02x?}", dev_id);
                return OperationResult::GetDeviceInfo(Nfs4Status::NoEnt, None);
            };
            let pr_key = match context.session_id {
                Some(sid) => self
                    .state_mgr
                    .sessions
                    .session_limits(&sid)
                    .map(|s| s.client_id)
                    .unwrap_or(0),
                None => 0,
            };
            if pr_key == 0 {
                warn!("❌ GETDEVICEINFO (scsi) without a session — no pr_key to hand out");
                return OperationResult::GetDeviceInfo(Nfs4Status::OpNotInSession, None);
            }
            let body = Self::encode_scsi_device_addr(&dev_id, pr_key);
            // Device notifications (CB_NOTIFY_DEVICEID, RFC 5661
            // §12.2.10) are what makes an online expand actually online:
            // the client caches this device's LENGTH, so a grown volume
            // stays invisible to it until it re-fetches, and the only
            // way for us to prompt that is a notification it asked for.
            // Grant the intersection of what the client requested with
            // what we send — never more, since an advertised-but-unsent
            // notification would have the client trust a stale cache
            // forever.
            use crate::nfs::v4::cb_compound::deviceid_notify_type as dnt;
            let requested = _notify_types.first().copied().unwrap_or(0);
            let granted = requested & (dnt::CHANGE | dnt::DELETE);
            if granted != 0 {
                // `pr_key` IS the client id (resolved from the session
                // just above) — and the client id is deliberately what
                // the address book keys on: the session that fetched is
                // gone after an MDS restart, the client and its cached
                // device are not.
                pnfs.note_scsi_device_fetch(&volume, pr_key, granted);
            }
            info!(
                "📡 GETDEVICEINFO (scsi): volume '{}' → BASE/NGUID device \
                 (notify_types requested={:#x}, granted={:#x})",
                volume, requested, granted
            );
            return Self::frame_getdeviceinfo_reply(layout_type, &body, _maxcount, granted);
        }

        let args = GetDeviceInfoArgs {
            device_id: dev_id,
            layout_type: match Self::layout_type_served(layout_type) {
                Ok(lt) => lt,
                Err(status) => {
                    warn!("❌ GETDEVICEINFO for layout type {} — we serve FILES (1) only",
                          layout_type);
                    return OperationResult::GetDeviceInfo(status, None);
                }
            },
            maxcount: _maxcount,
            notify_types: _notify_types,
        };
        
        match pnfs.getdeviceinfo(args) {
            Ok(result) => {
                let dev_addr_encoded = match Self::encode_device_addr(&result.device_addr) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!("❌ GETDEVICEINFO: device address will not encode: {}", e);
                        return OperationResult::GetDeviceInfo(Nfs4Status::ServerFault, None);
                    }
                };
                debug!("✅ GETDEVICEINFO successful");
                // Files layout: no notifications offered. A files DS
                // device's contents change by RECALL, not by cache
                // invalidation, so there is nothing to promise here.
                Self::frame_getdeviceinfo_reply(layout_type, &dev_addr_encoded, _maxcount, 0)
            }
            Err(_e) => {
                warn!("❌ GETDEVICEINFO failed");
                OperationResult::GetDeviceInfo(Nfs4Status::NoEnt, None)
            }
        }
    }
    
    /// LAYOUTRETURN (RFC 5661 §18.4 / RFC 8881 §18.44).
    ///
    /// The client tells the MDS it no longer needs a layout. Three flavors:
    /// FILE (one stateid), FSID (every layout this client holds in this
    /// filesystem), ALL (every layout this client holds anywhere). Linux
    /// issues ALL during unmount; without honouring it the MDS leaks
    /// layout state across mount cycles.
    ///
    /// We resolve `(client_id, fsid)` from the SEQUENCE-bound session and
    /// the CFH (currently every export shares fsid=1, matching what
    /// `handle_layoutget` stamps onto each `LayoutOwner`), then route
    /// through the pNFS handler.
    /// VERIFY (RFC 5661 §18.30) and NVERIFY (§18.31).
    ///
    /// VERIFY succeeds (Ok) iff the supplied fattr4 matches the server's
    /// view of the current FH; mismatch → NFS4ERR_NOT_SAME. NVERIFY is
    /// the inverse: match → NFS4ERR_SAME, mismatch → Ok. We re-use the
    /// GETATTR machinery for the canonical server encoding so the
    /// comparison is bytewise-trivial — RFC requires VERIFY to behave
    /// "as if" the server ran GETATTR for the same bitmap and compared.
    /// If any requested attr isn't in the server's supported_bitmap,
    /// reply NFS4ERR_ATTRNOTSUPP per §18.30.3.
    async fn handle_verify(
        &self,
        attrs: Bytes,
        is_nverify: bool,
        context: &mut CompoundContext,
    ) -> OperationResult {
        let mk = |s| if is_nverify {
            OperationResult::Nverify(s)
        } else {
            OperationResult::Verify(s)
        };

        // Decode the inbound fattr4: bitmap4 (u32 array) + attrlist4 (opaque).
        let mut decoder = crate::nfs::xdr::XdrDecoder::new(attrs);
        let bitmap_len = match decoder.decode_u32() {
            Ok(n) => n as usize,
            Err(_) => return mk(Nfs4Status::BadXdr),
        };
        let mut want_bitmap = Vec::with_capacity(bitmap_len);
        for _ in 0..bitmap_len {
            match decoder.decode_u32() {
                Ok(w) => want_bitmap.push(w),
                Err(_) => return mk(Nfs4Status::BadXdr),
            }
        }
        let want_vals = match decoder.decode_opaque() {
            Ok(b) => b,
            Err(_) => return mk(Nfs4Status::BadXdr),
        };

        // Ask the GETATTR handler for the server's encoding of the same bitmap.
        let op = GetAttrOp { attr_request: want_bitmap.clone() };
        let res = self.file_handler.handle_getattr(op, context).await;
        if res.status != Nfs4Status::Ok {
            return mk(res.status);
        }
        let fattr = match res.obj_attributes {
            Some(f) => f,
            None => return mk(Nfs4Status::ServerFault),
        };

        // ATTRNOTSUPP if the server's `attrmask` doesn't cover every
        // requested bit. Compare as bitwise subset, padding the shorter
        // bitmap with zeros so length differences don't trip us.
        let max_words = want_bitmap.len().max(fattr.attrmask.len());
        for i in 0..max_words {
            let want = want_bitmap.get(i).copied().unwrap_or(0);
            let have = fattr.attrmask.get(i).copied().unwrap_or(0);
            if (want & !have) != 0 {
                return mk(Nfs4Status::AttrNotsupp);
            }
        }

        // Bytewise compare the attrlist4 payloads.
        let same = want_vals.as_ref() == fattr.attr_vals.as_slice();
        let status = match (is_nverify, same) {
            (false, true)  => Nfs4Status::Ok,
            (false, false) => Nfs4Status::NotSame,
            (true, true)   => Nfs4Status::Same,
            (true, false)  => Nfs4Status::Ok,
        };
        mk(status)
    }

    async fn handle_layoutreturn(
        &self,
        reclaim: bool,
        layout_type: u32,
        iomode: u32,
        return_body: super::compound::LayoutReturn4Body,
        context: &CompoundContext,
    ) -> OperationResult {
        use crate::pnfs::mds::layout::{IoMode, LayoutType};
        use crate::pnfs::mds::operations::{LayoutReturnArgs, LayoutReturnType};
        use super::compound::LayoutReturn4Body;

        let pnfs = match &self.pnfs_handler {
            Some(h) => h,
            None => {
                warn!("LAYOUTRETURN received but pNFS not configured");
                return OperationResult::LayoutReturn(Nfs4Status::NotSupp, None);
            }
        };

        // FILE/FSID need a session for the (client_id, fsid) lookup; ALL
        // strictly only needs the client_id. Require SEQUENCE for all
        // three to keep the rule simple — RFC 8881 §2.10.5 mandates it
        // anyway for v4.1 ops.
        let client_id = match context.session_id {
            Some(sid) => self.state_mgr.sessions
                .session_limits(&sid)
                .map(|s| s.client_id)
                .unwrap_or(0),
            None => {
                warn!("LAYOUTRETURN without preceding SEQUENCE");
                return OperationResult::LayoutReturn(Nfs4Status::OpNotInSession, None);
            }
        };

        // NOT `layout_type_served`, deliberately. That guard exists
        // because LAYOUTGET and GETDEVICEINFO *emit* a layout-typed
        // body and must not mislabel it. LAYOUTRETURN emits nothing —
        // the body travels client→server, and we decode it as whatever
        // the client says it is, so there is nothing to mislabel.
        //
        // Staying lenient on type 4 is what lets a client hand back a
        // layout this server itself granted before `cdbbe21`, when
        // FFLv4 was briefly advertised. Refusing it would strand that
        // layout as unreturnable state on a server that has no other
        // way to learn the client is done with it. Return paths should
        // accept more than request paths grant.
        let lt = match layout_type {
            1 => LayoutType::NfsV4_1Files,
            4 => LayoutType::FlexFiles,  // RFC 8435 — accepted on return only
            5 => {
                let Some(pnfs) = &self.pnfs_handler else {
                    return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                };
                match return_body {
                    LayoutReturn4Body::File { offset, length, stateid, .. } => {
                        let mut sid = [0u8; 16];
                        sid[0..4].copy_from_slice(&stateid.seqid.to_be_bytes());
                        sid[4..16].copy_from_slice(&stateid.other);
                        // Peek, don't take: one layout per client and file
                        // now accumulates every range the client was
                        // granted, so whether it survives this return is
                        // decided below, once the rows are dropped.
                        let Some((owner_client, file_ident, layout_fh)) =
                            pnfs.scsi_layout_holder(&sid)
                        else {
                            // Already returned or server-side revoked —
                            // the benign shape, same as the files path
                            // after a revoke.
                            debug!("LAYOUTRETURN (scsi): unknown stateid — treating as done");
                            return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                        };
                        // Drop the allocator's grant rows: this is the
                        // client's quiescence promise, and what lets a
                        // reclaim of these extents complete cleanly
                        // instead of quarantining.
                        let Some(backend) = pnfs.extent_backend() else {
                            pnfs.take_scsi_layout(&sid);
                            return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                        };
                        let volume = file_ident
                            .split('/')
                            .find(|c| !c.is_empty())
                            .unwrap_or("")
                            .to_string();
                        // The file the layout was granted on, by the inode
                        // its filehandle carries. The path is no good after
                        // a REMOVE, which is when the file's reclaim recalls
                        // this layout and waits for this very return: rows
                        // left behind make the client a holder, fenced for
                        // returning on time. The path can also name another
                        // file by now. Handles without an inode fall back to
                        // the path.
                        let file_id = crate::nfs::v4::filehandle::FileHandleManager::object_ino(
                            &Nfs4FileHandle { data: layout_fh },
                        )
                        .filter(|&ino| ino != 0)
                        .unwrap_or_else(|| {
                            let export =
                                self.file_handler.fh_manager().get_export_path().to_path_buf();
                            use std::os::unix::fs::MetadataExt;
                            std::fs::metadata(export.join(&file_ident))
                                .map(|m| m.ino())
                                .unwrap_or(0)
                        });
                        if volume.is_empty() || file_id == 0 {
                            // A handle with no inode, on a file already
                            // removed: the grant rows will be
                            // swept by REMOVE's reclaim, or — if this
                            // client never returns again — by the lease
                            // sweep (start_lease_sweep). Loud, not
                            // fatal — the return itself succeeds.
                            pnfs.take_scsi_layout(&sid);
                            warn!(
                                "LAYOUTRETURN (scsi): '{}' unresolvable — grant rows \
                                 left for the reclaim/lease sweep",
                                file_ident
                            );
                            return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                        }
                        // Against this client's LAYOUTGETs on the file:
                        // the rows dropped below and the handle decision
                        // after must not straddle a grant's rows and its
                        // commit (`LayoutManager::scsi_serial`).
                        let _serial = pnfs.serialize_scsi_layout(owner_client, file_id).await;
                        let dropped = match backend
                            .extent_layout_return(&volume, file_id, owner_client, offset, length.min((i64::MAX as u64).saturating_sub(offset)))
                            .await
                        {
                            Ok(Ok(n)) => {
                                info!(
                                    "📄 LAYOUTRETURN (scsi): '{}' dropped {} grant row(s), \
                                     client {}",
                                    file_ident, n, owner_client
                                );
                                true
                            }
                            Ok(Err(e)) => {
                                tracing::error!(
                                    "LAYOUTRETURN (scsi) '{}': allocator refused: {} — \
                                     grant rows leak until the reclaim/lease sweep",
                                    file_ident, e
                                );
                                false
                            }
                            Err(e) => {
                                tracing::error!(
                                    "LAYOUTRETURN (scsi) '{}': backend error: {} — \
                                     grant rows leak until the reclaim sweep",
                                    file_ident, e
                                );
                                false
                            }
                        };
                        // Does the client still hold rows on the file? A
                        // return of part of the layout's byte range must
                        // not drop the handle the rest still hangs from:
                        // answer lrs_present with the bumped stateid
                        // instead (RFC 8881 §18.44.3, knfsd's
                        // `nfsd4_return_file_layouts`). The allocator's
                        // return is iomode-blind — a grant row's mode is
                        // whichever grant inserted it first — so an
                        // iomode-only return drops the whole range. Linux
                        // always returns [0, NFS4_MAX_UINT64)
                        // (`pnfs_init_layoutreturn_args`), which drops
                        // every row, so it always takes the full-return
                        // arm. When the allocator could not be asked, the
                        // handle goes with the return, as it always did.
                        let still_holds = dropped
                            && match backend
                                .extent_reclaim_snapshot(&volume, file_id, 0, i64::MAX as u64)
                                .await
                            {
                                Ok(Ok(holders)) => holders.contains(&owner_client),
                                _ => false,
                            };
                        if still_holds {
                            if let Some(kept) = pnfs.keep_scsi_layout(&sid) {
                                debug!(
                                    "LAYOUTRETURN (scsi): '{}' client {} still holds rows — \
                                     layout kept, lrs_present",
                                    file_ident, owner_client
                                );
                                return OperationResult::LayoutReturn(
                                    Nfs4Status::Ok,
                                    Some(layout_stateid4(&kept)),
                                );
                            }
                        }
                        pnfs.take_scsi_layout(&sid);
                        return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                    }
                    LayoutReturn4Body::Fsid | LayoutReturn4Body::All => {
                        // Bulk scsi returns (unmount): per-stateid rows are
                        // dropped as each File return arrives; a client
                        // that skips straight to ALL leaves grant rows for
                        // the lease/reclaim sweep. Accept — refusing would
                        // error a benign cleanup — and say so.
                        warn!(
                            "LAYOUTRETURN (scsi) {:?}: bulk return accepted; any \
                             remaining grant rows await the lease/reclaim sweep (owed)",
                            if matches!(return_body, LayoutReturn4Body::All) { "ALL" } else { "FSID" }
                        );
                        return OperationResult::LayoutReturn(Nfs4Status::Ok, None);
                    }
                }
            }
            _ => return OperationResult::LayoutReturn(Nfs4Status::UnknownLayoutType, None),
        };
        let im = match iomode {
            1 => IoMode::Read,
            2 => IoMode::ReadWrite,
            3 => IoMode::Any,
            _ => return OperationResult::LayoutReturn(Nfs4Status::BadIoMode, None),
        };

        let return_type = match return_body {
            LayoutReturn4Body::File { offset, length, stateid, body } => {
                let mut sid = [0u8; 16];
                sid[0..4].copy_from_slice(&stateid.seqid.to_be_bytes());
                sid[4..16].copy_from_slice(&stateid.other);
                LayoutReturnType::File {
                    offset,
                    length,
                    stateid: sid,
                    layout_body: body.to_vec(),
                }
            }
            LayoutReturn4Body::Fsid => LayoutReturnType::Fsid,
            LayoutReturn4Body::All => LayoutReturnType::All,
        };

        let args = LayoutReturnArgs {
            reclaim,
            layout_type: lt,
            iomode: im,
            return_type,
            client_id,
            // Single-fsid export model — see comment on doc string.
            fsid: 1,
        };

        match pnfs.layoutreturn(args) {
            Ok(kept) => {
                if let Some(m) = &self.f68a {
                    m.layouts_returned.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                info!(
                    "📥 LAYOUTRETURN ok (client_id={:#x}{})",
                    client_id,
                    if kept.is_some() { ", layout still held" } else { "" }
                );
                // A layout still held under the stateid goes back to the
                // client as lrs_stateid, which it adopts.
                OperationResult::LayoutReturn(Nfs4Status::Ok, kept.as_ref().map(layout_stateid4))
            }
            Err(e) => {
                // SERVERFAULT was wrong for every one of these and actively
                // harmful for BadStateId: RFC 8881 wants BAD_STATEID / a
                // no-matching-layout answer, which clients treat as benign,
                // and Linux compounds LAYOUTRETURN into CLOSE — a failed op
                // aborts the compound and the CLOSE behind it never runs
                // (audit R3).
                use crate::pnfs::mds::operations::LayoutReturnError;
                let status = match e {
                    LayoutReturnError::BadStateId => Nfs4Status::BadStateId,
                    LayoutReturnError::UnknownLayoutType => Nfs4Status::UnknownLayoutType,
                    LayoutReturnError::Inval => Nfs4Status::Inval,
                };
                warn!("LAYOUTRETURN failed: {:?} → {:?}", e, status);
                OperationResult::LayoutReturn(status, None)
            }
        }
    }

    /// LAYOUTCOMMIT (RFC 8881 §18.42).
    ///
    /// In the file-layout pNFS data path the *client* writes through
    /// the data servers. The MDS holds the file's metadata (size, mtime)
    /// but never sees those WRITEs, so without LAYOUTCOMMIT every
    /// readback through the MDS observes a 0-byte file. The client
    /// closes the gap by issuing LAYOUTCOMMIT before CLOSE / final
    /// LAYOUTRETURN, telling the MDS the highest offset it wrote so
    /// the MDS can extend EOF.
    ///
    /// Wire (§18.42.1): offset, length, reclaim, stateid,
    /// `last_write_offset` (Some → file ends at `last_write_offset+1`),
    /// optional `time_modify`, layoutupdate body. We honour
    /// `last_write_offset` and `time_modify`; the body is layout-type
    /// specific and FILES has nothing useful in it for a striped
    /// store, so we ignore it for now.
    ///
    /// We resolve CFH → on-disk path through the same FH manager the
    /// rest of the dispatcher uses, then `set_len(new_size)` if the
    /// file would grow. Sparse holes appear under the offsets the
    /// client routed to *other* DSes — that's expected, the kernel
    /// reassembles the logical extent from the layout, not from MDS
    /// bytes.
    async fn handle_layoutcommit(
        &self,
        _offset: u64,
        _length: u64,
        _reclaim: bool,
        _stateid: StateId,
        last_write_offset: Option<u64>,
        time_modify: Option<(i64, u32)>,
        _layout_type: u32,
        _layoutupdate: Bytes,
        context: &CompoundContext,
    ) -> OperationResult {
        let cfh = match &context.current_fh {
            Some(fh) => fh,
            None => {
                warn!("LAYOUTCOMMIT without current filehandle");
                return OperationResult::LayoutCommit(Nfs4Status::NoFileHandle, None);
            }
        };

        let path = match self.file_handler.fh_manager().resolve_handle(cfh) {
            Ok(p) => p,
            Err(e) => {
                warn!("LAYOUTCOMMIT: stale/invalid CFH: {}", e);
                return OperationResult::LayoutCommit(Nfs4Status::Stale, None);
            }
        };

        // pNFS Kerberos, Phase 1: a Kerberos caller is never granted a
        // files layout (`withhold_gss_layouts`), so it has none to
        // commit. Refused rather than applied: the commit below extends
        // the file with no permission check, which a Kerberos caller
        // could otherwise use to grow a file it may not write. The kernel
        // sends LAYOUTCOMMIT over the mount that holds the layout, so an
        // AUTH_SYS mount's commit is not caught here.
        if self.gss_layout_withheld(context) {
            let scsi = match (self.pnfs_current_fh_key(context), self.pnfs_handler.as_ref()) {
                (Some(k), Some(p)) => {
                    p.layout_class_for(&k) == crate::pnfs::mds::layout::LayoutClass::Scsi
                }
                _ => false,
            };
            if !scsi {
                warn!("❌ LAYOUTCOMMIT from an RPCSEC_GSS caller: no layout was granted → BADLAYOUT");
                return OperationResult::LayoutCommit(Nfs4Status::BadLayout, None);
            }
        }

        // Conflict site for the MDS lane (design §5.2, slice 5): the
        // commit publishes bytes written on the data servers — size,
        // mtime and the change attribute move here, on the MDS, and
        // this is the only op that moves them. Rule 6 and the
        // LAYOUTGET fence make a foreign live holder unreachable by
        // the time a commit arrives; the consult is the backstop that
        // says so rather than assumes it. Guard held across the
        // blocking closure that bumps the change counter.
        let _deleg_guard = match self.deleg_fence_stub_path(&path, context, "layoutcommit") {
            Ok(g) => g,
            Err(status) => return OperationResult::LayoutCommit(status, None),
        };

        // AUDIT C4: never extend the stub past a cut that is still landing
        // on the DSes. The recall a truncate fires is what prompts the
        // client to LAYOUTCOMMIT in the first place, so this is the common
        // ordering, not a rare one. The truncate is the newer operation and
        // wins; the commit's tail is bytes that are being deleted anyway.
        let commit_ceiling = self
            .pnfs_current_fh_key(context)
            .and_then(|k| self.pnfs_handler.as_ref().and_then(|p| p.truncate_gate_ceiling(&k)));

        // pnfs-block (scsi class): the allocator half runs FIRST, and a
        // refusal aborts before any size change — the transactional
        // coupling FlintExtents' UngatedSize mutation exists for (the
        // half-stub world is exactly "the size half lands while the
        // range half refuses"). Two stores are involved (sqlite, then
        // the stub file), so the coupling is ORDERING: size never
        // advances on a refused commit, and a crash between the two
        // leaves promotion-without-size — the safe direction (committed
        // extents beyond size are simply not yet visible).
        if let Some(key) = self.pnfs_current_fh_key(context) {
            let scsi = self
                .pnfs_handler
                .as_ref()
                .map(|p| p.layout_class_for(&key) == crate::pnfs::mds::layout::LayoutClass::Scsi)
                .unwrap_or(false);
            if scsi {
                if _layout_type != 5 {
                    warn!("❌ LAYOUTCOMMIT type {} on scsi-class volume — serves 5 only", _layout_type);
                    return OperationResult::LayoutCommit(Nfs4Status::UnknownLayoutType, None);
                }
                let backend = match self.pnfs_handler.as_ref().and_then(|p| p.extent_backend()) {
                    Some(b) => b,
                    None => {
                        warn!("❌ LAYOUTCOMMIT (scsi): no extent backend on this handler");
                        return OperationResult::LayoutCommit(Nfs4Status::ServerFault, None);
                    }
                };
                let client_id = match context.session_id {
                    Some(sid) => self
                        .state_mgr
                        .sessions
                        .session_limits(&sid)
                        .map(|s| s.client_id)
                        .unwrap_or(0),
                    None => 0,
                };
                if client_id == 0 {
                    return OperationResult::LayoutCommit(Nfs4Status::OpNotInSession, None);
                }
                let Some(volume) =
                    key.split('/').find(|c| !c.is_empty()).map(str::to_string)
                else {
                    return OperationResult::LayoutCommit(Nfs4Status::BadLayout, None);
                };
                // file_id = the stub's inode, the same identity the
                // fileid attribute reports — stable across rename,
                // fresh per re-create, which is what keys the extent
                // tables per file.
                use std::os::unix::fs::MetadataExt;
                let file_id = match std::fs::metadata(&path) {
                    Ok(m) => m.ino(),
                    Err(e) => {
                        warn!("❌ LAYOUTCOMMIT (scsi): stat {:?}: {}", path, e);
                        return OperationResult::LayoutCommit(Nfs4Status::Stale, None);
                    }
                };
                // Clamp the range into the allocator's i64 domain;
                // u64::MAX means to-EOF and every real commit list fits.
                let length = _length.min((i64::MAX as u64).saturating_sub(_offset));
                match backend
                    .extent_commit(&volume, file_id, client_id, _offset, length)
                    .await
                {
                    Ok(Ok(promoted)) => {
                        info!(
                            "📥 LAYOUTCOMMIT (scsi): '{}' [{}, +{}) promoted {} extent(s)",
                            key, _offset, length, promoted
                        );
                        // Fall through to the shared size path below.
                    }
                    Ok(Err(verdict)) => {
                        // The (client, gen)-validation refused: a stale,
                        // fenced, or forged commit. BADLAYOUT, and no
                        // size change happens — that is the point.
                        warn!("❌ LAYOUTCOMMIT (scsi) refused: '{}': {}", key, verdict);
                        return OperationResult::LayoutCommit(Nfs4Status::BadLayout, None);
                    }
                    Err(e) => {
                        warn!("❌ LAYOUTCOMMIT (scsi) backend error: '{}': {}", key, e);
                        return OperationResult::LayoutCommit(Nfs4Status::ServerFault, None);
                    }
                }
            }
        }

        // The open/set_len/set_times sequence hits the export's backing
        // device — run it on the blocking pool, not an async worker.
        let blocking_path = path.clone();
        let applied = tokio::task::spawn_blocking(move || -> Result<Option<u64>, String> {
            let mut new_size: Option<u64> = None;
            if let Some(lwo) = last_write_offset {
                // last_write_offset is the offset of the *last byte written*
                // (RFC 8881 §18.42.1), so EOF is one past that.
                let candidate = lwo.saturating_add(1);
                // Clamp rather than refuse: a client whose commit straddles a
                // truncate is not in error, and NFS4ERR_DELAY would only make
                // it retry a claim that can never become true.
                let candidate = match commit_ceiling {
                    Some(ceiling) if candidate > ceiling => {
                        debug!(
                            "📥 LAYOUTCOMMIT: clamping {} → {} (truncate to {} still landing)",
                            candidate, ceiling, ceiling,
                        );
                        ceiling
                    }
                    _ => candidate,
                };
                match crate::nfs::v4::open_beneath::open(
                    std::fs::OpenOptions::new().write(true),
                    &blocking_path,
                ) {
                    Ok(file) => {
                        let cur_size = file.metadata().map(|m| m.len()).unwrap_or(0);
                        if candidate > cur_size {
                            if let Err(e) = file.set_len(candidate) {
                                return Err(format!("set_len({}): {}", candidate, e));
                            }
                            debug!("📥 LAYOUTCOMMIT: extended {:?} {} → {}", blocking_path, cur_size, candidate);
                            new_size = Some(candidate);
                        }
                    }
                    Err(e) => return Err(format!("open: {}", e)),
                }
            }

            // Best-effort mtime update. The size update is the
            // load-bearing thing — if mtime doesn't apply we don't
            // fail the op. When the client sends no time, the server
            // sets NOW: the commit means bytes changed on the DSes,
            // and this stub's mtime/ctime are the only thing the
            // change attribute can be derived from — an in-place
            // overwrite that extends nothing would otherwise leave
            // CHANGE exactly where it was and no reader would ever
            // revalidate.
            let modified = match time_modify {
                Some((secs, nsecs)) => {
                    std::time::UNIX_EPOCH
                        + std::time::Duration::new(secs.max(0) as u64, nsecs)
                }
                None => std::time::SystemTime::now(),
            };
            if let Ok(file) = crate::nfs::v4::open_beneath::open(
                std::fs::OpenOptions::new().write(true),
                &blocking_path,
            ) {
                let _ = file.set_times(std::fs::FileTimes::new().set_modified(modified));
            }

            // The set_len/set_times above changed what GETATTR must
            // report, and nothing else on the pNFS path will ever say
            // so — the WRITEs went to the data servers, so no local
            // pwrite bumps this path's change counter. Without this
            // bump the attr cache serves the pre-commit size for its
            // full TTL, and a client that wrote through its layout
            // then re-opened read its own file as EMPTY (5/5 on lima;
            // the same loop passes with the cache disabled or this
            // bump in place). Inside the blocking closure like
            // ALLOCATE/DEALLOCATE: the counter must move before the
            // reply a GETATTR can ride behind.
            crate::nfs::v4::change_counter::bump_path(&blocking_path);
            Ok(new_size)
        })
        .await;

        let new_size_reported: Option<u64>;
        match applied {
            Ok(Ok(new_size)) => new_size_reported = new_size,
            Ok(Err(e)) => {
                warn!("LAYOUTCOMMIT: {:?}: {}", path, e);
                return OperationResult::LayoutCommit(Nfs4Status::Io, None);
            }
            Err(e) => {
                warn!("LAYOUTCOMMIT: spawn_blocking: {}", e);
                return OperationResult::LayoutCommit(Nfs4Status::ServerFault, None);
            }
        }

        // One INFO line per commit. LAYOUTCOMMIT is the operation that
        // PUBLISHES DS-written data to every other client, and until
        // now the files class logged it only at debug (the sole info!
        // above is inside the scsi branch) — so on an INFO-level
        // server the entire publish path was invisible. That silence
        // cost a live corruption investigation hours of false
        // negatives: "no LAYOUTCOMMIT lines in the log" could not
        // distinguish never-sent from never-logged. Per-commit, not
        // per-RPC, so the rate is bounded by file closes.
        info!(
            "📥 LAYOUTCOMMIT {:?}: last_write_offset={:?} → size {}",
            path,
            last_write_offset,
            match new_size_reported {
                Some(n) => n.to_string(),
                None => "unchanged".to_string(),
            },
        );
        OperationResult::LayoutCommit(Nfs4Status::Ok, new_size_reported)
    }
    
    /// Encode FILE layout with multiple segments for striping across DSes
    /// Per RFC 5661 Section 13.3 - NFSv4.1 File Layout Type
    ///
    /// `stripe_width` is the file's pinned DS count and is the ONLY
    /// thing that may set the wire stripe width. It used to be
    /// `segments.len()`, which is internal bookkeeping: for a bounded
    /// LAYOUTGET that count was the number of stripe units the request
    /// spanned, so a 4 KiB read produced a width-1 layout rotated to
    /// `file_id % 1 == 0` — pointing the client at slot 0 while the
    /// bytes lived on slot `file_id % N`, returning zeros with NFS4_OK
    /// (1.43.0, F-OCIAB-1/2).
    fn encode_file_layout_striped(
        segments: &[crate::pnfs::mds::layout::LayoutSegment],
        filehandle: &[u8],
        stripe_unit: u64,
        device_id_bytes: [u8; 16],
        file_id: u64,
        stripe_width: usize,
        signer: Option<(&crate::pnfs::ds_fh::FhKeys, &[u8], [u8; 8])>,
    ) -> Bytes {
        use crate::nfs::xdr::XdrEncoder;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        if segments.is_empty() || stripe_width == 0 {
            warn!(
                "⚠️ encode_file_layout_striped called with {} segments / width {}!",
                segments.len(),
                stripe_width,
            );
            return Bytes::new();
        }

        // The two must agree — `generate_stripe_layout` emits exactly
        // one segment per pinned DS. If they ever diverge again the
        // placement wins (it is what the DS storage is keyed on), but
        // say so loudly: a divergence here is silent data corruption,
        // not a cosmetic mismatch.
        if segments.len() != stripe_width {
            warn!(
                "⚠️ stripe width disagreement: {} segments vs pinned width {} \
                 (file_id {:016x}) — encoding the PINNED width; segments are \
                 internal bookkeeping and must not set the wire pattern",
                segments.len(),
                stripe_width,
                file_id,
            );
        }

        let mut encoder = XdrEncoder::new();

        // Rotate the stripe pattern per file: without this every file's
        // first stripe lands on DS[0], so any file smaller than one stripe
        // unit (8 MiB — i.e. most files in an ML dataset) lives entirely on
        // the first DS while the rest idle. nfl_first_stripe_index is the
        // protocol-native rotation knob (RFC 8881 §13.4.4): the client maps
        // stripe unit u to device (u + first_stripe_index) % N.
        //
        // The rotation MUST be derived from something immutable for the
        // file's lifetime — every LAYOUTGET ever issued for the file has
        // to agree, or readers reassemble the stripes in a different
        // order than the writer laid them down. For identity-keyed pins
        // that is the file_id (rename-stable; the FILEHANDLE is not —
        // a fresh reader post-rename holds a different FH, which is
        // exactly how the placement drill caught this). Legacy pins
        // (file_id 0) keep the historical FH-derived rotation — their
        // FHs are path-stable because their renames are refused.
        let first_stripe_index = if file_id != 0 {
            // THE shared formula (F66): the fallback proxy targets
            // stripes with the same rotation this encode advertises.
            // The two diverging is a proxied write on the wrong stripe
            // file — silent zeros on the client's next read.
            crate::pnfs::mds::layout::FilePlacement::wire_first_stripe_index(
                file_id,
                stripe_width,
            )
        } else {
            let mut h = DefaultHasher::new();
            filehandle.hash(&mut h);
            (h.finish() % stripe_width as u64) as u32
        };

        debug!("   🔧 Encoding STRIPED FILE layout (RFC 5661 Section 13.3):");
        debug!("      Number of DSes in stripe: {}", stripe_width);
        debug!("      device_id binary (16 bytes): {:02x?}", device_id_bytes);
        debug!("      stripe_unit: {} bytes ({} MB)", stripe_unit, stripe_unit / (1024*1024));
        debug!("      first_stripe_index: {} (per-file rotation)", first_stripe_index);
        debug!("      pattern_offset: 0");
        
        // Encode deviceid (16 bytes fixed, no length prefix)
        encoder.encode_fixed_opaque(&device_id_bytes);
        
        // nfl_util: stripe unit size (u32 per RFC 5661)
        encoder.encode_u32(stripe_unit as u32);
        
        // nfl_first_stripe_index: per-file rotation (see above).
        encoder.encode_u32(first_stripe_index);
        
        // nfl_pattern_offset: offset where stripe pattern starts (always 0)
        encoder.encode_u64(0);

        if file_id != 0 {
            // nfl_fh_list: one v2 (file-ID based) filehandle per DS
            // slot. Per RFC 8881 §13.4.2 / Linux filelayout, the FH for
            // stripe unit u is nfl_fh_list[j] where j is the same index
            // that selects the DS — so slot j's FH carries
            // stripe_index=j and the DS stores its stripes at
            // {file_id:016x}.stripe{j}, independent of the file's PATH.
            // That identity-keying is what makes RENAME a pure metadata
            // op and prevents a recreated same-name file from ever
            // reading its predecessor's stripes.
            encoder.encode_u32(stripe_width as u32);
            for j in 0..stripe_width {
                match signer {
                    // Phase 4: signed for the asking session's node.
                    Some((keys, node, volume)) => encoder.encode_opaque(&keys.mint(file_id, j as u32, volume, node)),
                    None => {
                        let fh = crate::nfs::v4::filehandle_pnfs::generate_pnfs_filehandle_from_id(
                            0, // instance check disabled DS-side (PNFS_INSTANCE_ID unset)
                            file_id,
                            j as u32,
                        );
                        encoder.encode_opaque(&fh.data);
                    }
                }
            }
            let result = encoder.finish();
            debug!(
                "      📦 Encoded STRIPED FILE layout: {} bytes total, {} v2 fh(s) (file_id {:016x})",
                result.len(),
                stripe_width,
                file_id
            );
            return result;
        }

        // Legacy (file_id == 0) pins: empty nfl_fh_list per RFC 8881
        // §13.4.2 — signals the kernel to use the MDS filehandle (from
        // LAYOUTGET's current_fh) for I/O to all DSes. The DSes accept
        // MDS filehandles via parse_path_lenient (path-rebased storage).
        encoder.encode_u32(0);

        let result = encoder.finish();
        debug!("      📦 Encoded STRIPED FILE layout: {} bytes total, empty nfl_fh_list (legacy pin)", result.len());
        debug!("      📦 First 128 bytes: {:02x?}", &result[..result.len().min(128)]);

        result
    }

    #[allow(dead_code)]
    fn encode_file_layout(
        segment: &crate::pnfs::mds::layout::LayoutSegment,
        filehandle: &[u8],
        stripe_unit: u64,
    ) -> Bytes {
        use crate::nfs::xdr::XdrEncoder;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        
        let mut encoder = XdrEncoder::new();
        
        // Convert device_id string to 16-byte binary format
        // Use same hashing approach as DeviceInfo::generate_binary_id
        let mut hasher = DefaultHasher::new();
        segment.device_id.hash(&mut hasher);
        let hash = hasher.finish();
        
        let mut device_id_bytes = [0u8; 16];
        device_id_bytes[0..8].copy_from_slice(&hash.to_be_bytes());
        device_id_bytes[8..16].copy_from_slice(&hash.to_be_bytes());
        
        debug!("   🔧 Encoding FILE layout (RFC 5661 Section 13.2):");
        debug!("      device_id string: '{}'", segment.device_id);
        debug!("      device_id binary (16 bytes): {:02x?}", device_id_bytes);
        debug!("      stripe_unit: {} bytes ({} MB)", stripe_unit, stripe_unit / (1024*1024));
        debug!("      first_stripe_index: {}", segment.stripe_index);
        debug!("      pattern_offset: {}", segment.pattern_offset);
        debug!("      filehandle length: {} bytes", filehandle.len());
        
        // Encode deviceid (16 bytes fixed, no length prefix)
        encoder.encode_fixed_opaque(&device_id_bytes);
        
        // nfl_util: stripe unit size (u32 per RFC 5661, not u64!)
        // CRITICAL: This is nfl_util4 which is a 32-bit value
        encoder.encode_u32(stripe_unit as u32);
        
        // nfl_first_stripe_index: which stripe to start with
        encoder.encode_u32(segment.stripe_index);
        
        // nfl_pattern_offset: offset where stripe pattern starts
        encoder.encode_u64(segment.pattern_offset);
        
        // nfl_fh_list: array of filehandles (one per DS in stripe pattern)
        // For simple layouts with one device, we have one filehandle
        encoder.encode_u32(1);  // Array count
        encoder.encode_opaque(filehandle);
        
        let result = encoder.finish();
        debug!("      📦 Encoded FILE layout: {} bytes total", result.len());
        debug!("      📦 First 64 bytes: {:02x?}", &result[..result.len().min(64)]);
        
        result
    }
    
    /// Encode striped device address per RFC 5661 Section 13.3
    /// 
    /// For N DSes in stripe pattern:
    /// - stripe_indices = [0, 1, 2, ..., N-1]  // Round-robin across all DSes
    /// - multipath_ds_list = [ [addr0], [addr1], ..., [addrN] ]  // All DS addresses
    /// Encode device address per RFC 8881 §13.2.1.
    ///
    /// nfsv4_1_file_layout_ds_addr4 {
    ///     uint32_t        stripe_indices<>;       // Indices into multipath_ds_list
    ///     multipath_list4 multipath_ds_list<>;    // Array of DS address sets
    /// }
    ///
    /// multipath_list4 {
    ///     netaddr4 ml_naddr<>;    // ALL addresses for ONE DS
    /// }
    ///
    /// One encoder for every shape: a single DS is a 1-entry ds_list, a
    /// stripe group is N entries, and each entry's inner list carries
    /// that DS's multipath addresses — the kernel opens a trunked
    /// transport per extra address (`rpc_clnt_add_xprt`), which is the
    /// server-side lever for single-client throughput.
    ///
    /// Fallible because `endpoint_to_uaddr` is. An endpoint that will
    /// not resolve to the IPv4 octets a universal address requires used
    /// to be encoded VERBATIM, which is the worst of the three options:
    /// `host:port` is a well-formed XDR string, so the client accepts
    /// the device, caches it, and only discovers the address is
    /// nonsense when a READ against that DS goes nowhere. Failing the
    /// GETDEVICEINFO says the same thing at the point where it is still
    /// attributable.
    fn encode_device_addr(
        addr: &crate::pnfs::mds::operations::DeviceAddr4,
    ) -> Result<Bytes, String> {
        use crate::nfs::xdr::XdrEncoder;
        use crate::pnfs::protocol::{endpoint_to_uaddr, split_endpoint_transport};

        let mut encoder = XdrEncoder::new();
        let n = addr.ds_list.len();

        // PART 1: stripe_indices<> — round-robin over the DS list.
        encoder.encode_u32(n as u32);
        for i in 0..n {
            encoder.encode_u32(i as u32);
        }

        // PART 2: multipath_ds_list<> — one multipath_list4 per DS.
        encoder.encode_u32(n as u32);
        for (i, ds_addrs) in addr.ds_list.iter().enumerate() {
            encoder.encode_u32(ds_addrs.len() as u32);
            for ep in ds_addrs {
                // netaddr4: netid + universal address
                // ("10.42.214.18:2049" → "tcp", "10.42.214.18.8.1";
                // "rdma://10.42.214.18:20049" → "rdma", "10.42.214.18.78.81").
                let (netid, hostport) = split_endpoint_transport(ep)
                    .map_err(|e| format!("DS[{i}] endpoint {ep}: {e}"))?;
                let uaddr = endpoint_to_uaddr(hostport)
                    .map_err(|e| format!("DS[{i}] endpoint {ep}: {e}"))?;
                encoder.encode_string(netid);
                encoder.encode_string(&uaddr);
            }
            debug!("   DS[{}]: {:?}", i, ds_addrs);
        }

        let result = encoder.finish();
        debug!(
            "📦 Device address encoded: {} DS(es), {} bytes",
            n,
            result.len()
        );
        Ok(result)
    }
}

/// Server statistics
#[derive(Debug, Clone)]
pub struct ServerStats {
    pub active_clients: usize,
    pub active_sessions: usize,
    pub active_stateids: usize,
    pub open_stateids: usize,
    pub lock_stateids: usize,
}

/// The opcode of `op` when that operation exists ONLY in NFSv4.2
/// (RFC 7862), else None.
///
/// The ACCESS bits a read-only export never grants (RFC 8881 §18.1):
/// MODIFY, EXTEND and DELETE. READ, LOOKUP and EXECUTE are unaffected.
const READ_ONLY_EXPORT_DENIED_ACCESS_BITS: u32 =
    crate::nfs::v4::operations::fileops::ACCESS4_MODIFY
        | crate::nfs::v4::operations::fileops::ACCESS4_EXTEND
        | crate::nfs::v4::operations::fileops::ACCESS4_DELETE;

/// F70: the NFS4ERR_ROFS answer for an operation a read-only export
/// refuses, or None when the operation does not mutate.
///
/// The list is what knfsd refuses on an `ro` export: the data writers
/// (WRITE, COMMIT, ALLOCATE, DEALLOCATE, COPY, CLONE), the attribute and
/// namespace writers (SETATTR, CREATE, REMOVE, RENAME, LINK), an OPEN
/// that asks for write access or would create, a write-type LOCK, and
/// the pNFS write path (a read-write LAYOUTGET, LAYOUTCOMMIT). Releases
/// are never refused — CLOSE, OPEN_DOWNGRADE, LOCKU, FREE_STATEID,
/// DELEGRETURN and LAYOUTRETURN all pass — so a client can always let go
/// of state it holds. SETATTR is refused whole, including a pure atime
/// or mode change, because every attribute it can set is on-disk state.
///
/// A total match, like `minor_version_2_opcode` below: a new mutating
/// operation added to `Operation` shows up here as a compile error, not
/// as a hole in the export.
fn read_only_refusal(op: &Operation) -> Option<(&'static str, OperationResult)> {
    use crate::nfs::v4::operations::ioops::OPEN4_SHARE_ACCESS_WRITE;
    use crate::pnfs::protocol::iomode::LAYOUTIOMODE4_READ;
    const WRITE_LT: u32 = 2;
    const WRITEW_LT: u32 = 4;
    let rofs = Nfs4Status::RoFs;
    Some(match op {
        Operation::Write { .. } => ("WRITE", OperationResult::Write(rofs, None)),
        Operation::Commit { .. } => ("COMMIT", OperationResult::Commit(rofs, None)),
        Operation::SetAttr { .. } => ("SETATTR", OperationResult::SetAttr(rofs, Vec::new())),
        Operation::Create { .. } => ("CREATE", OperationResult::Create(rofs, None, Vec::new())),
        Operation::Remove(_) => ("REMOVE", OperationResult::Remove(rofs, None)),
        Operation::Rename { .. } => ("RENAME", OperationResult::Rename(rofs, None, None)),
        Operation::Link(_) => ("LINK", OperationResult::Link(rofs, None)),
        // OPEN4_CREATE is decoded as `openhow.attrs.is_some()` for every
        // createmode (compound.rs); OPEN4_NOCREATE carries None.
        Operation::Open { share_access, openhow, .. }
            if share_access & OPEN4_SHARE_ACCESS_WRITE != 0 || openhow.attrs.is_some() =>
        {
            ("OPEN(write|create)", OperationResult::Open(rofs, None))
        }
        Operation::Lock { locktype, .. } if *locktype == WRITE_LT || *locktype == WRITEW_LT => {
            ("LOCK(write)", OperationResult::Lock(rofs, None, None))
        }
        Operation::Allocate { .. } => ("ALLOCATE", OperationResult::Allocate(rofs)),
        Operation::Deallocate { .. } => ("DEALLOCATE", OperationResult::Deallocate(rofs)),
        Operation::Copy { .. } => ("COPY", OperationResult::Copy(rofs, None)),
        Operation::Clone { .. } => ("CLONE", OperationResult::Clone(rofs)),
        Operation::LayoutGet { iomode, .. } if *iomode != LAYOUTIOMODE4_READ => {
            ("LAYOUTGET(rw)", OperationResult::LayoutGet(rofs, None))
        }
        Operation::LayoutCommit { .. } => ("LAYOUTCOMMIT", OperationResult::LayoutCommit(rofs, None)),

        // Everything below reads, releases, or manages sessions.
        Operation::Open { .. }
        | Operation::Lock { .. }
        | Operation::LayoutGet { .. }
        | Operation::PutRootFh
        | Operation::PutFh(_)
        | Operation::GetFh
        | Operation::SaveFh
        | Operation::RestoreFh
        | Operation::PutPubFh
        | Operation::Lookup(_)
        | Operation::LookupP
        | Operation::ReadDir { .. }
        | Operation::Close { .. }
        | Operation::OpenDowngrade { .. }
        | Operation::Read { .. }
        | Operation::DelegPurge { .. }
        | Operation::BackchannelCtl { .. }
        | Operation::DelegReturn { .. }
        | Operation::GetAttr(_)
        | Operation::Verify { .. }
        | Operation::Nverify { .. }
        | Operation::Access(_)
        | Operation::ReadLink
        | Operation::ExchangeId { .. }
        | Operation::CreateSession { .. }
        | Operation::DestroySession(_)
        | Operation::DestroyClientId(_)
        | Operation::BindConnToSession { .. }
        | Operation::Sequence { .. }
        | Operation::ReclaimComplete(_)
        | Operation::SecInfo(_)
        | Operation::SecInfoNoName(_)
        | Operation::TestStateId(_)
        | Operation::FreeStateId(_)
        | Operation::LockT { .. }
        | Operation::LockU { .. }
        | Operation::Seek { .. }
        | Operation::ReadPlus { .. }
        | Operation::IoAdvise { .. }
        | Operation::GetDeviceInfo { .. }
        | Operation::LayoutReturn { .. }
        | Operation::Unsupported(_)
        | Operation::BadXdr(_)
        | Operation::InvalidName(_) => return None,
    })
}

/// The NFS4ERR_ACCESS answer for an operation a peer outside the export's
/// `access:` list may not perform, or None. Only the three operations that
/// introduce a current filehandle are refused — PUTROOTFH, PUTPUBFH and
/// PUTFH — because every operation on a file needs one first and answers
/// NFS4ERR_NOFILEHANDLE without it; refusing at the root is what makes a
/// denied client's mount fail with EACCES instead of half-working.
impl CompoundDispatcher {
    /// [`crate::nfs::node_authz`]: EXCHANGE_ID and CREATE_SESSION only from
    /// an attached node's machine principal (NFS4ERR_ACCESS otherwise);
    /// SEQUENCE and BIND_CONN_TO_SESSION only on a session of an attached
    /// node's client, and by an attached node's machine principal or a
    /// user (NFS4ERR_BADSESSION otherwise: a detached node's client is
    /// gone, and its next EXCHANGE_ID is refused). An unknown session is
    /// left to the handler.
    fn unattached_refusal(
        &self,
        nodes: &crate::nfs::node_authz::AttachedNodes,
        op: &Operation,
        ctx: &CompoundContext,
    ) -> Option<OperationResult> {
        let who = || String::from_utf8_lossy(&ctx.principal).into_owned();
        let client_principal = |sid: &SessionId| {
            self.state_mgr
                .sessions
                .session_limits(sid)
                .and_then(|s| self.state_mgr.clients.get_client(s.client_id))
                .map(|c| c.principal)
        };
        match op {
            Operation::ExchangeId { .. } if !nodes.may_create(&ctx.principal) => {
                warn!("EXCHANGE_ID refused: {} is not a node this volume is attached to", who());
                Some(OperationResult::ExchangeId(Nfs4Status::Access, None))
            }
            Operation::CreateSession { .. } if !nodes.may_create(&ctx.principal) => {
                warn!("CREATE_SESSION refused: {} is not a node this volume is attached to", who());
                Some(OperationResult::CreateSession(Nfs4Status::Access, None))
            }
            Operation::Sequence { sessionid, .. } => {
                let owner = client_principal(sessionid)?;
                (!nodes.may_use(&ctx.principal, &owner)).then(|| {
                    warn!(
                        "SEQUENCE refused: {} on a session of {}, not of an attached node",
                        who(),
                        String::from_utf8_lossy(&owner)
                    );
                    OperationResult::Sequence(Nfs4Status::BadSession, None)
                })
            }
            Operation::BindConnToSession { sessionid, dir, use_conn_in_rdma_mode } => {
                let owner = client_principal(sessionid)?;
                (!nodes.may_use(&ctx.principal, &owner)).then(|| {
                    warn!("BIND_CONN_TO_SESSION refused: {} on a session of {}", who(), String::from_utf8_lossy(&owner));
                    OperationResult::BindConnToSession(Nfs4Status::BadSession, None, *dir, *use_conn_in_rdma_mode)
                })
            }
            _ => None,
        }
    }
}

/// Where a filehandle is, for the per-volume gate.
#[derive(Debug, PartialEq, Eq)]
enum FhPlace {
    /// The pseudo-root, or outside the export: no volume.
    Above,
    /// The export root: every name in it is a volume.
    Root,
    /// Inside this volume.
    In(String),
    /// Does not resolve (stale, or unlinked while open): the handler
    /// answers for it, and no path reaches anything through it.
    Unknown,
}

impl CompoundDispatcher {
    fn fh_place(&self, fh: &Nfs4FileHandle) -> FhPlace {
        let mgr = self.file_handler.fh_manager();
        if mgr.is_pseudo_root(fh) {
            return FhPlace::Above;
        }
        let Ok(path) = mgr.resolve_handle(fh) else {
            return FhPlace::Unknown;
        };
        match path.strip_prefix(mgr.get_export_path()) {
            Ok(rel) => crate::nfs::node_authz::volume_of(rel).map_or(FhPlace::Root, FhPlace::In),
            Err(_) => FhPlace::Above,
        }
    }

    /// May this compound's session reach `volume`? Its client is a
    /// node's (EXCHANGE_ID admits nothing else under the gate); no
    /// session, no volume.
    fn session_reaches(&self, volumes: &crate::nfs::node_authz::VolumeNodes, volume: &str, ctx: &CompoundContext) -> bool {
        self.session_client_principal(ctx)
            .is_some_and(|p| volumes.may_reach(volume, &p))
    }

    /// The principal that made the client of this compound's session (a
    /// node's machine principal under Kerberos); `None` without a session.
    fn session_client_principal(&self, ctx: &CompoundContext) -> Option<Vec<u8>> {
        ctx.session_id
            .as_ref()
            .and_then(|sid| self.state_mgr.sessions.session_limits(sid))
            .and_then(|s| self.state_mgr.clients.get_client(s.client_id))
            .map(|c| c.principal)
    }

    /// After PUTFH or RESTOREFH: true (and the current filehandle
    /// cleared) when the per-volume gate is on and it is inside a volume
    /// the session's node is not attached to.
    fn current_fh_out_of_reach(&self, op: &str, ctx: &mut CompoundContext) -> bool {
        let Some(volumes) = crate::nfs::node_authz::volumes() else {
            return false;
        };
        let Some(fh) = ctx.current_fh.as_ref() else {
            return false;
        };
        let FhPlace::In(volume) = self.fh_place(fh) else {
            return false;
        };
        if self.session_reaches(volumes, &volume, ctx) {
            return false;
        }
        warn!(
            "{op} refused: volume {volume} is not attached to the node of this session ({})",
            String::from_utf8_lossy(&ctx.principal)
        );
        ctx.current_fh = None;
        true
    }

    /// [`crate::nfs::node_authz::VolumeNodes`] for the operations that
    /// name an entry of a directory filehandle: at the export root the
    /// name is a volume, inside a volume it is that volume. NFS4ERR_ACCESS
    /// before the handler runs, so nothing is looked up, opened, made,
    /// removed, renamed or linked. A total match, as `read_only_refusal`.
    fn unattached_volume_refusal(
        &self,
        volumes: &crate::nfs::node_authz::VolumeNodes,
        op: &Operation,
        ctx: &CompoundContext,
    ) -> Option<OperationResult> {
        let access = Nfs4Status::Access;
        let cur = ctx.current_fh.as_ref();
        let saved = ctx.saved_fh.as_ref();
        let (name, targets, refused): (&str, Vec<(Option<&Nfs4FileHandle>, &str)>, OperationResult) = match op {
            Operation::Lookup(n) => ("LOOKUP", vec![(cur, n.as_str())], OperationResult::Lookup(access)),
            // By name: CLAIM_NULL, CLAIM_DELEGATE_CUR, CLAIM_DELEGATE_PREV.
            Operation::Open { claim, .. } if matches!(claim.claim_type, 0 | 2 | 3) => {
                ("OPEN", vec![(cur, claim.file.as_str())], OperationResult::Open(access, None))
            }
            Operation::Create { objname, .. } => {
                ("CREATE", vec![(cur, objname.as_str())], OperationResult::Create(access, None, Vec::new()))
            }
            Operation::Remove(n) => ("REMOVE", vec![(cur, n.as_str())], OperationResult::Remove(access, None)),
            Operation::Rename { oldname, newname } => (
                "RENAME",
                vec![(saved, oldname.as_str()), (cur, newname.as_str())],
                OperationResult::Rename(access, None, None),
            ),
            Operation::Link(n) => ("LINK", vec![(cur, n.as_str())], OperationResult::Link(access, None)),

            // A filehandle already checked (CLAIM_FH and the reclaims),
            // or no name at all.
            Operation::Open { .. }
            | Operation::Write { .. }
            | Operation::Commit { .. }
            | Operation::SetAttr { .. }
            | Operation::Lock { .. }
            | Operation::Allocate { .. }
            | Operation::Deallocate { .. }
            | Operation::Copy { .. }
            | Operation::Clone { .. }
            | Operation::LayoutGet { .. }
            | Operation::LayoutCommit { .. }
            | Operation::PutRootFh
            | Operation::PutFh(_)
            | Operation::GetFh
            | Operation::SaveFh
            | Operation::RestoreFh
            | Operation::PutPubFh
            | Operation::LookupP
            | Operation::ReadDir { .. }
            | Operation::Close { .. }
            | Operation::OpenDowngrade { .. }
            | Operation::Read { .. }
            | Operation::DelegPurge { .. }
            | Operation::BackchannelCtl { .. }
            | Operation::DelegReturn { .. }
            | Operation::GetAttr(_)
            | Operation::Verify { .. }
            | Operation::Nverify { .. }
            | Operation::Access(_)
            | Operation::ReadLink
            | Operation::ExchangeId { .. }
            | Operation::CreateSession { .. }
            | Operation::DestroySession(_)
            | Operation::DestroyClientId(_)
            | Operation::BindConnToSession { .. }
            | Operation::Sequence { .. }
            | Operation::ReclaimComplete(_)
            | Operation::SecInfo(_)
            | Operation::SecInfoNoName(_)
            | Operation::TestStateId(_)
            | Operation::FreeStateId(_)
            | Operation::LockT { .. }
            | Operation::LockU { .. }
            | Operation::Seek { .. }
            | Operation::ReadPlus { .. }
            | Operation::IoAdvise { .. }
            | Operation::GetDeviceInfo { .. }
            | Operation::LayoutReturn { .. }
            | Operation::Unsupported(_)
            | Operation::BadXdr(_)
            | Operation::InvalidName(_) => return None,
        };
        for (dir, entry) in targets {
            // No filehandle: the handler answers NOFILEHANDLE.
            let Some(dir) = dir else { continue };
            let volume = match self.fh_place(dir) {
                FhPlace::Root => entry.to_string(),
                FhPlace::In(v) => v,
                FhPlace::Above | FhPlace::Unknown => continue,
            };
            if !self.session_reaches(volumes, &volume, ctx) {
                warn!(
                    "{name} {entry:?} refused: volume {volume} is not attached to the node of this session ({})",
                    String::from_utf8_lossy(&ctx.principal)
                );
                return Some(refused);
            }
        }
        None
    }
}

fn denied_peer_refusal(op: &Operation) -> Option<(&'static str, OperationResult)> {
    let access = Nfs4Status::Access;
    Some(match op {
        Operation::PutRootFh => ("PUTROOTFH", OperationResult::PutRootFh(access)),
        Operation::PutPubFh => ("PUTPUBFH", OperationResult::PutPubFh(access)),
        Operation::PutFh(_) => ("PUTFH", OperationResult::PutFh(access)),
        _ => return None,
    })
}

/// Deliberately a total match over the 4.2 variants rather than a range
/// test on a numeric opcode: adding a new 4.2 operation to the `Operation`
/// enum without listing it here is a compile-time-visible omission in one
/// place, not a silently ungated handler.
fn minor_version_2_opcode(op: &Operation) -> Option<u32> {
    Some(match op {
        Operation::Allocate { .. } => opcode::ALLOCATE,
        Operation::Copy { .. } => opcode::COPY,
        Operation::Deallocate { .. } => opcode::DEALLOCATE,
        Operation::IoAdvise { .. } => opcode::IO_ADVISE,
        Operation::ReadPlus { .. } => opcode::READ_PLUS,
        Operation::Seek { .. } => opcode::SEEK,
        Operation::Clone { .. } => opcode::CLONE,
        _ => return None,
    })
}


/// A layout stateid as the layout manager keeps it (seqid, big-endian,
/// then `other`) as the wire's `stateid4`.
fn layout_stateid4(sid: &[u8; 16]) -> StateId {
    let mut other = [0u8; 12];
    other.copy_from_slice(&sid[4..16]);
    StateId { seqid: u32::from_be_bytes([sid[0], sid[1], sid[2], sid[3]]), other }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A LOCK GRANTED WHILE THE SWEEP IS BETWEEN ITS TWO HALVES MUST NOT BE
    /// ORPHANED.
    ///
    /// `courtesy_release_expired` used to strip the expired clients' locks
    /// FIRST and retire their records afterwards. A lock granted in that
    /// window belongs to a client that is about to be destroyed — and once it
    /// is, that lock has no client, no lease, and no reaper:
    /// `remove_client_locks` is reached only by iterating expired LEASES, and
    /// the id no longer has one. The row is persisted and re-seeded at every
    /// startup, so the range is refused to everyone, permanently. That is the
    /// case-5 cascade's failure mode reached by a second route, which is the
    /// argument for fixing the sweep rather than the site.
    ///
    /// Found by TLC — `formal/FlintClientIdentityLeaseOrphan.cfg`. Note the
    /// model needs a SECOND agent to reach it, because the sweep runs at the
    /// top of every COMPOUND and reaps EVERY expired client rather than the
    /// caller's: with several clusters on one hub it is the other cluster's
    /// traffic that strips this cluster's locks.
    ///
    /// WHAT EACH HALF OF THIS TEST IS WORTH, stated because they are not
    /// worth the same. Part 1 pins the post-condition of the real sweep and
    /// would hold in either order, since a unit test cannot schedule the
    /// race. Part 2 is the one that pins the ORDER: it drives the same two
    /// public calls the sweep drives, in each order, with the lock granted in
    /// between — and only one order survives it. That the interleaving is
    /// reachable at all is the model's claim, not this test's.
    #[test]
    fn a_lock_granted_mid_sweep_must_not_be_orphaned() {
        use crate::nfs::v4::operations::lockops::{Lock, LockRange, LockType};
        use crate::nfs::v4::state::client::ExchangeIdOutcome;
        use crate::nfs::v4::protocol::StateId;

        let mk_lock = |client_id: u64| Lock {
            stateid: StateId { seqid: 1, other: [7u8; 12] },
            client_id,
            owner: b"Linux NFSv4.2 agent".to_vec(),
            filehandle: b"/data/shared.db".to_vec(),
            lock_type: LockType::Write,
            range: LockRange { offset: 0, length: 4096 },
        };
        let seed = |d: &CompoundDispatcher| {
            let id = match d.state_mgr.clients.exchange_id(
                b"Linux NFSv4.2 agent".to_vec(), 1, 0, Vec::new(),
            ) {
                ExchangeIdOutcome::NewUnconfirmed { client_id, .. } => client_id,
                other => panic!("expected NewUnconfirmed, got {:?}", other),
            };
            d.state_mgr.clients.mark_confirmed(id);
            d.lock_mgr.add_lock(mk_lock(id));
            d.state_mgr.leases.expire_now(id);
            id
        };

        // ---- PART 1: the real sweep's post-condition. ----
        let (d, _t) = create_test_dispatcher();
        let victim = seed(&d);
        assert_eq!(d.courtesy_release_expired(), 1, "the sweep must retire it");
        assert!(d.state_mgr.clients.get_client(victim).is_none());
        assert_eq!(
            d.lock_mgr.get_client_locks(victim).len(), 0,
            "a swept client must leave no locks",
        );
        // The orphan's DEFINING property, and why "left behind" means
        // "left forever": once the id has no lease, the expired-lease list
        // can never name it again, and that list is the only way anything
        // reaches `remove_client_locks`.
        assert!(
            !d.state_mgr.leases.get_expired_clients().contains(&victim),
            "the reaper's only input can no longer see this id — so anything \
             left behind here is unreachable by every code path there is",
        );

        // ---- PART 2: the ordering, with the lock granted in the window. ----
        // THE OLD ORDER — strip, then retire.
        let (old, _t2) = create_test_dispatcher();
        let v_old = seed(&old);
        let snap: Vec<u64> = old.state_mgr.leases.get_expired_clients();
        old.lock_mgr.remove_client_locks(v_old);
        old.lock_mgr.add_lock(mk_lock(v_old)); // granted in the window
        old.state_mgr.cleanup_expired_ids(&snap);
        assert_eq!(
            old.lock_mgr.get_client_locks(v_old).len(), 1,
            "ANTI-VACUITY: in the old order the window is real and the lock \
             IS orphaned — if this ever reads 0, part 2 proves nothing",
        );
        assert!(
            old.state_mgr.clients.get_client(v_old).is_none(),
            "...and it is orphaned precisely because its client is gone",
        );

        // THE FIXED ORDER — retire, then strip. The window closes because
        // there is no longer a client to grant a lock to.
        let (new, _t3) = create_test_dispatcher();
        let v_new = seed(&new);
        let snap: Vec<u64> = new.state_mgr.leases.get_expired_clients();
        new.state_mgr.cleanup_expired_ids(&snap);
        assert!(
            new.state_mgr.clients.get_client(v_new).is_none(),
            "the record is retired FIRST, so no further LOCK can be founded \
             on it — that is what closes the window",
        );
        new.lock_mgr.remove_client_locks(v_new);
        assert_eq!(
            new.lock_mgr.get_client_locks(v_new).len(), 0,
            "and the strip that follows collects everything granted before it",
        );
    }

    /// RFC 8881 §18.50.3 says a client with ANY state is busy, not a
    /// client with a session.
    ///
    /// The gate checked sessions alone, and `remove_client` reaches only
    /// what `ClientManager` owns — record, owner index, lease, persisted
    /// row. So a sessionless client holding opens, locks or delegations
    /// was destroyed and all of it orphaned: rows naming a clientid the
    /// server can no longer resolve, denying their ranges to everyone,
    /// unreleasable because the holder's stateids went with the client.
    ///
    /// The control at the end is what makes this more than "DESTROY
    /// always answers busy": a client holding nothing must still be
    /// destroyable, which is the operation's entire purpose.
    #[tokio::test]
    async fn destroy_clientid_refuses_a_client_that_still_holds_state() {
        use crate::nfs::v4::state::client::ExchangeIdOutcome;
        use crate::nfs::v4::state::stateid::StateType;
        let (dispatcher, _temp) = create_test_dispatcher();

        let id_of = |o: ExchangeIdOutcome| match o {
            ExchangeIdOutcome::NewUnconfirmed { client_id, .. } => client_id,
            ExchangeIdOutcome::ExistingConfirmed { client_id, .. } => client_id,
            other => panic!("unexpected EXCHANGE_ID outcome: {other:?}"),
        };

        let holder = id_of(dispatcher.state_mgr.clients.exchange_id(
            b"Linux NFSv4.2 holder".to_vec(), 1, 0, b"sys:0".to_vec()));
        dispatcher.state_mgr.clients.mark_confirmed(holder);
        // An open stateid and no session at all — the shape the old gate
        // could not see.
        let _sid = dispatcher.state_mgr.stateids.allocate(StateType::Open, holder, None);
        assert!(
            dispatcher.state_mgr.sessions.get_client_sessions(holder).is_empty(),
            "precondition: no session, or the session gate would catch it anyway",
        );

        let res = dispatcher
            .dispatch_operation(Operation::DestroyClientId(holder), &mut CompoundContext::new(1))
            .await;
        assert!(
            matches!(res, OperationResult::DestroyClientId(Nfs4Status::ClientIdBusy)),
            "a client still holding an open stateid must answer CLIENTID_BUSY, got {res:?}",
        );
        assert!(
            dispatcher.state_mgr.clients.get_client(holder).is_some(),
            "the refused DESTROY must not have removed the record",
        );

        // CONTROL: a client holding nothing is still destroyable.
        let empty = id_of(dispatcher.state_mgr.clients.exchange_id(
            b"Linux NFSv4.2 empty".to_vec(), 2, 0, b"sys:0".to_vec()));
        dispatcher.state_mgr.clients.mark_confirmed(empty);
        let ok = dispatcher
            .dispatch_operation(Operation::DestroyClientId(empty), &mut CompoundContext::new(1))
            .await;
        assert!(
            matches!(ok, OperationResult::DestroyClientId(Nfs4Status::Ok)),
            "a stateless client must still be destroyable, got {ok:?}",
        );
    }

    /// Establish a real session with a caller-chosen `ca_maxresponsesize`.
    /// 256 is the server's negotiated floor (RFC 5661 §18.36.4 TOOSMALL),
    /// which is what pynfs's testRepTooBig relies on.
    /// A client whose lease lapsed finds out (BADSESSION) and registers
    /// again with the same owner and verifier: EXCHANGE_ID, then
    /// CREATE_SESSION. That must work, and does. Written while chasing a
    /// wedged hard mount behind the nfs proxy (2026-09-28), whose log
    /// showed "CREATE_SESSION: Client N not found" during a re-registration
    /// — which this rules out as a dispatcher defect (that client recovered).
    /// The per-compound courtesy release is a hub's (conflict checks heal
    /// at once), and it scans every lease per compound. The proxy holds no
    /// locks or opens, and its clients are every node of every client
    /// cluster, so it turns the per-compound pass off and reaps on a timer
    /// (step 6 profile: 5.3% of proxy CPU with ONE client). Pinned both
    /// ways: the default still reaps at the top of a compound, and the
    /// opt-out leaves the client for the sweep, which still retires it.
    #[tokio::test]
    async fn reaping_leaves_the_compound_path_only_when_asked() {
        use crate::nfs::v4::state::client::ExchangeIdOutcome;
        let empty = || CompoundRequest {
            tag: String::new(),
            tag_valid: true,
            minor_version: 2,
            operations: vec![],
            wire_size: 0,
        };
        let seed = |d: &CompoundDispatcher| {
            let id = match d.state_mgr.clients.exchange_id(b"gone-node".to_vec(), 1, 0, Vec::new()) {
                ExchangeIdOutcome::NewUnconfirmed { client_id, .. } => client_id,
                other => panic!("expected NewUnconfirmed, got {:?}", other),
            };
            d.state_mgr.clients.mark_confirmed(id);
            d.state_mgr.leases.expire_now(id);
            id
        };

        let (d, _t) = create_test_dispatcher();
        assert!(d.reaps_on_compound(), "a hub reaps per compound by default");
        let id = seed(&d);
        d.dispatch_compound(empty(), vec![]).await;
        assert!(d.state_mgr.clients.get_client(id).is_none(), "the compound reaped it");

        let (d, _t) = create_test_dispatcher();
        let d = d.with_reap_on_compound(false);
        let id = seed(&d);
        d.dispatch_compound(empty(), vec![]).await;
        assert!(d.state_mgr.clients.get_client(id).is_some(), "no per-compound scan");
        assert_eq!(d.courtesy_release_expired(), 1, "the sweep still retires it");
        assert!(d.state_mgr.clients.get_client(id).is_none());
    }

    #[tokio::test]
    async fn a_client_whose_lease_lapsed_can_register_again() {
        use crate::nfs::v4::compound::ChannelAttrs;
        let (d, _t) = create_test_dispatcher();
        let one = |op: Operation| CompoundRequest {
            tag: String::new(),
            tag_valid: true,
            minor_version: 2,
            operations: vec![op],
            wire_size: 0,
        };
        let eid = || one(Operation::ExchangeId {
            clientowner: ClientId { verifier: 7, id: b"lapsed-client".to_vec() },
            flags: 0,
            state_protect: 0, sp4_must_allow: Vec::new(),
            impl_id: vec![],
        });
        let cs = |clientid: u64, sequence: u32| one(Operation::CreateSession {
            clientid,
            sequence,
            flags: 0,
            fore_chan_attrs: ChannelAttrs::default(),
            back_chan_attrs: ChannelAttrs::default(),
            cb_program: 0x40000000,
            cb_sec: vec![],
        });
        let register = |r: CompoundResponse| match &r.results[0] {
            OperationResult::ExchangeId(Nfs4Status::Ok, Some(x)) => (x.clientid, x.sequenceid),
            other => panic!("EXCHANGE_ID: {other:?}"),
        };

        let (c1, s1) = register(d.dispatch_compound(eid(), Vec::new()).await);
        let r = d.dispatch_compound(cs(c1, s1), Vec::new()).await;
        assert_eq!(r.results[0].status(), Nfs4Status::Ok, "first CREATE_SESSION");

        d.state_mgr.leases.expire_now(c1);

        let (c2, s2) = register(d.dispatch_compound(eid(), Vec::new()).await);
        let r = d.dispatch_compound(cs(c2, s2), Vec::new()).await;
        assert_eq!(
            r.results[0].status(),
            Nfs4Status::Ok,
            "re-registration after the lease lapsed (clientid {c1:#x} then {c2:#x})"
        );
    }

    async fn session_with_max_response(
        d: &CompoundDispatcher,
        max_response: u32,
    ) -> SessionId {
        use crate::nfs::v4::compound::ChannelAttrs;
        let eid = d
            .dispatch_compound(
                CompoundRequest {
                    tag: String::new(),
                    tag_valid: true,
                    minor_version: 2,
                    operations: vec![Operation::ExchangeId {
                        clientowner: ClientId { verifier: 99, id: b"reptoobig".to_vec() },
                        flags: 0,
                        state_protect: 0, sp4_must_allow: Vec::new(),
                        impl_id: vec![],
                    }],
                    wire_size: 0,
                },
                Vec::new(),
            )
            .await;
        let clientid = match &eid.results[0] {
            OperationResult::ExchangeId(Nfs4Status::Ok, Some(r)) => r.clientid,
            other => panic!("EXCHANGE_ID failed: {other:?}"),
        };
        let attrs = ChannelAttrs {
            header_pad_size: 0,
            max_request_size: 4096,
            max_response_size: max_response,
            max_response_size_cached: 4096,
            max_operations: 64,
            max_requests: 8,
            rdma_ird: vec![],
        };
        let cs = d
            .dispatch_compound(
                CompoundRequest {
                    tag: String::new(),
                    tag_valid: true,
                    minor_version: 2,
                    operations: vec![Operation::CreateSession {
                        clientid,
                        sequence: 1,
                        flags: 0,
                        fore_chan_attrs: attrs.clone(),
                        back_chan_attrs: attrs,
                        cb_program: 0x40000000,
                        cb_sec: vec![],
                    }],
                    wire_size: 0,
                },
                Vec::new(),
            )
            .await;
        match &cs.results[0] {
            OperationResult::CreateSession(Nfs4Status::Ok, Some(r)) => r.sessionid,
            other => panic!("CREATE_SESSION failed: {other:?}"),
        }
    }

    fn seq_then(sessionid: SessionId, seq: u32, mut ops: Vec<Operation>) -> CompoundRequest {
        let mut v = vec![Operation::Sequence {
            sessionid,
            sequenceid: seq,
            slotid: 0,
            highest_slotid: 0,
            cachethis: false,
        }];
        v.append(&mut ops);
        CompoundRequest {
            tag: String::new(), // empty tag keeps the header offsets below trivial
            tag_valid: true,
            minor_version: 2,
            operations: v,
            wire_size: 0,
        }
    }

    /// Flatten `raw_reply` and read the COMPOUND header an empty tag makes
    /// trivially positional: status | tag_len(0) | num_results | first opcode.
    fn header_of(raw: &[crate::nfs::segment::Segment]) -> (u32, u32, u32) {
        let f: Vec<u8> = raw.iter().flat_map(|b| b.as_mem().iter().copied()).collect();
        assert!(f.len() >= 16, "reply too short to hold a header: {}", f.len());
        let g = |o: usize| u32::from_be_bytes([f[o], f[o + 1], f[o + 2], f[o + 3]]);
        assert_eq!(g(4), 0, "test builds an empty tag");
        (g(0), g(8), g(12)) // (status, num_results, first opcode)
    }

    /// RFC 8881 §18.46.4: a reply over `ca_maxresponsesize` is replaced by a
    /// stripped one — but the SEQUENCE result MUST survive as the first
    /// result, because the client indexes by op position to read sr_status
    /// (pynfs CSESS26 does exactly that).
    ///
    /// This path had NO unit coverage — only pynfs — until the size check
    /// was changed to stop cloning the whole result vector. It is the guard
    /// for that change: the SEQUENCE result is now captured explicitly
    /// rather than surviving as a by-product of the clone.
    #[tokio::test]
    async fn an_oversize_reply_is_stripped_but_keeps_the_sequence_result_first() {
        let (d, _t) = create_test_dispatcher();
        let sid = session_with_max_response(&d, 256).await;

        // PUTROOTFH + 8 GETFH: each GETFH returns a filehandle, so the
        // encoded reply comfortably clears the 256-byte cap.
        let mut ops = vec![Operation::PutRootFh];
        for _ in 0..8 {
            ops.push(Operation::GetFh);
        }
        let resp = d.dispatch_compound(seq_then(sid, 1, ops), Vec::new()).await;

        assert_eq!(resp.status, Nfs4Status::RepTooBig, "must trip the cap");
        let raw = resp.raw_reply.expect("an oversize reply is carried as raw bytes");
        let (status, n_results, first_op) = header_of(&raw);
        assert_eq!(status, Nfs4Status::RepTooBig as u32);
        assert_eq!(n_results, 2, "stripped to SEQUENCE + one sentinel");
        assert_eq!(
            first_op,
            opcode::SEQUENCE,
            "the SEQUENCE result must still be FIRST so the client can read sr_status"
        );
    }

    /// RFC 8881 §15.2: each result carries the opcode of ITS op. LOOKUPP
    /// was answered as a LOOKUP result (opcode 15, not 16), which the Linux
    /// client's `decode_op_hdr` rejects: the reply fails to decode (EIO).
    /// Found building the nfs-proxy pseudo-root, which answers LOOKUPP too.
    #[tokio::test]
    async fn a_lookupp_result_carries_the_lookupp_opcode() {
        let (d, _t) = create_test_dispatcher();
        let sid = session_with_max_response(&d, 4096).await;
        std::fs::create_dir(_t.path().join("sub")).unwrap();
        let ops = vec![Operation::PutRootFh, Operation::Lookup("sub".into()), Operation::LookupP];
        let resp = d.dispatch_compound(seq_then(sid, 1, ops), Vec::new()).await;
        let raw = resp.raw_reply.expect("session replies are carried as raw bytes");
        let f: Vec<u8> = raw.iter().flat_map(|b| b.as_mem().iter().copied()).collect();
        let g = |o: usize| u32::from_be_bytes([f[o], f[o + 1], f[o + 2], f[o + 3]]);
        assert_eq!(g(8), 4, "SEQUENCE + PUTROOTFH + LOOKUP + LOOKUPP");
        // header 12 | SEQUENCE ok 44 | PUTROOTFH 8 | LOOKUP 8 | LOOKUPP
        assert_eq!((g(12), g(56), g(64)), (opcode::SEQUENCE, opcode::PUTROOTFH, opcode::LOOKUP));
        assert_eq!(g(72), opcode::LOOKUPP);
        assert_eq!(g(76), Nfs4Status::Ok as u32);
    }

    /// Control for the test above: the same shape UNDER the cap must pass
    /// through untouched. Without this, a bug that stripped every reply —
    /// or a cap that always tripped — would look like a pass.
    #[tokio::test]
    async fn a_reply_within_the_cap_is_not_stripped() {
        let (d, _t) = create_test_dispatcher();
        let sid = session_with_max_response(&d, 4096).await;

        let ops = vec![Operation::PutRootFh, Operation::GetFh];
        let resp = d.dispatch_compound(seq_then(sid, 1, ops), Vec::new()).await;

        assert_eq!(resp.status, Nfs4Status::Ok, "must NOT trip the cap");
        let raw = resp.raw_reply.expect("session replies are carried as raw bytes");
        let (status, n_results, first_op) = header_of(&raw);
        assert_eq!(status, Nfs4Status::Ok as u32);
        assert_eq!(n_results, 3, "SEQUENCE + PUTROOTFH + GETFH, none dropped");
        assert_eq!(first_op, opcode::SEQUENCE);
    }

    fn create_test_dispatcher() -> (CompoundDispatcher, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let export_path = temp_dir.path().to_path_buf();
        let fh_mgr = Arc::new(FileHandleManager::new(export_path));
        let state_mgr = Arc::new(StateManager::new_in_memory(""));
        let lock_mgr = Arc::new(LockManager::new());
        let dispatcher = CompoundDispatcher::new(fh_mgr, state_mgr, lock_mgr);
        (dispatcher, temp_dir)
    }

    /// D1 (nfs-proxy census 2026-09-27, 2 of 2 runs on a real hub):
    /// Linux frees its lock stateid right after the owner's last LOCKU,
    /// and the hub answered LOCKS_HELD for EVERY live lock stateid —
    /// so the stateid leaked, and at unmount every DESTROY_CLIENTID got
    /// CLIENTID_BUSY ("still holds 1 stateid(s), 0 lock(s)"). RFC 8881
    /// §18.38.3 allows LOCKS_HELD only while locks remain. The arms
    /// that MUST stay refused are pinned too: a lock stateid whose
    /// owner still holds a range, and an open stateid (the open is
    /// itself a lock; pynfs CSID9).
    #[tokio::test]
    async fn free_stateid_releases_a_lock_stateid_once_its_last_range_is_unlocked() {
        let (dispatcher, t) = create_test_dispatcher();
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        dispatcher.state_mgr.leases.end_grace();
        const CLIENT: u64 = 91;
        let s = dispatcher.state_mgr.sessions.create_session(
            CLIENT, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1,
        );
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s.session_id);

        dispatcher.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        let open = Operation::Open {
            seqid: 0,
            share_access: 3,
            share_deny: 0,
            owner: b"open-owner".to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: None,
                attrmask: Vec::new(),
            },
            claim: crate::nfs::v4::compound::OpenClaim {
                claim_type: 0,
                file: "f".to_string(),
                delegate_type: None,
                delegate_stateid: None,
            },
        };
        let open_sid = match dispatcher.dispatch_operation(open, &mut ctx).await {
            OperationResult::Open(Nfs4Status::Ok, Some(r)) => r.stateid,
            other => panic!("OPEN: {other:?}"),
        };
        let lock = Operation::Lock {
            locktype: 2,
            reclaim: false,
            offset: 0,
            length: 1,
            stateid: open_sid,
            owner: b"lock-owner".to_vec(),
            new_lock_owner: true,
        };
        let lock_sid = match dispatcher.dispatch_operation(lock, &mut ctx).await {
            OperationResult::Lock(Nfs4Status::Ok, Some(sid), _) => sid,
            other => panic!("LOCK: {other:?}"),
        };
        let held = dispatcher.state_mgr.stateids.count_for_client(CLIENT);

        // Still holding the range: the free MUST be refused.
        let res = dispatcher
            .dispatch_operation(Operation::FreeStateId(lock_sid), &mut ctx)
            .await;
        assert!(
            matches!(res, OperationResult::FreeStateId(Nfs4Status::LocksHeld)),
            "a lock stateid whose owner still holds a range is not freeable: {res:?}"
        );

        let unlock = Operation::LockU {
            locktype: 2,
            seqid: 0,
            stateid: lock_sid,
            offset: 0,
            length: 1,
        };
        let lock_sid = match dispatcher.dispatch_operation(unlock, &mut ctx).await {
            OperationResult::LockU(Nfs4Status::Ok, Some(sid)) => sid,
            other => panic!("LOCKU: {other:?}"),
        };

        // The census sequence: last range gone, then FREE_STATEID.
        let res = dispatcher
            .dispatch_operation(Operation::FreeStateId(lock_sid), &mut ctx)
            .await;
        assert!(
            matches!(res, OperationResult::FreeStateId(Nfs4Status::Ok)),
            "a lock stateid with no ranges left must be freeable: {res:?}"
        );
        assert_eq!(
            dispatcher.state_mgr.stateids.count_for_client(CLIENT),
            held - 1,
            "the freed lock stateid must leave the client's index — the \
             leak is what made DESTROY_CLIENTID answer CLIENTID_BUSY"
        );
        match dispatcher
            .dispatch_operation(Operation::TestStateId(vec![lock_sid]), &mut ctx)
            .await
        {
            OperationResult::TestStateId(Nfs4Status::Ok, Some(st)) => {
                assert_eq!(st.as_slice(), &[Nfs4Status::BadStateId], "freed means gone");
            }
            other => panic!("TEST_STATEID: {other:?}"),
        }

        // The owner can lock again afterwards (a fresh lock stateid).
        let relock = Operation::Lock {
            locktype: 2,
            reclaim: false,
            offset: 0,
            length: 1,
            stateid: open_sid,
            owner: b"lock-owner".to_vec(),
            new_lock_owner: true,
        };
        let res = dispatcher.dispatch_operation(relock, &mut ctx).await;
        assert!(
            matches!(res, OperationResult::Lock(Nfs4Status::Ok, Some(_), _)),
            "relock after the free: {res:?}"
        );

        // The open stateid is itself a lock: still refused.
        let res = dispatcher
            .dispatch_operation(Operation::FreeStateId(open_sid), &mut ctx)
            .await;
        assert!(
            matches!(res, OperationResult::FreeStateId(Nfs4Status::LocksHeld)),
            "an open stateid stays unfreeable while open: {res:?}"
        );
    }

    /// THE DELEGATION WIRE ARMS, pinned at the dispatch level
    /// (docs/plans/nfs-delegations-design.md, slice 1 — inert without
    /// grants, but each answer is a live decoder-bug fix):
    ///
    ///   * DELEGPURGE  → clean NOTSUPP (used to truncate the compound);
    ///   * DELEGRETURN with an unknown stateid → BAD_STATEID through the
    ///     real DelegationManager lookup (used to truncate the compound);
    ///   * CLAIM_DELEGATE_PREV (3) / CLAIM_DELEG_PREV_FH (6) → NOTSUPP
    ///     in AND out of grace. Claim 3 used to collapse to a CLAIM_FH
    ///     open against the PARENT DIRECTORY with the name discarded —
    ///     the silent-misexecution class;
    ///   * CLAIM_DELEG_CUR_FH (5) with a stateid naming no delegation →
    ///     BAD_STATEID, never a plain open that ignores the stateid.
    #[tokio::test]
    async fn delegation_wire_arms_answer_honestly() {
        let (dispatcher, _t) = create_test_dispatcher();

        let res = dispatcher
            .dispatch_operation(
                Operation::DelegPurge { clientid: 0xdead },
                &mut CompoundContext::new(1),
            )
            .await;
        assert!(
            matches!(res, OperationResult::DelegPurge(Nfs4Status::NotSupp)),
            "DELEGPURGE must answer NOTSUPP cleanly, got {res:?}",
        );

        let bogus = StateId { seqid: 3, other: [0x5a; 12] };
        let res = dispatcher
            .dispatch_operation(
                Operation::DelegReturn { stateid: bogus },
                &mut CompoundContext::new(1),
            )
            .await;
        assert!(
            matches!(res, OperationResult::DelegReturn(Nfs4Status::BadStateId)),
            "DELEGRETURN of an unknown delegation must answer BAD_STATEID, got {res:?}",
        );

        // An OPEN claim needs a CFH; aim at the export root.
        let open = |claim: crate::nfs::v4::compound::OpenClaim| Operation::Open {
            seqid: 0,
            share_access: 1,
            share_deny: 0,
            owner: b"o".to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: None,
                attrmask: Vec::new(),
            },
            claim,
        };
        for claim_type in [3u32, 6] {
            let mut ctx = CompoundContext::new(1);
            let put = dispatcher
                .dispatch_operation(Operation::PutRootFh, &mut ctx)
                .await;
            assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
            let res = dispatcher
                .dispatch_operation(
                    open(crate::nfs::v4::compound::OpenClaim {
                        claim_type,
                        file: "victim.txt".to_string(),
                        delegate_type: None,
                        delegate_stateid: None,
                    }),
                    &mut ctx,
                )
                .await;
            assert!(
                matches!(res, OperationResult::Open(Nfs4Status::NotSupp, None)),
                "claim {claim_type} must answer NOTSUPP, got {res:?}",
            );
        }

        // Claim 5 is NOT a reclaim claim, so it rides the ordinary
        // non-reclaim OPEN gate — end grace first or the fresh fixture
        // answers GRACE before the stateid is ever looked at.
        dispatcher.state_mgr.leases.end_grace();
        let mut ctx = CompoundContext::new(1);
        let put = dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx)
            .await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        let res = dispatcher
            .dispatch_operation(
                open(crate::nfs::v4::compound::OpenClaim {
                    claim_type: 5,
                    file: String::new(),
                    delegate_type: None,
                    delegate_stateid: Some(bogus),
                }),
                &mut ctx,
            )
            .await;
        assert!(
            matches!(res, OperationResult::Open(Nfs4Status::BadStateId, None)),
            "a conversion open with an unknown delegation stateid must answer \
             BAD_STATEID, got {res:?}",
        );
    }

    /// Rearm-on-rebind is an EVENT, and `bind_back_channel`'s return
    /// value is what makes it one (design §5.4). The registry is
    /// idempotent — the same connection re-announcing itself is
    /// ordinary v4.1 traffic — so if every call counted as a rebind,
    /// CB_PATH_DOWN would come down on traffic over the very
    /// connection whose CB_RECALL just failed, and the bit would be
    /// unable to mean anything.
    #[tokio::test]
    async fn only_a_genuinely_new_writer_counts_as_a_rebind() {
        use crate::nfs::v4::protocol::seq4_status::CB_PATH_DOWN;

        let (dispatcher, _t) = create_test_dispatcher();
        let session = dispatcher
            .state_mgr
            .sessions
            .create_session(42, 0, 0, 65536, 65536, 16384, 16, 16, 0x4000_0000, None, 1);
        let sid = session.session_id;
        let mk_writer = || async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (conn, acc) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (_r, w) = conn.unwrap().into_split();
            std::mem::forget(acc.unwrap());
            crate::nfs::v4::back_channel::BackChannelWriter::new(
                tokio::io::BufWriter::new(w),
            )
        };

        let w1 = mk_writer().await;
        dispatcher.state_mgr.raise_seq_flags(42, CB_PATH_DOWN);
        assert!(
            CompoundDispatcher::bind_back_channel(&dispatcher.back_channels, sid, &w1),
            "first bind of a writer is new",
        );
        dispatcher.state_mgr.note_back_channel_bound(&sid);
        assert_eq!(dispatcher.state_mgr.seq_flags(42) & CB_PATH_DOWN, 0);

        // The same connection announcing itself again. Not an event —
        // and the assertion that matters is the one on the FLAG, not
        // on the bool: a caller that ignored the bool would leave this
        // green while lowering the bit on every SEQUENCE.
        dispatcher.state_mgr.raise_seq_flags(42, CB_PATH_DOWN);
        assert!(
            !CompoundDispatcher::bind_back_channel(&dispatcher.back_channels, sid, &w1),
            "re-announcing a registered writer is not a rebind",
        );
        assert_ne!(
            dispatcher.state_mgr.seq_flags(42) & CB_PATH_DOWN,
            0,
            "an idempotent re-bind must leave CB_PATH_DOWN standing",
        );

        // Now the reconnect the feature is for: the dead writer is
        // reaped (server_v4's InflightGuard does this on every
        // connection exit) and a fresh one binds.
        dispatcher.back_channels.retain(|_, ws| {
            ws.retain(|w| !Arc::ptr_eq(w, &w1));
            !ws.is_empty()
        });
        let w2 = mk_writer().await;
        assert!(
            CompoundDispatcher::bind_back_channel(&dispatcher.back_channels, sid, &w2),
            "a reconnect after the reap IS a rebind",
        );
        dispatcher.state_mgr.note_back_channel_bound(&sid);
        assert_eq!(dispatcher.state_mgr.seq_flags(42) & CB_PATH_DOWN, 0);
    }

    /// callback_ready IS THE GRANT GATE'S RULE 7 (design doc §4): each
    /// clause refused independently — no callback program, no live
    /// writer, an unemittable (GSS-only) callback cred, or a
    /// back-channel negotiated at ca_maxoperations=1 (CB_SEQUENCE +
    /// CB_RECALL is a two-op compound). A client is ready only when ONE
    /// session satisfies all four.
    #[tokio::test]
    async fn callback_ready_demands_program_writer_cred_and_two_ops() {
        use crate::nfs::v4::compound::CallbackSecParms;

        let (dispatcher, _t) = create_test_dispatcher();
        let mk_session = |client: u64, cb_program: u32, cred: Option<CallbackSecParms>| {
            dispatcher.state_mgr.sessions.create_session(
                client, 0, 0, 65536, 65536, 16384, 16, 16, cb_program, cred, 1,
            )
        };
        // A real writer needs a real socket; loopback pair, write half.
        let mk_writer = || async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (conn, acc) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (_r, w) = conn.unwrap().into_split();
            // Keep the accepted side alive by leaking it into the test's
            // lifetime — dropping it would not fail this test (nothing
            // is sent), but keep the shape honest.
            std::mem::forget(acc.unwrap());
            crate::nfs::v4::back_channel::BackChannelWriter::new(
                tokio::io::BufWriter::new(w),
            )
        };

        // Client 1: no sessions at all.
        assert!(!dispatcher.callback_ready(1), "no sessions");

        // Client 2: session but cb_program=0, writer bound, maxops fine.
        let s2 = mk_session(2, 0, Some(CallbackSecParms::None));
        dispatcher.state_mgr.sessions.set_back_chan_maxops(&s2.session_id, 8);
        dispatcher
            .back_channels
            .insert(s2.session_id, vec![mk_writer().await]);
        assert!(!dispatcher.callback_ready(2), "cb_program=0 refuses");

        // Client 3: program + cred + maxops, but NO bound writer.
        let s3 = mk_session(3, 0x40000000, Some(CallbackSecParms::None));
        dispatcher.state_mgr.sessions.set_back_chan_maxops(&s3.session_id, 8);
        assert!(!dispatcher.callback_ready(3), "no live writer refuses");

        // Client 4: everything but the back channel negotiated maxops=1.
        let s4 = mk_session(4, 0x40000000, Some(CallbackSecParms::None));
        dispatcher.state_mgr.sessions.set_back_chan_maxops(&s4.session_id, 1);
        dispatcher
            .back_channels
            .insert(s4.session_id, vec![mk_writer().await]);
        assert!(
            !dispatcher.callback_ready(4),
            "a 2-op CB compound cannot fit a maxops=1 backchannel",
        );

        // Client 5: GSS-only cb_sec — recognised but unemittable; a
        // grant on its strength could never be recalled.
        let s5 = mk_session(5, 0x40000000, Some(CallbackSecParms::Gss));
        dispatcher.state_mgr.sessions.set_back_chan_maxops(&s5.session_id, 8);
        dispatcher
            .back_channels
            .insert(s5.session_id, vec![mk_writer().await]);
        assert!(!dispatcher.callback_ready(5), "GSS-only cred refuses");

        // Client 6: all four clauses satisfied.
        let s6 = mk_session(6, 0x40000000, Some(CallbackSecParms::None));
        dispatcher.state_mgr.sessions.set_back_chan_maxops(&s6.session_id, 2);
        dispatcher
            .back_channels
            .insert(s6.session_id, vec![mk_writer().await]);
        assert!(dispatcher.callback_ready(6), "ready at exactly maxops=2");

        // ...and a session created but never CREATE_SESSION-negotiated
        // (back_chan_maxops defaults 0) must read not-ready: the
        // default is conservative by construction.
        let s7 = mk_session(7, 0x40000000, Some(CallbackSecParms::None));
        dispatcher
            .back_channels
            .insert(s7.session_id, vec![mk_writer().await]);
        assert!(
            !dispatcher.callback_ready(7),
            "un-negotiated back channel must not read as callback-capable",
        );
    }

    /// THE GRANT PATH END TO END (design §4, slice 3): flag forced on,
    /// machinery installed, callback-ready client — a read-only
    /// CLAIM_NULL OPEN of an existing file carries OPEN_DELEGATE_READ
    /// with a stateid minted in the ONE namespace; a second client's
    /// write-OPEN answers DELAY and fires the recall spawner exactly
    /// once (single-flight); DELEGRETURN drains the barrier and the
    /// writer's retry proceeds. The same OPEN with the flag back off
    /// stays NONE (the pinned default).
    #[tokio::test]
    async fn a_ready_client_gets_a_delegation_and_a_writer_forces_recall() {
        use crate::nfs::v4::compound::CallbackSecParms;
        let _flag = crate::nfs::v4::state::with_delegations(true);

        let (dispatcher, t) = create_test_dispatcher();
        std::fs::write(t.path().join("warm.txt"), b"warm bytes").unwrap();
        dispatcher.state_mgr.leases.end_grace();

        // The recall machinery, with the ladder replaced by a capture
        // sink — this test is about the grant/fence/return story, and
        // the ladder has its own paused-clock suite.
        let captured: Arc<std::sync::Mutex<Vec<crate::nfs::v4::state::RecallOrder>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        dispatcher
            .state_mgr
            .install_recall_spawner(Arc::new(move |orders| {
                cap.lock().unwrap().extend(orders);
            }));

        let mk_writer = || async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (conn, acc) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (_r, w) = conn.unwrap().into_split();
            std::mem::forget(acc.unwrap());
            crate::nfs::v4::back_channel::BackChannelWriter::new(
                tokio::io::BufWriter::new(w),
            )
        };

        // Reader: callback-ready client 71.
        let s1 = dispatcher.state_mgr.sessions.create_session(
            71, 0, 0, 65536, 65536, 16384, 16, 16, 0x40000000,
            Some(CallbackSecParms::None), 1,
        );
        dispatcher
            .state_mgr
            .sessions
            .set_back_chan_maxops(&s1.session_id, 2);
        dispatcher
            .back_channels
            .insert(s1.session_id, vec![mk_writer().await]);

        let open_op = |share_access: u32, owner: &[u8]| Operation::Open {
            seqid: 0,
            share_access,
            share_deny: 0,
            owner: owner.to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: None,
                attrmask: Vec::new(),
            },
            claim: crate::nfs::v4::compound::OpenClaim {
                claim_type: 0,
                file: "warm.txt".to_string(),
                delegate_type: None,
                delegate_stateid: None,
            },
        };

        let mut ctx1 = CompoundContext::new(1);
        ctx1.session_id = Some(s1.session_id);
        let put = dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx1)
            .await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        let res = dispatcher
            .dispatch_operation(open_op(1, b"reader"), &mut ctx1)
            .await;
        let deleg_sid = match res {
            OperationResult::Open(Nfs4Status::Ok, Some(ref open_res)) => {
                match open_res
                    .delegation
                    .as_ref()
                    .expect("a ready client must be GRANTED a read delegation")
                {
                    crate::nfs::v4::compound::Delegation::Read { stateid } => *stateid,
                    other => panic!("expected OPEN_DELEGATE_READ, got {other:?}"),
                }
            }
            other => panic!("expected a granted OPEN, got {other:?}"),
        };
        assert_eq!(dispatcher.state_mgr.delegations.live_count(), 1);
        assert!(
            dispatcher.state_mgr.stateids.is_delegation(&deleg_sid),
            "the delegation stateid must live in the ONE stateid namespace"
        );

        // Writer: client 72 (not callback-ready — irrelevant for a
        // write open) opens for WRITE → DELAY + exactly one recall.
        let s2 = dispatcher.state_mgr.sessions.create_session(
            72, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1,
        );
        let mut ctx2 = CompoundContext::new(1);
        ctx2.session_id = Some(s2.session_id);
        let put = dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx2)
            .await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        let res = dispatcher
            .dispatch_operation(open_op(2, b"writer"), &mut ctx2)
            .await;
        assert!(
            matches!(res, OperationResult::Open(Nfs4Status::Delay, None)),
            "a write OPEN against a delegated file must DELAY, got {res:?}"
        );
        {
            let orders = captured.lock().unwrap();
            assert_eq!(orders.len(), 1, "exactly one recall order (single-flight)");
            assert_eq!(orders[0].client_id, 71);
            assert_eq!(orders[0].stateid, deleg_sid);
        }
        // The writer retries while the recall is pending: DELAY again,
        // and NO new recall order.
        let res = dispatcher
            .dispatch_operation(open_op(2, b"writer"), &mut ctx2)
            .await;
        assert!(matches!(res, OperationResult::Open(Nfs4Status::Delay, None)));
        assert_eq!(captured.lock().unwrap().len(), 1, "no re-send on retry");

        // The reader returns its delegation; the barrier lifts and the
        // writer's next retry proceeds.
        let res = dispatcher
            .dispatch_operation(Operation::DelegReturn { stateid: deleg_sid }, &mut ctx1)
            .await;
        assert!(
            matches!(res, OperationResult::DelegReturn(Nfs4Status::Ok)),
            "DELEGRETURN of the granted stateid must succeed, got {res:?}"
        );
        assert_eq!(dispatcher.state_mgr.delegations.live_count(), 0);
        let res = dispatcher
            .dispatch_operation(open_op(2, b"writer"), &mut ctx2)
            .await;
        assert!(
            matches!(res, OperationResult::Open(Nfs4Status::Ok, Some(_))),
            "after DELEGRETURN the writer proceeds, got {res:?}"
        );

        // And with the flag off again, the same shaped OPEN grants
        // nothing (the pinned default, now proven against the LIVE
        // grant path rather than a stub).
        // NOT `with_delegations` here: this test already holds the
        // flag lock from the top of the function, and the guard is a
        // plain non-reentrant Mutex — taking it twice on one thread
        // deadlocks. Shadowing would not release the first guard
        // either. Inside the lock, flipping the flag directly is the
        // correct move; the outer guard still restores it on drop.
        crate::nfs::v4::state::override_delegations_enabled(Some(false));
        let mut ctx3 = CompoundContext::new(1);
        ctx3.session_id = Some(s1.session_id);
        let put = dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx3)
            .await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        let res = dispatcher
            .dispatch_operation(open_op(1, b"reader2"), &mut ctx3)
            .await;
        match res {
            OperationResult::Open(Nfs4Status::Ok, Some(ref open_res)) => {
                assert!(open_res.delegation.is_none(), "flag off ⇒ NONE");
            }
            other => panic!("expected plain OPEN, got {other:?}"),
        }
    }

    /// THE REVOCATION LOOP, CLIENT-VISIBLE END TO END (design §5.4/§6):
    /// a holder whose recall is definitively refused gets revoked by
    /// the REAL ladder; the SEQ4 bit rises; TEST_STATEID names the
    /// tombstone DELEG_REVOKED (not BAD_STATEID); FREE_STATEID drops
    /// it, the level-triggered bit falls, and the DELAYed writer
    /// proceeds. Silent revocation is the design's named worst case —
    /// this is the test that says it cannot happen.
    #[tokio::test]
    async fn a_revoked_tombstone_walks_test_free_and_lowers_seq4() {
        use crate::nfs::v4::cb_compound::{CbCompoundReply, CbResult};
        use crate::nfs::v4::compound::CallbackSecParms;
        use crate::nfs::v4::deleg_recall::{RecallDriver, RecallSender};
        use crate::nfs::v4::protocol::seq4_status;

        let _flag = crate::nfs::v4::state::with_delegations(true);

        // A sender whose client always refuses the recall outright —
        // the ladder classifies NOTSUPP as definitive and revokes
        // without waiting out any window.
        struct RefusingSender;
        impl RecallSender for RefusingSender {
            fn send_recalls(
                &self,
                _client_id: u64,
                _items: Vec<crate::nfs::v4::deleg_recall::RecallItem>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                CbCompoundReply,
                                crate::nfs::v4::back_channel::CallbackError,
                            >,
                        > + Send,
                >,
            > {
                Box::pin(async {
                    Ok(CbCompoundReply {
                        status: Nfs4Status::NotSupp,
                        tag: String::new(),
                        results: vec![CbResult::Recall {
                            status: Nfs4Status::NotSupp,
                        }],
                    })
                })
            }
        }

        let (dispatcher, t) = create_test_dispatcher();
        std::fs::write(t.path().join("doomed.txt"), b"bytes").unwrap();
        dispatcher.state_mgr.leases.end_grace();

        let driver = Arc::new(RecallDriver::new(
            Arc::clone(&dispatcher.state_mgr),
            Arc::new(RefusingSender),
        ));
        let d2 = Arc::clone(&driver);
        dispatcher
            .state_mgr
            .install_recall_spawner(Arc::new(move |orders| d2.spawn_recalls(orders)));

        let mk_writer = || async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (conn, acc) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (_r, w) = conn.unwrap().into_split();
            std::mem::forget(acc.unwrap());
            crate::nfs::v4::back_channel::BackChannelWriter::new(
                tokio::io::BufWriter::new(w),
            )
        };
        let s1 = dispatcher.state_mgr.sessions.create_session(
            81, 0, 0, 65536, 65536, 16384, 16, 16, 0x40000000,
            Some(CallbackSecParms::None), 1,
        );
        dispatcher
            .state_mgr
            .sessions
            .set_back_chan_maxops(&s1.session_id, 2);
        dispatcher
            .back_channels
            .insert(s1.session_id, vec![mk_writer().await]);

        let open_op = |share_access: u32, owner: &[u8]| Operation::Open {
            seqid: 0,
            share_access,
            share_deny: 0,
            owner: owner.to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: None,
                attrmask: Vec::new(),
            },
            claim: crate::nfs::v4::compound::OpenClaim {
                claim_type: 0,
                file: "doomed.txt".to_string(),
                delegate_type: None,
                delegate_stateid: None,
            },
        };

        let mut ctx1 = CompoundContext::new(1);
        ctx1.session_id = Some(s1.session_id);
        dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx1)
            .await;
        let res = dispatcher
            .dispatch_operation(open_op(1, b"holder"), &mut ctx1)
            .await;
        let deleg_sid = match res {
            OperationResult::Open(Nfs4Status::Ok, Some(ref r)) => {
                match r.delegation.as_ref().expect("granted") {
                    crate::nfs::v4::compound::Delegation::Read { stateid } => *stateid,
                    other => panic!("expected OPEN_DELEGATE_READ, got {other:?}"),
                }
            }
            other => panic!("expected grant, got {other:?}"),
        };

        // A second client's write OPEN triggers the recall; the
        // refusing client gets revoked by the real ladder task.
        let s2 = dispatcher.state_mgr.sessions.create_session(
            82, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1,
        );
        let mut ctx2 = CompoundContext::new(1);
        ctx2.session_id = Some(s2.session_id);
        dispatcher
            .dispatch_operation(Operation::PutRootFh, &mut ctx2)
            .await;
        let res = dispatcher
            .dispatch_operation(open_op(2, b"writer"), &mut ctx2)
            .await;
        assert!(matches!(res, OperationResult::Open(Nfs4Status::Delay, None)));

        // Bounded wait for the ladder task's revocation.
        let mut revoked = false;
        for _ in 0..100 {
            if dispatcher
                .state_mgr
                .delegations
                .snapshot(&deleg_sid)
                .map(|s| s.state == crate::nfs::v4::state::DelegState::Revoked)
                .unwrap_or(false)
            {
                revoked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(revoked, "a definitive refusal must revoke promptly");
        assert_ne!(
            dispatcher.state_mgr.seq_flags(81) & seq4_status::RECALLABLE_STATE_REVOKED,
            0,
            "revocation must raise the SEQ4 bit"
        );

        // TEST_STATEID names the tombstone truthfully.
        let res = dispatcher
            .dispatch_operation(Operation::TestStateId(vec![deleg_sid]), &mut ctx1)
            .await;
        match res {
            OperationResult::TestStateId(Nfs4Status::Ok, Some(ref statuses)) => {
                assert_eq!(statuses.as_slice(), &[Nfs4Status::DelegRevoked]);
            }
            other => panic!("expected TEST_STATEID result, got {other:?}"),
        }

        // FREE_STATEID drops it and the level-triggered bit falls.
        let res = dispatcher
            .dispatch_operation(Operation::FreeStateId(deleg_sid), &mut ctx1)
            .await;
        assert!(matches!(res, OperationResult::FreeStateId(Nfs4Status::Ok)));
        assert_eq!(
            dispatcher.state_mgr.seq_flags(81) & seq4_status::RECALLABLE_STATE_REVOKED,
            0,
            "the bit lowers with the last tombstone"
        );

        // The barrier is gone: the writer proceeds.
        let res = dispatcher
            .dispatch_operation(open_op(2, b"writer"), &mut ctx2)
            .await;
        assert!(
            matches!(res, OperationResult::Open(Nfs4Status::Ok, Some(_))),
            "after revocation + free the writer proceeds, got {res:?}"
        );
    }

    /// THE SEQ4 STATUS FLAGS ARE THE ONLY DELIVERABLE SIGNAL A
    /// DELEGATION HOLDER HAS LEFT (design doc §5.4, slice 2): a revoked
    /// holder sends no I/O RPCs — its lease-renewal SEQUENCE is the one
    /// place the news can ride, and sr_status_flags was hardcoded 0.
    /// Level-triggered: raised bits appear on EVERY SEQUENCE until
    /// lowered, and are never consumed by the read.
    #[tokio::test]
    async fn sequence_carries_raised_seq4_flags_until_lowered() {
        use crate::nfs::v4::protocol::seq4_status;

        let (dispatcher, _t) = create_test_dispatcher();
        let client_id = 42u64;
        let session = dispatcher.state_mgr.sessions.create_session(
            client_id, 0, 0, 64 * 1024, 64 * 1024, 16 * 1024, 16, 16, 0, None, 1,
        );
        let sid = session.session_id;

        let seq = |n: u32| Operation::Sequence {
            sessionid: sid,
            sequenceid: n,
            slotid: 0,
            highest_slotid: 0,
            cachethis: false,
        };
        let flags_of = |r: &OperationResult| match r {
            OperationResult::Sequence(Nfs4Status::Ok, Some(sr)) => sr.status_flags,
            other => panic!("SEQUENCE failed: {other:?}"),
        };

        let r = dispatcher
            .dispatch_operation(seq(1), &mut CompoundContext::new(1))
            .await;
        assert_eq!(flags_of(&r), 0, "no condition pending — no bits");

        dispatcher
            .state_mgr
            .raise_seq_flags(client_id, seq4_status::RECALLABLE_STATE_REVOKED);
        let r = dispatcher
            .dispatch_operation(seq(2), &mut CompoundContext::new(1))
            .await;
        assert_eq!(
            flags_of(&r),
            seq4_status::RECALLABLE_STATE_REVOKED,
            "a raised bit must ride the next SEQUENCE",
        );
        let r = dispatcher
            .dispatch_operation(seq(3), &mut CompoundContext::new(1))
            .await;
        assert_eq!(
            flags_of(&r),
            seq4_status::RECALLABLE_STATE_REVOKED,
            "level-triggered: the read must not consume the bit",
        );

        dispatcher
            .state_mgr
            .lower_seq_flags(client_id, seq4_status::RECALLABLE_STATE_REVOKED);
        let r = dispatcher
            .dispatch_operation(seq(4), &mut CompoundContext::new(1))
            .await;
        assert_eq!(flags_of(&r), 0, "lowered — the condition resolved");
    }

    /// The nfsv4_1_file_layout_ds_addr4 encoding must keep the two
    /// dimensions apart: outer = stripe map (one entry per DS), inner =
    /// multipath_list4 (all addresses of ONE DS). A DS with extra
    /// addresses must NOT grow the stripe map.
    #[test]
    fn multipath_device_addr_encoding_shape() {
        use crate::nfs::xdr::XdrDecoder;

        let addr = crate::pnfs::mds::operations::DeviceAddr4 {
            ds_list: vec![
                vec!["10.0.0.1:2049".to_string(), "10.0.1.1:2049".to_string()],
                vec!["10.0.0.2:2049".to_string()],
            ],
        };
        let body = CompoundDispatcher::encode_device_addr(&addr)
            .expect("IPv4 literals must encode");
        let mut d = XdrDecoder::new(body);

        // stripe_indices: exactly one index per DS, in order.
        assert_eq!(d.decode_u32().unwrap(), 2);
        assert_eq!(d.decode_u32().unwrap(), 0);
        assert_eq!(d.decode_u32().unwrap(), 1);

        // ds_list: DS[0] carries BOTH its addresses, DS[1] one.
        assert_eq!(d.decode_u32().unwrap(), 2);

        assert_eq!(d.decode_u32().unwrap(), 2); // DS[0] multipath count
        assert_eq!(d.decode_string().unwrap(), "tcp");
        assert_eq!(d.decode_string().unwrap(), "10.0.0.1.8.1");
        assert_eq!(d.decode_string().unwrap(), "tcp");
        assert_eq!(d.decode_string().unwrap(), "10.0.1.1.8.1");

        assert_eq!(d.decode_u32().unwrap(), 1); // DS[1] multipath count
        assert_eq!(d.decode_string().unwrap(), "tcp");
        assert_eq!(d.decode_string().unwrap(), "10.0.0.2.8.1");
    }

    /// Each netaddr4 carries the netid of ITS endpoint: an `rdma://`
    /// DS goes out as "rdma" with the scheme stripped from the uaddr,
    /// while the bare endpoint beside it in the same device stays
    /// "tcp" — the control that shows the netid is per address and not
    /// a device-wide switch.
    #[test]
    fn rdma_endpoint_encodes_rdma_netid_per_address() {
        use crate::nfs::xdr::XdrDecoder;

        let addr = crate::pnfs::mds::operations::DeviceAddr4 {
            ds_list: vec![
                vec!["rdma://10.0.0.1:20049".to_string()],
                vec!["10.0.0.2:2049".to_string()],
            ],
        };
        let body = CompoundDispatcher::encode_device_addr(&addr)
            .expect("an rdma:// IPv4 literal must encode");
        let mut d = XdrDecoder::new(body);
        assert_eq!(d.decode_u32().unwrap(), 2); // stripe_indices
        d.decode_u32().unwrap();
        d.decode_u32().unwrap();
        assert_eq!(d.decode_u32().unwrap(), 2); // ds_list

        assert_eq!(d.decode_u32().unwrap(), 1);
        assert_eq!(d.decode_string().unwrap(), "rdma");
        assert_eq!(d.decode_string().unwrap(), "10.0.0.1.78.81"); // 20049

        assert_eq!(d.decode_u32().unwrap(), 1);
        assert_eq!(d.decode_string().unwrap(), "tcp");
        assert_eq!(d.decode_string().unwrap(), "10.0.0.2.8.1");

        let bad = crate::pnfs::mds::operations::DeviceAddr4 {
            ds_list: vec![vec!["rmda://10.0.0.1:20049".to_string()]],
        };
        assert!(
            CompoundDispatcher::encode_device_addr(&bad).is_err(),
            "a misspelt transport must fail the encode, not go out as tcp"
        );
    }

    /// An endpoint that cannot become a universal address must FAIL the
    /// encode, not be written through as itself.
    ///
    /// The old fallback (`unwrap_or_else(|_| ep.clone())`) put
    /// `host:port` on the wire where a uaddr belongs. That is not a
    /// malformed reply the client rejects — it is a well-formed
    /// netaddr4 carrying a string that is not an address, so the client
    /// takes the device, caches it, and the fault surfaces later as I/O
    /// that goes nowhere, attributed to the wrong thing.
    ///
    /// The second half is the control: the SAME shape with a resolvable
    /// literal still encodes, so this test fails for the reason it
    /// names rather than because the encoder stopped working.
    #[test]
    fn a_device_address_that_will_not_encode_is_an_error_not_a_string() {
        let bad = crate::pnfs::mds::operations::DeviceAddr4 {
            // .invalid is reserved by RFC 2606 and never resolves.
            ds_list: vec![vec!["nonexistent.invalid:2049".to_string()]],
        };
        let err = CompoundDispatcher::encode_device_addr(&bad)
            .expect_err("an unresolvable DS endpoint must not encode");
        assert!(
            err.contains("nonexistent.invalid"),
            "the error must name the endpoint that caused it: {err}"
        );

        let good = crate::pnfs::mds::operations::DeviceAddr4 {
            ds_list: vec![vec!["10.0.0.2:2049".to_string()]],
        };
        assert!(
            CompoundDispatcher::encode_device_addr(&good).is_ok(),
            "control: a resolvable literal must still encode"
        );
    }

    /// A PnfsOperations that answers only the two questions the I/O
    /// guards ask, from a fixed set of pinned keys.
    ///
    /// It overrides `fallback_io_disposition` DIRECTLY rather than
    /// inheriting the trait default. The default derives its answer from
    /// `is_pnfs_managed` and can only ever return Serve or Delay — so a
    /// fake that overrode `is_pnfs_managed` alone would leave the
    /// `FailFast` arm of the READ/WRITE guard structurally unreachable,
    /// and any test claiming to cover it would be testing nothing.
    struct FakePnfs {
        pinned: std::collections::HashSet<String>,
        disposition: crate::pnfs::FallbackIoDisposition,
        /// Pinned files belong to a block-class (scsi) volume, and the
        /// extent backend answers headroom queries. Both are what the
        /// block lane's ENOSPC and EOF refinements branch on, so a
        /// file-layout-only fake would leave them unreachable.
        scsi: bool,
        backend: Option<Arc<dyn crate::state_backend::StateBackend>>,
        /// Grant rule 6 fixture: file_key → clients holding a
        /// write-capable layout. Shared so a test can flip it mid-run.
        write_holders: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>>>,
    }

    impl FakePnfs {
        fn new(
            pinned: &[&str],
            disposition: crate::pnfs::FallbackIoDisposition,
        ) -> Arc<dyn crate::pnfs::PnfsOperations> {
            Arc::new(Self {
                pinned: pinned.iter().map(|s| s.to_string()).collect(),
                disposition,
                scsi: false,
                backend: None,
                write_holders: Arc::new(std::sync::Mutex::new(Default::default())),
            })
        }

        /// Same as `new`, returning the concrete type so a test can
        /// reach `write_holders`.
        fn new_concrete(
            pinned: &[&str],
            disposition: crate::pnfs::FallbackIoDisposition,
        ) -> Arc<Self> {
            Arc::new(Self {
                pinned: pinned.iter().map(|s| s.to_string()).collect(),
                disposition,
                scsi: false,
                backend: None,
                write_holders: Arc::new(std::sync::Mutex::new(Default::default())),
            })
        }

        fn new_block(
            pinned: &[&str],
            backend: Arc<dyn crate::state_backend::StateBackend>,
        ) -> Arc<dyn crate::pnfs::PnfsOperations> {
            Arc::new(Self {
                pinned: pinned.iter().map(|s| s.to_string()).collect(),
                // The real block belt has exactly one answer for a
                // scsi-class file (the MDS holds no bytes for one).
                disposition: crate::pnfs::FallbackIoDisposition::FailFast,
                scsi: true,
                backend: Some(backend),
                write_holders: Arc::new(std::sync::Mutex::new(Default::default())),
            })
        }
    }

    #[tonic::async_trait]
    impl crate::pnfs::PnfsOperations for FakePnfs {
        fn layoutget(
            &self,
            _args: crate::pnfs::mds::operations::LayoutGetArgs,
        ) -> Result<
            crate::pnfs::mds::operations::LayoutGetResult,
            crate::pnfs::mds::operations::LayoutGetError,
        > {
            Err(crate::pnfs::mds::operations::LayoutGetError::LayoutUnavailable)
        }

        fn getdeviceinfo(
            &self,
            _args: crate::pnfs::mds::operations::GetDeviceInfoArgs,
        ) -> Result<
            crate::pnfs::mds::operations::GetDeviceInfoResult,
            crate::pnfs::mds::operations::GetDeviceInfoError,
        > {
            Err(crate::pnfs::mds::operations::GetDeviceInfoError::NoEnt)
        }

        fn layoutreturn(
            &self,
            _args: crate::pnfs::mds::operations::LayoutReturnArgs,
        ) -> Result<Option<[u8; 16]>, crate::pnfs::mds::operations::LayoutReturnError> {
            Ok(None)
        }

        fn is_pnfs_managed(&self, file_key: &str) -> bool {
            self.pinned.contains(file_key)
        }

        fn write_layout_holders(&self, file_key: &str) -> Vec<u64> {
            self.write_holders
                .lock()
                .unwrap()
                .get(file_key)
                .cloned()
                .unwrap_or_default()
        }

        fn fallback_io_disposition(
            &self,
            file_key: &str,
        ) -> crate::pnfs::FallbackIoDisposition {
            if self.pinned.contains(file_key) {
                self.disposition
            } else {
                crate::pnfs::FallbackIoDisposition::Serve
            }
        }

        fn layout_class_for(&self, file_key: &str) -> crate::pnfs::mds::layout::LayoutClass {
            if self.scsi && self.pinned.contains(file_key) {
                crate::pnfs::mds::layout::LayoutClass::Scsi
            } else {
                crate::pnfs::mds::layout::LayoutClass::File
            }
        }

        fn extent_backend(&self) -> Option<Arc<dyn crate::state_backend::StateBackend>> {
            self.backend.clone()
        }
    }

    fn create_test_dispatcher_pnfs(
        pinned: &[&str],
        disposition: crate::pnfs::FallbackIoDisposition,
    ) -> (CompoundDispatcher, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        // Canonicalized deliberately. FileHandleManager::new canonicalizes
        // the export path, while resolve_handle returns a path that is
        // explicitly NOT canonicalized (it must not follow symlinks), and
        // both pNFS key helpers strip one from the other. On macOS the temp
        // dir is /var/... with /private/var/... as its real path, so an
        // uncanonicalized export makes every strip_prefix miss and every
        // guard below silently degrade to "not striped" — the tests would
        // pass while asserting nothing. Production export paths have no
        // symlink component, so canonicalizing here reproduces production
        // rather than papering over it. (That the guards depend on this at
        // all is a real fragility; noted, not fixed here.)
        let export_path = temp_dir.path().canonicalize().unwrap();
        let fh_mgr = Arc::new(FileHandleManager::new(export_path));
        let state_mgr = Arc::new(StateManager::new_in_memory(""));
        let lock_mgr = Arc::new(LockManager::new());
        let dispatcher = CompoundDispatcher::new_with_pnfs(
            fh_mgr,
            state_mgr,
            lock_mgr,
            Some(FakePnfs::new(pinned, disposition)),
        );
        (dispatcher, temp_dir)
    }

    /// T0 — the harness meta-assertion every guard test below depends on.
    ///
    /// If `create_test_dispatcher_pnfs` ever loses its pNFS handler, every
    /// guard short-circuits to "no pnfs_handler ⇒ allow" before resolving
    /// anything, and each of those tests goes green while asserting
    /// nothing. Without this test that failure is invisible.
    #[test]
    fn the_pnfs_test_dispatcher_actually_has_a_pnfs_handler() {
        let (d, _t) = create_test_dispatcher_pnfs(
            &["f"],
            crate::pnfs::FallbackIoDisposition::Delay,
        );
        assert!(
            d.pnfs_handler.is_some(),
            "the pNFS test dispatcher must carry a handler or every guard test below is vacuous"
        );
        let (plain, _t2) = create_test_dispatcher();
        assert!(plain.pnfs_handler.is_none());
    }

    /// Set `current_fh` to a real file in the export and return an Open
    /// stateid bound to it.
    /// A3's doctor must cover every result whose op queues marks. The
    /// old match listed only the content arms while CREATE queues
    /// `capture::note_path` and REMOVE/RENAME queue identity tombstones
    /// — its own comment claimed the queue "only fills from the arms
    /// below", so on a failed durable drain those three OKs escaped
    /// un-doctored: a never-flushed file, or a lost tombstone that
    /// resurrects a deleted generation on import.
    #[test]
    fn tier_unacked_doctors_the_namespace_results_too() {
        use crate::nfs::v4::compound::OperationResult as R;
        let namespace: Vec<R> = vec![
            R::Create(Nfs4Status::Ok, None, vec![7]),
            R::Remove(Nfs4Status::Ok, None),
            R::Rename(Nfs4Status::Ok, None, None),
            R::Link(Nfs4Status::Ok, None),
        ];
        for r in namespace {
            let name = format!("{:?}", r);
            let doctored = CompoundDispatcher::tier_unacked(r);
            assert_eq!(
                doctored.status(),
                Nfs4Status::Io,
                "{name}: a failed durable drain must refuse the ack — an escaped OK \
                 is a file no manifest will ever name, or a tombstone that never lands"
            );
        }
        // The pass-through arm still passes through what queues nothing.
        let untouched = CompoundDispatcher::tier_unacked(R::GetAttr(Nfs4Status::Ok, None));
        assert_eq!(untouched.status(), Nfs4Status::Ok);
    }

    /// L2 step 2 (A3): a mutating op's reply must not exist before the
    /// file's durable dirty bit does. Drive a WRITE through the real
    /// dispatch path and assert the bit reached the backend — then that
    /// a cleared ROW with an intact durable memo does NOT re-mark (one
    /// sqlite write per file per cycle).
    ///
    /// Parallel lib tests share capture's process-global queue: another
    /// test's dispatch can drain OUR mark into ITS backend between the
    /// note and our drain (production has ONE backend). The bounded
    /// repair loop below re-notes and re-drains into OUR backend; the
    /// pre-ack PROPERTY is asserted via the durable memo, which any
    /// successful drain sets regardless of destination.
    #[tokio::test]
    async fn write_ack_requires_durable_dirty_bit() {
        // Queues and/or drains the PROCESS-GLOBAL capture queue.
        // Held for the whole body: the theft window is queue-to-drain,
        // not the drain alone. See `capture::test_exclusive`.
        let _excl = crate::tier::capture::test_exclusive();
        use std::os::unix::fs::MetadataExt;
        crate::tier::capture::force_enable();
        let (d, temp) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(2);
        let sid = pin_current_fh(&d, &mut ctx, &temp, "durable.bin", &vec![0u8; 4096]);
        let path = temp.path().canonicalize().unwrap().join("durable.bin");
        let md = std::fs::metadata(&path).unwrap();
        let (dev, ino) = (md.dev(), md.ino());
        let be = d.state_mgr.backend();

        let res = d
            .dispatch_operation(
                crate::nfs::v4::compound::Operation::Write {
                    stateid: sid,
                    offset: 0,
                    stable: 2, // FILE_SYNC4 — the ack A3 is about
                    data: Bytes::from(vec![9u8; 512]),
                },
                &mut ctx,
            )
            .await;
        assert_eq!(res.status(), Nfs4Status::Ok);
        assert!(
            crate::tier::capture::is_durable(dev, ino),
            "the reply exists but the durable memo is unset — the pre-ack drain \
             did not run"
        );
        // Land the row in OUR backend (theft repair; see doc comment).
        let mut landed = false;
        for _ in 0..50 {
            if be.tier_list_dirty().await.unwrap().iter().any(|r| r.dev == dev && r.ino == ino) {
                landed = true;
                break;
            }
            crate::tier::capture::clear_durable(dev, ino);
            crate::tier::capture::note(
                dev,
                ino,
                crate::tier::capture::Mutation::Write { offset: 0, len: 1 },
            );
            let _ = crate::tier::durable::drain_pending(&be).await;
        }
        assert!(landed, "the dirty row never reached the backend");

        // Mark-once: clear the ROW but keep the memo; a second WRITE
        // must not re-create it.
        be.tier_clear_dirty(dev, ino).await.unwrap();
        let sid2 = d.state_mgr.stateids.allocate(
            crate::nfs::v4::state::StateType::Open,
            1,
            ctx.current_fh.as_ref().map(|fh| fh.data.clone()),
        );
        let res = d
            .dispatch_operation(
                crate::nfs::v4::compound::Operation::Write {
                    stateid: sid2,
                    offset: 4096,
                    stable: 2,
                    data: Bytes::from(vec![8u8; 512]),
                },
                &mut ctx,
            )
            .await;
        assert_eq!(res.status(), Nfs4Status::Ok);
        let _ = crate::tier::durable::drain_pending(&be).await;
        assert!(
            !be.tier_list_dirty().await.unwrap().iter().any(|r| r.dev == dev && r.ino == ino),
            "durable memo intact ⇒ the second WRITE must not re-mark (one write \
             per file per cycle)"
        );
    }

    fn pin_current_fh(
        d: &CompoundDispatcher,
        ctx: &mut CompoundContext,
        temp: &TempDir,
        name: &str,
        contents: &[u8],
    ) -> StateId {
        let path = temp.path().canonicalize().unwrap().join(name);
        std::fs::write(&path, contents).unwrap();
        let fh = d.file_handler.fh_manager().path_to_filehandle(&path).unwrap();
        ctx.current_fh = Some(fh.clone());
        d.state_mgr.stateids.allocate(
            crate::nfs::v4::state::StateType::Open,
            1,
            Some(fh.data.clone()),
        )
    }

    /// A filehandle that fails resolution but still names the object
    /// by ino — the shape a v4 kernel handle takes when the kernel can
    /// no longer reconnect the inode (ESTALE), which is precisely when
    /// the io handler falls back to its cached fd. Byte 0 marks it v4,
    /// bytes 9..17 carry the ino; the fixture runs without kernel-handle
    /// mode, so resolution refuses it on every platform.
    fn unresolvable_handle_for(path: &std::path::Path) -> Nfs4FileHandle {
        use std::os::unix::fs::MetadataExt;
        let ino = std::fs::metadata(path).unwrap().ino();
        let mut data = vec![crate::nfs::v4::fh_kernel::FH_V4_VERSION];
        data.extend_from_slice(&0u64.to_be_bytes()); // instance id
        data.extend_from_slice(&ino.to_be_bytes()); // bytes 9..17
        data.resize(crate::nfs::v4::fh_kernel::FH_V4_MIN, 0);
        Nfs4FileHandle { data }
    }

    /// A dispatcher whose pinned files are block-class, with a real
    /// sqlite extent backend behind them.
    fn create_test_dispatcher_block(
        pinned: &[&str],
        backend: Arc<dyn crate::state_backend::StateBackend>,
    ) -> (CompoundDispatcher, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let export_path = temp_dir.path().canonicalize().unwrap();
        let fh_mgr = Arc::new(FileHandleManager::new(export_path));
        let state_mgr = Arc::new(StateManager::new_in_memory(""));
        let lock_mgr = Arc::new(LockManager::new());
        let dispatcher = CompoundDispatcher::new_with_pnfs(
            fh_mgr,
            state_mgr,
            lock_mgr,
            Some(FakePnfs::new_block(pinned, backend)),
        );
        (dispatcher, temp_dir)
    }

    /// A block-class stub at `<volume>/<file>` — the real file-key shape,
    /// whose FIRST COMPONENT is the volume the arena is keyed by. A flat
    /// name would leave that split unexercised.
    fn pin_block_stub(
        d: &CompoundDispatcher,
        ctx: &mut CompoundContext,
        temp: &TempDir,
        volume: &str,
        file: &str,
        size: usize,
    ) -> StateId {
        let dir = temp.path().canonicalize().unwrap().join(volume);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file);
        std::fs::write(&path, vec![0u8; size]).unwrap();
        let fh = d.file_handler.fh_manager().path_to_filehandle(&path).unwrap();
        ctx.current_fh = Some(fh.clone());
        d.state_mgr.stateids.allocate(
            crate::nfs::v4::state::StateType::Open,
            1,
            Some(fh.data.clone()),
        )
    }

    async fn block_backend_with_arena(
        volume: &str,
        ceiling: u64,
        granted: u64,
    ) -> Arc<dyn crate::state_backend::StateBackend> {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        backend.extent_register_volume(volume, ceiling).await.unwrap().unwrap();
        if granted > 0 {
            backend
                .extent_grant(volume, 42, 7, 0, granted, true)
                .await
                .unwrap()
                .unwrap();
        }
        backend
    }

    /// §12's capacity residual, closed at the wire: a WRITE that fell
    /// back to the MDS because the arena is FULL must report ENOSPC, not
    /// EIO. The client is here only because LAYOUTGET answered
    /// LAYOUTUNAVAIL over `NoSpace`; EIO on a full volume reads as data
    /// loss, and no application retries it usefully.
    #[tokio::test]
    async fn a_full_block_arena_answers_write_with_nospc_not_io() {
        let backend = block_backend_with_arena("pvc-full", 16384, 16384).await;
        let (d, temp) = create_test_dispatcher_block(&["pvc-full/data.bin"], backend);
        let mut ctx = CompoundContext::new(2);
        let sid = pin_block_stub(&d, &mut ctx, &temp, "pvc-full", "data.bin", 4096);

        let write = d
            .dispatch_operation(
                Operation::Write {
                    stateid: sid,
                    offset: 0,
                    stable: 2,
                    data: bytes::Bytes::from_static(b"zzzz"),
                },
                &mut ctx,
            )
            .await;
        assert_eq!(write.status(), Nfs4Status::NoSpc);
    }

    /// The A-arm's control, and the one that keeps the refinement
    /// narrow: with headroom left, a fallback WRITE is a layout problem,
    /// not a capacity one, and EIO remains the honest answer.
    #[tokio::test]
    async fn a_block_arena_with_headroom_still_answers_write_with_io() {
        let backend = block_backend_with_arena("pvc-room", 1 << 20, 8192).await;
        let (d, temp) = create_test_dispatcher_block(&["pvc-room/data.bin"], backend);
        let mut ctx = CompoundContext::new(2);
        let sid = pin_block_stub(&d, &mut ctx, &temp, "pvc-room", "data.bin", 4096);

        let write = d
            .dispatch_operation(
                Operation::Write {
                    stateid: sid,
                    offset: 0,
                    stable: 2,
                    data: bytes::Bytes::from_static(b"zzzz"),
                },
                &mut ctx,
            )
            .await;
        assert_eq!(write.status(), Nfs4Status::Io);
    }

    /// A dispatcher over the REAL scsi layout machinery — the pNFS
    /// operation handler, its layout manager and a sqlite extent
    /// allocator — with a Linux-shaped client on a session (its
    /// co_ownerid must derive an NVMe host identity, or LAYOUTGET
    /// refuses before granting anything) and a block stub at
    /// `<volume>/f.bin`.
    struct ScsiRig {
        d: CompoundDispatcher,
        _temp: TempDir,
        lm: Arc<crate::pnfs::mds::layout::LayoutManager>,
        backend: Arc<dyn crate::state_backend::StateBackend>,
        volume: String,
        file_key: String,
        ino: u64,
        client_id: u64,
        session: crate::nfs::v4::protocol::SessionId,
        fh: Nfs4FileHandle,
        open: StateId,
    }

    const MIB: u64 = 1 << 20;

    impl ScsiRig {
        async fn new(volume: &str) -> Self {
            use crate::nfs::v4::state::client::ExchangeIdOutcome;
            use crate::pnfs::mds::layout::{LayoutClass, LayoutManager, VolumeGeometry};
            use std::os::unix::fs::MetadataExt;
            let backend: Arc<dyn crate::state_backend::StateBackend> =
                Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
            let registry = Arc::new(crate::pnfs::mds::device::DeviceRegistry::new());
            let lm = Arc::new(LayoutManager::new(
                Arc::clone(&registry),
                crate::pnfs::config::LayoutPolicy::RoundRobin,
                8 * 1024 * 1024,
                Arc::clone(&backend),
            ));
            lm.set_volume_geometry(
                volume,
                VolumeGeometry { stripe_size: 0, stripe_width: 0, layout_class: LayoutClass::Scsi },
            )
            .await;
            lm.register_extent_arena(volume, 1 << 30).await.unwrap();
            let temp = TempDir::new().unwrap();
            let export = temp.path().canonicalize().unwrap();
            let handler = crate::pnfs::mds::operations::PnfsOperationHandler::new(
                Arc::clone(&lm),
                registry,
                export.to_string_lossy().into_owned(),
            );
            let d = CompoundDispatcher::new_with_pnfs(
                Arc::new(FileHandleManager::new(export.clone())),
                Arc::new(StateManager::new_in_memory("")),
                Arc::new(LockManager::new()),
                Some(Arc::new(handler) as Arc<dyn crate::pnfs::PnfsOperations>),
            );
            d.state_mgr.leases.end_grace();
            // Client ids are random u64s, and the extent allocator once
            // refused every one above i64::MAX, so half of all clients got
            // LAYOUTTRYLATER for ever (`extent_alloc::client_key`). Take
            // such an id, so every test on this rig holds the fix to it.
            let client_id = (0..)
                .map(|n| {
                    match d.state_mgr.clients.exchange_id(
                        format!("Linux NFSv4.1 worker-{n}").into_bytes(),
                        1,
                        0,
                        Vec::new(),
                    ) {
                        ExchangeIdOutcome::NewUnconfirmed { client_id, .. } => client_id,
                        other => panic!("{other:?}"),
                    }
                })
                .find(|&id| id > i64::MAX as u64)
                .unwrap();
            let session = d
                .state_mgr
                .sessions
                .create_session(client_id, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1)
                .session_id;
            let mut ctx = CompoundContext::new(1);
            let open = pin_block_stub(&d, &mut ctx, &temp, volume, "f.bin", 4096);
            let fh = ctx.current_fh.clone().unwrap();
            let ino = std::fs::metadata(export.join(volume).join("f.bin")).unwrap().ino();
            Self {
                d,
                _temp: temp,
                lm,
                backend,
                volume: volume.to_string(),
                file_key: format!("{volume}/f.bin"),
                ino,
                client_id,
                session,
                fh,
                open,
            }
        }

        /// A fresh COMPOUND's context: the rig's session, CFH = the stub.
        fn ctx(&self) -> CompoundContext {
            let mut ctx = CompoundContext::new(1);
            ctx.session_id = Some(self.session);
            ctx.current_fh = Some(self.fh.clone());
            ctx
        }

        async fn layoutget(
            &self,
            iomode: u32,
            offset: u64,
            length: u64,
            presented: StateId,
        ) -> OperationResult {
            let op = Operation::LayoutGet {
                signal_layout_avail: false,
                layout_type: 5,
                iomode,
                offset,
                length,
                minlength: 4096,
                stateid: presented,
                maxcount: 65536,
            };
            let mut ctx = self.ctx();
            self.d.dispatch_operation(op, &mut ctx).await
        }

        async fn layoutreturn(&self, offset: u64, length: u64, presented: StateId) -> OperationResult {
            let op = Operation::LayoutReturn {
                reclaim: false,
                layout_type: 5,
                iomode: 3,
                return_body: crate::nfs::v4::compound::LayoutReturn4Body::File {
                    offset,
                    length,
                    stateid: presented,
                    body: bytes::Bytes::new(),
                },
            };
            let mut ctx = self.ctx();
            self.d.dispatch_operation(op, &mut ctx).await
        }

        /// Set the stub's size, which is what LAYOUTCOMMIT advances.
        fn set_size(&self, size: u64) {
            let path = self._temp.path().canonicalize().unwrap().join(&self.file_key);
            std::fs::OpenOptions::new().write(true).open(path).unwrap().set_len(size).unwrap();
        }

        /// The live unfenced holders of grant rows over a range.
        async fn holders(&self, offset: u64, length: u64) -> Vec<u64> {
            self.backend
                .extent_reclaim_snapshot(&self.volume, self.ino, offset, length)
                .await
                .unwrap()
                .unwrap()
        }
    }

    /// The layout stateid a LAYOUTGET4resok carries (right after
    /// `logr_return_on_close`).
    fn granted_stateid(r: &OperationResult) -> StateId {
        let OperationResult::LayoutGet(Nfs4Status::Ok, Some(body)) = r else {
            panic!("expected a granted LAYOUTGET, got {r:?}");
        };
        let mut dec = crate::nfs::xdr::XdrDecoder::new(body.clone());
        dec.decode_bool().unwrap();
        as_stateid(&dec.decode_fixed_opaque(16).unwrap())
    }

    fn as_stateid(sid: &[u8]) -> StateId {
        StateId {
            seqid: u32::from_be_bytes(sid[0..4].try_into().unwrap()),
            other: sid[4..16].try_into().unwrap(),
        }
    }

    /// Pending for a good while = parked on something (here: the
    /// per-file serialization). The in-memory allocator answers in
    /// microseconds, so 200 ms is not a race.
    async fn stays_pending<F: std::future::Future + Unpin>(f: &mut F) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(200), f).await.is_err()
    }

    /// The bug, through the real handler: a block client's LAYOUTGET for
    /// a second range, presenting the layout it holds, must come back
    /// with the same `other` and the seqid bumped (RFC 8881 §12.5.3).
    /// It used to come back with a freshly minted stateid, which Linux's
    /// `pnfs_layout_process` treats as "an entirely new state ID" on a
    /// valid layout — every segment marked for return, the reply
    /// dropped, the I/O sent to the MDS (NFS4ERR_IO for this class).
    /// Then the partial and full returns of that one layout.
    #[tokio::test]
    async fn a_second_range_layoutget_extends_the_held_scsi_layout() {
        let rig = ScsiRig::new("pvc-stid").await;
        let s1 = granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
        let s2 = granted_stateid(&rig.layoutget(2, MIB, MIB, s1).await);
        assert_eq!(s2.other, s1.other, "the held layout's `other`, not a new stateid");
        assert_eq!(s2.seqid, s1.seqid + 1, "seqid bumped");
        // A READ layout on top of the RW one rides the same stateid.
        let s3 = granted_stateid(&rig.layoutget(1, 0, MIB, s2).await);
        assert_eq!(s3.other, s1.other);
        assert_eq!(s3.seqid, s2.seqid + 1);
        assert_eq!(rig.lm.layout_count(), 1, "one recall handle per client and file");
        assert_eq!(rig.holders(0, 2 * MIB).await, vec![rig.client_id]);

        // A return of part of the byte range keeps the layout: rows
        // remain, so the reply is lrs_present with the bumped stateid
        // (RFC 8881 §18.44.3), never "you hold nothing".
        let partial = rig.layoutreturn(0, MIB, s3).await;
        let OperationResult::LayoutReturn(Nfs4Status::Ok, Some(kept)) = &partial else {
            panic!("a partial return must keep the layout, got {partial:?}");
        };
        let kept = *kept;
        assert_eq!(kept.other, s1.other);
        assert_eq!(kept.seqid, s3.seqid + 1);
        assert_eq!(rig.lm.layout_count(), 1);
        assert!(rig.holders(0, MIB).await.is_empty(), "the returned range is dropped");
        assert_eq!(rig.holders(MIB, MIB).await, vec![rig.client_id], "the rest is still held");

        // lrs_present on the wire: status, TRUE, the stateid4.
        let mut e = crate::nfs::xdr::XdrEncoder::new();
        crate::nfs::v4::compound::CompoundResponse::encode_result(&mut e, partial);
        let mut dec = crate::nfs::xdr::XdrDecoder::new(e.finish());
        assert_eq!(dec.decode_u32().unwrap(), 51, "OP_LAYOUTRETURN");
        assert_eq!(dec.decode_u32().unwrap(), 0, "NFS4_OK");
        assert!(dec.decode_bool().unwrap(), "lrs_present");
        assert_eq!(dec.decode_u32().unwrap(), kept.seqid, "seqid");
        assert_eq!(dec.decode_fixed_opaque(12).unwrap()[..], kept.other[..]);

        // Linux's return (always [0, NFS4_MAX_UINT64)): nothing left,
        // so the layout goes and the reply says so.
        let full = rig.layoutreturn(0, u64::MAX, kept).await;
        assert!(matches!(full, OperationResult::LayoutReturn(Nfs4Status::Ok, None)), "{full:?}");
        assert_eq!(rig.lm.layout_count(), 0);
        assert!(rig.holders(0, 2 * MIB).await.is_empty());
    }

    /// A granted scsi READ layout off the wire: the layout4's (offset,
    /// length), then each extent's (file offset, length, state).
    fn granted_scsi_read(r: &OperationResult) -> ((u64, u64), Vec<(u64, u64, u32)>) {
        let OperationResult::LayoutGet(Nfs4Status::Ok, Some(body)) = r else {
            panic!("expected a granted LAYOUTGET, got {r:?}");
        };
        let mut dec = crate::nfs::xdr::XdrDecoder::new(body.clone());
        dec.decode_bool().unwrap(); // logr_return_on_close
        dec.decode_fixed_opaque(16).unwrap(); // logr_stateid
        assert_eq!(dec.decode_u32().unwrap(), 1, "one layout4");
        let range = (dec.decode_u64().unwrap(), dec.decode_u64().unwrap());
        assert_eq!(dec.decode_u32().unwrap(), 1, "LAYOUTIOMODE4_READ");
        assert_eq!(dec.decode_u32().unwrap(), 5, "LAYOUT4_SCSI");
        let mut body = crate::nfs::xdr::XdrDecoder::new(dec.decode_opaque().unwrap());
        let extents = (0..body.decode_u32().unwrap())
            .map(|_| {
                body.decode_fixed_opaque(16).unwrap(); // se_vol_id
                let file_offset = body.decode_u64().unwrap();
                let length = body.decode_u64().unwrap();
                body.decode_u64().unwrap(); // se_storage_offset
                (file_offset, length, body.decode_u32().unwrap())
            })
            .collect();
        (range, extents)
    }

    /// Linux asks for exactly the I/O's range on an O_DIRECT read
    /// (`nfs_dreq_bytes_left`). A READ layout of only that range cost
    /// every next read its own LAYOUTGET, one at a time: on the box rig,
    /// one pass over a 1 GiB file took 1,024 of them at 1 MiB per read
    /// and 8,192 at 128 KiB. The grant now covers the read window from
    /// the asked offset, clamped to EOF, and never less than was asked.
    #[tokio::test]
    async fn a_scsi_read_layout_covers_the_read_window_up_to_eof() {
        const READ_DATA: u32 = 1;
        const NONE_DATA: u32 = 3;
        let rig = ScsiRig::new("pvc-window").await;
        // 8 MiB written and committed, behind a stub of that size.
        let rw = granted_stateid(&rig.layoutget(2, 0, 8 * MIB, rig.open).await);
        rig.backend
            .extent_commit(&rig.volume, rig.ino, rig.client_id, 0, 8 * MIB)
            .await
            .unwrap()
            .unwrap();
        rig.set_size(8 * MIB);

        // An O_DIRECT reader's first 1 MiB: the layout runs to EOF.
        let r = rig.layoutget(1, 0, MIB, rw).await;
        let (range, extents) = granted_scsi_read(&r);
        assert_eq!(range, (0, 8 * MIB), "to EOF, not to the end of the read");
        assert!(extents.iter().all(|e| e.2 == READ_DATA), "{extents:?}");
        assert_eq!(extents.iter().map(|e| e.1).sum::<u64>(), 8 * MIB, "{extents:?}");

        // From the middle: from the read to EOF.
        let r = rig.layoutget(1, 5 * MIB, MIB, granted_stateid(&r)).await;
        assert_eq!(granted_scsi_read(&r).0, (5 * MIB, 3 * MIB));

        // At EOF there is no window left: what was asked, as before.
        let r = rig.layoutget(1, 8 * MIB, MIB, granted_stateid(&r)).await;
        assert_eq!(granted_scsi_read(&r), ((8 * MIB, MIB), vec![(8 * MIB, MIB, NONE_DATA)]));

        // A file longer than the window: the window, 1 GiB, with the
        // unwritten rest as NONE_DATA.
        rig.set_size(3 << 30);
        let r = rig.layoutget(1, 0, MIB, granted_stateid(&r)).await;
        let (range, extents) = granted_scsi_read(&r);
        assert_eq!(range, (0, 1 << 30));
        assert_eq!(extents.last(), Some(&(8 * MIB, (1 << 30) - 8 * MIB, NONE_DATA)), "{extents:?}");
        assert_eq!(
            extents.iter().filter(|e| e.2 == READ_DATA).map(|e| e.1).sum::<u64>(),
            8 * MIB,
            "{extents:?}"
        );

        // A WRITE grant is still what it allocates for the asked range.
        let room = rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap();
        granted_stateid(&rig.layoutget(2, 8 * MIB, MIB, granted_stateid(&r)).await);
        assert_eq!(
            rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap(),
            room - MIB,
            "no read window on writes"
        );
    }

    /// A reclaim's recall revokes the handle server-side; a client that
    /// still presents it gets BAD_STATEID — before the allocator runs,
    /// so nothing is allocated or granted for a layout that no longer
    /// exists (rows a later reclaim would read as a live holder, and
    /// fence a responsive client over). Linux then starts over from its
    /// open stateid, which mints.
    #[tokio::test]
    async fn a_layoutget_presenting_a_revoked_scsi_layout_is_bad_stateid_and_allocates_nothing() {
        let rig = ScsiRig::new("pvc-revoked").await;
        let s1 = granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
        // A reclaim's step 1, on a recall that failed or was not
        // followed by a return in time (`recall_scsi_holders`).
        let recalls = rig.lm.recall_layouts_for_file(&rig.file_key);
        assert_eq!(recalls.len(), 1);
        assert!(rig.lm.revoke_layout(&recalls[0].1));

        let room = rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap();
        let r = rig.layoutget(2, MIB, MIB, s1).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::BadStateId, None)), "{r:?}");
        assert_eq!(
            rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap(),
            room,
            "nothing allocated for a refused stateid"
        );
        assert!(rig.holders(MIB, MIB).await.is_empty(), "nothing granted either");
        assert_eq!(rig.lm.layout_count(), 0, "and no handle minted behind the client");

        let fresh = granted_stateid(&rig.layoutget(2, MIB, MIB, rig.open).await);
        assert_ne!(fresh.other, s1.other, "the open stateid starts a new layout");
    }

    /// While the file's extents are being reclaimed, a LAYOUTGET on it is
    /// NFS4ERR_RECALLCONFLICT — before anything is allocated or granted,
    /// since the reclaim fences whoever holds rows when its recalls are
    /// done — and is granted again once the reclaim is over.
    #[tokio::test]
    async fn a_layoutget_during_a_reclaim_of_the_file_is_recallconflict() {
        let rig = ScsiRig::new("pvc-reclaiming").await;
        let reclaim = rig
            .lm
            .begin_scsi_reclaim(
                &rig.volume,
                rig.ino,
                tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            )
            .await;
        let room = rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap();
        let r = rig.layoutget(2, 0, MIB, rig.open).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::RecallConflict, None)), "{r:?}");
        let mut e = crate::nfs::xdr::XdrEncoder::new();
        crate::nfs::v4::compound::CompoundResponse::encode_result(&mut e, r);
        let mut dec = crate::nfs::xdr::XdrDecoder::new(e.finish());
        assert_eq!(dec.decode_u32().unwrap(), 50, "OP_LAYOUTGET");
        assert_eq!(dec.decode_u32().unwrap(), 10061, "NFS4ERR_RECALLCONFLICT");
        assert_eq!(
            rig.backend.extent_volume_headroom(&rig.volume).await.unwrap().unwrap(),
            room,
            "nothing allocated"
        );
        assert!(rig.holders(0, MIB).await.is_empty(), "nothing granted");
        assert_eq!(rig.lm.layout_count(), 0, "no handle minted");

        drop(reclaim);
        granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
    }

    /// A LAYOUTRETURN after the file was removed still drops the client's
    /// rows. That is the moment REMOVE's reclaim recalls the layout and
    /// waits for this return; finding the file by its path, which is
    /// gone, left the rows behind and made the client a holder, fenced
    /// for returning on time. The handle's filehandle carries the inode.
    #[tokio::test]
    async fn a_layoutreturn_after_the_file_is_removed_drops_its_rows() {
        let rig = ScsiRig::new("pvc-removed").await;
        assert_eq!(
            FileHandleManager::object_ino(&rig.fh),
            Some(rig.ino),
            "the rig's handles carry the inode"
        );
        let s = granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
        assert_eq!(rig.holders(0, MIB).await, vec![rig.client_id]);
        std::fs::remove_file(rig._temp.path().join(&rig.file_key)).unwrap();

        let r = rig.layoutreturn(0, u64::MAX, s).await;
        assert!(matches!(r, OperationResult::LayoutReturn(Nfs4Status::Ok, None)), "{r:?}");
        assert!(rig.holders(0, MIB).await.is_empty(), "the rows go with the return");
        assert_eq!(rig.lm.layout_count(), 0);
    }

    /// A second-range LAYOUTGET and a full LAYOUTRETURN of the same
    /// layout, arriving together: they must land in SOME serial order.
    /// GET first: the return drops both ranges and the layout. Return
    /// first: the GET's stateid is gone (not revoked), so it mints. What
    /// they must not do is interleave — rows for a range with no handle
    /// a recall can find, or a handle answering lrs_present over rows
    /// the return already dropped. The test holds the per-file
    /// serialization (a grant in flight), queues both behind it in a
    /// chosen order, and releases (tokio's mutex is FIFO).
    #[tokio::test]
    async fn a_second_range_layoutget_queued_before_a_full_return_lands_first() {
        let rig = ScsiRig::new("pvc-race-get").await;
        let s = granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
        let held = rig.lm.serialize_scsi_layout(rig.client_id, rig.ino).await;

        let get = rig.layoutget(2, MIB, MIB, s);
        tokio::pin!(get);
        assert!(stays_pending(&mut get).await, "the LAYOUTGET waits for the grant in flight");
        let ret = rig.layoutreturn(0, u64::MAX, s);
        tokio::pin!(ret);
        assert!(stays_pending(&mut ret).await, "the LAYOUTRETURN waits too");
        assert_eq!(rig.lm.layout_count(), 1, "nothing moved while they waited");
        assert_eq!(rig.holders(0, MIB).await, vec![rig.client_id]);

        drop(held);
        let (g, r) = tokio::join!(get, ret);
        let g = granted_stateid(&g);
        assert_eq!(g.other, s.other, "GET first: it extended the held layout");
        assert_eq!(g.seqid, s.seqid + 1);
        assert!(matches!(r, OperationResult::LayoutReturn(Nfs4Status::Ok, None)), "{r:?}");
        assert_eq!(rig.lm.layout_count(), 0, "the full return then took the layout");
        assert!(rig.holders(0, 2 * MIB).await.is_empty(), "both ranges' rows went with it");
    }

    #[tokio::test]
    async fn a_full_return_queued_before_a_second_range_layoutget_leaves_it_to_mint() {
        let rig = ScsiRig::new("pvc-race-ret").await;
        let s = granted_stateid(&rig.layoutget(2, 0, MIB, rig.open).await);
        let held = rig.lm.serialize_scsi_layout(rig.client_id, rig.ino).await;

        let ret = rig.layoutreturn(0, u64::MAX, s);
        tokio::pin!(ret);
        assert!(stays_pending(&mut ret).await, "the LAYOUTRETURN waits for the grant in flight");
        let get = rig.layoutget(2, MIB, MIB, s);
        tokio::pin!(get);
        assert!(stays_pending(&mut get).await, "the LAYOUTGET waits too");

        drop(held);
        let (r, g) = tokio::join!(ret, get);
        assert!(matches!(r, OperationResult::LayoutReturn(Nfs4Status::Ok, None)), "{r:?}");
        let g = granted_stateid(&g);
        assert_ne!(g.other, s.other, "return first: the GET's stateid was gone, so it minted");
        assert_eq!(rig.lm.layout_count(), 1);
        assert!(rig.lm.get_layout(&{
            let mut k = [0u8; 16];
            k[0..4].copy_from_slice(&g.seqid.to_be_bytes());
            k[4..16].copy_from_slice(&g.other);
            k
        })
        .is_some());
        assert!(rig.holders(0, MIB).await.is_empty(), "the returned range is gone");
        assert_eq!(rig.holders(MIB, MIB).await, vec![rig.client_id], "the new range is held");
    }

    /// Rig-found (frozen-VM zombie drill): a probing O_DIRECT read past
    /// EOF collected the block belt's blanket EIO. At or past the
    /// server's committed size the correct answer is a short read with
    /// `eof` — and a read INSIDE the file keeps its loud EIO, because
    /// serving zeros there is the house failure mode.
    #[tokio::test]
    async fn a_past_eof_block_read_is_eof_while_an_in_file_read_stays_loud() {
        let backend = block_backend_with_arena("pvc-eof", 1 << 20, 8192).await;
        let (d, temp) = create_test_dispatcher_block(&["pvc-eof/data.bin"], backend);
        let mut ctx = CompoundContext::new(2);
        let sid = pin_block_stub(&d, &mut ctx, &temp, "pvc-eof", "data.bin", 4096);

        let past = d
            .dispatch_operation(
                Operation::Read { stateid: sid.clone(), offset: 4096, count: 4096 },
                &mut ctx,
            )
            .await;
        assert_eq!(past.status(), Nfs4Status::Ok, "past EOF is not an error");
        match past {
            OperationResult::Read(_, Some(r)) => {
                assert!(r.eof, "eof must be set");
                assert!(r.data.is_empty(), "no bytes past EOF, and never zeros");
            }
            other => panic!("expected a Read result, got {other:?}"),
        }

        let inside = d
            .dispatch_operation(
                Operation::Read { stateid: sid, offset: 0, count: 4096 },
                &mut ctx,
            )
            .await;
        assert_eq!(
            inside.status(),
            Nfs4Status::Io,
            "a refused read INSIDE the file must stay loud"
        );
    }

    /// THE EOF REFINEMENT'S OWN BELT — added the day the zombie drill
    /// caught the first version silently truncating a read.
    ///
    /// The stub's length only advances at LAYOUTCOMMIT, so a client
    /// that has written 8 MiB and not yet committed it leaves the
    /// server believing the file is shorter. Answering "EOF" for the
    /// uncovered tail turns a loud, retryable refusal into a SILENT
    /// SHORT READ — the drill's read-back polled twenty times against a
    /// stable, WRONG checksum. When committed extents reach past the
    /// stub, the size is what is stale, and the belt's EIO must stand.
    #[tokio::test]
    async fn committed_extents_past_the_stub_size_are_not_eof() {
        let backend = block_backend_with_arena("pvc-lag", 1 << 20, 0).await;
        let (d, temp) = create_test_dispatcher_block(&["pvc-lag/data.bin"], backend);
        let mut ctx = CompoundContext::new(2);
        // …behind a stub that still says 4 KiB (the pre-LAYOUTCOMMIT
        // window). file_id is the stub's inode, so the arena rows must
        // be keyed by it for this test to mean anything.
        let sid = pin_block_stub(&d, &mut ctx, &temp, "pvc-lag", "data.bin", 4096);
        let ino = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(temp.path().canonicalize().unwrap().join("pvc-lag/data.bin"))
                .unwrap()
                .ino()
        };
        // 8 KiB of COMMITTED extents behind a 4 KiB stub.
        let arena = d.pnfs_handler.as_ref().unwrap().extent_backend().unwrap();
        arena.extent_grant("pvc-lag", ino, 7, 0, 8192, true).await.unwrap().unwrap();
        arena.extent_commit("pvc-lag", ino, 7, 0, 8192).await.unwrap().unwrap();

        let read = d
            .dispatch_operation(
                Operation::Read { stateid: sid, offset: 4096, count: 4096 },
                &mut ctx,
            )
            .await;
        assert_eq!(
            read.status(),
            Nfs4Status::Io,
            "committed bytes live past the stub's size — this is a stale SIZE, not an EOF"
        );
    }

    /// T1 — retro-coverage for the READ/WRITE stub guard.
    ///
    /// That guard has shipped since runn (2026-07-06) with NOTHING in the
    /// tree that would go red if it were deleted. Both dispositions are
    /// asserted by exact status, and the `FailFast` arm is reachable only
    /// because FakePnfs overrides `fallback_io_disposition` directly
    /// rather than inheriting the trait default (which cannot produce it).
    #[tokio::test]
    async fn read_and_write_through_the_mds_honour_both_stub_dispositions() {
        for (disposition, expected) in [
            (crate::pnfs::FallbackIoDisposition::Delay, Nfs4Status::Delay),
            (crate::pnfs::FallbackIoDisposition::FailFast, Nfs4Status::Io),
        ] {
            let (d, temp) = create_test_dispatcher_pnfs(&["striped.dat"], disposition);
            let mut ctx = CompoundContext::new(2);
            let sid = pin_current_fh(&d, &mut ctx, &temp, "striped.dat", b"stub");

            let read = d
                .dispatch_operation(
                    Operation::Read { stateid: sid.clone(), offset: 0, count: 4 },
                    &mut ctx,
                )
                .await;
            assert_eq!(read.status(), expected, "READ under {:?}", disposition);

            let write = d
                .dispatch_operation(
                    Operation::Write {
                        stateid: sid,
                        offset: 0,
                        stable: 2,
                        data: bytes::Bytes::from_static(b"zzzz"),
                    },
                    &mut ctx,
                )
                .await;
            assert_eq!(write.status(), expected, "WRITE under {:?}", disposition);
        }
    }

    /// F68 CORRECTNESS FIX — the gate must cover the SECOND
    /// byte-producing route, not just the first.
    ///
    /// `stub_io_disposition` used to answer Serve whenever
    /// `resolve_handle` failed, on the reasoning that an unresolvable
    /// handle names nothing. It does not: `handle_read` has its own
    /// fallback (`stale_open_fallback`) that finds the still-open fd
    /// by stateid/ino and serves from it. So an unresolvable handle
    /// skipped the striped-file check while READ went right on
    /// serving — and on an MDS that fd is the file's SPARSE STUB, so
    /// the client got zeros with NFS4_OK: no error, no short read, DS
    /// logs clean. The WRITE mirror landed client bytes in the stub
    /// where no layout reader would ever see them.
    ///
    /// Root-caused 2026-09-01 against a live 1.43.0 fleet (the oci-ab
    /// campaign: a registry blob read back with page-aligned zero
    /// holes while the DS stripes held it intact, and a 20-byte file
    /// read back as 20 NULs). The F68a meter — which fires only on a
    /// locally-served op that returned OK — landed on both windows.
    ///
    /// This test drives the exact shape: open a striped file so its fd
    /// is cached, move it out from under its filehandle so resolution
    /// fails, then read. Before the fix that READ returned Ok with the
    /// local file's bytes; it must now honour the disposition.
    #[tokio::test]
    async fn an_unresolvable_handle_cannot_smuggle_a_striped_file_onto_the_mds_lane() {
        for (disposition, expected) in [
            (crate::pnfs::FallbackIoDisposition::Delay, Nfs4Status::Delay),
            (crate::pnfs::FallbackIoDisposition::FailFast, Nfs4Status::Io),
        ] {
            let (d, temp) = create_test_dispatcher_pnfs(&["striped.dat"], disposition);
            d.state_mgr.leases.end_grace();
            let root = temp.path().canonicalize().unwrap();
            std::fs::write(root.join("striped.dat"), b"STUBBYTES").unwrap();

            // A real OPEN, so the fd cache is seeded the way production
            // seeds it — this is what the fallback will later find.
            let mut ctx = CompoundContext::new(2);
            assert!(matches!(
                d.dispatch_operation(Operation::PutRootFh, &mut ctx).await,
                OperationResult::PutRootFh(Nfs4Status::Ok)
            ));
            let opened = d
                .dispatch_operation(
                    Operation::Open {
                        seqid: 0,
                        share_access: 3,
                        share_deny: 0,
                        owner: b"o".to_vec(),
                        openhow: crate::nfs::v4::compound::OpenHow {
                            createmode: 0,
                            attrs: None,
                            attrmask: Vec::new(),
                        },
                        claim: crate::nfs::v4::compound::OpenClaim {
                            claim_type: 0,
                            file: "striped.dat".to_string(),
                            delegate_type: None,
                            delegate_stateid: None,
                        },
                    },
                    &mut ctx,
                )
                .await;
            let sid = match opened {
                OperationResult::Open(Nfs4Status::Ok, Some(ref r)) => r.stateid,
                other => panic!("OPEN of the striped file failed: {other:?}"),
            };

            // Now present the file through a handle that CANNOT be
            // resolved but still carries the object's ino — the
            // production ESTALE shape (a v4 kernel handle whose inode
            // the kernel can no longer reconnect). The fd stays cached
            // and the fallback finds it by ino, exactly as it does in
            // the field.
            ctx.current_fh = Some(unresolvable_handle_for(&root.join("striped.dat")));
            assert!(
                d.file_handler
                    .fh_manager()
                    .resolve_handle(ctx.current_fh.as_ref().unwrap())
                    .is_err(),
                "precondition: the filehandle must not resolve — otherwise this test \
                 exercises the ordinary path and proves nothing",
            );

            let read = d
                .dispatch_operation(
                    Operation::Read { stateid: sid, offset: 0, count: 9 },
                    &mut ctx,
                )
                .await;
            assert_eq!(
                read.status(),
                expected,
                "an unresolvable handle must NOT serve a striped file's stub ({:?})",
                disposition,
            );
            if let OperationResult::Read(_, Some(ref r)) = read {
                panic!(
                    "the MDS served {} bytes of the stub for a striped file — this is \
                     the shipped corruption (zeros with OK to the client)",
                    r.data.len()
                );
            }

            // The WRITE mirror: silent loss rather than silent zeros.
            let write = d
                .dispatch_operation(
                    Operation::Write {
                        stateid: sid,
                        offset: 0,
                        stable: 2,
                        data: bytes::Bytes::from_static(b"LOSTBYTES"),
                    },
                    &mut ctx,
                )
                .await;
            assert_eq!(
                write.status(),
                expected,
                "an unresolvable handle must NOT land client bytes in a striped \
                 file's stub ({:?})",
                disposition,
            );
        }
    }

    /// The falsifiability arm: the same unresolvable-handle shape on a
    /// file that was NEVER layouted must still be SERVED. Without this,
    /// a fix that simply refused every unresolvable handle on an MDS
    /// would pass the test above while breaking the renamed-over-file
    /// fallback (F17b) for ordinary files.
    #[tokio::test]
    async fn an_unresolvable_handle_to_an_ordinary_file_is_still_served() {
        let (d, temp) = create_test_dispatcher_pnfs(
            &["striped.dat"],
            crate::pnfs::FallbackIoDisposition::FailFast,
        );
        d.state_mgr.leases.end_grace();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("plain.dat"), b"REALBYTES").unwrap();

        let mut ctx = CompoundContext::new(2);
        d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        let opened = d
            .dispatch_operation(
                Operation::Open {
                    seqid: 0,
                    share_access: 3,
                    share_deny: 0,
                    owner: b"o".to_vec(),
                    openhow: crate::nfs::v4::compound::OpenHow {
                        createmode: 0,
                        attrs: None,
                        attrmask: Vec::new(),
                    },
                    claim: crate::nfs::v4::compound::OpenClaim {
                        claim_type: 0,
                        file: "plain.dat".to_string(),
                        delegate_type: None,
                        delegate_stateid: None,
                    },
                },
                &mut ctx,
            )
            .await;
        let sid = match opened {
            OperationResult::Open(Nfs4Status::Ok, Some(ref r)) => r.stateid,
            other => panic!("OPEN failed: {other:?}"),
        };
        ctx.current_fh = Some(unresolvable_handle_for(&root.join("plain.dat")));
        assert!(
            d.file_handler
                .fh_manager()
                .resolve_handle(ctx.current_fh.as_ref().unwrap())
                .is_err(),
            "precondition: resolution must fail, so this exercises the fallback route",
        );

        let read = d
            .dispatch_operation(
                Operation::Read { stateid: sid, offset: 0, count: 9 },
                &mut ctx,
            )
            .await;
        assert_eq!(
            read.status(),
            Nfs4Status::Ok,
            "an ordinary file's open-fd fallback must keep working on an MDS",
        );
        match read {
            OperationResult::Read(_, Some(ref r)) => {
                assert_eq!(
                    r.data.as_mem().as_ref(),
                    b"REALBYTES",
                    "and serve the real bytes",
                );
            }
            other => panic!("expected data, got {other:?}"),
        }
    }

    /// The two remaining pre-placement fail-opens are safe by
    /// construction rather than by check, and this pins the reasoning
    /// so a later "tighten them too" change has to confront it: with no
    /// CURRENT filehandle the op names no file at all, so it cannot
    /// produce bytes — the io handler answers NFS4ERR_NOFILEHANDLE
    /// before any file is touched. (The other is "no pNFS handler",
    /// i.e. not an MDS, where no striped file can exist.)
    #[tokio::test]
    async fn a_read_with_no_filehandle_names_no_file_to_substitute() {
        let (d, _t) = create_test_dispatcher_pnfs(
            &["striped.dat"],
            crate::pnfs::FallbackIoDisposition::FailFast,
        );
        let mut ctx = CompoundContext::new(2);
        let sid = d.state_mgr.stateids.allocate(
            crate::nfs::v4::state::StateType::Open,
            1,
            None,
        );
        let read = d
            .dispatch_operation(
                Operation::Read { stateid: sid, offset: 0, count: 4 },
                &mut ctx,
            )
            .await;
        assert_eq!(read.status(), Nfs4Status::NoFileHandle);
    }

    /// The same guard must not touch a file that was never layouted. An
    /// MDS deliberately serves those; a role-level guard would break them
    /// and still pass the test above.
    #[tokio::test]
    async fn read_of_a_never_layouted_file_on_an_mds_is_served() {
        let (d, temp) = create_test_dispatcher_pnfs(
            &["some-other-file.dat"],
            crate::pnfs::FallbackIoDisposition::FailFast,
        );
        let mut ctx = CompoundContext::new(2);
        let sid = pin_current_fh(&d, &mut ctx, &temp, "ordinary.dat", b"real bytes");

        let read = d
            .dispatch_operation(
                Operation::Read { stateid: sid, offset: 0, count: 10 },
                &mut ctx,
            )
            .await;
        assert_eq!(read.status(), Nfs4Status::Ok);
    }

    /// The space-management guard's predicate, asserted directly so it is
    /// covered on every platform. The wired-up A/B test below can only run
    /// on Linux (see its comment), and a predicate this small should not
    /// be provable on one target only.
    #[test]
    fn the_space_op_guard_fires_only_for_pinned_files_and_only_on_an_mds() {
        let (d, temp) = create_test_dispatcher_pnfs(
            &["striped.dat"],
            crate::pnfs::FallbackIoDisposition::FailFast,
        );
        let mut ctx = CompoundContext::new(2);
        pin_current_fh(&d, &mut ctx, &temp, "striped.dat", b"stub");
        assert_eq!(d.refuse_if_striped("SEEK", &ctx), Some(Nfs4Status::NotSupp));

        pin_current_fh(&d, &mut ctx, &temp, "ordinary.dat", b"real");
        assert_eq!(d.refuse_if_striped("SEEK", &ctx), None);

        // Standalone / DS role: no pnfs handler, nothing is striped.
        let (plain, temp2) = create_test_dispatcher();
        let mut ctx2 = CompoundContext::new(2);
        pin_current_fh(&plain, &mut ctx2, &temp2, "striped.dat", b"stub");
        assert_eq!(plain.refuse_if_striped("SEEK", &ctx2), None);
    }

    /// ALLOCATE / DEALLOCATE / SEEK on a striped file are refused, and on
    /// an unpinned file still work.
    ///
    /// Linux-only, and the B arm is why. The real bodies of all three are
    /// `#[cfg(target_os = "linux")]`; every other target returns NOTSUPP
    /// unconditionally, so on darwin the pinned arm would pass against
    /// completely unguarded code. Arm B — the unpinned control must NOT
    /// answer NOTSUPP — is what distinguishes a working guard from a build
    /// where the operation simply does not exist.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn space_ops_refuse_striped_files_and_still_serve_unpinned_ones() {
        use crate::nfs::v4::compound::Operation as Op;

        for pinned in [true, false] {
            let (d, temp) = create_test_dispatcher_pnfs(
                &["striped.dat"],
                crate::pnfs::FallbackIoDisposition::FailFast,
            );
            let name = if pinned { "striped.dat" } else { "ordinary.dat" };
            let mut ctx = CompoundContext::new(2);
            let sid = pin_current_fh(&d, &mut ctx, &temp, name, &vec![0u8; 8192]);

            let ops = [
                Op::Allocate { stateid: sid.clone(), offset: 0, length: 4096 },
                Op::Deallocate { stateid: sid.clone(), offset: 0, length: 4096 },
                Op::Seek { stateid: sid.clone(), offset: 0, what: 0 },
            ];
            for op in ops {
                let label = format!("{:?} pinned={}", std::mem::discriminant(&op), pinned);
                let res = d.dispatch_operation(op, &mut ctx).await;
                if pinned {
                    assert_eq!(res.status(), Nfs4Status::NotSupp, "{label}");
                } else {
                    assert_ne!(
                        res.status(),
                        Nfs4Status::NotSupp,
                        "{label}: the guard fired on a file that was never layouted"
                    );
                }
            }
        }
    }

    /// The opcode/minor-version gate. An NFSv4.2 operation in a 4.1
    /// COMPOUND is OP_ILLEGAL, and the same operation in a 4.2 COMPOUND
    /// reaches its handler.
    ///
    /// Arm B is mandatory: without it, a gate that rejected these opcodes
    /// unconditionally — i.e. removed 4.2 support altogether — passes.
    #[tokio::test]
    async fn nfsv4_2_opcodes_are_illegal_in_a_4_1_compound() {
        use crate::nfs::v4::compound::Operation as Op;

        let dummy = crate::nfs::v4::protocol::StateId::new(1, [0u8; 12]);
        let mk = || {
            vec![
                (opcode::ALLOCATE, Op::Allocate { stateid: dummy.clone(), offset: 0, length: 1 }),
                (opcode::DEALLOCATE, Op::Deallocate { stateid: dummy.clone(), offset: 0, length: 1 }),
                (opcode::SEEK, Op::Seek { stateid: dummy.clone(), offset: 0, what: 0 }),
                (opcode::READ_PLUS, Op::ReadPlus { stateid: dummy.clone(), offset: 0, count: 1 }),
                (opcode::COPY, Op::Copy {
                    src_stateid: dummy.clone(), dst_stateid: dummy.clone(),
                    src_offset: 0, dst_offset: 0, count: 1,
                    consecutive: false, synchronous: true,
                    source_server_count: 0,
                }),
                (opcode::CLONE, Op::Clone {
                    src_stateid: dummy.clone(), dst_stateid: dummy.clone(),
                    src_offset: 0, dst_offset: 0, count: 1,
                }),
            ]
        };

        // Arm A: minorversion 1 — illegal, and the reply names the opcode.
        for (code, op) in mk() {
            let (d, _t) = create_test_dispatcher();
            let mut ctx = CompoundContext::new(1);
            let res = d.dispatch_operation(op, &mut ctx).await;
            assert_eq!(res.status(), Nfs4Status::OpIllegal, "opcode {code} at 4.1");
            match res {
                OperationResult::Unsupported { opcode, .. } => assert_eq!(opcode, code),
                other => panic!("opcode {code}: expected Unsupported, got {other:?}"),
            }
        }

        // Arm B: minorversion 2 — the gate must let them through to their
        // handlers. A dummy stateid means they fail on BADSTATEID, which is
        // exactly the point: they got past the gate.
        for (code, op) in mk() {
            let (d, _t) = create_test_dispatcher();
            let mut ctx = CompoundContext::new(2);
            let res = d.dispatch_operation(op, &mut ctx).await;
            assert_ne!(
                res.status(),
                Nfs4Status::OpIllegal,
                "opcode {code} must be legal in a 4.2 COMPOUND"
            );
        }
    }

    /// An inter-server COPY is refused, not silently performed locally.
    ///
    /// The stateids are dummies, so a server that ignored
    /// `ca_source_server` would answer BADSTATEID here. Asserting the
    /// exact NOTSUPP is what distinguishes "refused the inter-server
    /// request" from "failed for an unrelated reason", and it also proves
    /// the check runs BEFORE stateid resolution.
    #[tokio::test]
    async fn an_inter_server_copy_is_refused_rather_than_done_locally() {
        let dummy = crate::nfs::v4::protocol::StateId::new(1, [0u8; 12]);
        let mk = |source_server_count| Operation::Copy {
            src_stateid: dummy.clone(),
            dst_stateid: dummy.clone(),
            src_offset: 0,
            dst_offset: 0,
            count: 1,
            consecutive: false,
            synchronous: true,
            source_server_count,
        };

        let (d, _t) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(2);
        assert_eq!(
            d.dispatch_operation(mk(1), &mut ctx).await.status(),
            Nfs4Status::NotSupp
        );

        // Control: the ordinary intra-server case must still reach the
        // handler. Without this arm, refusing every COPY passes.
        assert_eq!(
            d.dispatch_operation(mk(0), &mut ctx).await.status(),
            Nfs4Status::BadStateId
        );
    }

    /// A striped file must not report zero allocation.
    ///
    /// The MDS stub is `set_len`-only, so `blocks()` is 0 while the size
    /// is real — the metadata signature of a fully sparse file. Measured
    /// on lima 2026-08-01 with the raw value: `tar --sparse` of a 24 MiB
    /// striped file produced a 10,240-byte archive and restored a file
    /// with ZERO non-zero bytes, exit status 0. `du` said 0.
    ///
    /// The unpinned arm is mandatory. Without it, "always report size"
    /// passes — and that would break genuinely sparse files, which are
    /// the reason the attribute exists.
    #[tokio::test]
    async fn a_striped_file_does_not_report_zero_allocation() {
        use crate::nfs::v4::operations::fileops::GetAttrOp;
        const FATTR4_SPACE_USED: u32 = 45;
        const SIZE: u64 = 3 * 1024 * 1024;

        for pinned in [true, false] {
            let (d, temp) = create_test_dispatcher_pnfs(
                &["stub.dat"],
                crate::pnfs::FallbackIoDisposition::FailFast,
            );
            let name = if pinned { "stub.dat" } else { "ordinary.dat" };
            let path = temp.path().canonicalize().unwrap().join(name);

            // A size-only stub: real length, zero blocks — exactly what
            // the MDS creates for a placement-pinned file.
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(SIZE).unwrap();
            drop(f);

            let mut ctx = CompoundContext::new(1);
            ctx.current_fh =
                Some(d.file_handler.fh_manager().path_to_filehandle(&path).unwrap());

            let res = d
                .file_handler
                .handle_getattr(
                    GetAttrOp {
                        // attr 45 lives in bitmap WORD 1 (attrs 32..63),
                        // bit 45-32 = 13.
                        attr_request: vec![0, 1u32 << (FATTR4_SPACE_USED - 32), 0],
                    },
                    &ctx,
                )
                .await;
            assert_eq!(res.status, Nfs4Status::Ok, "GETATTR failed for {name}");

            // fattr4 body: bitmap words are in the reply; the value we
            // asked for is the only one present, so it is the trailing u64.
            let attrs = res.obj_attributes.expect("attributes present");
            let v = &attrs.attr_vals;
            assert!(v.len() >= 8, "attr body too short for a u64: {} bytes", v.len());
            let space_used =
                u64::from_be_bytes(v[v.len() - 8..].try_into().expect("8 bytes"));

            if pinned {
                assert_eq!(
                    space_used, SIZE,
                    "a striped file must report its size as allocated, not 0 — \
                     0 makes tar --sparse back up nothing"
                );
            } else {
                assert_eq!(
                    space_used, 0,
                    "a genuinely sparse, never-layouted file must keep reporting \
                     its real (zero) allocation"
                );
            }
        }
    }

    /// COPY's `wr_writeverf` must equal what COMMIT reports.
    ///
    /// Measured on lima (Ubuntu 24.04, kernel 6.8.0-136) on 2026-08-01:
    /// Linux issues COPY and COMMIT in ONE compound and compares the two
    /// verifiers. flint returned a hardcoded zero for COPY's, commented
    /// "sync copy: unused". The client read every successful copy as a
    /// server reboot and reissued the identical COPY — a single
    /// `copy_file_range()` of 1 MiB produced 264,601 COPY RPCs, each of
    /// which the server really performed, and the syscall never returned.
    ///
    /// No single-operation assertion can see this: both replies are
    /// individually well-formed and both say NFS4_OK. Only the RELATION
    /// between them is wrong, so the test has to compare the two.
    #[tokio::test]
    async fn copy_and_commit_report_the_same_write_verifier() {
        let (d, temp) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(2);

        let src = temp.path().join("src.bin");
        let dst = temp.path().join("dst.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        std::fs::write(&dst, b"").unwrap();
        let src_fh = d.file_handler.fh_manager().path_to_filehandle(&src).unwrap();
        let dst_fh = d.file_handler.fh_manager().path_to_filehandle(&dst).unwrap();
        let mk_sid = |fh: &crate::nfs::v4::protocol::Nfs4FileHandle| {
            d.state_mgr.stateids.allocate(
                crate::nfs::v4::state::StateType::Open, 1, Some(fh.data.clone()))
        };

        ctx.current_fh = Some(dst_fh.clone());
        let copy = d
            .dispatch_operation(
                Operation::Copy {
                    src_stateid: mk_sid(&src_fh),
                    dst_stateid: mk_sid(&dst_fh),
                    src_offset: 0,
                    dst_offset: 0,
                    count: 4096,
                    consecutive: false,
                    synchronous: true,
                    source_server_count: 0,
                },
                &mut ctx,
            )
            .await;

        let copy_verf = match copy {
            OperationResult::Copy(Nfs4Status::Ok, Some(r)) => r.verifier,
            other => panic!("COPY did not succeed: {other:?}"),
        };

        let commit = d
            .dispatch_operation(Operation::Commit { offset: 0, count: 4096 }, &mut ctx)
            .await;
        let commit_verf = match commit {
            OperationResult::Commit(Nfs4Status::Ok, Some(v)) => u64::from_be_bytes(v),
            other => panic!("COMMIT did not succeed: {other:?}"),
        };

        assert_eq!(
            copy_verf, commit_verf,
            "COPY's wr_writeverf must equal COMMIT's verifier; a mismatch makes a \
             Linux client retry the copy forever"
        );
        assert_ne!(copy_verf, 0, "a zero verifier is what caused the livelock");

        // AND on the wire. The struct assertions above are not enough: the
        // original bug was in the ENCODER, which wrote a hardcoded zero and
        // ignored whatever the handler produced. A test that stops at
        // CopyResult passes against the broken encoder — verified by
        // mutation, which is how this half came to be written.
        let encoded = crate::nfs::v4::compound::CompoundResponse {
            status: Nfs4Status::Ok,
            tag: String::new(),
            results: vec![OperationResult::Copy(
                Nfs4Status::Ok,
                Some(crate::nfs::v4::compound::CopyResult {
                    count: 4096,
                    consecutive: true,
                    synchronous: true,
                    verifier: copy_verf,
                }),
            )],
            raw_reply: None,
            cache_slot: None,
        }
        .encode();

        // status(4) tag_len(4) count(4) | opcode(4) status(4)
        // wr_callback_id count(4) wr_count(8) wr_committed(4) wr_writeverf(8)
        let verf_off = 4 + 4 + 4 + 4 + 4 + 4 + 8 + 4;
        let on_wire = u64::from_be_bytes(
            encoded[verf_off..verf_off + 8].try_into().expect("8 verifier bytes"),
        );
        assert_eq!(
            on_wire, copy_verf,
            "the ENCODED wr_writeverf must carry the real verifier, not a constant"
        );
    }

    /// data_content4 has exactly two arms. Anything else is
    /// NFS4ERR_UNION_NOTSUPP (RFC 7862 §11.1.1.1), not silently treated
    /// as HOLE.
    #[tokio::test]
    async fn seek_rejects_an_unknown_data_content_arm() {
        let dummy = crate::nfs::v4::protocol::StateId::new(1, [0u8; 12]);
        let (d, _t) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(2);

        for what in [2u32, 3, u32::MAX] {
            let res = d
                .dispatch_operation(
                    Operation::Seek { stateid: dummy.clone(), offset: 0, what },
                    &mut ctx,
                )
                .await;
            assert_eq!(res.status(), Nfs4Status::UnionNotsupp, "sa_what={what}");
        }

        // Both defined arms must get PAST the union check. They fail on the
        // dummy stateid, which is the point — they were not rejected here.
        for what in [0u32, 1] {
            let res = d
                .dispatch_operation(
                    Operation::Seek { stateid: dummy.clone(), offset: 0, what },
                    &mut ctx,
                )
                .await;
            assert_ne!(res.status(), Nfs4Status::UnionNotsupp, "sa_what={what}");
        }
    }

    /// Operations that exist in 4.1 are untouched by the gate.
    #[tokio::test]
    async fn the_minor_version_gate_does_not_catch_pre_4_2_operations() {
        let (d, _t) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(1);
        let res = d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        assert_eq!(res.status(), Nfs4Status::Ok);
        assert!(minor_version_2_opcode(&Operation::PutRootFh).is_none());
        assert!(minor_version_2_opcode(&Operation::GetFh).is_none());
    }

    #[tokio::test]
    async fn test_simple_compound() {
        let (dispatcher, _temp) = create_test_dispatcher();

        let request = CompoundRequest {
            tag: "test".to_string(),
            tag_valid: true,
            minor_version: 0, // NFSv4.0 — no SEQUENCE/session-enforcement
            operations: vec![
                Operation::PutRootFh,
                Operation::GetFh,
            ],
            wire_size: 0,
        };

        let response = dispatcher.dispatch_compound(request, Vec::new()).await;
        assert_eq!(response.status, Nfs4Status::Ok);
        assert_eq!(response.results.len(), 2);
    }

    /// Pins the idle-signal WIRING: dispatching a content read must
    /// move the activity counters, i.e. `note_compound` really runs on
    /// the dispatch path. Which ops count is pinned separately by the
    /// unit tests in `crate::nfs::activity` — asserted there rather than
    /// here because the counters are process-global and other tests
    /// dispatch compounds in parallel, so "unchanged" is not a claim
    /// this test can make without flaking.
    #[tokio::test]
    async fn dispatching_a_read_records_activity() {
        use crate::nfs::activity;
        let (dispatcher, _temp) = create_test_dispatcher();
        let before = activity::snapshot().data_ops;

        // The READ itself fails without a filehandle; classification is
        // by intent, not outcome — a client asking for bytes is a user.
        dispatcher
            .dispatch_compound(
                CompoundRequest {
                    tag: "activity".to_string(),
                    tag_valid: true,
                    minor_version: 0,
                    operations: vec![Operation::Read {
                        stateid: StateId::ANONYMOUS,
                        offset: 0,
                        count: 1,
                    }],
                    wire_size: 0,
                },
                Vec::new(),
            )
            .await;
        assert!(activity::snapshot().data_ops > before);
    }

    #[tokio::test]
    async fn test_session_compound() {
        let (dispatcher, _temp) = create_test_dispatcher();

        let request = CompoundRequest {
            tag: "session".to_string(),
            tag_valid: true,
            minor_version: 2,
            operations: vec![
                Operation::ExchangeId {
                    clientowner: ClientId {
                        verifier: 12345,
                        id: b"test-client".to_vec(),
                    },
                    flags: 0,
                    state_protect: 0, sp4_must_allow: Vec::new(),
                    impl_id: vec![],
                },
            ],
            wire_size: 0,
        };

        let response = dispatcher.dispatch_compound(request, Vec::new()).await;
        assert_eq!(response.status, Nfs4Status::Ok);
        assert_eq!(response.results.len(), 1);

        match &response.results[0] {
            OperationResult::ExchangeId(status, result) => {
                assert_eq!(*status, Nfs4Status::Ok);
                if let Some(res) = result {
                    assert_ne!(res.clientid, 0);
                }
            }
            _ => panic!("Expected ExchangeId result"),
        }
    }

    /// EXCHANGE_ID must advertise the pNFS MDS role when — and only when —
    /// the dispatcher has a pNFS handler.
    ///
    /// This used to be a post-dispatch patch inside the MDS's own copy of
    /// the RPC layer. That copy is gone (it silently missed the SEQUENCE
    /// reply cache and the F55 drain gate for months), and this flag was the
    /// only behaviour it carried. Getting it wrong is quiet and expensive:
    /// without EXCHGID4_FLAG_USE_PNFS_MDS the client never asks for a
    /// layout, so every read and write goes through the metadata server and
    /// pNFS degrades to a plain — and much slower — NFS mount, with nothing
    /// failing to say so.
    #[tokio::test]
    async fn exchange_id_advertises_the_mds_role_only_when_pnfs_is_enabled() {
        use crate::pnfs::exchange_id::is_pnfs_mds_mode;

        async fn flags_from(dispatcher: &CompoundDispatcher) -> u32 {
            let request = CompoundRequest {
                tag: "eid".to_string(),
                tag_valid: true,
                minor_version: 2,
                operations: vec![Operation::ExchangeId {
                    clientowner: ClientId {
                        verifier: 99,
                        id: b"pnfs-flag-probe".to_vec(),
                    },
                    flags: 0,
                    state_protect: 0, sp4_must_allow: Vec::new(),
                    impl_id: vec![],
                }],
                wire_size: 0,
            };
            match &dispatcher.dispatch_compound(request, Vec::new()).await.results[0] {
                OperationResult::ExchangeId(Nfs4Status::Ok, Some(res)) => res.flags,
                other => panic!("expected a successful ExchangeId, got {:?}", other),
            }
        }

        let (pnfs_dispatcher, _t1) = create_test_dispatcher_pnfs(
            &[],
            crate::pnfs::FallbackIoDisposition::Serve,
        );
        assert!(
            is_pnfs_mds_mode(flags_from(&pnfs_dispatcher).await),
            "a pNFS dispatcher must set USE_PNFS_MDS, or clients never request a layout"
        );

        let (plain_dispatcher, _t2) = create_test_dispatcher();
        assert!(
            !is_pnfs_mds_mode(flags_from(&plain_dispatcher).await),
            "the standalone server must NOT claim to be a pNFS MDS"
        );
    }

    #[tokio::test]
    async fn test_file_ops_compound() {
        let (dispatcher, _temp) = create_test_dispatcher();

        let request = CompoundRequest {
            tag: "fileops".to_string(),
            tag_valid: true,
            minor_version: 0,
            operations: vec![
                Operation::PutRootFh,
                Operation::SaveFh,
                Operation::RestoreFh,
                Operation::GetFh,
            ],
            wire_size: 0,
        };

        let response = dispatcher.dispatch_compound(request, Vec::new()).await;
        assert_eq!(response.status, Nfs4Status::Ok);
        assert_eq!(response.results.len(), 4);
    }

    #[tokio::test]
    async fn test_error_stops_compound() {
        let (dispatcher, _temp) = create_test_dispatcher();

        let request = CompoundRequest {
            tag: "error".to_string(),
            tag_valid: true,
            minor_version: 0,
            operations: vec![
                Operation::GetFh,  // This will fail (no current FH)
                Operation::PutRootFh,  // This won't execute
            ],
            wire_size: 0,
        };

        let response = dispatcher.dispatch_compound(request, Vec::new()).await;
        assert_ne!(response.status, Nfs4Status::Ok);
        assert_eq!(response.results.len(), 1); // Only first operation
    }

    #[tokio::test]
    async fn test_get_stats() {
        let (dispatcher, _temp) = create_test_dispatcher();

        // Create a client via EXCHANGE_ID
        let request = CompoundRequest {
            tag: "stats".to_string(),
            tag_valid: true,
            minor_version: 2,
            operations: vec![
                Operation::ExchangeId {
                    clientowner: ClientId {
                        verifier: 1,
                        id: b"test".to_vec(),
                    },
                    flags: 0,
                    state_protect: 0, sp4_must_allow: Vec::new(),
                    impl_id: vec![],
                },
            ],
            wire_size: 0,
        };

        dispatcher.dispatch_compound(request, Vec::new()).await;

        let stats = dispatcher.get_stats();
        assert_eq!(stats.active_clients, 1);
    }

    /// nfl_first_stripe_index sits after the 16-byte deviceid + 4-byte
    /// nfl_util in the encoded nfsv4_1_file_layout4.
    fn encoded_first_stripe_index(fh: &[u8], file_id: u64, n_ds: usize) -> u32 {
        use crate::pnfs::mds::layout::{IoMode, LayoutSegment};
        let ids: Vec<String> = (0..n_ds).map(|i| format!("ds-{}", i + 1)).collect();
        let segments: Vec<LayoutSegment> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| LayoutSegment {
                offset: 0,
                length: u64::MAX,
                iomode: IoMode::ReadWrite,
                device_id: id.clone(),
                stripe_index: i as u32,
                pattern_offset: 0,
            })
            .collect();
        let device_id = crate::pnfs::mds::layout::composite_device_id(&ids);
        let enc = CompoundDispatcher::encode_file_layout_striped(
            &segments, fh, 8 << 20, device_id, file_id, n_ds, None,
        );
        u32::from_be_bytes(enc[20..24].try_into().unwrap())
    }

    /// **F-OCIAB-1/2: the wire stripe width comes from the PLACEMENT,
    /// never from the segment list.**
    ///
    /// `segments` is flint-internal bookkeeping. For a bounded
    /// LAYOUTGET it used to be a per-stripe-unit decomposition, so its
    /// length was "units this request spans" — 1 for a 4 KiB read of an
    /// 8 MiB-striped file. The encoder read the stripe width off it and
    /// emitted a width-1 layout: rotation `file_id % 1 == 0` and a lone
    /// FH naming `.stripe0`, while the bytes lived on slot
    /// `file_id % N`. Absent stripe file ⇒ zeros with NFS4_OK.
    ///
    /// `generate_stripe_layout` no longer produces that shape, but the
    /// encoder must not depend on its caller getting it right — this
    /// pins the contract by handing it the exact bad input.
    #[test]
    fn wire_stripe_width_follows_the_placement_not_the_segment_count() {
        use crate::pnfs::mds::layout::{composite_device_id, IoMode, LayoutSegment};

        const WIDTH: usize = 3;
        // file_id % 3 == 2: a file whose data does NOT live on slot 0,
        // so a width-1 encode is detectably wrong. (Picking a file_id
        // divisible by the width is how this class of bug hides.)
        const FILE_ID: u64 = 0x00d4_db4d_e5ab_4bff;
        assert_eq!(FILE_ID % WIDTH as u64, 2, "the test's own premise");

        let ids: Vec<String> = (0..WIDTH).map(|i| format!("ds-{}", i)).collect();
        let device_id = composite_device_id(&ids);

        // The poisoned input: ONE segment, as a 4 KiB request produced.
        let one_segment = vec![LayoutSegment {
            offset: 0,
            length: 4096,
            iomode: IoMode::Read,
            device_id: ids[0].clone(),
            stripe_index: 0,
            pattern_offset: 0,
        }];

        let enc = CompoundDispatcher::encode_file_layout_striped(
            &one_segment,
            b"fh",
            8 << 20,
            device_id,
            FILE_ID,
            WIDTH,
            None,
        );

        // nfl_first_stripe_index: deviceid(16) + nfl_util(4).
        let fsi = u32::from_be_bytes(enc[20..24].try_into().unwrap());
        assert_eq!(
            fsi as u64,
            FILE_ID % WIDTH as u64,
            "rotation must be file_id % pinned_width; a segment-derived width \
             would have said 0 and pointed the client at the wrong DS",
        );

        // nfl_fh_list count: + nfl_pattern_offset(8).
        let fh_count = u32::from_be_bytes(enc[32..36].try_into().unwrap());
        assert_eq!(
            fh_count, WIDTH as u32,
            "one FH per pinned DS — a short list re-keys the whole stripe map",
        );

        // And the honest case encodes identically: the width is the
        // placement's either way, so the segment count cannot matter.
        let per_device: Vec<LayoutSegment> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| LayoutSegment {
                offset: 0,
                length: 4096,
                iomode: IoMode::Read,
                device_id: id.clone(),
                stripe_index: i as u32,
                pattern_offset: 0,
            })
            .collect();
        let enc_ok = CompoundDispatcher::encode_file_layout_striped(
            &per_device,
            b"fh",
            8 << 20,
            device_id,
            FILE_ID,
            WIDTH,
            None,
        );
        assert_eq!(enc, enc_ok, "the segment list must not reach the wire at all");
    }

    /// The identity-keyed rotation — the live path for every file with
    /// an allocated `file_id`.
    ///
    /// This is what the old version of this test *claimed* to cover and
    /// did not: it passed `file_id = 0` for every case, which routes to
    /// the legacy filehandle-hash arm, so the `file_id % N` branch was
    /// never executed once.
    #[test]
    fn striped_layout_rotates_first_stripe_index_per_file_id() {
        // Exactly the documented mapping, not merely "some rotation":
        // a wrong-but-deterministic formula would satisfy a spread check.
        for file_id in 1..=32u64 {
            assert_eq!(
                encoded_first_stripe_index(b"any-fh", file_id, 4),
                (file_id % 4) as u32,
                "file_id {} must rotate to file_id % N", file_id,
            );
        }

        // Always inside the stripe count, for stripe widths that are not
        // powers of two.
        for n in [1usize, 2, 3, 5, 7] {
            for file_id in [1u64, 2, 9, 1_000_003, u64::MAX] {
                assert!(encoded_first_stripe_index(b"fh", file_id, n) < n as u32);
            }
        }

        // Small files must not all start on DS[0]: across a sample of
        // file_ids every DS is used as a starting point.
        let mut seen = std::collections::HashSet::new();
        for file_id in 1..=64u64 {
            seen.insert(encoded_first_stripe_index(b"fh", file_id, 4));
        }
        assert_eq!(seen.len(), 4, "rotation does not reach every DS");
    }

    /// The invariant the placement drill actually caught, and the reason
    /// the rotation is keyed on `file_id` rather than the filehandle:
    /// a reader that arrives after a RENAME holds a *different* FH for
    /// the same file. If rotation followed the FH, that reader would
    /// reassemble the stripes in a different order than the writer laid
    /// them down.
    ///
    /// Uses many filehandles, not two: with N=4 a single pair has a 1-in-4
    /// chance of hashing to the same index anyway, so a two-FH version of
    /// this test passes 25% of the time on a server that is broken. It was
    /// written that way first, and the mutation run caught it.
    #[test]
    fn striped_layout_rotation_survives_rename() {
        const FILE_ID: u64 = 0xDEAD_BEEF;
        let expected = (FILE_ID % 4) as u32;
        for fh in [
            b"fh-before-rename".as_ref(),
            b"a-completely-different-fh",
            b"/exports/data/train-00001.tfrecord",
            b"\x02\x00\x00\x00\x00\x00\x00\x00\x01",
            b"x",
            b"",
        ] {
            assert_eq!(
                encoded_first_stripe_index(fh, FILE_ID, 4), expected,
                "rotation must depend on file_id alone, not the filehandle",
            );
        }
    }

    /// Legacy pins (`file_id == 0`) keep the historical FH-derived
    /// rotation. Their filehandles are path-stable because their renames
    /// are refused, so keying on the FH is safe for them — but it must
    /// stay deterministic and spread.
    #[test]
    fn striped_layout_legacy_pins_rotate_on_filehandle() {
        assert_eq!(encoded_first_stripe_index(b"file-A", 0, 2),
                   encoded_first_stripe_index(b"file-A", 0, 2));

        // Distinct from the identity-keyed arm: same FH, file_id 0 vs a
        // file_id chosen so the two arms must disagree. If the branch
        // were ever collapsed, this is what would catch it.
        //
        // The `+ 4` is load-bearing: it keeps the probe file_id non-zero
        // when `(legacy + 1) % 4 == 0`, which would otherwise land back
        // on the legacy sentinel and compare the arm against itself.
        let legacy = encoded_first_stripe_index(b"probe", 0, 4);
        let probe_file_id = (legacy as u64 + 1) % 4 + 4;
        assert_ne!(probe_file_id, 0);
        let identity = encoded_first_stripe_index(b"probe", probe_file_id, 4);
        assert_ne!(legacy, identity);

        let mut seen = std::collections::HashSet::new();
        for i in 0..16u8 {
            seen.insert(encoded_first_stripe_index(&[b'f', i], 0, 2));
        }
        assert_eq!(seen.len(), 2, "legacy rotation never picks the second DS");
    }

    /// We advertise `[LAYOUT4_NFSV4_1_FILES]` only, so the two
    /// operations that emit a layout-typed body must refuse everything
    /// else rather than answer with a mislabelled one.
    #[test]
    fn only_the_served_layout_types_are_accepted() {
        assert_eq!(CompoundDispatcher::layout_type_served(1),
                   Ok(crate::pnfs::mds::layout::LayoutType::NfsV4_1Files));
        // Since the pnfs-block class: LAYOUT4_SCSI is in the served set
        // (per-volume policing — a files volume still refuses 5 — lives
        // in the handlers, where the file's class is known).
        assert_eq!(CompoundDispatcher::layout_type_served(5),
                   Ok(crate::pnfs::mds::layout::LayoutType::Scsi));

        // Type 4 is the one that mattered: it used to be ACCEPTED here
        // and then answered NFS4_OK with a body tagged type 1.
        assert_eq!(CompoundDispatcher::layout_type_served(4),
                   Err(Nfs4Status::UnknownLayoutType));

        // RFC 8881 §15.1: the error is UNKNOWN_LAYOUTTYPE (10062), not
        // the generic NOTSUPP this used to return for 2 and 3.
        for t in [0u32, 2, 3, 99, u32::MAX] {
            assert_eq!(CompoundDispatcher::layout_type_served(t),
                       Err(Nfs4Status::UnknownLayoutType), "layout type {}", t);
        }
        assert_eq!(Nfs4Status::UnknownLayoutType as u32, 10062);
    }

    /// Golden bytes for the scsi device address (RFC 8154 §2.2.2): one
    /// BASE volume, BINARY code set, EUI64-form designator carrying the
    /// 16-byte NGUID, then the caller's pr_key. The kernel's blocklayout
    /// driver parses this strictly; the framing is pinned here the way
    /// tests/layoutget_encoding_test.rs pins the files layout.
    #[test]
    fn scsi_device_addr_encoding_shape() {
        let nguid: [u8; 16] = *b"0123456789abcdef";
        let body = CompoundDispatcher::encode_scsi_device_addr(&nguid, 0xDEAD_BEEF_CAFE_F00D);
        let mut want = bytes::BytesMut::new();
        want.extend_from_slice(&1u32.to_be_bytes());  // sda_volumes<> len
        want.extend_from_slice(&4u32.to_be_bytes());  // PNFS_SCSI_VOLUME_BASE
        want.extend_from_slice(&1u32.to_be_bytes());  // PS_CODE_SET_BINARY
        want.extend_from_slice(&2u32.to_be_bytes());  // PS_DESIGNATOR_EUI64
        want.extend_from_slice(&16u32.to_be_bytes()); // sd_designator len
        want.extend_from_slice(&nguid);               // 16 bytes, no pad needed
        want.extend_from_slice(&0xDEAD_BEEF_CAFE_F00Du64.to_be_bytes());
        assert_eq!(&body[..], &want[..]);
    }

    /// maxcount is honoured, and TOOSMALL replies carry gdir_mincount.
    #[test]
    fn getdeviceinfo_maxcount_toosmall_carries_mincount() {
        let body = [0u8; 40];
        // Total = 4 (type) + 4 (opaque len) + 40 + 4 (empty notify) = 52.
        match CompoundDispatcher::frame_getdeviceinfo_reply(5, &body, 51, 0) {
            OperationResult::GetDeviceInfo(Nfs4Status::TooSmall, Some(b)) => {
                assert_eq!(&b[..], &52u32.to_be_bytes());
            }
            other => panic!("expected TooSmall with mincount, got {:?}", other),
        }
        match CompoundDispatcher::frame_getdeviceinfo_reply(5, &body, 52, 0) {
            OperationResult::GetDeviceInfo(Nfs4Status::Ok, Some(b)) => {
                assert_eq!(b.len(), 52);
                assert_eq!(&b[0..4], &5u32.to_be_bytes(), "echoes the layout type");
            }
            other => panic!("expected Ok, got {:?}", other),
        }
        // maxcount 0 = the client declared no ceiling.
        assert!(matches!(
            CompoundDispatcher::frame_getdeviceinfo_reply(5, &body, 0, 0),
            OperationResult::GetDeviceInfo(Nfs4Status::Ok, Some(_))
        ));
        // An advertised notification costs one extra bitmap word, and
        // the size accounting has to know: a reply that fits at 52 with
        // an empty bitmap must NOT claim to fit with a word appended.
        match CompoundDispatcher::frame_getdeviceinfo_reply(5, &body, 52, 0x2) {
            OperationResult::GetDeviceInfo(Nfs4Status::TooSmall, Some(b)) => {
                assert_eq!(&b[..], &56u32.to_be_bytes());
            }
            other => panic!("expected TooSmall at 56 bytes, got {:?}", other),
        }
        match CompoundDispatcher::frame_getdeviceinfo_reply(5, &body, 56, 0x2) {
            OperationResult::GetDeviceInfo(Nfs4Status::Ok, Some(b)) => {
                assert_eq!(b.len(), 56);
                assert_eq!(&b[48..52], &1u32.to_be_bytes(), "one bitmap word");
                assert_eq!(&b[52..56], &2u32.to_be_bytes(), "the granted mask");
            }
            other => panic!("expected Ok with a notification bitmap, got {:?}", other),
        }
    }

    /// The co_ownerid → host NQN derivation, against the exact strings
    /// v6.11's `nfs4_init_uniform_client_string` emits (verified in the
    /// kernel source, not guessed): `"Linux NFSv4.<minor> <nodename>"`,
    /// or `"Linux NFSv4.<minor> <uniquifier>/<nodename>"` with
    /// nfs.nfs4_unique_id set. Everything else refuses — no admission is
    /// safer than a guessed one.
    #[test]
    fn hostnqn_derivation_handles_the_kernel_owner_shapes() {
        let derive = |s: &str| CompoundDispatcher::hostnqn_from_co_ownerid(s.as_bytes());
        assert_eq!(
            derive("Linux NFSv4.1 worker-3"),
            Some("nqn.2024-11.com.flint:node:worker-3".to_string()),
            "plain uniform shape"
        );
        assert_eq!(
            derive("Linux NFSv4.2 my-uniq-id/worker-3"),
            Some("nqn.2024-11.com.flint:node:worker-3".to_string()),
            "uniquifier shape: nodename is the LAST /-component"
        );
        // v4.0's nonuniform shape ends in the peer ADDRESS, not the
        // nodename — deriving from it would admit a host named after an
        // IP. v4.0 does no pNFS; refuse.
        assert_eq!(derive("Linux NFSv4.0 worker-3/10.0.0.7"), None);
        assert_eq!(derive("pynfs-owner-12345"), None, "non-Linux owners refuse");
        assert_eq!(derive("Linux NFSv4.1 "), None, "empty nodename refuses");
        assert_eq!(
            CompoundDispatcher::hostnqn_from_co_ownerid(&[0xff, 0xfe]),
            None,
            "non-UTF8 owners refuse"
        );
    }

    /// READ-layout segment tiling, against the kernel's `verify_extent`
    /// law: no RW/INVALID states, and segments must tile the layout
    /// window contiguously — leading, interior, and trailing holes as
    /// NONE_DATA, committed extents clipped into the window as
    /// READ_DATA with the storage offset shifted by the clip.
    #[test]
    fn read_segments_tile_the_window_with_none_data_holes() {
        use crate::state_backend::extent_alloc::GrantedExtent;
        let ext = |lo: u64, len: u64, phys: u64| GrantedExtent {
            logical_offset: lo,
            length: len,
            physical_offset: phys,
            generation: 1,
            committed: true,
            needs_scrub: false,
        };
        // Window [4096, 4096+24576); committed extents [0,8192) (clipped)
        // and [16384, 20480) — leading part-overlap, interior hole,
        // trailing hole.
        let segs = CompoundDispatcher::scsi_read_segments(
            &[ext(0, 8192, 100_000), ext(16384, 4096, 200_000)],
            4096,
            24576,
        );
        let flat: Vec<(u64, u64, u64, u32)> = segs
            .iter()
            .map(|s| (s.file_offset, s.length, s.storage_offset, s.state))
            .collect();
        assert_eq!(
            flat,
            vec![
                (4096, 4096, 104_096, 1), // clipped READ_DATA, phys shifted
                (8192, 8192, 0, 3),       // interior hole
                (16384, 4096, 200_000, 1),
                (20480, 8192, 0, 3),      // trailing hole
            ]
        );
        // Contiguity — the exact thing verify_extent polices.
        let mut cursor = 4096;
        for (off, len, _, state) in &flat {
            assert_eq!(*off, cursor, "gapless tiling");
            assert_ne!(*state, 0, "no RW_DATA in a read layout");
            assert_ne!(*state, 2, "no INVALID_DATA in a read layout");
            cursor = off + len;
        }
        assert_eq!(cursor, 4096 + 24576, "window fully covered");

        // Empty file: the whole window is one NONE_DATA hole.
        let segs = CompoundDispatcher::scsi_read_segments(&[], 0, 4096);
        assert_eq!(segs.len(), 1);
        assert_eq!((segs[0].file_offset, segs[0].length, segs[0].state), (0, 4096, 3));
    }

    /// A7 (v1): LINK is refused while the tier is on — the tier keys
    /// objects by single-path identity, and a second hard link would
    /// let eviction/hydration corrupt through the other name.
    #[tokio::test]
    async fn link_refused_while_tier_enabled() {
        // Capture is process-global and keyed by (dev, ino), and TempDir
        // inodes are reused, so a test that enables it and then touches
        // files collides with whatever tier rig is running beside it.
        // `capture::test_exclusive` says so itself: "Every test that
        // queues OR drains must take this — not just the tier ones."
        let _excl = crate::tier::capture::test_exclusive();
        crate::tier::capture::force_enable();
        let (d, _temp) = create_test_dispatcher();
        let mut ctx = CompoundContext::new(2);
        let res = d
            .dispatch_operation(
                crate::nfs::v4::compound::Operation::Link("second-name".to_string()),
                &mut ctx,
            )
            .await;
        match res {
            OperationResult::Link(status, _) => assert_eq!(
                status,
                Nfs4Status::NotSupp,
                "LINK must refuse before touching any filehandle"
            ),
            other => panic!("expected a Link result, got {:?}", other),
        }
    }

    // ── Slice 5: the MDS posture (design §3/§4 rule 6/§5.2 site 9) ──

    /// A callback-ready session for `client_id` with a live back-channel
    /// writer, so grant rule 7 passes and the grant decision is the
    /// posture's alone.
    async fn ready_session(
        d: &CompoundDispatcher,
        client_id: u64,
    ) -> crate::nfs::v4::protocol::SessionId {
        use crate::nfs::v4::compound::CallbackSecParms;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (conn, acc) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let (_r, w) = conn.unwrap().into_split();
        std::mem::forget(acc.unwrap());
        let writer = crate::nfs::v4::back_channel::BackChannelWriter::new(
            tokio::io::BufWriter::new(w),
        );
        let s = d.state_mgr.sessions.create_session(
            client_id, 0, 0, 65536, 65536, 16384, 16, 16, 0x40000000,
            Some(CallbackSecParms::None), 1,
        );
        d.state_mgr.sessions.set_back_chan_maxops(&s.session_id, 2);
        d.back_channels.insert(s.session_id, vec![writer]);
        s.session_id
    }

    fn read_open(owner: &[u8], file: &str) -> Operation {
        Operation::Open {
            seqid: 0,
            share_access: 1,
            share_deny: 0,
            owner: owner.to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: None,
                attrmask: Vec::new(),
            },
            claim: crate::nfs::v4::compound::OpenClaim {
                claim_type: 0,
                file: file.to_string(),
                delegate_type: None,
                delegate_stateid: None,
            },
        }
    }

    /// OPEN(read) as `sid`'s client; Some(delegation stateid) if granted.
    async fn open_read(
        d: &CompoundDispatcher,
        sid: crate::nfs::v4::protocol::SessionId,
        owner: &[u8],
        file: &str,
    ) -> Option<StateId> {
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(sid);
        let put = d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        match d.dispatch_operation(read_open(owner, file), &mut ctx).await {
            OperationResult::Open(Nfs4Status::Ok, Some(res)) => match res.delegation {
                Some(crate::nfs::v4::compound::Delegation::Read { stateid }) => Some(stateid),
                _ => None,
            },
            other => panic!("expected an OPEN, got {other:?}"),
        }
    }

    /// The posture and its rule are ONE wiring step: a dispatcher
    /// with a pNFS handler has both, one without has neither. Without
    /// the probe the rule fails closed and every grant is refused —
    /// silently, the way the missing recall machinery was.
    #[test]
    fn an_mds_posture_dispatcher_installs_the_layout_probe_with_its_posture() {
        let (d, _t) = create_test_dispatcher_pnfs(&[], crate::pnfs::FallbackIoDisposition::Serve);
        assert!(d.state_mgr.pnfs_posture());
        assert!(
            d.state_mgr.layout_probe_installed(),
            "MDS posture without rule 6's oracle refuses every grant with no visible cause"
        );
        let (plain, _t2) = create_test_dispatcher();
        assert!(!plain.state_mgr.pnfs_posture());
        assert!(!plain.state_mgr.layout_probe_installed());
    }

    /// FLINT_NFS_DELEGATIONS alone does not grant on an MDS; the
    /// posture needs FLINT_NFS_DELEGATIONS_PNFS too, and the refusal is
    /// counted under its own reason so a rig against the MDS binary can
    /// tell "posture" from "machinery missing".
    #[tokio::test]
    async fn the_mds_posture_needs_its_own_flag_to_grant() {
        let _flag = crate::nfs::v4::state::with_delegations_pnfs(true, false);
        let (d, t) = create_test_dispatcher_pnfs(&[], crate::pnfs::FallbackIoDisposition::Serve);
        std::fs::write(t.path().join("warm.txt"), b"warm").unwrap();
        d.state_mgr.leases.end_grace();
        d.state_mgr.install_recall_spawner(Arc::new(|_| {}));
        let sid = ready_session(&d, 71).await;

        assert!(open_read(&d, sid, b"r1", "warm.txt").await.is_none(), "PNFS flag off ⇒ NONE");
        assert_eq!(d.state_mgr.delegations.refusal_count_named("posture"), 1);
        assert_eq!(d.state_mgr.delegations.grants_total(), 0);

        // Flip the posture flag inside the held lock (see the note on
        // re-entrancy in the grant test above).
        crate::nfs::v4::state::override_pnfs_delegations_enabled(Some(true));
        assert!(
            open_read(&d, sid, b"r2", "warm.txt").await.is_some(),
            "both flags on ⇒ the MDS grants"
        );
        assert_eq!(d.state_mgr.delegations.refusal_count_named("posture"), 1, "no second refusal");
        assert_eq!(d.state_mgr.delegations.grants_total(), 1);
    }

    /// Grant rule 6, through the real OPEN path: a write-capable layout
    /// held by ANOTHER client refuses the grant (a DS-path writer's
    /// bytes never cross the MDS, so no fence could recall in time);
    /// the requester's own layout does not; and a returned layout lets
    /// the next OPEN through.
    #[tokio::test]
    async fn a_foreign_write_capable_layout_refuses_the_grant() {
        let _flag = crate::nfs::v4::state::with_delegations_pnfs(true, true);
        let temp_dir = TempDir::new().unwrap();
        let export_path = temp_dir.path().canonicalize().unwrap();
        std::fs::write(export_path.join("warm.txt"), b"warm").unwrap();
        let fake = FakePnfs::new_concrete(&[], crate::pnfs::FallbackIoDisposition::Serve);
        let d = CompoundDispatcher::new_with_pnfs(
            Arc::new(FileHandleManager::new(export_path)),
            Arc::new(StateManager::new_in_memory("")),
            Arc::new(LockManager::new()),
            Some(Arc::clone(&fake) as Arc<dyn crate::pnfs::PnfsOperations>),
        );
        d.state_mgr.leases.end_grace();
        d.state_mgr.install_recall_spawner(Arc::new(|_| {}));
        let sid = ready_session(&d, 71).await;

        // Client 99 holds an RW layout on the file.
        fake.write_holders.lock().unwrap().insert("warm.txt".into(), vec![99]);
        assert!(open_read(&d, sid, b"a", "warm.txt").await.is_none(), "foreign RW layout ⇒ NONE");
        assert_eq!(
            d.state_mgr.delegations.refusal_count(crate::nfs::v4::state::GrantRefusal::Precheck),
            1,
            "rule 6 refuses under the entry lock, as a precheck"
        );
        // Only the requester holds one: no conflict.
        fake.write_holders.lock().unwrap().insert("warm.txt".into(), vec![71]);
        let own = open_read(&d, sid, b"b", "warm.txt").await;
        assert!(own.is_some(), "the requester's own layout is not a conflict");
        d.dispatch_operation(
            Operation::DelegReturn { stateid: own.unwrap() },
            &mut {
                let mut c = CompoundContext::new(1);
                c.session_id = Some(sid);
                c
            },
        )
        .await;
        // Layout returned: grants flow.
        fake.write_holders.lock().unwrap().clear();
        assert!(open_read(&d, sid, b"c", "warm.txt").await.is_some());
        // ANTI-VACUITY: the refusal above was rule 6's, not some other
        // gate's — the identical OPEN with a foreign holder refuses again.
        fake.write_holders.lock().unwrap().insert("warm.txt".into(), vec![5]);
        assert!(open_read(&d, sid, b"d", "warm.txt").await.is_none());
    }

    /// Conflict site 9: a write-capable LAYOUTGET on a delegated file
    /// recalls the holder and answers LAYOUTTRYLATER; a READ LAYOUTGET
    /// does not touch the delegation at all; after DELEGRETURN the RW
    /// request passes the fence.
    #[tokio::test]
    async fn a_write_capable_layoutget_on_a_delegated_file_recalls_and_answers_trylater() {
        let _flag = crate::nfs::v4::state::with_delegations_pnfs(true, true);
        let (d, t) = create_test_dispatcher_pnfs(&[], crate::pnfs::FallbackIoDisposition::Serve);
        let export = t.path().canonicalize().unwrap();
        std::fs::write(export.join("warm.txt"), b"warm").unwrap();
        d.state_mgr.leases.end_grace();
        let captured: Arc<std::sync::Mutex<Vec<crate::nfs::v4::state::RecallOrder>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        d.state_mgr
            .install_recall_spawner(Arc::new(move |orders| cap.lock().unwrap().extend(orders)));
        let s_holder = ready_session(&d, 71).await;
        let deleg = open_read(&d, s_holder, b"h", "warm.txt")
            .await
            .expect("precondition: the holder is granted");

        // Client 72 asks for layouts on the same file.
        let s_writer = d.state_mgr.sessions.create_session(72, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let fh = d.file_handler.fh_manager().path_to_filehandle(&export.join("warm.txt")).unwrap();
        let layoutget = |iomode: u32| Operation::LayoutGet {
            signal_layout_avail: false,
            layout_type: 1,
            iomode,
            offset: 0,
            length: u64::MAX,
            minlength: 4096,
            stateid: StateId { seqid: 0, other: [0; 12] },
            maxcount: 65536,
        };
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s_writer.session_id);
        ctx.current_fh = Some(fh.clone());

        // READ layout: not a conflict; the fake refuses layouts, and
        // that refusal — not TRYLATER — is what comes back.
        let r = d.dispatch_operation(layoutget(1), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None)), "{r:?}");
        assert!(captured.lock().unwrap().is_empty(), "a READ layout recalls nothing");

        // RW layout: recall + LAYOUTTRYLATER.
        let r = d.dispatch_operation(layoutget(2), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutTrylater, None)), "{r:?}");
        assert_eq!(captured.lock().unwrap().len(), 1, "exactly one recall order");
        assert_eq!(captured.lock().unwrap()[0].stateid, deleg);
        assert_eq!(d.state_mgr.delegations.meter().delay_count("layoutget_rw"), 1);
        // ANY is not an iomode a layout is granted in: BADIOMODE, and
        // no second recall.
        let r = d.dispatch_operation(layoutget(3), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::BadIoMode, None)), "{r:?}");
        assert_eq!(captured.lock().unwrap().len(), 1, "single-flight");

        // The holder returns; the fence lifts and the RW request reaches
        // the handler (whose refusal is the fake's, proving it got there).
        let mut hctx = CompoundContext::new(1);
        hctx.session_id = Some(s_holder);
        let r = d.dispatch_operation(Operation::DelegReturn { stateid: deleg }, &mut hctx).await;
        assert!(matches!(r, OperationResult::DelegReturn(Nfs4Status::Ok)));
        let r = d.dispatch_operation(layoutget(2), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None)), "{r:?}");
    }

    /// A PnfsOperations that GRANTS a one-DS files layout and counts its
    /// LAYOUTGETs, so a test can tell a grant from a refusal and see
    /// whether a refusal came from the handler or before it.
    struct GrantingPnfs {
        layoutgets: std::sync::atomic::AtomicUsize,
        /// What `gss_unready_data_servers` answers.
        unready: std::sync::Mutex<Vec<String>>,
    }

    #[tonic::async_trait]
    impl crate::pnfs::PnfsOperations for GrantingPnfs {
        fn gss_unready_data_servers(&self) -> Vec<String> {
            self.unready.lock().unwrap().clone()
        }

        fn layoutget(
            &self,
            args: crate::pnfs::mds::operations::LayoutGetArgs,
        ) -> Result<
            crate::pnfs::mds::operations::LayoutGetResult,
            crate::pnfs::mds::operations::LayoutGetError,
        > {
            self.layoutgets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::pnfs::mds::operations::LayoutGetResult {
                return_on_close: false,
                stateid: [7; 16],
                layouts: vec![crate::pnfs::mds::operations::Layout {
                    offset: 0,
                    length: u64::MAX,
                    iomode: args.iomode,
                    layout_type: args.layout_type,
                    segments: vec![crate::pnfs::mds::layout::LayoutSegment {
                        offset: 0,
                        length: u64::MAX,
                        iomode: args.iomode,
                        device_id: "ds-0".into(),
                        stripe_index: 0,
                        pattern_offset: 0,
                    }],
                    stripe_unit: 65536,
                    device_id_bin: [1; 16],
                    file_id: 42,
                    stripe_width: 1,
                }],
            })
        }

        fn getdeviceinfo(
            &self,
            _args: crate::pnfs::mds::operations::GetDeviceInfoArgs,
        ) -> Result<
            crate::pnfs::mds::operations::GetDeviceInfoResult,
            crate::pnfs::mds::operations::GetDeviceInfoError,
        > {
            Err(crate::pnfs::mds::operations::GetDeviceInfoError::NoEnt)
        }

        fn layoutreturn(
            &self,
            _args: crate::pnfs::mds::operations::LayoutReturnArgs,
        ) -> Result<Option<[u8; 16]>, crate::pnfs::mds::operations::LayoutReturnError> {
            Ok(None)
        }

        fn write_layout_holders(&self, _file_key: &str) -> Vec<u64> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn keyed_layouts_carry_data_server_handles_signed_for_the_asking_node() {
        use crate::nfs::v4::state::client::ExchangeIdOutcome;
        const K: &str = "1:000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let keys = crate::pnfs::ds_fh::FhKeys::from_values(Some(K), None).unwrap().unwrap();
        let t = TempDir::new().unwrap();
        let export = t.path().canonicalize().unwrap();
        let pnfs = Arc::new(GrantingPnfs { layoutgets: Default::default(), unready: Default::default() });
        let d = CompoundDispatcher::new_with_pnfs(
            Arc::new(FileHandleManager::new(export.clone())),
            Arc::new(StateManager::new_in_memory("")),
            Arc::new(LockManager::new()),
            Some(Arc::clone(&pnfs) as Arc<dyn crate::pnfs::PnfsOperations>),
        )
        .with_ds_fh_keys(Some(keys.clone()));
        std::fs::write(export.join("f"), b"data").unwrap();
        d.state_mgr.leases.end_grace();
        // A session of a client made by w1's machine key.
        let client_id = match d.state_mgr.clients.exchange_id(b"w1".to_vec(), 1, 0, b"gss:nfs/w1.corp@CORP".to_vec()) {
            ExchangeIdOutcome::NewUnconfirmed { client_id, .. } => client_id,
            other => panic!("{other:?}"),
        };
        let s = d.state_mgr.sessions.create_session(client_id, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let mut ctx = CompoundContext::with_principal(1, b"gss:nfs/w1.corp@CORP".to_vec());
        ctx.session_id = Some(s.session_id);
        ctx.current_fh = Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());
        let op = Operation::LayoutGet {
            signal_layout_avail: false,
            layout_type: 1,
            iomode: 2,
            offset: 0,
            length: u64::MAX,
            minlength: 4096,
            stateid: StateId { seqid: 0, other: [0; 12] },
            maxcount: 65536,
        };
        let OperationResult::LayoutGet(Nfs4Status::Ok, Some(body)) = d.dispatch_operation(op, &mut ctx).await else {
            panic!("no layout");
        };
        // LAYOUTGET4resok: return_on_close, stateid, one layout4: offset,
        // length, iomode, type, then the nfsv4_1_file_layout4 opaque.
        let mut dec = crate::nfs::xdr::XdrDecoder::new(body);
        dec.decode_bool().unwrap();
        dec.decode_fixed_opaque(16).unwrap();
        assert_eq!(dec.decode_u32().unwrap(), 1);
        dec.decode_u64().unwrap();
        dec.decode_u64().unwrap();
        dec.decode_u32().unwrap();
        assert_eq!(dec.decode_u32().unwrap(), 1, "files layout");
        let mut l = crate::nfs::xdr::XdrDecoder::new(dec.decode_opaque().unwrap());
        l.decode_fixed_opaque(16).unwrap(); // deviceid
        l.decode_u32().unwrap(); // nfl_util
        l.decode_u32().unwrap(); // first stripe index
        l.decode_u64().unwrap(); // pattern offset
        assert_eq!(l.decode_u32().unwrap(), 1, "one handle per slot");
        let fh = l.decode_opaque().unwrap();
        assert_eq!(fh[0], crate::pnfs::ds_fh::VERSION);
        assert_eq!(
            keys.verify(&fh, b"w1.corp"),
            Some((42, 0, crate::pnfs::ds_fh::volume_tag("f"))),
            "file 42, stripe 0, in volume f (its first path component), for w1"
        );
        assert_eq!(keys.verify(&fh, b"w2.corp"), None, "not for another node");
    }

    /// The range on the wire, through the real MDS handler: a one-page
    /// READ or RW request (what Linux sends once the file has cached
    /// pages, or while it already holds a layout for it) is answered
    /// `[0, NFS4_UINT64_MAX)`.
    #[tokio::test]
    async fn layouts_go_out_whole_file_for_read_and_rw() {
        use crate::pnfs::mds::device::{DeviceInfo, DeviceRegistry};
        use crate::pnfs::mds::layout::LayoutManager;
        let t = TempDir::new().unwrap();
        let export = t.path().canonicalize().unwrap();
        let registry = Arc::new(DeviceRegistry::new());
        for id in ["ds-1", "ds-2"] {
            registry.register(DeviceInfo::new(id.into(), format!("{id}:2049"), vec![])).unwrap();
        }
        let mgr = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            crate::pnfs::config::LayoutPolicy::Stripe,
            8 << 20,
            crate::state_backend::memory_backend(),
        ));
        let handler =
            crate::pnfs::mds::operations::PnfsOperationHandler::new(mgr, registry, "/data/exports".into());
        let d = CompoundDispatcher::new_with_pnfs(
            Arc::new(FileHandleManager::new(export.clone())),
            Arc::new(StateManager::new_in_memory("")),
            Arc::new(LockManager::new()),
            Some(Arc::new(handler) as Arc<dyn crate::pnfs::PnfsOperations>),
        );
        std::fs::write(export.join("f"), b"").unwrap();
        d.state_mgr.leases.end_grace();
        let s = d.state_mgr.sessions.create_session(73, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s.session_id);
        ctx.current_fh = Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());

        // LAYOUTGET4resok up to the first layout4's iomode and type.
        async fn range_on_the_wire(
            d: &CompoundDispatcher,
            ctx: &mut CompoundContext,
            iomode: u32,
            offset: u64,
            length: u64,
        ) -> (u64, u64, u32) {
            let op = Operation::LayoutGet {
                signal_layout_avail: false,
                layout_type: 1,
                iomode,
                offset,
                length,
                minlength: 4096,
                stateid: StateId { seqid: 0, other: [0; 12] },
                maxcount: 65536,
            };
            let r = d.dispatch_operation(op, ctx).await;
            let OperationResult::LayoutGet(Nfs4Status::Ok, Some(body)) = r else {
                panic!("no layout: {r:?}");
            };
            let mut dec = crate::nfs::xdr::XdrDecoder::new(body);
            dec.decode_bool().unwrap(); // return_on_close
            dec.decode_fixed_opaque(16).unwrap(); // stateid
            assert_eq!(dec.decode_u32().unwrap(), 1, "one layout4");
            let range = (dec.decode_u64().unwrap(), dec.decode_u64().unwrap());
            let iomode = dec.decode_u32().unwrap();
            assert_eq!(dec.decode_u32().unwrap(), 1, "files layout");
            (range.0, range.1, iomode)
        }

        assert_eq!(
            range_on_the_wire(&d, &mut ctx, 1, 55_287_808, 4096).await,
            (0, u64::MAX, 1),
            "READ: whole file"
        );
        assert_eq!(
            range_on_the_wire(&d, &mut ctx, 2, 40 << 20, 4096).await,
            (0, u64::MAX, 2),
            "RW: whole file"
        );
    }

    /// LAYOUTGET's iomode is READ or RW. ANY "MUST" be refused
    /// NFS4ERR_BADIOMODE (RFC 8881 §18.43.3), as is anything that is not
    /// an iomode at all. The fake handler refuses every layout
    /// LAYOUTUNAVAIL, so BADIOMODE coming back shows the request never
    /// reached it.
    #[tokio::test]
    async fn a_layoutget_for_iomode_any_is_badiomode() {
        let (d, t) = create_test_dispatcher_pnfs(&[], crate::pnfs::FallbackIoDisposition::Serve);
        let export = t.path().canonicalize().unwrap();
        std::fs::write(export.join("f"), b"x").unwrap();
        d.state_mgr.leases.end_grace();
        let s = d.state_mgr.sessions.create_session(74, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s.session_id);
        ctx.current_fh = Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());
        for (iomode, want) in [
            (1, Nfs4Status::LayoutUnavail),
            (2, Nfs4Status::LayoutUnavail),
            (3, Nfs4Status::BadIoMode),
            (0, Nfs4Status::BadIoMode),
            (4, Nfs4Status::BadIoMode),
        ] {
            let op = Operation::LayoutGet {
                signal_layout_avail: false,
                layout_type: 1,
                iomode,
                offset: 0,
                length: u64::MAX,
                minlength: 4096,
                stateid: StateId { seqid: 0, other: [0; 12] },
                maxcount: 65536,
            };
            let r = d.dispatch_operation(op, &mut ctx).await;
            assert!(
                matches!(&r, OperationResult::LayoutGet(s, None) if *s == want),
                "iomode {iomode}: {r:?}"
            );
        }
    }

    /// The stateid on the wire, through the real MDS handler: an RW
    /// LAYOUTGET presenting the layout stateid a READ one got back is
    /// answered with the same `other` and the next seqid, which Linux
    /// takes as the layout it holds, extended. A seqid the server never
    /// handed out is NFS4ERR_BAD_STATEID.
    #[tokio::test]
    async fn a_holders_layoutget_gets_its_own_stateid_back() {
        use crate::pnfs::mds::device::{DeviceInfo, DeviceRegistry};
        use crate::pnfs::mds::layout::LayoutManager;
        let t = TempDir::new().unwrap();
        let export = t.path().canonicalize().unwrap();
        let registry = Arc::new(DeviceRegistry::new());
        for id in ["ds-1", "ds-2"] {
            registry.register(DeviceInfo::new(id.into(), format!("{id}:2049"), vec![])).unwrap();
        }
        let mgr = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            crate::pnfs::config::LayoutPolicy::Stripe,
            8 << 20,
            crate::state_backend::memory_backend(),
        ));
        let handler =
            crate::pnfs::mds::operations::PnfsOperationHandler::new(mgr, registry, "/data/exports".into());
        let d = CompoundDispatcher::new_with_pnfs(
            Arc::new(FileHandleManager::new(export.clone())),
            Arc::new(StateManager::new_in_memory("")),
            Arc::new(LockManager::new()),
            Some(Arc::new(handler) as Arc<dyn crate::pnfs::PnfsOperations>),
        );
        std::fs::write(export.join("f"), b"").unwrap();
        d.state_mgr.leases.end_grace();
        let s = d.state_mgr.sessions.create_session(73, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s.session_id);
        ctx.current_fh = Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());

        // The status, and on NFS4_OK the reply's stateid and first iomode.
        async fn layoutget(
            d: &CompoundDispatcher,
            ctx: &mut CompoundContext,
            iomode: u32,
            stateid: StateId,
        ) -> (Nfs4Status, Option<(StateId, u32)>) {
            let op = Operation::LayoutGet {
                signal_layout_avail: false,
                layout_type: 1,
                iomode,
                offset: 8 << 20,
                length: 4096,
                minlength: 4096,
                stateid,
                maxcount: 65536,
            };
            match d.dispatch_operation(op, ctx).await {
                OperationResult::LayoutGet(Nfs4Status::Ok, Some(body)) => {
                    let mut dec = crate::nfs::xdr::XdrDecoder::new(body);
                    dec.decode_bool().unwrap(); // return_on_close
                    let sid = dec.decode_fixed_opaque(16).unwrap();
                    assert_eq!(dec.decode_u32().unwrap(), 1, "one layout4");
                    dec.decode_u64().unwrap();
                    dec.decode_u64().unwrap();
                    let iomode = dec.decode_u32().unwrap();
                    let mut other = [0u8; 12];
                    other.copy_from_slice(&sid[4..16]);
                    let seqid = u32::from_be_bytes([sid[0], sid[1], sid[2], sid[3]]);
                    (Nfs4Status::Ok, Some((StateId { seqid, other }, iomode)))
                }
                OperationResult::LayoutGet(status, _) => (status, None),
                r => panic!("not a LAYOUTGET result: {r:?}"),
            }
        }

        let open = StateId { seqid: 1, other: [0x0e; 12] };
        let (status, read) = layoutget(&d, &mut ctx, 1, open).await;
        let (read, _) = read.unwrap_or_else(|| panic!("READ: {status:?}"));
        assert_eq!(read.seqid, 1);
        assert_ne!(read.other, open.other, "a layout stateid of its own");

        let (status, rw) = layoutget(&d, &mut ctx, 2, read).await;
        let (rw, iomode) = rw.unwrap_or_else(|| panic!("RW: {status:?}"));
        assert_eq!((rw.other, rw.seqid, iomode), (read.other, 2, 2), "the same layout, seqid bumped, RW");

        let ahead = StateId { seqid: 9, other: read.other };
        assert_eq!(layoutget(&d, &mut ctx, 2, ahead).await.0, Nfs4Status::BadStateId);

        // The writer's close: RW returned, READ kept. The reply carries
        // the stateid the READ segments are still held under.
        let ret = |iomode, stateid| Operation::LayoutReturn {
            reclaim: false,
            layout_type: 1,
            iomode,
            return_body: crate::nfs::v4::compound::LayoutReturn4Body::File {
                offset: 0,
                length: u64::MAX,
                stateid,
                body: Default::default(),
            },
        };
        let r = d.dispatch_operation(ret(2, rw), &mut ctx).await;
        let OperationResult::LayoutReturn(Nfs4Status::Ok, Some(kept)) = &r else {
            panic!("RW return: {r:?}");
        };
        let kept = *kept;
        assert_eq!((kept.other, kept.seqid), (read.other, 3));
        // layoutreturn_stateid on the wire: lrs_present TRUE, then it.
        let mut enc = crate::nfs::xdr::XdrEncoder::new();
        CompoundResponse::encode_result(&mut enc, r);
        let mut dec = crate::nfs::xdr::XdrDecoder::new(enc.finish());
        assert_eq!(dec.decode_u32().unwrap(), 51, "LAYOUTRETURN");
        assert_eq!(dec.decode_u32().unwrap(), 0, "NFS4_OK");
        assert!(dec.decode_bool().unwrap(), "lrs_present");
        assert_eq!(dec.decode_u32().unwrap(), 3, "seqid");
        assert_eq!(&dec.decode_fixed_opaque(12).unwrap()[..], &read.other[..]);

        let r = d.dispatch_operation(ret(1, kept), &mut ctx).await;
        assert!(
            matches!(r, OperationResult::LayoutReturn(Nfs4Status::Ok, None)),
            "the last segments returned: no stateid back, {r:?}"
        );
    }

    #[tokio::test]
    async fn gss_callers_get_layouts_only_while_every_data_server_refuses_auth_sys() {
        let t = TempDir::new().unwrap();
        let export = t.path().canonicalize().unwrap();
        let pnfs = Arc::new(GrantingPnfs { layoutgets: Default::default(), unready: Default::default() });
        let d = CompoundDispatcher::new_with_pnfs(
            Arc::new(FileHandleManager::new(export.clone())),
            Arc::new(StateManager::new_in_memory("")),
            Arc::new(LockManager::new()),
            Some(Arc::clone(&pnfs) as Arc<dyn crate::pnfs::PnfsOperations>),
        )
        .with_gss_layouts_withheld(false);
        std::fs::write(export.join("f"), b"data").unwrap();
        d.state_mgr.leases.end_grace();
        let layoutget = || Operation::LayoutGet {
            signal_layout_avail: false,
            layout_type: 1,
            iomode: 2,
            offset: 0,
            length: u64::MAX,
            minlength: 4096,
            stateid: StateId { seqid: 0, other: [0; 12] },
            maxcount: 65536,
        };
        let get = |principal: &'static [u8]| {
            let s = d.state_mgr.sessions.create_session(9, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
            let mut ctx = CompoundContext::with_principal(1, principal.to_vec());
            ctx.session_id = Some(s.session_id);
            ctx.current_fh = Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());
            let op = layoutget();
            let d = &d;
            async move { d.dispatch_operation(op, &mut ctx).await }
        };
        // Every DS ready: Kerberos callers get layouts.
        let r = get(b"gss:host/w1@CORP").await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");
        // One DS without Kerberos or a floor: none for Kerberos callers ...
        *pnfs.unready.lock().unwrap() = vec!["ds-2".into()];
        let r = get(b"gss:host/w1@CORP").await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None)), "{r:?}");
        let r = get(b"gss:alice@CORP").await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None)), "{r:?}");
        // ... while AUTH_SYS callers keep theirs.
        let r = get(b"sys:w1:0").await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");
        // It comes back with the DS.
        pnfs.unready.lock().unwrap().clear();
        let r = get(b"gss:host/w1@CORP").await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");
    }

    /// pNFS Kerberos, Phase 1 (option B): with layouts withheld, a
    /// LAYOUTGET from an RPCSEC_GSS call answers LAYOUTUNAVAIL without
    /// reaching the handler (no placement is minted), an AUTH_SYS call
    /// on the same session still gets its layout, and with the knob off
    /// (`FLINT_PNFS_LAYOUTS_FOR_GSS`, or no keytab) the GSS call gets one
    /// too. A GSS LAYOUTCOMMIT, having no layout, is refused and leaves
    /// the size alone.
    #[tokio::test]
    async fn gss_callers_get_no_files_layout_when_withheld() {
        let build = |withheld: bool| {
            let t = TempDir::new().unwrap();
            let export = t.path().canonicalize().unwrap();
            let pnfs = Arc::new(GrantingPnfs { layoutgets: Default::default(), unready: Default::default() });
            let d = CompoundDispatcher::new_with_pnfs(
                Arc::new(FileHandleManager::new(export.clone())),
                Arc::new(StateManager::new_in_memory("")),
                Arc::new(LockManager::new()),
                Some(Arc::clone(&pnfs) as Arc<dyn crate::pnfs::PnfsOperations>),
            )
            .with_gss_layouts_withheld(withheld);
            std::fs::write(export.join("f"), b"data").unwrap();
            d.state_mgr.leases.end_grace();
            (d, pnfs, export, t)
        };
        let layoutget = |iomode: u32| Operation::LayoutGet {
            signal_layout_avail: false,
            layout_type: 1,
            iomode,
            offset: 0,
            length: u64::MAX,
            minlength: 4096,
            stateid: StateId { seqid: 0, other: [0; 12] },
            maxcount: 65536,
        };
        let ctx_for = |d: &CompoundDispatcher, export: &std::path::Path, principal: &[u8]| {
            let s = d.state_mgr.sessions.create_session(9, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
            let mut ctx = CompoundContext::with_principal(1, principal.to_vec());
            ctx.session_id = Some(s.session_id);
            ctx.current_fh =
                Some(d.file_handler.fh_manager().path_to_filehandle(&export.join("f")).unwrap());
            ctx
        };
        let calls = |p: &Arc<GrantingPnfs>| p.layoutgets.load(std::sync::atomic::Ordering::SeqCst);

        let (d, pnfs, export, _t) = build(true);
        // GSS (krb5i/krb5p alike: the flavor decides, not the service).
        for principal in [&b"gss:host/w1.corp@CORP"[..], &b"gss:alice@CORP"[..]] {
            for iomode in [1, 2] {
                let mut ctx = ctx_for(&d, &export, principal);
                let r = d.dispatch_operation(layoutget(iomode), &mut ctx).await;
                assert!(
                    matches!(r, OperationResult::LayoutGet(Nfs4Status::LayoutUnavail, None)),
                    "{principal:?} iomode {iomode}: {r:?}"
                );
            }
        }
        assert_eq!(calls(&pnfs), 0, "withheld before the handler: nothing minted");
        // AUTH_SYS: a layout, exactly as before.
        let mut ctx = ctx_for(&d, &export, b"sys:w1:0");
        let r = d.dispatch_operation(layoutget(2), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");
        assert_eq!(calls(&pnfs), 1);
        // AUTH_NONE (empty principal) is not GSS either.
        let mut ctx = ctx_for(&d, &export, b"");
        let r = d.dispatch_operation(layoutget(1), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");

        // LAYOUTCOMMIT from GSS: no layout, so BADLAYOUT, size untouched.
        let commit = || Operation::LayoutCommit {
            offset: 0,
            length: u64::MAX,
            reclaim: false,
            stateid: StateId { seqid: 0, other: [0; 12] },
            last_write_offset: Some(1 << 20),
            time_modify: None,
            layout_type: 1,
            layoutupdate: Bytes::new(),
        };
        let mut ctx = ctx_for(&d, &export, b"gss:alice@CORP");
        let r = d.dispatch_operation(commit(), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutCommit(Nfs4Status::BadLayout, _)), "{r:?}");
        assert_eq!(std::fs::metadata(export.join("f")).unwrap().len(), 4, "size untouched");

        // Knob on (or no keytab): the GSS caller gets its layout, and its
        // commit is applied as any other.
        let (d, pnfs, export, _t) = build(false);
        let mut ctx = ctx_for(&d, &export, b"gss:alice@CORP");
        let r = d.dispatch_operation(layoutget(2), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutGet(Nfs4Status::Ok, Some(_))), "{r:?}");
        assert_eq!(calls(&pnfs), 1);
        let mut ctx = ctx_for(&d, &export, b"gss:alice@CORP");
        let r = d.dispatch_operation(commit(), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutCommit(Nfs4Status::Ok, _)), "{r:?}");
    }

    /// The LAYOUTCOMMIT lane: it moves size/mtime/change on the MDS for
    /// bytes written on the DSes, and it is fenced like every other
    /// mutation — a foreign holder is recalled and the commit DELAYed.
    #[tokio::test]
    async fn layoutcommit_on_a_delegated_file_recalls_and_delays() {
        let _flag = crate::nfs::v4::state::with_delegations_pnfs(true, true);
        let (d, t) = create_test_dispatcher_pnfs(&[], crate::pnfs::FallbackIoDisposition::Serve);
        let export = t.path().canonicalize().unwrap();
        std::fs::write(export.join("warm.txt"), b"warm").unwrap();
        d.state_mgr.leases.end_grace();
        let captured: Arc<std::sync::Mutex<Vec<crate::nfs::v4::state::RecallOrder>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        d.state_mgr
            .install_recall_spawner(Arc::new(move |orders| cap.lock().unwrap().extend(orders)));
        let s_holder = ready_session(&d, 71).await;
        let deleg = open_read(&d, s_holder, b"h", "warm.txt").await.expect("granted");

        let s_writer = d.state_mgr.sessions.create_session(72, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 1);
        let fh = d.file_handler.fh_manager().path_to_filehandle(&export.join("warm.txt")).unwrap();
        let commit = || Operation::LayoutCommit {
            offset: 0,
            length: u64::MAX,
            reclaim: false,
            stateid: StateId { seqid: 0, other: [0; 12] },
            last_write_offset: Some(4095),
            time_modify: None,
            layout_type: 1,
            layoutupdate: Bytes::new(),
        };
        let mut ctx = CompoundContext::new(1);
        ctx.session_id = Some(s_writer.session_id);
        ctx.current_fh = Some(fh.clone());

        let r = d.dispatch_operation(commit(), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutCommit(Nfs4Status::Delay, None)), "{r:?}");
        assert_eq!(captured.lock().unwrap().len(), 1);
        assert_eq!(captured.lock().unwrap()[0].stateid, deleg);
        assert_eq!(d.state_mgr.delegations.meter().delay_count("layoutcommit"), 1);
        assert_eq!(
            std::fs::metadata(export.join("warm.txt")).unwrap().len(),
            4,
            "a DELAYed commit must not have extended the stub"
        );

        let mut hctx = CompoundContext::new(1);
        hctx.session_id = Some(s_holder);
        d.dispatch_operation(Operation::DelegReturn { stateid: deleg }, &mut hctx).await;
        let r = d.dispatch_operation(commit(), &mut ctx).await;
        assert!(matches!(r, OperationResult::LayoutCommit(Nfs4Status::Ok, _)), "{r:?}");
        assert_eq!(std::fs::metadata(export.join("warm.txt")).unwrap().len(), 4096, "now it extends");
    }

    // ───────────── F70: a read-only export is enforced by the SERVER ─────────────
    //
    // Until 2026-09-28 `NfsConfig.read_only` was carried from the CSI
    // controller into this process and never read. A ROX volume was
    // read-only only because kubelet asked the client to mount `ro`; a pod
    // without `readOnly: true`, a hand mount, or a client in another
    // cluster wrote through it. These tests pin the server's own refusal.

    fn null_stateid() -> StateId {
        StateId { seqid: 0, other: [0u8; 12] }
    }

    fn create_attrs() -> crate::nfs::v4::operations::fileops::Fattr4 {
        crate::nfs::v4::operations::fileops::Fattr4 { attrmask: Vec::new(), attr_vals: Vec::new() }
    }

    fn open_op(share_access: u32, create: bool, file: &str) -> Operation {
        Operation::Open {
            seqid: 0,
            share_access,
            share_deny: 0,
            owner: b"f70-owner".to_vec(),
            openhow: crate::nfs::v4::compound::OpenHow {
                createmode: 0,
                attrs: if create { Some(Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 0])) } else { None },
                attrmask: if create { vec![0, 0] } else { Vec::new() },
            },
            claim: crate::nfs::v4::compound::OpenClaim {
                claim_type: 0,
                file: file.to_string(),
                delegate_type: None,
                delegate_stateid: None,
            },
        }
    }

    /// Every operation a read-only export must refuse, with the arguments
    /// a client would send. Stateids are NULL on purpose: the refusal has
    /// to land before stateid validation, or the answer would be
    /// BAD_STATEID and a client holding a valid open would reach the
    /// handler.
    fn mutating_ops() -> Vec<(&'static str, Operation)> {
        let sid = null_stateid();
        vec![
            ("WRITE", Operation::Write { stateid: sid, offset: 0, stable: 0, data: Bytes::from_static(b"x") }),
            ("COMMIT", Operation::Commit { offset: 0, count: 0 }),
            ("SETATTR", Operation::SetAttr { stateid: sid, attrs: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 0]) }),
            ("CREATE", Operation::Create {
                objtype: Nfs4FileType::Directory,
                objname: "f70-dir".to_string(),
                linkdata: None,
                createattrs: create_attrs(),
            }),
            ("REMOVE", Operation::Remove("f".to_string())),
            ("RENAME", Operation::Rename { oldname: "f".to_string(), newname: "g".to_string() }),
            ("LINK", Operation::Link("f-link".to_string())),
            ("OPEN write", open_op(crate::nfs::v4::operations::ioops::OPEN4_SHARE_ACCESS_WRITE, false, "f")),
            ("OPEN both", open_op(crate::nfs::v4::operations::ioops::OPEN4_SHARE_ACCESS_BOTH, false, "f")),
            ("OPEN read+create", open_op(1, true, "f70-new")),
            ("LOCK write", Operation::Lock {
                locktype: 2, reclaim: false, offset: 0, length: 1, stateid: sid,
                owner: b"f70-lock".to_vec(), new_lock_owner: true,
            }),
            ("LOCK writew", Operation::Lock {
                locktype: 4, reclaim: false, offset: 0, length: 1, stateid: sid,
                owner: b"f70-lock".to_vec(), new_lock_owner: true,
            }),
            ("ALLOCATE", Operation::Allocate { stateid: sid, offset: 0, length: 4096 }),
            ("DEALLOCATE", Operation::Deallocate { stateid: sid, offset: 0, length: 4096 }),
            ("COPY", Operation::Copy {
                src_stateid: sid, dst_stateid: sid, src_offset: 0, dst_offset: 0, count: 1,
                consecutive: false, synchronous: true, source_server_count: 0,
            }),
            ("CLONE", Operation::Clone { src_stateid: sid, dst_stateid: sid, src_offset: 0, dst_offset: 0, count: 1 }),
            ("LAYOUTGET rw", Operation::LayoutGet {
                signal_layout_avail: false, layout_type: 1,
                iomode: crate::pnfs::protocol::iomode::LAYOUTIOMODE4_RW,
                offset: 0, length: u64::MAX, minlength: 0, stateid: sid, maxcount: 4096,
            }),
            ("LAYOUTCOMMIT", Operation::LayoutCommit {
                offset: 0, length: 1, reclaim: false, stateid: sid,
                last_write_offset: None, time_modify: None, layout_type: 1, layoutupdate: Bytes::new(),
            }),
        ]
    }

    async fn ro_dispatcher_with_file() -> (CompoundDispatcher, TempDir, CompoundContext) {
        let (d, t) = create_test_dispatcher();
        let d = d.with_read_only(true);
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        d.state_mgr.leases.end_grace();
        let s = d.state_mgr.sessions.create_session(
            70, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 2,
        );
        let mut ctx = CompoundContext::new(2);
        ctx.session_id = Some(s.session_id);
        let put = d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        assert!(matches!(put, OperationResult::PutRootFh(Nfs4Status::Ok)));
        (d, t, ctx)
    }

    /// F70: every mutating operation answers NFS4ERR_ROFS on a read-only
    /// export, and nothing on disk moves.
    #[tokio::test]
    async fn a_read_only_export_refuses_every_mutating_op_with_rofs() {
        let (d, t, mut ctx) = ro_dispatcher_with_file().await;
        for (name, op) in mutating_ops() {
            let r = d.dispatch_operation(op, &mut ctx).await;
            assert_eq!(r.status(), Nfs4Status::RoFs, "{name} on a read-only export: {r:?}");
        }
        assert_eq!(std::fs::read(t.path().join("f")).unwrap(), b"hello", "the file is untouched");
        assert!(!t.path().join("f70-dir").exists(), "CREATE made nothing");
        assert!(!t.path().join("f70-new").exists(), "OPEN(create) made nothing");
        assert!(!t.path().join("g").exists() && !t.path().join("f-link").exists(), "no rename, no link");
    }

    /// The control for the test above: the SAME operations against the
    /// same dispatcher built read-write never answer ROFS. Without this,
    /// a refusal that fired for every export would pass the test above.
    #[tokio::test]
    async fn a_read_write_export_never_answers_rofs_to_the_same_ops() {
        let (d, t) = create_test_dispatcher();
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        d.state_mgr.leases.end_grace();
        let s = d.state_mgr.sessions.create_session(
            71, 0, 0, 65536, 65536, 16384, 16, 16, 0, None, 2,
        );
        let mut ctx = CompoundContext::new(2);
        ctx.session_id = Some(s.session_id);
        d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        assert!(!d.is_read_only());
        for (name, op) in mutating_ops() {
            let r = d.dispatch_operation(op, &mut ctx).await;
            assert_ne!(r.status(), Nfs4Status::RoFs, "{name} on a read-write export: {r:?}");
        }
    }

    /// The read path of a read-only export is untouched: LOOKUP, GETATTR,
    /// ACCESS, a read OPEN, READ, CLOSE and the release ops all succeed.
    /// ACCESS supports the write bits but grants none of them, the way
    /// knfsd answers on an `ro` export — Linux consults ACCESS before OPEN.
    #[tokio::test]
    async fn a_read_only_export_still_serves_reads_and_releases() {
        let (d, _t, mut ctx) = ro_dispatcher_with_file().await;

        let r = d.dispatch_operation(Operation::Access(0x3f), &mut ctx).await;
        match r {
            OperationResult::Access(Nfs4Status::Ok, Some((supported, granted))) => {
                // (EXECUTE is not reported as supported on a directory, so
                // only the bits the refusal governs are asserted here.)
                assert_eq!(
                    supported & READ_ONLY_EXPORT_DENIED_ACCESS_BITS,
                    READ_ONLY_EXPORT_DENIED_ACCESS_BITS,
                    "the write bits are still SUPPORTED: {supported:#x}"
                );
                assert_eq!(
                    granted & READ_ONLY_EXPORT_DENIED_ACCESS_BITS,
                    0,
                    "MODIFY/EXTEND/DELETE must not be granted: {granted:#x}"
                );
                assert_ne!(granted & 0x1, 0, "READ is granted: {granted:#x}");
            }
            other => panic!("ACCESS: {other:?}"),
        }

        let r = d.dispatch_operation(Operation::Lookup("f".to_string()), &mut ctx).await;
        assert!(matches!(r, OperationResult::Lookup(Nfs4Status::Ok)), "{r:?}");
        let r = d.dispatch_operation(Operation::GetAttr(vec![0x10, 0]), &mut ctx).await;
        assert!(matches!(r, OperationResult::GetAttr(Nfs4Status::Ok, Some(_))), "{r:?}");

        d.dispatch_operation(Operation::PutRootFh, &mut ctx).await;
        let open_sid = match d.dispatch_operation(open_op(1, false, "f"), &mut ctx).await {
            OperationResult::Open(Nfs4Status::Ok, Some(res)) => res.stateid,
            other => panic!("a read OPEN must succeed on a read-only export: {other:?}"),
        };
        let r = d.dispatch_operation(Operation::Read { stateid: open_sid, offset: 0, count: 5 }, &mut ctx).await;
        match r {
            OperationResult::Read(Nfs4Status::Ok, Some(res)) => {
                assert_eq!(&res.data.as_mem()[..], b"hello");
            }
            other => panic!("READ: {other:?}"),
        }
        // A READ lock is fine; only write-type locks are refused.
        let r = d.dispatch_operation(Operation::Lock {
            locktype: 1, reclaim: false, offset: 0, length: 1, stateid: open_sid,
            owner: b"f70-rlock".to_vec(), new_lock_owner: true,
        }, &mut ctx).await;
        let lock_sid = match r {
            OperationResult::Lock(Nfs4Status::Ok, Some(sid), _) => sid,
            other => panic!("a read LOCK must be granted on a read-only export: {other:?}"),
        };
        let r = d.dispatch_operation(Operation::LockU { locktype: 1, seqid: 0, stateid: lock_sid, offset: 0, length: 1 }, &mut ctx).await;
        assert!(matches!(r, OperationResult::LockU(Nfs4Status::Ok, _)), "LOCKU is never refused: {r:?}");
        let r = d.dispatch_operation(Operation::Close { seqid: 0, stateid: open_sid }, &mut ctx).await;
        assert!(matches!(r, OperationResult::Close(Nfs4Status::Ok, _)), "CLOSE is never refused: {r:?}");
    }

    /// The refusal ends the COMPOUND with ROFS as the top-level status, so
    /// a client sees the error on the op that caused it and nothing after
    /// it runs (RFC 8881 §15.2). Sent through the public session path.
    #[tokio::test]
    async fn a_refused_op_ends_the_compound_with_rofs() {
        let (d, t) = create_test_dispatcher();
        let d = d.with_read_only(true);
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        d.state_mgr.leases.end_grace();
        let sid = session_with_max_response(&d, 1 << 20).await;
        let ops = vec![
            Operation::PutRootFh,
            Operation::Remove("f".to_string()),
            Operation::GetFh,
        ];
        let resp = d.dispatch_compound(seq_then(sid, 1, ops), Vec::new()).await;
        assert_eq!(resp.status, Nfs4Status::RoFs, "{resp:?}");
        let raw = resp.raw_reply.expect("session replies are carried as raw bytes");
        let (status, n_results, _first) = header_of(&raw);
        assert_eq!(status, Nfs4Status::RoFs as u32);
        assert_eq!(n_results, 3, "SEQUENCE + PUTROOTFH + the refused REMOVE; GETFH never ran");
        assert!(t.path().join("f").exists(), "REMOVE removed nothing");
    }

    // ---- `access[]`: per-network permissions and refusal (2026-09-29) ----

    fn access(rules: &[(&str, bool)]) -> crate::nfs::export_access::ExportAccess {
        use crate::nfs::export_access::{AccessRule, ExportAccess};
        ExportAccess::new(rules.iter().map(|(n, ro)| AccessRule::new(n, *ro).unwrap()).collect())
    }

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    /// `ops` as a peer with `policy`, through the per-connection entry
    /// point the TCP server uses (a v4.0 COMPOUND: no session needed).
    async fn as_peer(
        d: &CompoundDispatcher,
        policy: crate::nfs::export_access::PeerPolicy,
        ops: Vec<Operation>,
    ) -> CompoundResponse {
        let req = CompoundRequest { tag: String::new(), tag_valid: true, minor_version: 0, operations: ops, wire_size: 0 };
        d.dispatch_compound_with_cred(req, Vec::new(), None, Vec::new(), None, false, policy, false).await
    }

    /// The example config's shape — the cluster network read-write, the
    /// rest read-only. A peer in the read-only network gets ROFS on REMOVE
    /// and the file stays; the SAME dispatcher performs the SAME REMOVE for
    /// a peer in the read-write network. The export itself is read-write
    /// (`is_read_only()` false), so the network alone decides.
    #[tokio::test]
    async fn a_peer_in_a_read_only_network_gets_rofs_and_one_in_a_read_write_network_does_not() {
        use crate::nfs::export_access::PeerPolicy;
        let (d, t) = create_test_dispatcher();
        let d = d.with_export_access(access(&[("10.0.0.0/8", false), ("0.0.0.0/0", true)]));
        d.state_mgr.leases.end_grace();
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        assert!(!d.is_read_only(), "the export is read-write; only the network is ro");

        let ro = d.peer_policy(ip("192.168.1.1"));
        assert_eq!(ro, PeerPolicy::READ_ONLY);
        let resp = as_peer(&d, ro, vec![Operation::PutRootFh, Operation::Remove("f".to_string())]).await;
        assert_eq!(resp.status, Nfs4Status::RoFs, "{resp:?}");
        assert!(t.path().join("f").exists(), "REMOVE removed nothing");

        let rw = d.peer_policy(ip("10.1.2.3"));
        assert_eq!(rw, PeerPolicy::ALLOW);
        let resp = as_peer(&d, rw, vec![Operation::PutRootFh, Operation::Remove("f".to_string())]).await;
        assert_eq!(resp.status, Nfs4Status::Ok, "{resp:?}");
        assert!(!t.path().join("f").exists(), "the read-write peer's REMOVE performed");
    }

    /// The export-wide `ro` folds into every peer's policy: a peer whose
    /// network says `rw` is still refused on an `ro` export.
    #[tokio::test]
    async fn an_ro_export_overrides_a_read_write_network() {
        let (d, t) = create_test_dispatcher();
        let d = d.with_read_only(true).with_export_access(access(&[("0.0.0.0/0", false)]));
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        let p = d.peer_policy(ip("10.1.2.3"));
        assert!(p.read_only && !p.denied, "{p:?}");
        let resp = as_peer(&d, p, vec![Operation::PutRootFh, Operation::Remove("f".to_string())]).await;
        assert_eq!(resp.status, Nfs4Status::RoFs, "{resp:?}");
        assert!(t.path().join("f").exists());
    }

    /// A peer outside every network of the list is refused at each
    /// filehandle-introducing op with NFS4ERR_ACCESS, the refusal ends the
    /// COMPOUND (nothing after it runs), and session establishment is still
    /// served — the session is the server's, the export is what is refused.
    /// The control: the shape every shipped config renders (`0.0.0.0/0 rw`)
    /// serves the same peer.
    #[tokio::test]
    async fn a_peer_outside_every_access_network_is_refused_at_the_filehandle() {
        use crate::nfs::export_access::PeerPolicy;
        let (d, t) = create_test_dispatcher();
        let d = d.with_export_access(access(&[("10.0.0.0/8", false)]));
        std::fs::write(t.path().join("f"), b"hello").unwrap();
        let denied = d.peer_policy(ip("192.168.1.1"));
        assert_eq!(denied, PeerPolicy::DENIED);

        let fh_ops: Vec<(&str, Operation)> = vec![
            ("PUTROOTFH", Operation::PutRootFh),
            ("PUTPUBFH", Operation::PutPubFh),
            ("PUTFH", Operation::PutFh(Nfs4FileHandle { data: vec![0xAB; 16] })),
        ];
        for (name, op) in fh_ops {
            let resp = as_peer(&d, denied, vec![op, Operation::Remove("f".to_string())]).await;
            assert_eq!(resp.status, Nfs4Status::Access, "{name}: {resp:?}");
            assert_eq!(resp.results.len(), 1, "{name}: the refused op ends the COMPOUND; REMOVE never ran");
            assert_eq!(resp.results[0].status(), Nfs4Status::Access, "{name}: {:?}", resp.results[0]);
        }
        assert!(t.path().join("f").exists(), "nothing reached the file");

        // Session establishment is not the export's to refuse.
        let eid = as_peer(
            &d,
            denied,
            vec![Operation::ExchangeId {
                clientowner: ClientId { verifier: 7, id: b"denied-peer".to_vec() },
                flags: 0,
                state_protect: 0, sp4_must_allow: Vec::new(),
                impl_id: vec![],
            }],
        )
        .await;
        assert!(
            matches!(eid.results.first(), Some(OperationResult::ExchangeId(Nfs4Status::Ok, Some(_)))),
            "EXCHANGE_ID is served to a denied peer: {eid:?}"
        );

        // The control: a catch-all `rw` list — what every chart renders —
        // serves the same peer at the same ops.
        let (d2, _t2) = create_test_dispatcher();
        let d2 = d2.with_export_access(access(&[("0.0.0.0/0", false)]));
        let p = d2.peer_policy(ip("192.168.1.1"));
        assert_eq!(p, PeerPolicy::ALLOW);
        let resp = as_peer(&d2, p, vec![Operation::PutRootFh]).await;
        assert_eq!(resp.status, Nfs4Status::Ok, "{resp:?}");
    }

    /// ACCESS for a read-only peer never grants the write bits (as on an
    /// `ro` export), so Linux fails `open(2)` for write with EROFS before
    /// sending anything; the read-write peer of the same export is granted
    /// them (the control).
    #[tokio::test]
    async fn a_read_only_peer_is_granted_no_write_bits_by_access() {
        let (d, _t) = create_test_dispatcher();
        let d = d.with_export_access(access(&[("10.0.0.0/8", false), ("0.0.0.0/0", true)]));
        async fn granted(d: &CompoundDispatcher, p: crate::nfs::export_access::PeerPolicy) -> u32 {
            let resp = as_peer(d, p, vec![Operation::PutRootFh, Operation::Access(0x3f)]).await;
            assert_eq!(resp.status, Nfs4Status::Ok, "{resp:?}");
            match &resp.results[1] {
                OperationResult::Access(Nfs4Status::Ok, Some((_, granted))) => *granted,
                other => panic!("ACCESS: {other:?}"),
            }
        }
        let ro = granted(&d, d.peer_policy(ip("192.168.1.1"))).await;
        assert_eq!(ro & READ_ONLY_EXPORT_DENIED_ACCESS_BITS, 0, "read-only peer granted write bits: {ro:#x}");
        assert_ne!(ro & 0x1, 0, "READ is granted: {ro:#x}");
        let rw = granted(&d, d.peer_policy(ip("10.1.2.3"))).await;
        assert_eq!(
            rw & READ_ONLY_EXPORT_DENIED_ACCESS_BITS,
            READ_ONLY_EXPORT_DENIED_ACCESS_BITS,
            "the read-write peer is granted them (the control): {rw:#x}"
        );
    }

    // ── SP4_MACH_CRED: sessions bound to their machine (RFC 8881 §18.35) ──
    //
    // Under krb5i a session id crosses the wire in the clear. With
    // SP4_MACH_CRED, as knfsd does it, that id is no use to anyone but the
    // machine that made the client: another connection must bind to the
    // session first, and binding needs the machine's own credential.

    mod mach_cred {
        use super::*;
        use crate::nfs::v4::back_channel::BackChannelWriter;

        const NODE: &[u8] = b"gss:nfs/w1.corp@CORP";
        const OTHER_NODE: &[u8] = b"gss:nfs/w2.corp@CORP";
        const BOB: &[u8] = b"gss:bob@CORP";

        /// A connection: its writer is the connection's identity.
        async fn conn() -> Arc<BackChannelWriter> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (c, acc) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (_r, w) = c.unwrap().into_split();
            std::mem::forget(acc.unwrap());
            BackChannelWriter::new(tokio::io::BufWriter::new(w))
        }

        /// One COMPOUND from `principal` on connection `c`, under krb5i
        /// when `krb5i`.
        async fn call(
            d: &CompoundDispatcher,
            ops: Vec<Operation>,
            principal: &[u8],
            c: &Arc<BackChannelWriter>,
            krb5i: bool,
        ) -> CompoundResponse {
            let req = CompoundRequest {
                tag: "mc".into(),
                tag_valid: true,
                minor_version: 2,
                operations: ops,
                wire_size: 0,
            };
            d.dispatch_compound_with_cred(
                req,
                principal.to_vec(),
                None,
                Vec::new(),
                Some(Arc::clone(c)),
                false,
                Default::default(),
                krb5i,
            )
            .await
        }

        fn exchange_id(sp4: u32) -> Operation {
            Operation::ExchangeId {
                clientowner: ClientId { verifier: 7, id: b"Linux NFSv4.2 w1.corp".to_vec() },
                flags: 0,
                state_protect: sp4,
                // The Linux client's offer is wider than what is granted.
                sp4_must_allow: vec![u32::MAX, u32::MAX],
                impl_id: vec![],
            }
        }

        /// EXCHANGE_ID and CREATE_SESSION from NODE on `c`, under krb5i.
        async fn mount(d: &CompoundDispatcher, c: &Arc<BackChannelWriter>, sp4: u32) -> (u64, SessionId) {
            let r = call(d, vec![exchange_id(sp4)], NODE, c, true).await;
            let (cid, seq) = match &r.results[0] {
                OperationResult::ExchangeId(Nfs4Status::Ok, Some(x)) => (x.clientid, x.sequenceid),
                o => panic!("EXCHANGE_ID: {o:?}"),
            };
            let r = call(d, vec![create_session(cid, seq)], NODE, c, true).await;
            match &r.results[0] {
                OperationResult::CreateSession(Nfs4Status::Ok, Some(x)) => (cid, x.sessionid),
                o => panic!("CREATE_SESSION: {o:?}"),
            }
        }

        fn create_session(clientid: u64, sequence: u32) -> Operation {
            Operation::CreateSession {
                clientid,
                sequence,
                flags: 0,
                fore_chan_attrs: Default::default(),
                back_chan_attrs: Default::default(),
                cb_program: 0x4000_0000,
                cb_sec: vec![],
            }
        }

        fn sequence(sessionid: SessionId, sequenceid: u32) -> Operation {
            Operation::Sequence { sessionid, sequenceid, slotid: 0, highest_slotid: 0, cachethis: false }
        }

        fn bind(sessionid: SessionId) -> Operation {
            Operation::BindConnToSession { sessionid, dir: 3, use_conn_in_rdma_mode: false }
        }

        fn bits(ops: &[u32]) -> Vec<u32> {
            let mut w = vec![0u32; 2];
            for &op in ops {
                w[(op / 32) as usize] |= 1 << (op % 32);
            }
            w
        }

        #[tokio::test]
        async fn granted_under_krb5i_with_knfsds_op_sets_and_refused_without() {
            let (d, _t) = create_test_dispatcher();
            let c = conn().await;

            let r = call(&d, vec![exchange_id(1)], NODE, &c, false).await;
            assert_eq!(r.status, Nfs4Status::Inval, "no machine credential without GSS integrity");

            let r = call(&d, vec![exchange_id(1)], NODE, &c, true).await;
            let mc = match &r.results[0] {
                OperationResult::ExchangeId(Nfs4Status::Ok, Some(x)) => x.mach_cred.clone().expect("granted"),
                o => panic!("{o:?}"),
            };
            assert_eq!(
                mc.must_enforce,
                bits(&[
                    opcode::BIND_CONN_TO_SESSION,
                    opcode::EXCHANGE_ID,
                    opcode::CREATE_SESSION,
                    opcode::DESTROY_SESSION,
                    opcode::DESTROY_CLIENTID,
                ]),
                "the five the Linux client requires"
            );
            assert_eq!(
                mc.must_allow,
                bits(&[
                    opcode::CLOSE,
                    opcode::OPEN_DOWNGRADE,
                    opcode::LOCKU,
                    opcode::DELEGRETURN,
                    opcode::TEST_STATEID,
                    opcode::FREE_STATEID,
                ]),
                "the offer narrowed to state cleanup: not WRITE or COMMIT"
            );

            // On the wire: spr_how SP4_MACH_CRED, then the two bitmaps.
            use crate::nfs::v4::xdr::Nfs4XdrDecoder;
            let mut x = crate::nfs::xdr::XdrDecoder::new(r.encode());
            assert_eq!(x.decode_u32().unwrap(), 0, "compound status");
            let _tag = x.decode_opaque().unwrap();
            assert_eq!(x.decode_u32().unwrap(), 1, "one result");
            assert_eq!(x.decode_u32().unwrap(), opcode::EXCHANGE_ID);
            assert_eq!(x.decode_u32().unwrap(), 0);
            let (_cid, _seq, _flags) = (x.decode_u64().unwrap(), x.decode_u32().unwrap(), x.decode_u32().unwrap());
            assert_eq!(x.decode_u32().unwrap(), 1, "spr_how = SP4_MACH_CRED");
            assert_eq!(x.decode_bitmap().unwrap(), mc.must_enforce);
            assert_eq!(x.decode_bitmap().unwrap(), mc.must_allow);

            let r = call(&d, vec![exchange_id(0)], NODE, &c, true).await;
            assert!(
                matches!(&r.results[0], OperationResult::ExchangeId(Nfs4Status::Ok, Some(x)) if x.mach_cred.is_none()),
                "SP4_NONE asked, SP4_NONE given"
            );
        }

        #[tokio::test]
        async fn a_sniffed_session_id_is_no_use_from_another_connection() {
            let (d, _t) = create_test_dispatcher();
            let (a, b) = (conn().await, conn().await);
            let (_cid, sid) = mount(&d, &a, 1).await;

            // A user rides the node's session on the node's connection.
            assert_eq!(call(&d, vec![sequence(sid, 1)], BOB, &a, true).await.status, Nfs4Status::Ok);

            // Someone else with the id, on their own connection: refused,
            // whoever they are, before the slot is touched.
            for who in [BOB, OTHER_NODE] {
                let r = call(&d, vec![sequence(sid, 2)], who, &b, true).await;
                assert_eq!(r.status, Nfs4Status::ConnNotBoundToSession);
                let r = call(&d, vec![bind(sid)], who, &b, true).await;
                assert_eq!(r.status, Nfs4Status::WrongCred, "binding needs the node's own key");
                let r = call(&d, vec![Operation::DestroySession(sid)], who, &b, true).await;
                assert_eq!(r.status, Nfs4Status::WrongCred);
            }

            // The node itself reconnecting: it binds, and carries on with
            // the slot's next seqid (the refused calls consumed nothing).
            assert_eq!(call(&d, vec![sequence(sid, 2)], NODE, &b, true).await.status, Nfs4Status::ConnNotBoundToSession);
            assert_eq!(call(&d, vec![bind(sid)], NODE, &b, true).await.status, Nfs4Status::Ok);
            assert_eq!(call(&d, vec![sequence(sid, 2)], NODE, &b, true).await.status, Nfs4Status::Ok);
            assert_eq!(call(&d, vec![sequence(sid, 3)], BOB, &b, true).await.status, Nfs4Status::Ok);
        }

        #[tokio::test]
        async fn an_sp4_none_session_still_binds_on_first_use() {
            let (d, _t) = create_test_dispatcher();
            let (a, b) = (conn().await, conn().await);
            let (_cid, sid) = mount(&d, &a, 0).await;
            assert_eq!(
                call(&d, vec![sequence(sid, 1)], BOB, &b, true).await.status,
                Nfs4Status::Ok,
                "RFC 8881 §2.10.3.1: SP4_NONE binds implicitly (AUTH_SYS and krb5 clients)"
            );
        }

        #[tokio::test]
        async fn the_client_is_its_machines_alone() {
            let (d, _t) = create_test_dispatcher();
            let (a, b) = (conn().await, conn().await);
            let (cid, sid) = mount(&d, &a, 1).await;

            let r = call(&d, vec![create_session(cid, 2)], OTHER_NODE, &b, true).await;
            assert_eq!(r.status, Nfs4Status::WrongCred);
            let r = call(&d, vec![Operation::DestroyClientId(cid)], BOB, &b, true).await;
            assert_eq!(r.status, Nfs4Status::WrongCred);

            // Even with no session left, the record is the node's while
            // its lease runs: another node's EXCHANGE_ID for the same
            // owner is a collision, not a takeover. (SP4_NONE would let
            // it replace a stateless record.)
            assert_eq!(call(&d, vec![Operation::DestroySession(sid)], NODE, &a, true).await.status, Nfs4Status::Ok);
            let r = call(&d, vec![exchange_id(1)], OTHER_NODE, &b, true).await;
            assert_eq!(r.status, Nfs4Status::ClIdInUse);

            // The node itself may destroy its client.
            let r = call(&d, vec![Operation::DestroyClientId(cid)], NODE, &a, true).await;
            assert_eq!(r.status, Nfs4Status::Ok);
        }

        // ── FLINT_NFS_REQUIRE_MACH_CRED: no SP4_NONE clients ──
        //
        // A client that does not ask for SP4_MACH_CRED gets SP4_NONE, and
        // its session id is then the session. With the knob on it is
        // refused instead, so every session is bound to its machine.

        #[tokio::test]
        async fn required_an_sp4_none_exchange_id_is_refused_and_makes_no_client() {
            let (d, _t) = create_test_dispatcher();
            let d = d.with_require_mach_cred(true);
            let c = conn().await;

            // A node without rpc.gssd's state management over krb5i, or a
            // client that never asks: under krb5i, plain krb5, AUTH_SYS.
            for (who, krb5i) in [(NODE, true), (NODE, false), (b"".as_slice(), false)] {
                let r = call(&d, vec![exchange_id(0)], who, &c, krb5i).await;
                assert!(
                    matches!(&r.results[0], OperationResult::ExchangeId(Nfs4Status::Access, None)),
                    "SP4_NONE from {:?} (krb5i {krb5i}): {:?}",
                    String::from_utf8_lossy(who),
                    r.results[0]
                );
            }
            assert_eq!(d.state_mgr.clients.client_count(), 0, "a refused EXCHANGE_ID records nothing");

            // Asking for it without integrity is INVAL, as before; the
            // client's fallback, SP4_NONE, is the refusal above.
            let r = call(&d, vec![exchange_id(1)], NODE, &c, false).await;
            assert_eq!(r.status, Nfs4Status::Inval);

            // SP4_SSV keeps its own answer.
            let r = call(&d, vec![exchange_id(2)], NODE, &c, true).await;
            assert_eq!(r.status, Nfs4Status::EncrAlgUnsupp);
        }

        #[tokio::test]
        async fn required_sp4_mach_cred_under_krb5i_is_granted_and_mounts() {
            let (d, _t) = create_test_dispatcher();
            let d = d.with_require_mach_cred(true);
            let (a, b) = (conn().await, conn().await);

            // The Linux client: EXCHANGE_ID, CREATE_SESSION, a user's
            // calls on the node's connection, a reconnect that binds (the
            // binding is SP4_MACH_CRED's: it was granted).
            let (_cid, sid) = mount(&d, &a, 1).await;
            assert_eq!(call(&d, vec![sequence(sid, 1)], BOB, &a, true).await.status, Nfs4Status::Ok);
            assert_eq!(call(&d, vec![sequence(sid, 2)], NODE, &b, true).await.status, Nfs4Status::ConnNotBoundToSession);
            assert_eq!(call(&d, vec![bind(sid)], NODE, &b, true).await.status, Nfs4Status::Ok);
            assert_eq!(call(&d, vec![sequence(sid, 2)], NODE, &b, true).await.status, Nfs4Status::Ok);
        }

        #[tokio::test]
        async fn not_required_an_sp4_none_exchange_id_is_served() {
            // The control: the same calls with the knob off (the default).
            let (d, _t) = create_test_dispatcher();
            let c = conn().await;
            for (who, krb5i) in [(NODE, true), (NODE, false), (b"".as_slice(), false)] {
                let r = call(&d, vec![exchange_id(0)], who, &c, krb5i).await;
                assert!(
                    matches!(&r.results[0], OperationResult::ExchangeId(Nfs4Status::Ok, Some(x)) if x.mach_cred.is_none()),
                    "SP4_NONE from {:?} (krb5i {krb5i}): {:?}",
                    String::from_utf8_lossy(who),
                    r.results[0]
                );
            }
            let (d, _t) = create_test_dispatcher();
            let (_cid, sid) = mount(&d, &c, 0).await;
            assert_eq!(call(&d, vec![sequence(sid, 1)], NODE, &c, true).await.status, Nfs4Status::Ok);
        }

        #[test]
        fn the_knob_is_on_off_or_an_error() {
            use crate::nfs::v4::operations::session::parse_require_mach_cred as parse;
            for off in [None, Some(""), Some("false"), Some("0"), Some(" Off "), Some("no")] {
                assert_eq!(parse(off), Ok(false), "{off:?}");
            }
            for on in [Some("true"), Some("1"), Some("TRUE"), Some(" yes"), Some("on")] {
                assert_eq!(parse(on), Ok(true), "{on:?}");
            }
            for typo in ["ture", "enabled", "2"] {
                let e = parse(Some(typo)).unwrap_err();
                assert!(e.contains("FLINT_NFS_REQUIRE_MACH_CRED"), "a typo is not off: {e}");
            }
        }
    }
}
