//! pNFS Operations
//!
//! Implements pNFS-specific NFS operations as per RFC 8881:
//! - LAYOUTGET (opcode 50) - Get layout information
//! - LAYOUTRETURN (opcode 51) - Return layout to server
//! - LAYOUTCOMMIT (opcode 52) - Commit layout changes
//! - GETDEVICEINFO (opcode 47) - Get device addressing information
//! - GETDEVICELIST (opcode 48) - List all devices
//!
//! # Protocol References
//! - RFC 8881 Section 18.40 - GETDEVICEINFO
//! - RFC 8881 Section 18.41 - GETDEVICELIST
//! - RFC 8881 Section 18.42 - LAYOUTCOMMIT
//! - RFC 8881 Section 18.43 - LAYOUTGET
//! - RFC 8881 Section 18.44 - LAYOUTRETURN
//! - RFC 8881 Chapter 13 - NFSv4.1 File Layout Type

use crate::pnfs::mds::layout::{
    truncate_gate_key, FilePlacement, IoMode, LayoutManager, LayoutOwner, LayoutSegment,
    LayoutType,
};
use crate::pnfs::mds::device::{DeviceId, DeviceRegistry, DeviceStatus};
use crate::pnfs::handler_trait::FallbackIoDisposition;
use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Ceiling on how long a fallback READ/WRITE for a pinned file is
/// parked with NFS4ERR_DELAY while a pinned DS is down. Past this the
/// MDS fails the RPC with NFS4ERR_IO instead — an indefinitely-DELAYed
/// fallback is a client livelock (the kernel's fallback loop never
/// re-drives its layout path; see docs/pnfs-operator-runbook.md).
/// 90 s covers the drilled DS-recovery windows (reschedule 49–64 s,
/// node death + taint 64–70 s) with slack.
/// Override: FLINT_PNFS_FALLBACK_DELAY_CEILING_SECS.
const FALLBACK_DELAY_CEILING_DEFAULT: Duration = Duration::from_secs(90);

fn fallback_delay_ceiling() -> Duration {
    static CEILING: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *CEILING.get_or_init(|| {
        std::env::var("FLINT_PNFS_FALLBACK_DELAY_CEILING_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(FALLBACK_DELAY_CEILING_DEFAULT)
    })
}

/// pNFS operation handler
pub struct PnfsOperationHandler {
    layout_manager: Arc<LayoutManager>,
    device_registry: Arc<DeviceRegistry>,
    /// When this handler (≈ the MDS process) came up. Anchors the
    /// outage clock for pinned devices that have not (re-)registered
    /// with this MDS incarnation at all — e.g. during the boot grace
    /// or an MDS-node-blackhole re-register window.
    boot_instant: Instant,
    /// The MDS export root's filesystem path (e.g. "/data/exports").
    /// Needed to compute the DS-side rebased relative path of a LEGACY
    /// pin's stripe files for cleanup (DSes store legacy stripes at
    /// <ds-data-dir>/<export-path-minus-leading-slash>/<file_key>).
    export_fs_path: String,

    /// Cached DsControl clients (MDS → DS), keyed by control endpoint.
    /// Entries are evicted on RPC failure so retries re-dial fresh.
    ds_control_clients: Arc<DashMap<String, crate::pnfs::grpc::AuthedDsControlClient>>,

    /// Back-channel fan-out, for recalling layouts on truncate (F65).
    ///
    /// Attached AFTER construction rather than passed to `new`, because
    /// the wiring is a cycle: `CallbackManager` borrows the
    /// dispatcher's back-channel registry, the dispatcher needs this
    /// handler as its `PnfsOperations`, and this handler needs the
    /// CallbackManager. `MdsServer::new` builds them in that order and
    /// calls `attach_callback_manager` last.
    ///
    /// `None` (never attached) is a legitimate state — unit tests build
    /// the handler standalone — and means no recall is sent. That is
    /// the pre-F65 behaviour, so the truncate gate still holds; only
    /// the held-layout window reopens.
    callback_manager: std::sync::OnceLock<Arc<crate::pnfs::mds::callback::CallbackManager>>,

    /// F68a data-path meter. Created here, fed by the dispatcher's
    /// READ/WRITE fallback lanes and layout ops, drained by the MDS's
    /// reporter task.
    f68a: Arc<crate::pnfs::mds::f68a_meter::DataPathMeter>,
}

impl PnfsOperationHandler {
    /// Create a new pNFS operation handler
    pub fn new(
        layout_manager: Arc<LayoutManager>,
        device_registry: Arc<DeviceRegistry>,
        export_fs_path: String,
    ) -> Self {
        Self {
            layout_manager,
            device_registry,
            boot_instant: Instant::now(),
            export_fs_path,
            ds_control_clients: Arc::new(DashMap::new()),
            callback_manager: std::sync::OnceLock::new(),
            f68a: Arc::new(crate::pnfs::mds::f68a_meter::DataPathMeter::default()),
        }
    }

    /// F68a: the meter, for the MDS reporter task.
    pub fn f68a_meter_arc(&self) -> Arc<crate::pnfs::mds::f68a_meter::DataPathMeter> {
        Arc::clone(&self.f68a)
    }

    /// Hand the handler the back-channel fan-out, once the dispatcher
    /// that owns the back-channel registry exists. Idempotent; a second
    /// call is ignored (the first wins) rather than panicking, because
    /// losing this race is harmless — both callers pass the same Arc.
    pub fn attach_callback_manager(
        &self,
        callbacks: Arc<crate::pnfs::mds::callback::CallbackManager>,
    ) {
        if self.callback_manager.set(callbacks).is_err() {
            debug!("PnfsOperationHandler: callback manager already attached");
        }
    }

    /// Recall + revoke every outstanding layout for a file whose size
    /// is changing (F65). No-op when nothing holds a layout, which is
    /// the common case — `return_on_close` is set on every grant, so
    /// layouts rarely outlive the open that created them.
    ///
    /// Silently does nothing when no `CallbackManager` was attached.
    /// That is the standalone-handler case (unit tests); a real MDS
    /// always attaches one in `MdsServer::new`.
    async fn recall_layouts_for_truncate(&self, gate: &str, new_size: u64) {
        let Some(callbacks) = self.callback_manager.get() else {
            debug!(
                "truncate of {}: no callback manager attached, layouts not recalled",
                gate
            );
            return;
        };
        let recalls = self.layout_manager.recall_layouts_for_file(gate);
        if recalls.is_empty() {
            return;
        }
        let pairs: Vec<(crate::nfs::v4::protocol::SessionId, _, _)> = recalls
            .into_iter()
            .map(|(sid, stateid, fh)| (crate::nfs::v4::protocol::SessionId(sid), stateid, fh))
            .collect();
        crate::pnfs::mds::callback::recall_layouts_for_truncate(
            callbacks,
            &self.layout_manager,
            gate,
            new_size,
            &pairs,
        )
        .await;
    }

    /// Re-arm the background retry for every truncate that was still
    /// parked when this MDS last stopped (audit R4).
    ///
    /// Restoring the GATE without the retry would be a wedge: LAYOUTGET
    /// answers TRYLATER forever and nothing ever confirms the cut. Call
    /// once at startup, after placements are loaded.
    ///
    /// Returns how many were re-armed. Deliberately loud even at zero on
    /// the "some were parked" path — an operator seeing this line knows
    /// a file is unreadable-by-layout until a DS comes back, which is
    /// the honest state.
    pub fn resume_parked_truncates(&self) -> usize {
        let parked = self.layout_manager.parked_truncates();
        for (gate, file_key, placement, pending) in &parked {
            warn!(
                "⏳ resuming parked truncate for '{}' (gate {}, deepest cut {}) — \
                 a pinned DS never confirmed before the last restart",
                file_key, gate, pending,
            );
            let registry = Arc::clone(&self.device_registry);
            let clients = Arc::clone(&self.ds_control_clients);
            let manager = Arc::clone(&self.layout_manager);
            let export = self.export_fs_path.clone();
            let key = file_key.clone();
            let gate = gate.clone();
            let placement = placement.clone();
            tokio::spawn(async move {
                // Same shape as note_truncate's retry: bounded backoff,
                // unbounded duration. The first attempts will very likely
                // fail — at startup the DSes have not re-registered yet —
                // which is exactly what the backoff is for.
                let mut delay = Duration::from_millis(500);
                loop {
                    tokio::time::sleep(delay).await;
                    let Some((_, min_size)) = manager.truncate_dirty_state(&gate) else {
                        return;
                    };
                    if truncate_fanout(&registry, &clients, &export, &key, &placement, min_size)
                        .await
                    {
                        manager.clear_truncate_dirty_if(&gate, min_size);
                        info!(
                            "✂️ resumed truncate for '{}' (set_len {}) confirmed on all pinned DSes",
                            key, min_size,
                        );
                        return;
                    }
                    delay = (delay * 2).min(Duration::from_secs(10));
                }
            });
        }
        parked.len()
    }

    /// DS-relative path of a legacy (path-keyed) pin's stripe file.
    fn legacy_stripe_rel_path(&self, file_key: &str) -> String {
        let export_rel = self.export_fs_path.trim_start_matches('/');
        format!("{}/{}", export_rel, file_key)
    }

    /// Bounded-DELAY escalation for MDS-fallback I/O on a pinned file
    /// (see `FallbackIoDisposition`). Policy:
    /// - not pinned → Serve (the MDS holds the real bytes);
    /// - every pinned DS Active/Degraded → FailFast: a fallback RPC
    ///   arriving while the fleet is healthy means the CLIENT is stuck
    ///   in its MDS-fallback trap, and only a fatal error springs it;
    /// - a pinned DS is down (Offline or never registered with this
    ///   MDS incarnation) → Delay while the longest such outage is
    ///   under the ceiling, FailFast after.
    fn fallback_io_disposition_impl(&self, file_key: &str) -> FallbackIoDisposition {
        // pnfs-block: a scsi-class file's bytes live in extents on the
        // lvol; the stub is a sparse size-only anchor. Until the §8
        // fallback lane exists (MDS-side NVMe initiator that consults
        // extent_grants and reads the device), an MDS READ here would
        // serve the stub's zeros for committed data — F67's exact shape,
        // reachable the moment the export goes live and a client's first
        // sub-blksize I/O routes through the MDS. FailFast (NFS4ERR_IO)
        // is the only honest answer: loud, recoverable, never zeros.
        if self.layout_manager.layout_class_for(file_key)
            == crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            tracing::error!(
                "MDS I/O on scsi-class file '{}' refused (NFS4ERR_IO): the block fallback \
                 lane is not built yet, and the stub holds no data",
                file_key
            );
            return FallbackIoDisposition::FailFast;
        }
        self.fallback_io_disposition_bounded(file_key, fallback_delay_ceiling())
    }

    /// Ceiling-parameterized core of the policy (tests pass explicit
    /// ceilings; the env-derived one is process-wide via OnceLock).
    fn fallback_io_disposition_bounded(
        &self,
        file_key: &str,
        ceiling: Duration,
    ) -> FallbackIoDisposition {
        self.fallback_io_disposition_core(file_key, ceiling, fallback_proxy_enabled())
    }

    /// Fully-parameterized core: tests pass `proxy_enabled` explicitly
    /// because the env-derived value is process-wide via OnceLock and
    /// cannot be flipped per-test.
    fn fallback_io_disposition_core(
        &self,
        file_key: &str,
        ceiling: Duration,
        proxy_enabled: bool,
    ) -> FallbackIoDisposition {
        // F67: a map miss must consult the stub binding before deciding
        // this file is MDS-native — a records-lost MDS still recognizes
        // striped files by their xattr.
        let Some(placement) = self.layout_manager.placement_or_recovered(file_key) else {
            // No binding anywhere. Dense stub (blocks > 0) = an
            // MDS-native file whose data IS the stub: Serve, the
            // pre-F67 behavior. Sparse-with-size = either an all-holes
            // native file (serving zeros would be correct) or a striped
            // file whose binding was destroyed (serving zeros is silent
            // corruption). Indistinguishable — so fail LOUD on the
            // ambiguity rather than quiet on the corruption. (F67; an
            // all-sparse native file hitting this is rare, and EIO is
            // recoverable where zeros-for-data is not.)
            if let Some(meta) = self.layout_manager.stub_meta(file_key) {
                if meta.len > 0 && meta.blocks == 0 {
                    tracing::error!(
                        "🛑 F67: MDS fallback I/O for '{}' — {} bytes claimed, zero \
                         blocks allocated, no placement binding. Refusing rather than \
                         serving zeros.",
                        file_key, meta.len
                    );
                    return FallbackIoDisposition::FailFast;
                }
            }
            return FallbackIoDisposition::Serve;
        };
        // Truncate-dirty overrides the healthy-fleet trap check: the
        // client is (correctly) being refused layouts right now, so its
        // MDS-fallback I/O is expected, not a trap symptom. Park it
        // while the confirmation retry runs; ceiling still applies so a
        // permanently unreachable DS can't livelock the client.
        // `truncate_dirty_age`, NOT `truncate_dirty_since`: the age has
        // to span MDS incarnations. Measuring from a process-local
        // Instant re-armed this ceiling at every restart, so a client on
        // the fallback path during a long park could be DELAYed without
        // bound as long as the MDS bounced periodically — the exact
        // livelock the ceiling exists to prevent.
        let gate = truncate_gate_key(&placement, file_key);
        if let Some(age) = self.layout_manager.truncate_dirty_age(&gate) {
            return if age < ceiling {
                FallbackIoDisposition::Delay
            } else {
                FallbackIoDisposition::FailFast
            };
        }
        let now = Instant::now();
        // Longest current outage among the file's pinned DSes — and,
        // for F66, whether the whole pinned set is proxy-reachable
        // (registered, not Offline, DsControl listener advertised, and
        // a v2 pin — legacy rotation is FH-derived and unproxyable).
        let mut worst_outage: Option<Duration> = None;
        let mut proxy_ready = placement.file_id != 0;
        for device_id in &placement.device_ids {
            let outage = match self.device_registry.get(device_id) {
                // Degraded still serves I/O — not an outage.
                Some(d) if d.status != DeviceStatus::Offline => {
                    if d.control_endpoint.is_none() {
                        // Healthy but unproxyable: without a DsControl
                        // listener the Proxy arm would Delay-loop
                        // forever on a config gap. Fall back to the
                        // pre-F66 answer for this file.
                        proxy_ready = false;
                    }
                    continue;
                }
                // (checked before the loop: legacy pins are never
                // proxy_ready — their rotation is FH-derived)
                // Offline: down since its last heartbeat.
                Some(d) => now.saturating_duration_since(d.last_heartbeat),
                // Unknown to this MDS incarnation: anchor at boot.
                None => now.saturating_duration_since(self.boot_instant),
            };
            worst_outage = Some(worst_outage.map_or(outage, |w| w.max(outage)));
        }
        match worst_outage {
            // F66: a healthy fleet no longer means FailFast — it means
            // the MDS can apply the I/O to the stripes itself. The
            // client this arm used to "spring" with NFS4ERR_IO was, in
            // the fsx repro, a HEALTHY client whose straggler write
            // (queued during the truncate-time no-layout window) got
            // EIO surfaced to msync. FailFast remains for proxy-off
            // and unproxyable configurations.
            None if proxy_ready && proxy_enabled => FallbackIoDisposition::Proxy,
            None => FallbackIoDisposition::FailFast,
            Some(outage) if outage < ceiling => FallbackIoDisposition::Delay,
            Some(_) => FallbackIoDisposition::FailFast,
        }
    }

    /// Handle LAYOUTGET operation (opcode 50)
    /// 
    /// Returns layout information telling the client which data servers
    /// to use for I/O on a specific byte range.
    pub fn layoutget(
        &self,
        args: LayoutGetArgs,
    ) -> Result<LayoutGetResult, LayoutGetError> {
        debug!("🔥🔥🔥 PnfsOperationHandler::layoutget() CALLED 🔥🔥🔥");
        debug!(
            "📥 LAYOUTGET: offset={}, length={}, iomode={:?}, layout_type={:?}",
            args.offset, args.length, args.iomode, args.layout_type
        );

        // Truncate-dirty gate: while a size change is unconfirmed on
        // any pinned DS, a fresh layout would let the client read
        // stale stripe bytes beyond the new EOF. TRYLATER regardless
        // of how long it has been dirty — layouts must NEVER expose
        // stale bytes; the fallback path's ceiling keeps clients from
        // parking forever.
        if let Some(placement) = self.layout_manager.placement_for(&args.file_key) {
            let gate = truncate_gate_key(&placement, &args.file_key);
            if self.layout_manager.truncate_dirty_since(&gate).is_some() {
                warn!(
                    "⏳ LAYOUTGET for truncate-dirty file '{}' → TRYLATER (stripe truncation unconfirmed)",
                    args.file_key
                );
                return Err(LayoutGetError::TryLater);
            }
        }

        // Check available devices
        let active_devices = self.device_registry.count_by_status(
            crate::pnfs::mds::device::DeviceStatus::Active
        );
        debug!("   Available data servers: {}", active_devices);

        // Validate layout type (support FILE and FFLv4)
        match args.layout_type {
            LayoutType::NfsV4_1Files | LayoutType::FlexFiles => {
                // Supported
            }
            _ => {
                warn!("❌ Unsupported layout type: {:?}", args.layout_type);
                return Err(LayoutGetError::UnknownLayoutType);
            }
        }

        // What the grant covers: the whole file, whatever was asked —
        // see `GRANTED_RANGE`.
        let (grant_offset, grant_length) = GRANTED_RANGE;

        // The layout the client holds for the file, extended, when the
        // LAYOUTGET presented its stateid; a new one otherwise. Grants go
        // through the file's pinned placement; a pinned-but-missing DS is
        // a refusal, not a re-map.
        let layout = self.layout_manager
            .grant_layout(
                &args.stateid,
                args.owner,
                args.filehandle.clone(),
                &args.file_key,
                grant_offset,
                grant_length,
                args.iomode,
            )
            .map_err(|e| {
                // A grant that raced an arming truncate is TRYLATER, not
                // "unavailable": the file is fine, the client just has to
                // ask again once the stripes are cut. Same answer the
                // up-front gate check gives, so a racing client and a
                // late client are indistinguishable to the client.
                if e == crate::pnfs::mds::layout::GRANT_RACED_TRUNCATE {
                    LayoutGetError::TryLater
                } else if e == crate::pnfs::mds::layout::PRESENTED_STATEID_INVALID {
                    LayoutGetError::BadStateId
                } else {
                    warn!("❌ Layout generation failed: {}", e);
                    LayoutGetError::LayoutUnavailable
                }
            })?;

        // The grant above pinned (or reused) the placement; surface
        // its stripe unit + composite deviceid so the encoder
        // advertises exactly the pinned group.
        let placement = self
            .layout_manager
            .placement_for(&args.file_key)
            .ok_or(LayoutGetError::LayoutUnavailable)?;
        let device_id_bin =
            crate::pnfs::mds::layout::composite_device_id(&placement.device_ids);

        debug!("✅ LAYOUTGET successful: {} segments returned", layout.segments.len());

        Ok(LayoutGetResult {
            return_on_close: layout.return_on_close,
            stateid: layout.stateid,
            layouts: vec![Layout {
                offset: grant_offset,
                length: grant_length,
                iomode: args.iomode,
                layout_type: args.layout_type,
                segments: layout.segments,
                stripe_unit: placement.stripe_size,
                device_id_bin,
                file_id: placement.file_id,
                stripe_width: placement.device_ids.len(),
            }],
        })
    }

    /// Handle GETDEVICEINFO operation (opcode 47)
    /// 
    /// Returns network addressing information for a specific data server
    /// device ID.
    pub fn getdeviceinfo(
        &self,
        args: GetDeviceInfoArgs,
    ) -> Result<GetDeviceInfoResult, GetDeviceInfoError> {
        debug!(
            "🔥 GETDEVICEINFO: device_id={:02x?}, layout_type={:?}",
            &args.device_id[0..8],
            args.layout_type
        );

        // Validate layout type
        match args.layout_type {
            LayoutType::NfsV4_1Files | LayoutType::FlexFiles => {
                // Supported
            }
            _ => {
                warn!("❌ Unsupported layout type: {:?}", args.layout_type);
                return Err(GetDeviceInfoError::UnknownLayoutType);
            }
        }

        // A DS's full client-path address list: primary first, then the
        // multipath extras (each one an additional trunked transport on
        // the client).
        fn addr_list(d: &crate::pnfs::mds::device::DeviceInfo) -> Vec<String> {
            let mut addrs = Vec::with_capacity(1 + d.endpoints.len());
            addrs.push(d.primary_endpoint.clone());
            addrs.extend(d.endpoints.iter().cloned());
            addrs
        }

        // Try to look up device as single DS
        let device_addr = if let Some(device_info) = self.device_registry.get_by_binary_id(&args.device_id) {
            // Single DS device found
            debug!("✅ Found single device: id={}, endpoints={:?}",
                  device_info.device_id, addr_list(&device_info));

            DeviceAddr4 {
                ds_list: vec![addr_list(&device_info)],
            }
        } else if let Some(group) = self.layout_manager.stripe_group_devices(&args.device_id) {
            // Composite (striped) deviceid: resolve the placement's
            // ordered device list — the ORDER here is the stripe map
            // clients apply, so it must come from the pinned group,
            // never from the registry's current membership/iteration
            // order. Endpoints stay live (a re-registered DS serves
            // its new address); a missing group member is NoEnt, not
            // a silently shuffled stripe pattern.
            debug!(
                "🔧 Composite stripe deviceid: {} pinned DSes {:?}",
                group.len(),
                group
            );

            let mut ds_list = Vec::with_capacity(group.len());
            for id in &group {
                match self.device_registry.get(id) {
                    Some(d) => ds_list.push(addr_list(&d)),
                    None => {
                        warn!(
                            "❌ Stripe-group DS '{}' not registered — refusing GETDEVICEINFO",
                            id
                        );
                        return Err(GetDeviceInfoError::NoEnt);
                    }
                }
            }

            DeviceAddr4 {
                ds_list,
            }
        } else {
            warn!(
                "❌ Unknown deviceid {:02x?} — no registered DS and no stripe group",
                &args.device_id[0..8]
            );
            return Err(GetDeviceInfoError::NoEnt);
        };

        debug!(
            "📤 Returning device address: {} DS(es), {:?} addr(s) each",
            device_addr.ds_list.len(),
            device_addr.ds_list.iter().map(Vec::len).collect::<Vec<_>>()
        );

        Ok(GetDeviceInfoResult {
            device_addr,
            notification: Vec::new(),
        })
    }

    /// Handle LAYOUTRETURN operation (opcode 51)
    ///
    /// Client returns a layout to the server, indicating it no longer
    /// needs it.
    pub fn layoutreturn(
        &self,
        args: LayoutReturnArgs,
    ) -> Result<LayoutReturnResult, LayoutReturnError> {
        debug!(
            "LAYOUTRETURN: layout_type={:?}, iomode={:?}, return_type={:?}",
            args.layout_type, args.iomode, args.return_type
        );

        // Validate layout type (support both FILE and FlexFiles)
        match args.layout_type {
            LayoutType::NfsV4_1Files | LayoutType::FlexFiles => {
                // Supported
            }
            _ => {
                warn!("Unsupported layout type: {:?}", args.layout_type);
                return Err(LayoutReturnError::UnknownLayoutType);
            }
        }

        let mut new_stateid = None;
        match args.return_type {
            LayoutReturnType::File { stateid, layout_body, .. } => {
                // Process FFLv4 layout return body if present
                if args.layout_type == LayoutType::FlexFiles && !layout_body.is_empty() {
                    let body_bytes = bytes::Bytes::from(layout_body);
                    self.process_fflv4_layout_return(&body_bytes, &stateid)?;
                }

                // This iomode's segments; a layout with others left stays,
                // and the reply carries its stateid.
                new_stateid = self
                    .layout_manager
                    .return_layout_iomode(&stateid, args.iomode)
                    .map_err(|e| {
                        warn!("Layout return failed: {}", e);
                        LayoutReturnError::BadStateId
                    })?;
            }
            LayoutReturnType::Fsid => {
                // Drop every layout this client holds in `fsid`. The
                // by-client/by-fsid index lives on `LayoutOwner` so the
                // manager filters internally; we just hand it the keys.
                let dropped = self.layout_manager
                    .return_fsid_for_client(args.client_id, args.fsid);
                debug!(
                    "LAYOUTRETURN FSID: released {} layout(s) for client_id={} fsid={}",
                    dropped.len(), args.client_id, args.fsid,
                );
            }
            LayoutReturnType::All => {
                // Linux issues this during unmount. Drop every layout
                // owned by this client across all filesystems.
                let dropped = self.layout_manager
                    .return_all_for_client(args.client_id);
                debug!(
                    "LAYOUTRETURN ALL: released {} layout(s) for client_id={}",
                    dropped.len(), args.client_id,
                );
            }
        }

        Ok(LayoutReturnResult { new_stateid })
    }

    /// Process FFLv4 layout return body (errors and statistics)
    fn process_fflv4_layout_return(
        &self,
        layout_body: &bytes::Bytes,
        stateid: &[u8; 16],
    ) -> Result<(), LayoutReturnError> {
        use crate::nfs::xdr::XdrDecoder;
        use crate::pnfs::protocol::FfLayoutReturn4;

        let mut decoder = XdrDecoder::new(layout_body.clone());
        let ff_return = FfLayoutReturn4::decode(&mut decoder)
            .map_err(|e| {
                warn!("Failed to decode FFLv4 layout return: {}", e);
                LayoutReturnError::Inval
            })?;

        // Process error reports
        if !ff_return.ioerr_report.is_empty() {
            debug!(
                "📋 LAYOUTRETURN received {} error reports for layout {:?}",
                ff_return.ioerr_report.len(),
                &stateid[0..4]
            );

            for (i, err_report) in ff_return.ioerr_report.iter().enumerate() {
                debug!(
                    "   Error report {}: offset={}, length={}, {} device errors",
                    i, err_report.offset, err_report.length, err_report.errors.len()
                );

                for (j, dev_err) in err_report.errors.iter().enumerate() {
                    warn!(
                        "      Device error {}: device_id={:02x?}, status=0x{:x}, opnum={}",
                        j,
                        &dev_err.device_id[0..4],
                        dev_err.status,
                        dev_err.opnum
                    );

                    // Mark device as degraded if errors are persistent
                    // TODO: Implement error threshold and device health tracking
                    if dev_err.status != 0 {
                        warn!("      ⚠️ Device {:02x?} experienced I/O error - may need recovery",
                              &dev_err.device_id[0..4]);
                    }
                }
            }
        }

        // Process statistics reports
        if !ff_return.iostats_report.is_empty() {
            debug!(
                "📊 LAYOUTRETURN received {} statistics reports for layout {:?}",
                ff_return.iostats_report.len(),
                &stateid[0..4]
            );

            for (i, stats) in ff_return.iostats_report.iter().enumerate() {
                debug!(
                    "   Stats report {}: offset={}, length={}, device={:02x?}",
                    i, stats.offset, stats.length, &stats.device_id[0..4]
                );
                debug!(
                    "      Read: {} bytes, {} ops",
                    stats.read.bytes, stats.read.ops
                );
                debug!(
                    "      Write: {} bytes, {} ops",
                    stats.write.bytes, stats.write.ops
                );

                // TODO: Store statistics for performance monitoring and optimization
                // This data can be used to:
                // - Identify hot files/ranges
                // - Optimize layout policies
                // - Detect performance bottlenecks
                // - Trigger data migration
            }
        }

        Ok(())
    }

    /// Handle LAYOUTCOMMIT operation (opcode 52)
    ///
    /// Client commits changes made through a layout (e.g., updates file size
    /// after writes to data servers).
    ///
    /// Per RFC 8435 Section 7, the MDS must ensure data stability before
    /// processing LAYOUTCOMMIT and updating metadata.
    pub fn layoutcommit(
        &self,
        args: LayoutCommitArgs,
    ) -> Result<LayoutCommitResult, LayoutCommitError> {
        debug!(
            "📝 LAYOUTCOMMIT: offset={}, length={}, stateid={:?}",
            args.offset,
            args.length,
            &args.stateid[0..4]
        );

        // Verify layout exists
        let layout = self.layout_manager
            .get_layout(&args.stateid)
            .ok_or_else(|| {
                warn!("Layout not found for commit: {:?}", &args.stateid[0..4]);
                LayoutCommitError::BadStateId
            })?;

        // Extract file information from layout
        debug!(
            "   Layout has {} segments for filehandle length={}",
            layout.segments.len(),
            layout.filehandle.len()
        );

        // Update file metadata if new offset is provided
        let new_size = if let Some(new_offset) = args.new_offset {
            debug!("   Updating file size to {} bytes", new_offset);

            // Try to update file size via filehandle
            if let Err(e) = self.update_file_size(&layout.filehandle, new_offset) {
                warn!("   Failed to update file size: {}", e);
                // Don't fail the operation - the metadata update is best-effort
            }

            Some(new_offset)
        } else {
            debug!("   No size update requested");
            None
        };

        // Update modification time
        let new_time = if args.new_time.is_some() {
            args.new_time
        } else {
            // Use current time if not specified
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_nanos() as u64);

            if let Some(time) = now {
                debug!("   Setting mtime to current time: {}", time);
                if let Err(e) = self.update_file_mtime(&layout.filehandle, time) {
                    warn!("   Failed to update mtime: {}", e);
                }
            }

            now
        };

        debug!("   ✅ LAYOUTCOMMIT completed successfully");

        Ok(LayoutCommitResult {
            new_size,
            new_time,
        })
    }

    /// Update file size based on filehandle
    fn update_file_size(&self, filehandle: &[u8], new_size: u64) -> Result<(), String> {
        use std::fs;
        
        use crate::nfs::v4::filehandle_pnfs;

        // Parse filehandle to get file path
        let path = if filehandle.len() >= 21 && filehandle[0] == 2 {
            // pNFS filehandle - extract file_id
            let fh = crate::nfs::v4::protocol::Nfs4FileHandle {
                data: filehandle.to_vec(),
            };

            match filehandle_pnfs::parse_pnfs_filehandle(&fh) {
                Ok((_, file_id, _stripe_index)) => {
                    // For MDS, we need to map file_id back to original file
                    // Since we don't have a persistent mapping yet, use a simple approach
                    // TODO: Implement persistent file_id -> path mapping
                    let base_path = std::path::Path::new("/data");
                    base_path.join(format!("{:016x}", file_id))
                }
                Err(e) => {
                    return Err(format!("Failed to parse pNFS filehandle: {}", e));
                }
            }
        } else {
            // Traditional filehandle - we can't easily extract path
            // TODO: Implement filehandle -> path mapping
            return Err("Traditional filehandle path resolution not implemented".to_string());
        };

        // Truncate or extend file to new size
        match fs::OpenOptions::new().write(true).open(&path) {
            Ok(file) => {
                if let Err(e) = file.set_len(new_size) {
                    return Err(format!("Failed to set file size: {}", e));
                }
                Ok(())
            }
            Err(e) => {
                // File might not exist on MDS if it's on DS
                Err(format!("File not found on MDS: {}", e))
            }
        }
    }

    /// Update file modification time
    fn update_file_mtime(&self, filehandle: &[u8], mtime_nanos: u64) -> Result<(), String> {
        
        use filetime::{FileTime, set_file_mtime};
        use crate::nfs::v4::filehandle_pnfs;

        // Parse filehandle to get file path (same logic as update_file_size)
        let path = if filehandle.len() >= 21 && filehandle[0] == 2 {
            let fh = crate::nfs::v4::protocol::Nfs4FileHandle {
                data: filehandle.to_vec(),
            };

            match filehandle_pnfs::parse_pnfs_filehandle(&fh) {
                Ok((_, file_id, _)) => {
                    let base_path = std::path::Path::new("/data");
                    base_path.join(format!("{:016x}", file_id))
                }
                Err(e) => {
                    return Err(format!("Failed to parse pNFS filehandle: {}", e));
                }
            }
        } else {
            return Err("Traditional filehandle path resolution not implemented".to_string());
        };

        // Convert nanos to seconds for filetime
        let secs = (mtime_nanos / 1_000_000_000) as i64;
        let nsecs = (mtime_nanos % 1_000_000_000) as u32;
        let mtime = FileTime::from_unix_time(secs, nsecs);

        set_file_mtime(&path, mtime)
            .map_err(|e| format!("Failed to set mtime: {}", e))
    }

    /// Handle GETDEVICELIST operation (opcode 48)
    /// 
    /// Returns a list of all available device IDs.
    pub fn getdevicelist(
        &self,
        args: GetDeviceListArgs,
    ) -> Result<GetDeviceListResult, GetDeviceListError> {
        debug!(
            "GETDEVICELIST: layout_type={:?}, maxdevices={}",
            args.layout_type, args.maxdevices
        );

        // Validate layout type
        if args.layout_type != LayoutType::NfsV4_1Files {
            warn!("Unsupported layout type: {:?}", args.layout_type);
            return Err(GetDeviceListError::UnknownLayoutType);
        }

        // Get all active devices
        let devices = self.device_registry.list_active();
        let device_ids: Vec<DeviceId> = devices
            .iter()
            .take(args.maxdevices as usize)
            .map(|d| d.binary_device_id)
            .collect();

        Ok(GetDeviceListResult {
            cookie: 0,
            cookieverf: [0u8; 8],
            device_ids,
            eof: true,
        })
    }
}

/// `NFS4_UINT64_MAX` as a layout length: from the offset through
/// end-of-file, however long the file grows (RFC 8881 §18.43.3).
pub const NFS4_UINT64_MAX: u64 = u64::MAX;

/// The byte range every files or flexfiles LAYOUTGET grants, as
/// `(offset, length)`: the whole file, `[0, NFS4_UINT64_MAX)`, whatever
/// was asked, READ and RW alike.
///
/// Linux asks for a whole-file layout inside OPEN only when it holds no
/// layout for the file and, for a reader, the file has no cached pages
/// (`_lgopen_prepare_attached`). Every other layout comes from a
/// LAYOUTGET for just the pages it is about to read or write:
/// `req_offset` and `wb_bytes`, page-aligned (`filelayout_pg_init_read`,
/// `filelayout_pg_init_write`). Reads take that path on every open of a
/// file read before, since its pages are cached; writes take it when the
/// client already holds a layout for the file (a reader has it open),
/// when it opened the file under a delegation and sent no OPEN, and after
/// a recall. Echoing the range meant the next I/O anywhere else in the
/// file, such as a Parquet column chunk after the footer, needed another
/// LAYOUTGET, and every DS READ or WRITE stopped at the layout's end
/// (`pnfs_generic_pg_test`), so at 4 KiB. Every grant then minted a new
/// stateid, and a reply whose stateid differs from the one the client
/// holds reads to Linux as "an entirely new state ID": it marks every
/// segment it holds for return, drops the reply and sends that I/O
/// through the MDS (`pnfs_layout_process`). So a second range cost two
/// LAYOUTGETs, a LAYOUTRETURN and a trip through the MDS, and the layout
/// it had was gone. A whole-file grant covers every later I/O while the
/// layout is held, and a LAYOUTGET that still comes, an RW one from a
/// client holding READ, extends the held layout under its own stateid
/// (`LayoutManager::grant_layout`).
///
/// RFC 8881 allows it. Table 22 bounds a reply only from below: its
/// offset MUST be <= the request's, and it must reach at least
/// `minlength` past it (through EOF for a READ that asks for
/// `NFS4_UINT64_MAX`, and `NFS4_UINT64_MAX` itself for RW). The range
/// gives a client no access it did not have: a DS handle
/// (`pnfs::ds_fh`) names a file and a stripe, never a range or an
/// iomode. And nothing in flint reads a granted range back: recalls,
/// delegation conflicts, the truncate gate and LAYOUTCOMMIT all work per
/// file. knfsd's flexfiles layouts are whole-file for both iomodes too.
pub const GRANTED_RANGE: (u64, u64) = (0, NFS4_UINT64_MAX);

// ============================================================================
// Operation Arguments and Results
// ============================================================================

/// LAYOUTGET arguments (RFC 8881 Section 18.43.1)
#[derive(Debug, Clone)]
pub struct LayoutGetArgs {
    pub signal_layout_avail: bool,
    pub layout_type: LayoutType,
    pub iomode: IoMode,
    pub offset: u64,
    pub length: u64,
    pub minlength: u64,
    pub stateid: [u8; 16],
    pub maxcount: u32,
    pub filehandle: Vec<u8>,
    /// Export-relative path of the file (resolved from the CFH by the
    /// dispatcher). Keys the pinned per-file placement — the same
    /// identity the DSes use for path-nested local storage.
    pub file_key: String,
    /// Identity of the issuing client / session / fsid (set by the
    /// COMPOUND dispatcher from `CompoundContext`). Tracked on the
    /// resulting layout so CB_LAYOUTRECALL can find its session and
    /// LAYOUTRETURN with `return_type=ALL`/`FSID` can filter by client.
    pub owner: LayoutOwner,
}

/// LAYOUTGET result (RFC 8881 Section 18.43.2)
#[derive(Debug, Clone)]
pub struct LayoutGetResult {
    pub return_on_close: bool,
    pub stateid: [u8; 16],
    pub layouts: Vec<Layout>,
}

/// Layout structure
#[derive(Debug, Clone)]
pub struct Layout {
    pub offset: u64,
    pub length: u64,
    pub iomode: IoMode,
    pub layout_type: LayoutType,
    pub segments: Vec<LayoutSegment>,
    /// Stripe unit (`nfl_util`) from the file's pinned placement —
    /// NOT the live config, which may have changed since the file was
    /// first striped.
    pub stripe_unit: u64,
    /// The composite deviceid advertising this file's stripe group.
    /// Derived from the placement's ordered device list; the encoder
    /// must use this verbatim so GETDEVICEINFO resolves to the same
    /// group.
    pub device_id_bin: [u8; 16],
    /// The placement's immutable file identity. Nonzero ⇒ the encoder
    /// emits per-DS v2 file-ID filehandles in nfl_fh_list (DS storage
    /// keyed by identity, rename-safe); 0 ⇒ legacy empty fh list (DSes
    /// rebase the MDS path filehandle).
    pub file_id: u64,
    /// How many DSes the file is striped over, from the pinned
    /// placement — the wire's stripe width. The encoder MUST take it
    /// from here and never from `segments.len()`: the segment list is
    /// internal bookkeeping whose length has been a per-unit count in
    /// the past, and deriving the width from it advertised a rotation
    /// that disagreed with where the bytes actually live (1.43.0's
    /// F-OCIAB-1/2 — zeros returned with NFS4_OK). Same rule as
    /// `stripe_unit`, `device_id_bin` and `file_id`: everything the
    /// stripe map is made of comes from the placement.
    pub stripe_width: usize,
}

/// LAYOUTGET errors
#[derive(Debug, Clone, Copy)]
pub enum LayoutGetError {
    LayoutUnavailable,
    UnknownLayoutType,
    BadStateId,
    Io,
    /// Transient refusal (NFS4ERR_LAYOUTTRYLATER): the file is
    /// truncate-dirty — its new size reached the MDS stub but not yet
    /// every pinned DS's stripe file, so a fresh layout would expose
    /// stale bytes beyond the new EOF.
    TryLater,
}

/// GETDEVICEINFO arguments (RFC 8881 Section 18.40.1)
#[derive(Debug, Clone)]
pub struct GetDeviceInfoArgs {
    pub device_id: DeviceId,
    pub layout_type: LayoutType,
    pub maxcount: u32,
    pub notify_types: Vec<u32>,
}

/// GETDEVICEINFO result (RFC 8881 Section 18.40.2)
#[derive(Debug, Clone)]
pub struct GetDeviceInfoResult {
    pub device_addr: DeviceAddr4,
    pub notification: Vec<u32>,
}

/// Device address structure (RFC 8881 Section 3.3.14 / §13.2.1).
///
/// `ds_list` is stripe-ordered: one inner Vec per data server, and each
/// inner Vec is that ONE DS's complete client-path address list — the
/// wire's `multipath_list4` ([0] = primary, the rest are trunking
/// extras the kernel adds a transport per). The two dimensions must
/// never be conflated: the outer list is the stripe map, the inner
/// list is bandwidth to a single DS.
///
/// There is no netid field: each endpoint carries its own transport
/// (`rdma://host:port`, bare = tcp — `protocol::split_endpoint_transport`)
/// because netaddr4 does, per address. One field for the whole device
/// could not say "this DS over RDMA, that one over TCP".
#[derive(Debug, Clone)]
pub struct DeviceAddr4 {
    pub ds_list: Vec<Vec<String>>,
}

/// GETDEVICEINFO errors
#[derive(Debug, Clone, Copy)]
pub enum GetDeviceInfoError {
    NoEnt,
    UnknownLayoutType,
    TooSmall,
}

/// LAYOUTRETURN arguments (RFC 8881 Section 18.44.1)
///
/// `client_id` and `fsid` are *not* on the wire — they're resolved by the
/// dispatcher from the SEQUENCE-bound session and the CFH respectively.
/// We need them here because FSID/ALL filter `LayoutManager.by_owner` and
/// `LayoutOwner.fsid`.
#[derive(Debug, Clone)]
pub struct LayoutReturnArgs {
    pub reclaim: bool,
    pub layout_type: LayoutType,
    pub iomode: IoMode,
    pub return_type: LayoutReturnType,
    pub client_id: u64,
    pub fsid: u64,
}

/// Layout return type
#[derive(Debug, Clone)]
pub enum LayoutReturnType {
    File {
        offset: u64,
        length: u64,
        stateid: [u8; 16],
        layout_body: Vec<u8>,
    },
    Fsid,
    All,
}

/// LAYOUTRETURN result (RFC 8881 Section 18.44.2)
#[derive(Debug, Clone)]
pub struct LayoutReturnResult {
    pub new_stateid: Option<[u8; 16]>,
}

/// LAYOUTRETURN errors
#[derive(Debug, Clone, Copy)]
pub enum LayoutReturnError {
    BadStateId,
    UnknownLayoutType,
    Inval,
}

/// LAYOUTCOMMIT arguments (RFC 8881 Section 18.42.1)
#[derive(Debug, Clone)]
pub struct LayoutCommitArgs {
    pub offset: u64,
    pub length: u64,
    pub reclaim: bool,
    pub stateid: [u8; 16],
    pub new_offset: Option<u64>,
    pub new_time: Option<u64>,
    pub layout_body: Vec<u8>,
}

/// LAYOUTCOMMIT result (RFC 8881 Section 18.42.2)
#[derive(Debug, Clone)]
pub struct LayoutCommitResult {
    pub new_size: Option<u64>,
    pub new_time: Option<u64>,
}

/// LAYOUTCOMMIT errors
#[derive(Debug, Clone, Copy)]
pub enum LayoutCommitError {
    BadStateId,
    Inval,
    Io,
}

/// GETDEVICELIST arguments (RFC 8881 Section 18.41.1)
#[derive(Debug, Clone)]
pub struct GetDeviceListArgs {
    pub layout_type: LayoutType,
    pub maxdevices: u32,
    pub cookie: u64,
    pub cookieverf: [u8; 8],
}

/// GETDEVICELIST result (RFC 8881 Section 18.41.2)
#[derive(Debug, Clone)]
pub struct GetDeviceListResult {
    pub cookie: u64,
    pub cookieverf: [u8; 8],
    pub device_ids: Vec<DeviceId>,
    pub eof: bool,
}

/// GETDEVICELIST errors
#[derive(Debug, Clone, Copy)]
pub enum GetDeviceListError {
    UnknownLayoutType,
    TooSmall,
}



/// One TruncateStripeFile RPC to one DS, through the shared client
/// cache. Transport failures evict the cached client so the next
/// attempt re-dials.
async fn ds_truncate_one(
    clients: &DashMap<String, crate::pnfs::grpc::AuthedDsControlClient>,
    endpoint: &str,
    device_id: &str,
    rel_path: &str,
    new_length: u64,
) -> Result<(), String> {
    const DIAL_TIMEOUT: Duration = Duration::from_secs(2);
    const RPC_TIMEOUT: Duration = Duration::from_secs(3);

    let mut client = match clients.get(endpoint).map(|c| c.clone()) {
        Some(c) => c,
        None => {
            let uri = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                endpoint.to_string()
            } else {
                format!("http://{}", endpoint)
            };
            // TLS when FLINT_PNFS_CONTROL_TLS_DIR is set (Phase 5).
            let channel = tokio::time::timeout(DIAL_TIMEOUT, crate::pnfs::control_tls::connect(&uri, None))
                .await
                .map_err(|_| format!("dial {} timed out", endpoint))?
                .map_err(|e| format!("dial {}: {}", endpoint, e))?;
            let c = crate::pnfs::grpc::authed_ds_control_client(channel);
            clients.insert(endpoint.to_string(), c.clone());
            c
        }
    };

    let req = crate::pnfs::grpc::TruncateStripeFileRequest {
        device_id: device_id.to_string(),
        rel_path: rel_path.to_string(),
        new_length,
    };
    match tokio::time::timeout(RPC_TIMEOUT, client.truncate_stripe_file(tonic::Request::new(req)))
        .await
    {
        Ok(Ok(resp)) => {
            let r = resp.into_inner();
            if r.ok {
                Ok(())
            } else {
                // The DS answered and refused — not a channel problem.
                Err(format!("DS {} refused: {}", device_id, r.message))
            }
        }
        Ok(Err(status)) => {
            clients.remove(endpoint);
            Err(format!("DS {} rpc failed: {}", device_id, status))
        }
        Err(_) => {
            clients.remove(endpoint);
            Err(format!("DS {} rpc timed out", device_id))
        }
    }
}

/// Push `new_size` to every pinned DS's stripe file for one file.
/// Returns true only when EVERY DS confirmed — anything less leaves
/// the truncate-dirty gate in place.
async fn truncate_fanout(
    device_registry: &DeviceRegistry,
    clients: &DashMap<String, crate::pnfs::grpc::AuthedDsControlClient>,
    export_fs_path: &str,
    file_key: &str,
    placement: &FilePlacement,
    new_size: u64,
) -> bool {
    let legacy_rel = format!("{}/{}", export_fs_path.trim_start_matches('/'), file_key);
    let mut all_ok = true;
    for (slot, device_id) in placement.device_ids.iter().enumerate() {
        let rel = if placement.file_id != 0 {
            placement.stripe_rel_path(slot)
        } else {
            legacy_rel.clone()
        };
        let Some(info) = device_registry.get(device_id) else {
            warn!(
                "✂️ truncate('{}'): DS {} not registered with this MDS incarnation",
                file_key, device_id
            );
            all_ok = false;
            continue;
        };
        let Some(endpoint) = info.control_endpoint else {
            warn!(
                "✂️ truncate('{}'): DS {} advertises no DsControl listener (set bind.controlPort)",
                file_key, device_id
            );
            all_ok = false;
            continue;
        };
        match ds_truncate_one(clients, &endpoint, device_id, &rel, new_size).await {
            Ok(()) => debug!("✂️ {}: {} set_len({}) confirmed", device_id, rel, new_size),
            Err(e) => {
                warn!("✂️ truncate('{}') on {}: {}", file_key, device_id, e);
                all_ok = false;
            }
        }
    }
    all_ok
}

// ── F66: the MDS fallback-I/O proxy ─────────────────────────────────────
// docs/plans/mds-fallback-proxy-plan.md. A layout-less client's I/O
// through the MDS is applied to the stripes over the same DsControl
// channel truncate_fanout proved, instead of being refused with
// NFS4ERR_IO — which fsx showed surfacing as msync EIO on a HEALTHY
// client (the straggler write queued during the truncate-time no-layout
// window; LAYOUTGET succeeded 200 µs before the refused WRITE).

/// Kill switch: FLINT_MDS_FALLBACK_PROXY, default ON. OFF restores the
/// pre-F66 FailFast verbatim — the bug, but an operator diagnosing
/// corruption must be able to remove the proxy's write channel from the
/// suspect list in one restart. Read once; a flip requires the restart
/// it implies anyway.
fn fallback_proxy_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("FLINT_MDS_FALLBACK_PROXY").as_deref(),
            Ok("0") | Ok("off") | Ok("false")
        )
    })
}

/// Dial-once client cache access, the exact pattern `ds_truncate_one`
/// proved: transport failures evict so the next attempt re-dials.
async fn dial_control_client(
    clients: &DashMap<String, crate::pnfs::grpc::AuthedDsControlClient>,
    endpoint: &str,
) -> Result<crate::pnfs::grpc::AuthedDsControlClient, String> {
    const DIAL_TIMEOUT: Duration = Duration::from_secs(2);
    if let Some(c) = clients.get(endpoint).map(|c| c.clone()) {
        return Ok(c);
    }
    let uri = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint.to_string()
    } else {
        format!("http://{}", endpoint)
    };
    // TLS when FLINT_PNFS_CONTROL_TLS_DIR is set (Phase 5).
    let channel = tokio::time::timeout(DIAL_TIMEOUT, crate::pnfs::control_tls::connect(&uri, None))
        .await
        .map_err(|_| format!("dial {} timed out", endpoint))?
        .map_err(|e| format!("dial {}: {}", endpoint, e))?;
    let c = crate::pnfs::grpc::authed_ds_control_client(channel);
    clients.insert(endpoint.to_string(), c.clone());
    Ok(c)
}

/// Zero-fill-and-truncate assembly for a proxied READ: pure, so the
/// hole semantics are unit-testable without a DS. `chunks` are
/// `(file_offset, bytes_the_DS_returned)` — SHORT and EMPTY entries are
/// holes the DS reported raw (it does not know the file size; only the
/// stub does, and that authority is exercised HERE and nowhere else).
fn assemble_fallback_read(
    chunks: &[(u64, Vec<u8>)],
    offset: u64,
    count: u32,
    stub_size: u64,
) -> (Vec<u8>, bool) {
    let want = (count as u64).min(stub_size.saturating_sub(offset)) as usize;
    let mut out = vec![0u8; want];
    for (co, data) in chunks {
        if data.is_empty() {
            continue; // hole — stays zero
        }
        let start = (co - offset) as usize;
        if start >= want {
            continue; // chunk entirely past EOF — stub size rules
        }
        let n = data.len().min(want - start);
        out[start..start + n].copy_from_slice(&data[..n]);
    }
    let eof = offset + want as u64 >= stub_size;
    (out, eof)
}

impl PnfsOperationHandler {
    /// Resolve one chunk's (device_id, control endpoint, stripe path).
    fn proxy_target(
        &self,
        placement: &FilePlacement,
        file_key: &str,
        chunk_offset: u64,
    ) -> Result<(String, String, String), String> {
        if placement.file_id == 0 {
            // Legacy pins rotate their stripe pattern by a hash of the
            // FILEHANDLE (see the dispatcher's layout encode), which
            // this path does not carry — an unrotated guess writes the
            // wrong stripe file. The disposition never answers Proxy
            // for legacy pins; this is the belt behind that gate.
            return Err(format!(
                "legacy path-keyed pin '{}' — proxy unsupported (FH-derived rotation)",
                file_key
            ));
        }
        let slot = placement.slot_for_offset(chunk_offset);
        let device_id = placement.device_ids[slot].clone();
        let info = self
            .device_registry
            .get(&device_id)
            .ok_or_else(|| format!("DS {} not registered", device_id))?;
        let endpoint = info
            .control_endpoint
            .ok_or_else(|| format!("DS {} advertises no DsControl listener", device_id))?;
        let rel = if placement.file_id != 0 {
            placement.stripe_rel_path(slot)
        } else {
            self.legacy_stripe_rel_path(file_key)
        };
        Ok((device_id, endpoint, rel))
    }

    pub(crate) async fn proxy_fallback_read_impl(
        &self,
        file_key: &str,
        offset: u64,
        count: u32,
        stub_size: u64,
    ) -> Result<(Vec<u8>, bool), String> {
        const RPC_TIMEOUT: Duration = Duration::from_secs(3);
        let placement = self
            .layout_manager
            .placement_for(file_key)
            .ok_or_else(|| format!("no placement for '{}'", file_key))?;
        // Reads past EOF need no DS at all — the stub decides.
        let effective = (count as u64).min(stub_size.saturating_sub(offset));
        let mut chunks: Vec<(u64, Vec<u8>)> = Vec::with_capacity(2);
        for (co, cl) in placement.split_at_stripe_bounds(offset, effective) {
            let (device_id, endpoint, rel) = self.proxy_target(&placement, file_key, co)?;
            let mut client = dial_control_client(&self.ds_control_clients, &endpoint).await?;
            let req = crate::pnfs::grpc::ReadStripeRequest {
                device_id: device_id.clone(),
                rel_path: rel,
                offset: co,
                count: cl as u32,
            };
            let resp = tokio::time::timeout(
                RPC_TIMEOUT,
                client.read_stripe(tonic::Request::new(req)),
            )
            .await
            .map_err(|_| {
                self.ds_control_clients.remove(&endpoint);
                format!("ReadStripe to {} timed out", device_id)
            })?
            .map_err(|e| {
                self.ds_control_clients.remove(&endpoint);
                format!("ReadStripe to {}: {}", device_id, e)
            })?
            .into_inner();
            if !resp.ok {
                return Err(format!("DS {} refused ReadStripe: {}", device_id, resp.message));
            }
            chunks.push((co, resp.data));
        }
        Ok(assemble_fallback_read(&chunks, offset, count, stub_size))
    }

    pub(crate) async fn proxy_fallback_write_impl(
        &self,
        file_key: &str,
        offset: u64,
        data: bytes::Bytes,
    ) -> Result<(), String> {
        const RPC_TIMEOUT: Duration = Duration::from_secs(5);
        let placement = self
            .layout_manager
            .placement_for(file_key)
            .ok_or_else(|| format!("no placement for '{}'", file_key))?;
        for (co, cl) in placement.split_at_stripe_bounds(offset, data.len() as u64) {
            let (device_id, endpoint, rel) = self.proxy_target(&placement, file_key, co)?;
            let mut client = dial_control_client(&self.ds_control_clients, &endpoint).await?;
            let start = (co - offset) as usize;
            let req = crate::pnfs::grpc::WriteStripeRequest {
                device_id: device_id.clone(),
                rel_path: rel,
                offset: co,
                data: data[start..start + cl as usize].to_vec(),
            };
            let resp = tokio::time::timeout(
                RPC_TIMEOUT,
                client.write_stripe(tonic::Request::new(req)),
            )
            .await
            .map_err(|_| {
                self.ds_control_clients.remove(&endpoint);
                format!("WriteStripe to {} timed out", device_id)
            })?
            .map_err(|e| {
                self.ds_control_clients.remove(&endpoint);
                format!("WriteStripe to {}: {}", device_id, e)
            })?
            .into_inner();
            if !resp.ok {
                return Err(format!("DS {} refused WriteStripe: {}", device_id, resp.message));
            }
            info!(
                "🔁 fallback WRITE proxied: '{}' [{}, +{}) → {} (durable)",
                file_key, co, cl, device_id
            );
        }
        Ok(())
    }
}

/// Fence one block-layout client of a volume — all three layers, in
/// order:
///
///  1. **Durable fence rows** (`extent_fence_client`): the allocator
///     refuses the client all future grants. On reclaim its extents
///     FREE cleanly when the fence was confirmed at the target (the
///     delivered mark below) and QUARANTINE when it was not. The only
///     hard error — without the rows the fence never happened.
///  2. **The PRIMARY fence** (§5, RFC 9561 §2.2): reservation preempt
///     at the target, as the MDS's own NVMe host. Per-command and
///     target-side — delivery does not depend on the client being
///     reachable, which is the point: the client being fenced is
///     precisely the one that stopped answering.
///  3. **The functional-fence backstop**: yank the client's host NQN
///     from the export allow-list. An NQN shared with another live
///     client of the volume survives in the remaining list.
///
/// Steps 2 and 3 are best-effort and LOUD. Their failure never blocks
/// the fence verdict — it only downgrades the reclaim's disposition:
/// a CONFIRMED preempt marks the fence DELIVERED (extents free
/// cleanly; the rig proved a confirmed exclusion is real), an
/// unconfirmed one leaves them quarantining (freeing on an unconfirmed
/// fence is FlintExtentsLostFence.cfg's machine-checked corruption).
/// Returns a one-line summary for the caller's log; the fence rig
/// greps it.
pub async fn fence_block_client(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    context: &str,
    volume: &str,
    client_id: u64,
) -> Result<String, String> {
    let backend = layout_manager.state_backend();
    let witness = layout_manager.block_witness();
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // The durable fence RECORD comes FIRST — before the grant-row fence,
    // the reservation, and the eviction. It is the one trace of the
    // fence that survives everything: the grant rows clear on the
    // client's return-after-fence, the eviction is a deletion, and the
    // reservation dies with the ptpl_file. Capturing it first means a
    // crash anywhere after this point still leaves a positive record the
    // next startup re-establishes the fence from (and it grabs the
    // host_nqn while block_hosts still holds it, pre-eviction).
    // THE FENCE IDENTITY goes to the witness, because the target that
    // must keep this client out may not be this one: after a failover
    // the survivor builds its allow-list from what IT can read, and a
    // fence recorded only here is a fence that does not travel —
    // FlintCompositionFenceLocal.cfg is that counterexample. The
    // ENFORCEMENT that follows (the extent rows, the preempt, the
    // delivered mark) stays local and witness-free.
    let fenced_nqn = match witness.fence_record(volume, client_id, now_unix).await {
        Ok(nqn) => nqn,
        Err(e) => return Err(format!("fence record refused: {e}")),
    };
    match backend.extent_fence_client(volume, client_id).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(format!("fence rows refused: {e}")),
        Err(e) => return Err(format!("fence rows failed: {e}")),
    }
    let mut summary = if fenced_nqn.is_empty() {
        format!("client {client_id} fenced (durable record + rows)")
    } else {
        format!("client {client_id} ({fenced_nqn}) fenced (durable record + rows)")
    };

    let Some(rec) = layout_manager.block_export() else {
        summary.push_str("; no block export attached — rows only");
        return Ok(summary);
    };

    // Preempt BEFORE evicting: the preempt session converges the
    // allow-list from sqlite, and the victim's rows still being there
    // keeps its (now-doomed) admission stable while the reservation is
    // taken away under it.
    match rec.fence_preempt(volume, client_id).await {
        Ok(s) => {
            info!("⛔ {}: reservation preempt — {}", context, s);
            summary.push_str("; reservation preempted");
            // The preempt was CONFIRMED (post-report verified: MDS key
            // holds EA-RO, victim absent) — mark the fence DELIVERED.
            // This is what licenses the reclaim to FREE this client's
            // extents instead of quarantining them
            // (FreeRequiresDelivered, model-gated). A failed mark just
            // means quarantine later — the safe side — so it is loud
            // but never blocks the fence.
            match backend.block_fence_delivered(volume, client_id, now_unix).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::error!(
                        "{}: delivered-mark for client {} refused: {} — its extents \
                         will quarantine instead of freeing",
                        context, client_id, e
                    );
                }
                Err(e) => {
                    tracing::error!(
                        "{}: delivered-mark for client {} failed: {} — its extents \
                         will quarantine instead of freeing",
                        context, client_id, e
                    );
                }
            }
        }
        Err(e) => {
            tracing::error!(
                "{}: reservation preempt of client {} FAILED: {} — falling back to \
                 the allow-list fence only; extents stay QUARANTINE-only (the fence \
                 is unconfirmed, so the reclaim will never free them)",
                context,
                client_id,
                e
            );
            summary.push_str("; preempt FAILED (see log)");
        }
    }

    // The eviction is the allow-list half of the fence, so it lands
    // where the allow-list is read from.
    match witness.host_evict(volume, client_id).await {
        Ok((evicted, _)) if !evicted.is_empty() => {
            if let Err(e) = rec.reconcile_hosts(volume).await {
                tracing::error!(
                    "{}: host eviction of {:?} did not converge: {} — the fenced \
                     client may still reach the device until the next reconcile",
                    context,
                    evicted,
                    e
                );
                summary.push_str("; host eviction DID NOT CONVERGE");
            } else {
                info!(
                    "♻️  {}: evicted {:?} from the export allow-list (functional fence)",
                    context, evicted
                );
                summary.push_str("; host evicted");
            }
        }
        Ok(_) => {
            // The NQN stays: another live client of the volume shares it.
        }
        Err(e) => {
            tracing::error!("{}: host-evict rows for {} refused: {}", context, client_id, e);
            summary.push_str("; host-evict refused");
        }
    }
    Ok(summary)
}

/// Lift one client's fence — the inverse of `fence_block_client`, in
/// the SAFE order:
///
///  1. **Clear the durable record** (`block_unfence`) FIRST. A crash
///     anywhere after leaves the reservation standing with no record —
///     the fence persists at the device (safe direction), and a retry
///     of this lever converges (no record → the release runs again).
///     Clearing also reopens `admit_block_host`, so the client's next
///     LAYOUTGET re-admits it durably.
///  2. **Release the EA-RO reservation** — but ONLY when no OTHER
///     client is still fenced on the volume. The reservation is
///     volume-wide (EA-RO + kernel clients registering no key means it
///     blocks every non-registrant), so it must outlive any single
///     client's unfence while a sibling's fence stands.
///
/// The client's fenced GRANT rows are deliberately untouched: they
/// clear through the client's own LAYOUTRETURN (the return-after-fence
/// clean free) or quarantine on reclaim. Un-marking them would
/// resurrect stale holders that block every free; deleting them would
/// clean-free extents under a client that may still believe it holds
/// them.
pub async fn unfence_block_client(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    context: &str,
    volume: &str,
    client_id: u64,
) -> Result<String, String> {
    let witness = layout_manager.block_witness();
    let cleared = match witness.unfence(volume, client_id).await {
        Ok(cleared) => cleared,
        Err(e) => return Err(format!("unfence record refused: {e}")),
    };
    let mut summary = if cleared {
        format!("client {client_id} unfenced (durable record cleared)")
    } else {
        // Idempotent replay, or a release retry after a crashed first
        // attempt — proceed to the release either way.
        format!("client {client_id} held no fence record (replay)")
    };

    let still_fenced: Vec<u64> = match witness.fenced_all().await {
        Ok(all) => all
            .into_iter()
            .filter(|(v, _)| v == volume)
            .map(|(_, c)| c)
            .collect(),
        Err(e) => return Err(format!("fenced-set read refused: {e}")),
    };
    if !still_fenced.is_empty() {
        summary.push_str(&format!(
            "; reservation KEPT — client(s) {still_fenced:?} still fenced on '{volume}'"
        ));
        return Ok(summary);
    }

    let Some(rec) = layout_manager.block_export() else {
        summary.push_str("; no block export attached — record only");
        return Ok(summary);
    };
    match rec.fence_release(volume).await {
        Ok(s) => {
            info!("✅ {}: reservation release — {}", context, s);
            summary.push_str(&format!("; {s}"));
        }
        Err(e) => {
            // LOUD and non-fatal, but unlike the fence's best-effort
            // arms this failure leaves the client still BLOCKED at the
            // device — the record is already cleared, so a retry of
            // the lever re-runs the release and converges.
            tracing::error!(
                "{}: reservation release on '{}' FAILED: {} — the volume stays fenced \
                 at the device; retry UnfenceBlockClient to converge",
                context,
                volume,
                e
            );
            summary.push_str("; release FAILED (volume still blocked — retry; see log)");
        }
    }

    // NOT notified here, and the negative result is worth keeping.
    //
    // Rig-found (`FENCE=1 UNFENCE=1 NOREBOOT=1`): a fenced client's nvme
    // controller is torn down by the eviction, so recovery re-stages
    // onto a BRAND NEW controller and namespace (/dev/nvme0n1 →
    // /dev/nvme0n2) while the mount still holds a cached blocklayout
    // device for the old one. The obvious remedy — send
    // CB_NOTIFY_DEVICEID from here so the client drops it — was tried
    // and does NOT work: the unfence necessarily precedes the re-stage
    // (attach is refused while the fence stands), so the notification
    // lands before the replacement device exists. It was accepted
    // (1/1) and the write still failed on the old path. Timing it
    // correctly needs a signal the MDS does not have today — "this
    // node's session is up" — which is a csi-node-side event after
    // ensure_session, not anything visible here.
    //
    // So a live mount does not survive its client being fenced: recovery
    // needs a remount (or a node reboot, which is what the operator
    // runbook and the rebooting arm of the drill do).
    Ok(summary)
}

/// Everything a csi-node needs to build the volume's nvme session —
/// `AttachBlockNode`'s answer, resolved MDS-side so the node carries no
/// export-layout knowledge of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAttachInfo {
    pub traddr: String,
    pub trsvcid: u16,
    pub subnqn: String,
    pub nguid: String,
    /// The NQN the MDS admitted. The node MUST connect with exactly
    /// this string — it is also what LAYOUTGET-time admission derives
    /// from the kernel's co_ownerid, so returning it keeps the three
    /// derivations (controller, node, MDS) from ever drifting.
    pub host_nqn: String,
}

/// Per-node host admission for a block-class volume — the
/// ControllerPublish half of csi-node session management (design doc
/// §5). Runs BEFORE any NFS traffic exists: the node's `nvme connect`
/// must succeed before the kernel's first LAYOUTGET tries to resolve
/// the device, and the default-closed allow-list refuses unadmitted
/// hosts. Records the attach durably (tgt-restart replay converges it
/// back), converges the allow-list, and returns the session
/// coordinates. Refused while the node's NQN is fenced on the volume —
/// attach is the one admission door the per-client fence guard cannot
/// see, so it carries its own NQN-level guard.
pub async fn attach_block_node(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    context: &str,
    volume: &str,
    node_name: &str,
) -> Result<BlockAttachInfo, String> {
    let witness = layout_manager.block_witness();
    // THE CLASS GATE — and it cannot be answered from this shard's rows
    // alone, which is the last of the four defects that stranded runbq's
    // client. `volume_is_scsi` reads the geometry cache, seeded from THIS
    // shard's sqlite; shards share nothing, so a sibling asked to
    // re-attach a volume it did not create answers "not block-class" for
    // a volume that is very much block-class. The redirect lane exists
    // precisely to ask siblings — a composer death takes out the shard
    // that holds the row — so the gate had to learn a second source.
    //
    // A SEAT IS PROOF OF CLASS. Seats are minted only by `seat_volume`,
    // which only the block composition path ever calls, so a files-class
    // volume cannot have one: no false admissions are bought with this.
    // And everything past this gate is already witness-derived or
    // deterministic (`node_attach`, `seat_list`, `listener_for`,
    // `stable_ns_identity`), so the class was the ONLY shard-local fact
    // standing between a survivor and a correct answer.
    //
    // Read only when the local rows come up empty: the common case — the
    // volume's own shard answering — costs no witness round trip and
    // stays reachable through a witness outage, exactly as before.
    if !layout_manager.volume_is_scsi(volume) {
        match witness.volume_seat(volume).await {
            Ok(Some(seat)) => info!(
                "{}: '{}' is not in this shard's geometry, but the witness seats it at {} \
                 (epoch {}) — block-class, answering for a volume this shard does not own",
                context, volume, seat.composer, seat.epoch
            ),
            Ok(None) => {
                return Err(format!(
                    "volume '{volume}' is not block-class — nothing to attach (files-class \
                     volumes need no nvme session)"
                ))
            }
            // FAIL CLOSED. An unreadable witness is not evidence of
            // anything, and §13's fail-open — a seat read that errored
            // being taken for an answer — destroyed a live composed
            // volume. Refusing costs a retry: NodeStageVolume is retried,
            // and the recorded endpoint is tried before any sibling, so
            // this arm only ever delays the failover path.
            Err(e) => {
                return Err(format!(
                    "'{volume}' is not in this shard's geometry and the composition witness \
                     is unreadable ({e}) — refusing rather than guessing its class"
                ))
            }
        }
    }
    let Some(rec) = layout_manager.block_export() else {
        // Unlike the fence's rows-only degradation, attach without a
        // reconciler is refused outright: the caller needs listener
        // coordinates that only the reconciler holds, and handing back
        // a durable row with no way to connect would fail later and
        // farther from the cause.
        return Err("no block export attached — this MDS cannot serve block volumes".into());
    };
    let host_nqn = crate::nvmeof_export::flint_host_nqn(node_name);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // The admission goes to the witness — this is the row that makes
    // the client reachable, so it has to be readable by whichever
    // target ends up composing the volume. Its fence guard travels with
    // it, which is what keeps a fenced node refused at a SURVIVOR that
    // never saw the fence being minted.
    match witness
        .node_attach(volume, &host_nqn, node_name, now_unix)
        .await
    {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.refusal(),
                Some(crate::state_backend::extent_alloc::ExtentAllocError::FencedClient)
            ) =>
        {
            return Err(format!(
                "node {node_name} ({host_nqn}) is fenced on '{volume}' — refusing \
                 attach (clear the fence with UnfenceBlockClient to re-admit)"
            ));
        }
        Err(e) => return Err(format!("node attach refused: {e}")),
    }
    // CONVERGE ONLY WHAT THIS TARGET SERVES. The allow-list lives on the
    // COMPOSER's tgt, and after a failover the shard answering this
    // attach is no longer it: the client still asks the MDS it has
    // always asked, and that MDS still answers correctly (the address
    // below comes from the record), but it cannot open a door on
    // somebody else's target — its own converge refuses, rightly,
    // because the lease it would need belongs to the new composer.
    //
    // The rig caught this on the first client redirect after a
    // promotion: the attach was RECORDED and then reported as failed,
    // so the node never dialled the survivor that was already serving.
    // Skipping the local converge is not a gap — the admission is in
    // the witness, and the composer's own level-triggered pass builds
    // its door from there. The node's connect may land a pass early;
    // NodeStageVolume is retried, which is the same contract the
    // refusal above was relying on.
    let seated_here = match rec.seat_list().await {
        Ok(seats) => seats
            .iter()
            .any(|s| s.volume == volume && s.composer == rec.target_id()),
        // Unreadable record: converge as before rather than assume.
        Err(_) => true,
    };
    if seated_here {
        rec.reconcile_hosts(volume).await.map_err(|e| {
            // The durable row stands; a retry (or the next reconcile
            // pass) converges. Surfacing the error makes the CSI
            // attacher retry rather than letting the node connect into
            // a refusal.
            format!("attach recorded but allow-list did not converge: {e}")
        })?;
    } else {
        info!(
            "{}: '{}' is composed elsewhere — the admission is recorded and the composer's \
             next pass opens its door; this shard converges nothing it does not serve",
            context, volume
        );
    }
    // The address the node will dial comes from the volume's record, not
    // from this MDS's configuration: after a failover the seat is what
    // knows where the volume lives, and a csi-node handed a stale traddr
    // connects to a target that no longer serves it.
    let (traddr, trsvcid) = rec.listener_for(volume).await?;
    let (_uuid, nguid) = crate::nvmeof_export::stable_ns_identity(volume);
    info!(
        "🔌 {}: node {} ({}) attached to '{}' — allow-list converged, dial {}:{}",
        context, node_name, host_nqn, volume, traddr, trsvcid
    );
    Ok(BlockAttachInfo {
        traddr,
        trsvcid,
        subnqn: crate::identity::block_volume_export_nqn(volume),
        nguid,
        host_nqn,
    })
}

/// The inverse: drop the node's attach row (ControllerUnpublish) and
/// converge. Idempotent — a replay or a detach after a fence already
/// evicted the row reports "no attach record". The NQN can stay on the
/// allow-list through client-earned `block_hosts` rows; only their own
/// lifecycle (return / lease sweep / fence) removes those.
pub async fn detach_block_node(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    context: &str,
    volume: &str,
    node_name: &str,
) -> Result<String, String> {
    let host_nqn = crate::nvmeof_export::flint_host_nqn(node_name);
    let witness = layout_manager.block_witness();
    let (removed, remaining) = match witness.node_detach(volume, &host_nqn).await {
        Ok(r) => r,
        Err(e) => return Err(format!("node detach refused: {e}")),
    };
    let mut summary = if removed {
        format!("node {node_name} ({host_nqn}) detached from '{volume}'")
    } else {
        format!("node {node_name} held no attach record on '{volume}' (replay)")
    };
    if removed {
        if let Some(rec) = layout_manager.block_export() {
            match rec.reconcile_hosts(volume).await {
                Ok(()) => {
                    if remaining.iter().any(|h| h == &host_nqn) {
                        summary.push_str("; NQN kept (client-earned admission stands)");
                    } else {
                        summary.push_str("; allow-list converged");
                    }
                }
                Err(e) => {
                    // Row is gone; the next converge pass (any admit /
                    // fence / reconcile on the volume) sweeps the tgt.
                    // Loud, not fatal: failing the detach would wedge
                    // ControllerUnpublish on a tgt blip for a node that
                    // has already disconnected.
                    tracing::error!(
                        "{}: detach of {} recorded but allow-list did not converge: {}",
                        context, host_nqn, e
                    );
                    summary.push_str("; allow-list DID NOT CONVERGE (next pass repairs)");
                }
            }
        }
    }
    info!("🔌 {}: {}", context, summary);
    Ok(summary)
}

/// ONE pass of export convergence: re-converge every scsi volume's
/// export chain from durable state, then re-establish every ACTIVE
/// fence from the durable `fenced_clients` record. This is BOTH the
/// startup replay (context `"startup"`) and the periodic reconcile
/// loop (context `"reconcile"`) — one body, so the two can never
/// drift.
///
/// The periodic caller is what finally repairs a **tgt-ONLY restart**
/// (the MDS keeps running; the tgt comes back with empty memory):
/// until it existed, the startup replay and the runbook's
/// roll-the-MDS-after-a-tgt-restart rule were the only repair.
/// `reconcile_all` re-adds each namespace with its ptpl_file — which
/// is also what lets SPDK restore the reservations the ptpl carried —
/// and the fence arm re-acquires EA-RO where the ptpl did NOT survive,
/// marking the fence DELIVERED on confirmation (the crash-window
/// closure, now continuous instead of boot-only). `fence_preempt` is
/// idempotent: when the reservation survived, the pass is a no-op
/// (`registered=false acquired=false`).
///
/// Returns `(volumes reconciled, fences re-established)`.
pub async fn export_reconcile_pass(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    context: &str,
) -> (usize, usize) {
    let Some(reconciler) = layout_manager.block_export() else {
        return (0, 0);
    };
    // Announce this target's coordinates first, and unconditionally: the
    // registry row is a fact about the target, not about any volume, and
    // a shard whose first block volume has not been created yet still
    // needs a row by the time that volume's first attach resolves an
    // address.
    if let Err(e) = reconciler.self_register().await {
        tracing::error!("{} target registration failed: {}", context, e);
    }
    // The pass's subject is every volume this target has anything to do
    // with, which is NOT the same as every volume it serves: a target
    // that merely HOSTS A LEG of someone else's volume has no geometry
    // for it — geometry is recorded at CreateVolume, on the composer —
    // and would drop out of the pass entirely, leaving the leg export
    // nothing ever converges. The seat is what it does have, so the
    // subject is the union.
    //
    // Read from the WITNESS, not this shard's own record: the volumes
    // this target hosts a leg of were seated by somebody else, and in a
    // replicated deployment "somebody else" is a different database on
    // a different node. A seat list read locally is a list of the
    // volumes this shard happens to have heard about.
    let seats: std::collections::HashMap<String, String> = match reconciler.seat_list().await {
        Ok(list) => list.into_iter().map(|s| (s.volume, s.composer)).collect(),
        Err(e) => {
            tracing::error!("{} seat list unreadable: {} — converging none", context, e);
            return (0, 0);
        }
    };
    let mut volumes = layout_manager.scsi_volumes();
    for v in seats.keys() {
        if !volumes.contains(v) {
            volumes.push(v.clone());
        }
    }
    if volumes.is_empty() {
        // No scsi volumes ⇒ no fences either: a fence record exists
        // only for a volume with geometry, and DeleteVolume sweeps
        // both together (drop_volume).
        return (0, 0);
    }

    // THE VERDICTS, before anything that talks to a target: probe every
    // registered target at the coordinates the registry holds, and let
    // the answers decide what the rest of this pass is even about.
    //
    // Note what a verdict does NOT claim. `Unreachable` is about reach,
    // never about liveness — the target may be serving every one of its
    // clients through paths this MDS cannot see, which is exactly the
    // world every belt in FlintComposition was built for.
    let verdicts = reconciler.probe_all_targets().await;
    let condemned: std::collections::HashSet<String> = verdicts
        .iter()
        .filter(|(_, v)| v.is_unreachable())
        .map(|(id, v)| {
            if let crate::pnfs::mds::block_export::Reachability::Unreachable {
                strikes,
                since_unix,
            } = v
            {
                tracing::error!(
                    "🔻 {}: target '{}' UNREACHABLE ({} consecutive failed probes since {}) — \
                     this says nothing about whether it is still serving its clients",
                    context, id, strikes, since_unix
                );
            }
            id.clone()
        })
        .collect();

    // Partition the volumes by the composer their RECORD names. This is
    // the obligation the CAS commit wrote down and left for the prober:
    // once a seat can point somewhere else, "our target is down" stops
    // being the same statement as "this volume is down", and a pass that
    // conflated them would strand every volume that had already been
    // promoted away.
    let me = crate::pnfs::mds::block_export::target_id();
    let mut stranded: Vec<String> = Vec::new();
    let mut serviceable: Vec<String> = Vec::new();
    let mut hosted: Vec<String> = Vec::new();
    for v in &volumes {
        match seats.get(v) {
            Some(c) if condemned.contains(c) => stranded.push(v.clone()),
            // Seated somewhere else and that somewhere is answering:
            // not ours to converge. This reconciler drives one tgt, and
            // the MDS that drives the composer's is the one that owns
            // this volume's export.
            // Seated somewhere else, and this target holds a COPY of
            // it: the leg export is ours to converge — the door the
            // composer mirrors and rebuilds through, and the door
            // `EvictAtLeg` closes when the seat moves. Level-triggered
            // like everything else, so the allow-list follows the seat
            // without anyone remembering to revoke.
            Some(c) if *c != me => {
                tracing::debug!("{} '{}': seated at '{}', not this target", context, v, c);
                hosted.push(v.clone());
            }
            // Seated here, or unseated — the unseated case is left to
            // converge so its refusal is reported where it always was.
            _ => serviceable.push(v.clone()),
        }
    }

    // THE DEAD-MAN, before converging anything. For every volume this
    // target still holds a lease on, renew it; a renewal the record
    // refuses, on a lease that has already expired, means this target
    // has lost the right to serve and must stop itself. It is the only
    // exclusion a composer's LOCAL leg has — eviction at a survivor's
    // leg-export cannot reach a partitioned composer serving its own
    // disk to its own clients.
    for (v, why) in reconciler.deadman_pass().await {
        tracing::error!(
            "⛔ {} '{}': export SUSPENDED by the dead-man — {}",
            context, v, why
        );
    }

    // Every volume whose composer is condemned is a promotion candidate.
    // The CAS's own gates decide; on a single-copy volume they refuse
    // every time, because there is nowhere to promote TO — the correct
    // answer, logged as one rather than left as silence.
    for v in &stranded {
        match reconciler.attempt_promotion(v).await {
            crate::pnfs::mds::block_export::PromotionOutcome::Promoted {
                from,
                to,
                epoch,
                evict_after_unix,
            } => {
                tracing::warn!(
                    "🔀 {} '{}': composer '{}' → '{}' at epoch {} — the deposed lease runs to \
                     {}, and nothing may assemble until it lapses: the deposed composer can \
                     still be acking, and tearing its fan-in away before then is what strands \
                     those writes",
                    context, v, from, to, epoch, evict_after_unix
                );
            }
            crate::pnfs::mds::block_export::PromotionOutcome::NoCandidate { reason } => {
                tracing::warn!("⏸ {} '{}': no promotion — {}", context, v, reason);
            }
            crate::pnfs::mds::block_export::PromotionOutcome::Raced { epoch, composer } => {
                tracing::info!(
                    "{} '{}': promotion raced, seat now epoch {} composer '{}'",
                    context, v, epoch, composer
                );
            }
            crate::pnfs::mds::block_export::PromotionOutcome::Refused(r) => {
                tracing::warn!("{} '{}': promotion refused — {}", context, v, r);
            }
        }
    }

    // The LEG exports, and they come BEFORE the early return below: a
    // target may hold copies of volumes it composes none of, and for
    // that target every list the rest of this pass works from is empty.
    // For each volume this target holds a copy of but does not compose,
    // offer that copy to the composer the record names. Nothing else
    // builds these, and without them a placed leg is an lvol nobody can
    // reach — the composer's rebuild would defer forever on a
    // destination that never answers.
    for v in &hosted {
        if let Err(e) = reconciler.ensure_leg_export(v).await {
            tracing::warn!("{} '{}': leg export not converged — {}", context, v, e);
        }
    }

    // Converging a volume against a target that is not answering
    // produces one error and repairs nothing; the next pass re-probes,
    // and a target that comes back converges then. Volumes seated
    // elsewhere are untouched by their neighbour's outage.
    let volumes = serviceable;
    if volumes.is_empty() {
        return (0, 0);
    }

    // ASSEMBLY, before converging: a volume the record seats here but
    // whose epoch this target holds no lease for has been ELECTED and
    // not yet made to serve. Assembly waits out the deposed composer's
    // horizon, evicts it at this target's leg-export, marks its leg
    // stale, grants this epoch's lease and opens the export with
    // standing fences replayed into the allow-list. Ordinary passes
    // report nothing here — every volume already holds its own lease.
    for (v, outcome) in reconciler.assembly_pass(&volumes).await {
        match outcome {
            crate::pnfs::mds::block_export::AssemblyOutcome::Assembled { epoch, deposed } => {
                tracing::warn!(
                    "🔧 {} '{}': ASSEMBLED at epoch {}{} — the export is up with standing \
                     fences replayed and the allow-list rebuilt from the witness; clients \
                     follow when their node re-resolves the record",
                    context,
                    v,
                    epoch,
                    deposed.map(|d| format!(", deposing '{d}'")).unwrap_or_default()
                );
            }
            crate::pnfs::mds::block_export::AssemblyOutcome::AwaitingHorizon {
                deposed,
                until_unix,
            } => {
                tracing::info!(
                    "⏳ {} '{}': assembly waits for '{}''s lease to lapse at {} — tearing its \
                     fan-in out now would strand its clients' acked writes",
                    context, v, deposed, until_unix
                );
            }
            crate::pnfs::mds::block_export::AssemblyOutcome::AlreadyAssembled { .. } => {}
            crate::pnfs::mds::block_export::AssemblyOutcome::Refused(r) => {
                tracing::error!("{} '{}': assembly refused — {}", context, v, r);
            }
        }
    }

    // THE DEGRADE BARRIER, before the converge that would rebuild the
    // composition: for every volume this target composes, a peer leg
    // under an unreachability verdict is marked STALE and only then
    // removed from the raid. Until that mark lands the composed leg's
    // transport is queueing, so no write can be acked behind the
    // record's back — mark, then degrade, never the other way round.
    for v in &volumes {
        for leg in reconciler.degrade_pass(v).await {
            tracing::warn!("⛓️ {} '{}': degraded away from leg '{}'", context, v, leg);
        }
    }

    reconciler.reconcile_all(&volumes).await;

    // THE REBUILD, spawned and deliberately not awaited. A stale leg is
    // brought back by a sparse copy of the whole volume, which at
    // multi-TB takes hours — and the loop that would be blocked is this
    // one, the loop that renews every serving lease this target holds.
    // The in-flight guard lives in the reconciler, so a pass that comes
    // round while a copy is still running starts nothing new.
    //
    // AFTER the converge, because the slot a leg rejoins through is part
    // of the frame the converge builds. A rebuild that ran first would
    // find no room and refuse.
    for (v, peer) in reconciler.rebuild_candidates(&volumes).await {
        let r = std::sync::Arc::clone(&reconciler);
        let ctx = context.to_string();
        tokio::spawn(async move {
            use crate::pnfs::mds::block_export::RebuildOutcome;
            match r.rebuild_leg(&v, &peer).await {
                RebuildOutcome::Rebuilt { rounds, clusters, .. } => tracing::info!(
                    "✅ {} '{}': leg '{}' rebuilt — {} cluster(s) over {} round(s); the volume \
                     is two copies again",
                    ctx, v, peer, clusters, rounds
                ),
                // The ordinary case while a peer is away or busy: the
                // next pass tries again, so this is not news.
                RebuildOutcome::Deferred(why) => {
                    tracing::debug!("{} '{}': rebuild of '{}' deferred — {}", ctx, v, peer, why)
                }
                // This one IS news: retrying alone will never help.
                RebuildOutcome::Refused(why) => tracing::warn!(
                    "{} '{}': rebuild of leg '{}' REFUSED — {}",
                    ctx, v, peer, why
                ),
                RebuildOutcome::NotNeeded => {}
            }
        });
    }

    // Seats whose composer has no registry row cannot be dialed — the
    // deliberate refusal at every dial site. Say so once per pass,
    // naming the volumes, so the refusal downstream is diagnosable
    // rather than mysterious.
    match reconciler.seat_audit().await {
        Ok(audit) => {
            let orphaned: Vec<String> = audit
                .iter()
                .filter(|(_, resolvable)| !resolvable)
                .map(|(s, _)| format!("{} → '{}'", s.volume, s.composer))
                .collect();
            if !orphaned.is_empty() {
                tracing::error!(
                    "{}: {} volume(s) seated at an UNREGISTERED composer — every fence and \
                     attach for them will be refused until that target registers: {}",
                    context,
                    orphaned.len(),
                    orphaned.join(", ")
                );
            }
        }
        Err(e) => tracing::warn!("{} seat audit unavailable: {}", context, e),
    }

    // The fence IDENTITIES come from the witness; everything this loop
    // then does with them — the delivered mark, the quarantine sweep —
    // is the enforcement lane and stays on this shard's own record.
    let backend = layout_manager.state_backend();
    let mut refenced = 0usize;
    match reconciler.witness().fenced_all().await {
        Ok(fenced) if !fenced.is_empty() => {
            for (v, c) in fenced {
                // Re-fencing THROUGH a condemned composer dials a target
                // that is not answering: it cannot land, and the fence
                // stays undelivered — which is the safe side, and is
                // already what the quarantine holds ranges for. Skip it
                // for the same reason converge is skipped, and leave the
                // record standing so the next pass retries.
                if seats.get(&v).is_some_and(|comp| condemned.contains(comp)) {
                    tracing::warn!(
                        "{} '{}' client {}: re-fence deferred — composer '{}' is unreachable",
                        context,
                        v,
                        c,
                        seats.get(&v).map(String::as_str).unwrap_or("?")
                    );
                    continue;
                }
                match reconciler.fence_preempt(&v, c).await {
                    Ok(s) => {
                        info!("⛔ {} re-fence '{}' client {}: {}", context, v, c, s);
                        refenced += 1;
                        // Confirmed at the target — mark DELIVERED so
                        // the reclaim may free this client's extents.
                        // Loud-only on failure: unmarked = quarantine,
                        // the safe side.
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        match backend.block_fence_delivered(&v, c, now).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => tracing::error!(
                                "{} delivered-mark '{}' client {}: {}",
                                context, v, c, e
                            ),
                            Err(e) => tracing::error!(
                                "{} delivered-mark '{}' client {}: {}",
                                context, v, c, e
                            ),
                        }
                    }
                    Err(e) => tracing::error!(
                        "{} re-fence '{}' client {} FAILED: {} — the client may reach \
                         the device until the next reconcile pass",
                        context, v, c, e
                    ),
                }
            }
        }
        Ok(_) => {}
        Err(e) => tracing::error!("{} fenced-set read failed: {}", context, e),
    }

    // THE QUARANTINE SWEEP, and it runs HERE for one reason: the loop
    // above is the only thing in the server that turns an unconfirmed
    // fence into a confirmed one. A range parked by a fence that landed
    // late is releasable the instant that mark is written, and nothing
    // else ever revisits it — before this, such a range leaked until an
    // operator ran the whole-volume lever.
    //
    // AFTER the retry, never before: sweeping first would re-check the
    // same delivered bits the previous pass already found missing and
    // free nothing, making every release wait a full extra pass. That
    // ordering is asserted by
    // `the_reconcile_pass_sweeps_quarantine_after_confirming_the_fence`,
    // which fails with (1, 8192) left parked if these two are swapped.
    for v in &volumes {
        match backend.block_sweep_quarantine(v).await {
            Ok(Ok((0, _))) => {}
            Ok(Ok((ranges, bytes))) => info!(
                "🧹 {} quarantine sweep '{}': released {} range(s), {} bytes — \
                 every remembered holder is now confirmed excluded",
                context, v, ranges, bytes
            ),
            // Parked capacity staying parked is the SAFE side, so this
            // is a warning about a leak, not about a corruption.
            Ok(Err(e)) => tracing::warn!("{} quarantine sweep '{}' refused: {}", context, v, e),
            Err(e) => tracing::warn!("{} quarantine sweep '{}' failed: {}", context, v, e),
        }
    }
    (volumes.len(), refenced)
}

/// ONE pass of the lease sweep — the reaper the dispatcher's
/// LAYOUTRETURN comments have promised since the scsi arm shipped
/// ("grant rows left for the reclaim sweep"). Client-lease expiry in
/// this server is otherwise LAZY (a top-of-COMPOUND check) and its
/// cascade never touches layouts: a volume whose only client died is
/// never reaped at all, and its grant rows would block every other
/// client's grants forever.
///
/// `alive` is the lease verdict (injected so tests need no lease
/// machinery; the spawn site passes `leases.is_valid`). Candidates come
/// from BOTH durable grant rows (survive MDS restarts) and in-memory
/// layout handles (files-class layouts hold no grant rows). For each
/// dead client:
///
///   1. `return_all_for_client` — drop its layout handles (files and
///      scsi), cancelling recall state.
///   2. Per volume with grant rows: `fence_block_client` (idempotent;
///      cuts the possibly-only-partitioned client's raw path and marks
///      DELIVERED on a confirmed preempt) → `block_revoke_client` (the
///      bulk return, REFUSED unless the fence confirmed — an
///      unconfirmed fence leaves the rows for the next tick) →
///      `unfence_block_client` (auto-release, so a rescheduled RWO
///      pod's replacement client recovers without an operator; the
///      sibling-fence check keeps shared volumes fenced while any other
///      fence stands).
///
/// Post-release the standing zombie barrier is the durable HOST
/// eviction (the dead client's NQN row is gone; reconnect refused).
/// That barrier is per-Host-Identifier — RFC 8154's own granularity —
/// so a replacement pod on the SAME node re-admits the NQN a same-node
/// zombie could ride. Documented residual, not closable at this layer;
/// the block model cannot state it without an admission tranche (noted
/// in §9's OWED list rather than shipped as a vacuous green).
///
/// Returns the number of (volume, client) pairs fully swept.
pub async fn lease_sweep_pass(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    alive: &(dyn Fn(u64) -> bool + Sync),
) -> u64 {
    let backend = layout_manager.state_backend();

    // Dead layout-handle owners first (files-class and scsi handles).
    for c in layout_manager.owner_clients() {
        if alive(c) {
            continue;
        }
        let dropped = layout_manager.return_all_for_client(c);
        if !dropped.is_empty() {
            warn!(
                "💀 lease sweep: revoked {} layout handle(s) of expired client {}",
                dropped.len(),
                c
            );
        }
    }

    // Durable grant rows: the fence → revoke → release chain.
    let pairs = match backend.block_grant_clients().await {
        Ok(Ok(pairs)) => pairs,
        Ok(Err(e)) => {
            tracing::error!("lease sweep: grant-client enumeration refused: {}", e);
            return 0;
        }
        Err(e) => {
            tracing::error!("lease sweep: grant-client enumeration failed: {}", e);
            return 0;
        }
    };
    let mut swept = 0u64;
    for (volume, c) in pairs {
        if alive(c) {
            continue;
        }
        warn!(
            "💀 lease sweep: client {} of '{}' holds grant rows past its lease — fencing",
            c, volume
        );
        let ctx = format!("lease sweep '{volume}'");
        match fence_block_client(layout_manager, &ctx, &volume, c).await {
            Ok(s) => info!("💀 {}: {}", ctx, s),
            Err(e) => {
                tracing::error!("{}: fence of {} failed: {} — retrying next tick", ctx, c, e);
                continue;
            }
        }
        match backend.block_revoke_client(&volume, c).await {
            Ok(Ok(rows)) => {
                info!(
                    "💀 {}: revoked {} grant row(s) of client {} (bulk return)",
                    ctx, rows, c
                );
            }
            Ok(Err(crate::state_backend::extent_alloc::ExtentAllocError::UnconfirmedFence)) => {
                warn!(
                    "💀 {}: fence of client {} not yet CONFIRMED at the target — rows \
                     kept (quarantine discipline), retrying next tick",
                    ctx, c
                );
                continue;
            }
            Ok(Err(e)) => {
                tracing::error!("{}: revoke of {} refused: {}", ctx, c, e);
                continue;
            }
            Err(e) => {
                tracing::error!("{}: revoke of {} failed: {}", ctx, c, e);
                continue;
            }
        }
        match unfence_block_client(layout_manager, &ctx, &volume, c).await {
            Ok(s) => info!("💀 {}: {}", ctx, s),
            Err(e) => {
                // The revoke landed; only the release lags. The unfence
                // lever's own retry semantics apply (record already
                // cleared or not — either way next tick converges).
                tracing::error!("{}: unfence of {} failed: {} — retrying next tick", ctx, c, e);
                continue;
            }
        }
        swept += 1;
    }
    swept
}

/// The scsi reclaim driver — §8's GC, FlintExtents' reclaim machine in
/// code: keep new grants out of the file, recall every layout handle on
/// it and wait for the clients that took the recall to return
/// (`recall_scsi_holders`; an unreachable client is bound by the FENCE,
/// not the recall), then drive the free through the belted path:
/// complete → NotQuiescent{holders} → fence → retry. Bounded at 3
/// rounds because convergence is real — returned holders free clean,
/// fenced holders quarantine, and the only thing that can extend the
/// loop is a NEW grant racing in past the gate's deadline (the
/// FreeRevalidates belt refusing is the machine-checked behaviour, not
/// a bug). A non-converged reclaim leaves the rows for the next attempt
/// and says so loudly.
///
/// `from` = first byte to reclaim: 0 for REMOVE, new_size for a
/// truncate-shrink. Returns the outcome, `None` = gave up (rows leak
/// to the next sweep).
pub async fn reclaim_scsi_extents(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    callbacks: Option<&Arc<crate::pnfs::mds::callback::CallbackManager>>,
    file_key: &str,
    file_id: u64,
    from: u64,
) -> Option<crate::state_backend::extent_alloc::FreeOutcome> {
    // As long as one callback may take to be answered: a client that
    // answered the recall has had its I/O in flight for no longer.
    let wait = callbacks
        .map_or(crate::pnfs::mds::callback::DEFAULT_CB_TIMEOUT, |cb| cb.timeout());
    let recall = callbacks.map(|cb| {
        let cb = Arc::clone(cb);
        move |session: crate::pnfs::mds::layout::SessionIdBytes,
              stateid: crate::pnfs::mds::layout::LayoutStateId,
              fh: Vec<u8>,
              from: u64| {
            let cb = Arc::clone(&cb);
            async move {
                cb.recall_scsi_layout(
                    &crate::nfs::v4::protocol::SessionId(session),
                    &stateid,
                    fh,
                    from,
                )
                .await
            }
        }
    });
    reclaim_scsi_extents_with(layout_manager, recall, wait, file_key, file_id, from).await
}

/// [`reclaim_scsi_extents`], with the CB_LAYOUTRECALL made by `recall`
/// (`None` = no callback manager: every holder is fenced) and returns
/// waited for up to `wait`.
pub(crate) async fn reclaim_scsi_extents_with<R, Fut>(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    recall: Option<R>,
    wait: Duration,
    file_key: &str,
    file_id: u64,
    from: u64,
) -> Option<crate::state_backend::extent_alloc::FreeOutcome>
where
    R: Fn(
        crate::pnfs::mds::layout::SessionIdBytes,
        crate::pnfs::mds::layout::LayoutStateId,
        Vec<u8>,
        u64,
    ) -> Fut,
    Fut: std::future::Future<Output = crate::pnfs::mds::callback::ScsiRecallAnswer>,
{
    use crate::state_backend::extent_alloc::ExtentAllocError;

    let backend = layout_manager.state_backend();
    let volume = file_key.split('/').find(|c| !c.is_empty())?.to_string();

    // RECLAIM ON A BLOCK BOUNDARY, ROUNDING UP.
    //
    // `from` is a file size the application chose, so it lands anywhere;
    // every other reclaim range arrives block-aligned from a client's
    // LAYOUTGET window. The allocator is byte-granular and will happily
    // free a range starting mid-block — and then hand that block's
    // second half to another file, which shares a physical block with
    // this one. The client does whole-block I/O, so the next
    // read-modify-write of that block by either file clobbers the
    // other's bytes.
    //
    // Rounding UP frees strictly less: the tail of the last partial
    // block stays allocated to this file as slack, which is what a
    // filesystem does anyway. Rounding DOWN would free a block this
    // file still owns bytes in — the same corruption from the other
    // side.
    //
    // 4096 is the block size flint's exports actually run (lvols over
    // 4096-byte bdevs; a 512-byte device is covered, since 4096 is a
    // multiple of it). A device with a LARGER logical block would need
    // this raised — it must be a multiple of the device block, not
    // merely close to it.
    const RECLAIM_ALIGN: u64 = 4096;
    let from = match from % RECLAIM_ALIGN {
        0 => from,
        rem => from.saturating_add(RECLAIM_ALIGN - rem),
    };

    let length = (i64::MAX as u64).saturating_sub(from);
    if length == 0 {
        return None;
    }

    // 0. No new grants on the file until the free is done, and none
    //    still on their way to a handle the recall below cannot see
    //    (`LayoutManager::begin_scsi_reclaim`).
    let _reclaiming = layout_manager
        .begin_scsi_reclaim(&volume, file_id, tokio::time::Instant::now() + wait)
        .await;

    // 1. Recall every handle on the file and wait for the returns. A
    //    client that cannot be reached, or does not return in time, has
    //    its handle revoked, and step 2 fences it.
    match recall {
        Some(recall) => {
            recall_scsi_holders(layout_manager, &recall, &volume, file_key, file_id, from, length, wait)
                .await
        }
        None => debug!("reclaim of '{}': no callback manager — holders will be fenced", file_key),
    }

    // 2. Fence-and-free. The snapshot the recall worked from is
    //    advisory; the free transaction re-validates (FreeRevalidates)
    //    and names the live holders it refuses over — those are the
    //    unresponsive, and fencing them is what unblocks the free.
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    for round in 0..3 {
        match backend
            .extent_reclaim_complete(&volume, file_id, from, length, now_unix)
            .await
        {
            Ok(Ok(out)) => {
                if out.freed_extents + out.quarantined_extents > 0 {
                    info!(
                        "♻️  reclaim '{}' [{}, ∞): freed {} extent(s)/{}B, quarantined \
                         {} extent(s)/{}B (round {})",
                        file_key,
                        from,
                        out.freed_extents,
                        out.freed_bytes,
                        out.quarantined_extents,
                        out.quarantined_bytes,
                        round,
                    );
                }
                return Some(out);
            }
            Ok(Err(ExtentAllocError::NotQuiescent { holders })) => {
                for c in holders {
                    warn!(
                        "♻️  reclaim '{}': fencing unresponsive client {} (round {})",
                        file_key, c, round
                    );
                    let ctx = format!("reclaim '{}'", file_key);
                    match fence_block_client(layout_manager, &ctx, &volume, c).await {
                        Ok(s) => info!("♻️  {}: {}", ctx, s),
                        Err(e) => {
                            tracing::error!("{}: fence of {}: {}", ctx, c, e)
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::error!("reclaim '{}': allocator refused: {} — giving up", file_key, e);
                return None;
            }
            Err(e) => {
                tracing::error!("reclaim '{}': backend error: {} — giving up", file_key, e);
                return None;
            }
        }
    }
    warn!(
        "♻️  reclaim '{}' [{}, ∞) did not converge in 3 rounds (grants kept racing in) — \
         rows left for the next sweep",
        file_key, from
    );
    None
}

/// The longest pause between two looks for the returns a reclaim waits
/// for. The first is 10 ms: a client with no I/O in flight returns
/// within a round trip of answering.
const RECLAIM_RETURN_MAX_PAUSE: Duration = Duration::from_millis(200);

/// Step 1 of the reclaim: recall every layout on the file, and wait up to
/// `wait` for the clients that took the recall to return it.
///
/// Fencing is for clients that cannot be reached, and a client that
/// answered the recall and is draining its I/O is not one. This step
/// used to revoke each handle as soon as its recall was answered, and
/// the free that followed found that client's rows still there — its
/// LAYOUTRETURN comes after the answer, once its I/O is done — and
/// fenced it: its reservation on the volume preempted and the extents
/// quarantined, for a client that did everything right. knfsd waits for
/// the return instead (`nfsd4_cb_layout_done` polls the recall until the
/// client's layouts are gone) and fences only once that wait runs out.
///
/// So, per answer:
/// - accepted: wait until the client holds no rows in the range, which
///   is its LAYOUTRETURN landing; still holding at the deadline, its
///   handle is revoked and step 2 fences it;
/// - no layout, for the whole file (`from` 0): it holds nothing of the
///   file, so the rows the server still has for it are stale; they are
///   dropped as its return would drop them, and the handle revoked, as
///   knfsd drops the layouts when a recall finds none;
/// - no layout, past a truncate point: waited for as if accepted. Its
///   return may be on the way; and its rows in the range cannot simply
///   be dropped, since one may be on an extent that straddles the
///   truncate point, under a layout below it that the client still
///   reads through;
/// - failed: revoked at once, as before; only the fence binds it.
#[allow(clippy::too_many_arguments)]
async fn recall_scsi_holders<R, Fut>(
    layout_manager: &crate::pnfs::mds::layout::LayoutManager,
    recall: &R,
    volume: &str,
    file_key: &str,
    file_id: u64,
    from: u64,
    length: u64,
    wait: Duration,
) where
    R: Fn(
        crate::pnfs::mds::layout::SessionIdBytes,
        crate::pnfs::mds::layout::LayoutStateId,
        Vec<u8>,
        u64,
    ) -> Fut,
    Fut: std::future::Future<Output = crate::pnfs::mds::callback::ScsiRecallAnswer>,
{
    use crate::pnfs::mds::callback::ScsiRecallAnswer;

    let backend = layout_manager.state_backend();
    let recalls = layout_manager.recall_layouts_for_file(file_key);
    if recalls.is_empty() {
        return;
    }
    info!(
        "📢 {} block-layout recall(s) for reclaim of '{}' [{}, ∞)",
        recalls.len(),
        file_key,
        from
    );
    // Whose each layout is, read before a return can take the handle.
    let owners: Vec<Option<u64>> = recalls
        .iter()
        .map(|(_, sid, _)| layout_manager.get_layout(sid).map(|l| l.owner.client_id))
        .collect();
    // Concurrent across sessions; one session's recalls queue on its
    // back-channel slot (`send_layoutrecall_range`).
    let answers = futures::future::join_all(
        recalls.iter().map(|(session, sid, fh)| recall(*session, *sid, fh.clone(), from)),
    )
    .await;

    let mut returning: Vec<(u64, crate::pnfs::mds::layout::LayoutStateId)> = Vec::new();
    for (((_, sid, _), owner), answer) in recalls.iter().zip(&owners).zip(answers) {
        match (answer, owner) {
            // Gone already: its return dropped its rows.
            (ScsiRecallAnswer::Accepted | ScsiRecallAnswer::NoLayout, None) => {}
            (ScsiRecallAnswer::Accepted, Some(client)) => returning.push((*client, *sid)),
            (ScsiRecallAnswer::NoLayout, Some(client)) if from > 0 => {
                returning.push((*client, *sid))
            }
            (ScsiRecallAnswer::NoLayout, Some(client)) => {
                let why = match backend
                    .extent_layout_return(volume, file_id, *client, from, length)
                    .await
                {
                    Ok(Ok(n)) => {
                        if n > 0 {
                            info!(
                                "♻️  reclaim '{}': client {} holds no layout — dropped its {} \
                                 stale grant row(s)",
                                file_key, client, n
                            );
                        }
                        None
                    }
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(e) => Some(e.to_string()),
                };
                if let Some(why) = why {
                    warn!(
                        "reclaim '{}': rows of client {} (no layout) not dropped: {} — the \
                         free will fence it",
                        file_key, client, why
                    );
                }
                layout_manager.revoke_layout(sid);
            }
            (ScsiRecallAnswer::Failed(why), owner) => {
                warn!(
                    "❌ block-layout recall for reclaim of '{}' failed (client {:?}): {} — \
                     revoked; the fence binds it",
                    file_key, owner, why
                );
                layout_manager.revoke_layout(sid);
            }
        }
    }
    if returning.is_empty() {
        return;
    }

    let started = tokio::time::Instant::now();
    let deadline = started + wait;
    let mut pause = Duration::from_millis(10);
    loop {
        match backend.extent_reclaim_snapshot(volume, file_id, from, length).await {
            Ok(Ok(holders)) => returning.retain(|(client, _)| holders.contains(client)),
            Ok(Err(e)) => {
                warn!("reclaim '{}': holders unknown ({}) — the free decides", file_key, e);
                break;
            }
            Err(e) => {
                warn!("reclaim '{}': holders unknown ({}) — the free decides", file_key, e);
                break;
            }
        }
        if returning.is_empty() {
            info!(
                "♻️  reclaim '{}': every recalled layout returned in {:?}",
                file_key,
                started.elapsed()
            );
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(pause.min(deadline - now)).await;
        pause = (pause * 2).min(RECLAIM_RETURN_MAX_PAUSE);
    }
    for (client, sid) in &returning {
        warn!(
            "♻️  reclaim '{}': client {} took the recall but did not return within {:?} — \
             revoked, to be fenced",
            file_key, client, wait
        );
        layout_manager.revoke_layout(sid);
    }
}

// Implement PnfsOperations trait for PnfsOperationHandler
#[tonic::async_trait]
impl crate::pnfs::PnfsOperations for PnfsOperationHandler {
    fn f68a_meter(&self) -> Option<Arc<crate::pnfs::mds::f68a_meter::DataPathMeter>> {
        Some(Arc::clone(&self.f68a))
    }

    fn layoutget(&self, args: LayoutGetArgs) -> Result<LayoutGetResult, LayoutGetError> {
        self.layoutget(args)
    }

    fn getdeviceinfo(&self, args: GetDeviceInfoArgs) -> Result<GetDeviceInfoResult, GetDeviceInfoError> {
        self.getdeviceinfo(args)
    }
    
    fn layoutreturn(&self, args: LayoutReturnArgs) -> Result<Option<[u8; 16]>, LayoutReturnError> {
        self.layoutreturn(args).map(|r| r.new_stateid)
    }

    fn is_pnfs_managed(&self, file_key: &str) -> bool {
        self.layout_manager.has_placement(file_key)
    }

    fn fallback_io_disposition(&self, file_key: &str) -> FallbackIoDisposition {
        self.fallback_io_disposition_impl(file_key)
    }

    async fn proxy_fallback_read(
        &self,
        file_key: &str,
        offset: u64,
        count: u32,
        stub_size: u64,
    ) -> Result<(Vec<u8>, bool), String> {
        self.proxy_fallback_read_impl(file_key, offset, count, stub_size).await
    }

    async fn proxy_fallback_write(
        &self,
        file_key: &str,
        offset: u64,
        data: bytes::Bytes,
    ) -> Result<(), String> {
        self.proxy_fallback_write_impl(file_key, offset, data).await
    }

    fn truncate_gate_ceiling(&self, file_key: &str) -> Option<u64> {
        let placement = self.layout_manager.placement_for(file_key)?;
        let gate = truncate_gate_key(&placement, file_key);
        self.layout_manager.truncate_dirty_state(&gate).map(|(_, min)| min)
    }

    fn layout_class_for(&self, file_key: &str) -> crate::pnfs::mds::layout::LayoutClass {
        self.layout_manager.layout_class_for(file_key)
    }

    fn gss_unready_data_servers(&self) -> Vec<String> {
        self.layout_manager.gss_unready_data_servers()
    }

    fn extent_backend(&self) -> Option<std::sync::Arc<dyn crate::state_backend::StateBackend>> {
        Some(self.layout_manager.state_backend())
    }

    fn scsi_volume_for_deviceid(&self, device_id: &[u8; 16]) -> Option<String> {
        self.layout_manager.scsi_volume_for_deviceid(device_id)
    }

    fn note_scsi_device_fetch(&self, volume: &str, client_id: u64, notify_mask: u32) {
        self.layout_manager.note_device_fetch(volume, client_id, notify_mask);
    }

    fn check_scsi_layout_stateid(
        &self,
        presented: &[u8; 16],
        client_id: u64,
        file_key: &str,
    ) -> Result<bool, crate::pnfs::mds::layout::ScsiStateidRefusal> {
        self.layout_manager.check_scsi_stateid(presented, client_id, file_key)
    }

    fn grant_scsi_layout(
        &self,
        presented: &[u8; 16],
        extend: bool,
        owner: crate::pnfs::mds::layout::LayoutOwner,
        filehandle: Vec<u8>,
        file_key: &str,
        iomode: crate::pnfs::mds::layout::IoMode,
    ) -> Option<Result<[u8; 16], crate::pnfs::mds::layout::ScsiStateidRefusal>> {
        Some(self.layout_manager.grant_scsi_layout(
            presented, extend, owner, filehandle, file_key, iomode,
        ))
    }

    fn scsi_layout_holder(&self, stateid: &[u8; 16]) -> Option<(u64, String, Vec<u8>)> {
        self.layout_manager
            .get_layout(stateid)
            .map(|l| (l.owner.client_id, l.file_ident, l.filehandle))
    }

    fn enter_scsi_grant(
        &self,
        volume: &str,
        file_id: u64,
    ) -> Result<crate::pnfs::mds::layout::ScsiGrantTicket, crate::pnfs::mds::layout::ScsiReclaimInProgress>
    {
        self.layout_manager.enter_scsi_grant(volume, file_id)
    }

    fn keep_scsi_layout(&self, stateid: &[u8; 16]) -> Option<[u8; 16]> {
        self.layout_manager.keep_scsi_layout(stateid)
    }

    fn take_scsi_layout(&self, stateid: &[u8; 16]) -> Option<(u64, String)> {
        self.layout_manager
            .take_scsi_layout(stateid)
            .map(|l| (l.owner.client_id, l.file_ident))
    }

    async fn serialize_scsi_layout(
        &self,
        client_id: u64,
        file_id: u64,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Some(self.layout_manager.serialize_scsi_layout(client_id, file_id).await)
    }

    async fn admit_block_host(
        &self,
        volume: &str,
        client_id: u64,
        host_nqn: &str,
    ) -> Result<(), String> {
        let witness = self.layout_manager.block_witness();
        // Fence guard FIRST: a fenced client must not be re-admitted by
        // its own fresh LAYOUTGET. The reservation blocks it at the
        // device regardless, but re-admitting it to the allow-list would
        // let its nvme session reconnect (a confusing half-state) and
        // undoes the durable eviction. This is the whole point of the
        // positive `fenced_clients` record — the block_hosts absence
        // could not distinguish "fenced" from "never admitted".
        match witness.is_fenced(volume, client_id).await {
            Ok(true) => {
                return Err(format!(
                    "client {client_id} is fenced on '{volume}' — refusing admission \
                     (clear the fence to re-admit)"
                ))
            }
            Ok(false) => {}
            Err(e) => return Err(format!("fence check refused: {e}")),
        }
        // Was the NQN already desired? Only the RPC converge may be
        // skipped on that answer — never the per-client row below. The
        // desired list is a UNION of client rows and NODE-attach rows,
        // and skipping the row when a stage-time attach already held
        // the NQN left the fence with nothing to capture or evict: the
        // attach row kept the fenced NQN on the allow-list and the
        // fenced client simply reconnected (the fence rig's F5 caught
        // this live — the exact side door the attach-row purge exists
        // to close, entered through the fast path).
        let already_desired = match witness.hosts(volume).await {
            Ok(hosts) => hosts.iter().any(|h| h == host_nqn),
            Err(e) => return Err(format!("allow-list read refused: {e}")),
        };
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        match witness
            .host_admit(volume, client_id, host_nqn, now_unix)
            .await
        {
            Ok(_) => {}
            Err(e) => return Err(format!("host admit refused: {e}")),
        }
        // Steady state: the tgt already carries the NQN — assume it
        // converged when the first admission wrote it and skip the RPC
        // pass. A tgt restart CAN diverge from this assumption; until
        // the periodic reconcile loop exists, the startup replay and
        // the runbook's roll-after-tgt-restart rule are the repair.
        if already_desired {
            return Ok(());
        }
        match self.layout_manager.block_export() {
            Some(reconciler) => reconciler.reconcile_hosts(volume).await,
            // No reconciler attached: unit-test / legacy shape (see the
            // trait doc — CreateVolume gates real volumes on it). The
            // durable row is written; a later attach converges it.
            None => {
                debug!(
                    "admit of {} on '{}' recorded durably; no reconciler attached",
                    host_nqn, volume
                );
                Ok(())
            }
        }
    }

    /// Delegation grant rule 6. The layout index is keyed by the
    /// placement's file identity (the truncate-gate key), so the
    /// export-relative path is resolved through the placement first.
    /// A file with no placement has never been layouted: nobody holds
    /// anything on it.
    fn write_layout_holders(&self, file_key: &str) -> Vec<u64> {
        match self.layout_manager.placement_for(file_key) {
            Some(p) => self
                .layout_manager
                .write_capable_holders(&truncate_gate_key(&p, file_key)),
            None => Vec::new(),
        }
    }

    fn link_allowed(&self, target_key: &str) -> bool {
        // scsi-class: extents key on the stub's inode and REMOVE of any
        // name reclaims them — a hard link would let one name's removal
        // destroy the surviving name's data. Refused outright.
        if self.layout_manager.layout_class_for(target_key)
            == crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            return false;
        }
        !self.is_pnfs_managed(target_key)
    }

    fn note_remove(&self, file_key: &str, file_id: u64) {
        if self.layout_manager.layout_class_for(file_key)
            == crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            if file_id == 0 {
                warn!(
                    "REMOVE of scsi file '{}' with unknown file_id — extents leak \
                     until the reclaim sweep",
                    file_key
                );
                return;
            }
            // The stub is already gone; the extents are reclaimed in the
            // background (recall → fence → free). Spawned because this
            // hook is sync and the reclaim does backend round-trips.
            let lm = self.layout_manager.clone();
            let cb = self.callback_manager.get().cloned();
            let key = file_key.to_string();
            tokio::spawn(async move {
                reclaim_scsi_extents(&lm, cb.as_ref(), &key, file_id, 0).await;
            });
            return;
        }
        if let Some(placement) = self.layout_manager.forget_placement(file_key) {
            if placement.file_id != 0 {
                self.layout_manager.enqueue_stripe_cleanup(&placement, file_key);
            } else {
                let rel = self.legacy_stripe_rel_path(file_key);
                self.layout_manager.enqueue_legacy_cleanup(&placement, &rel);
            }
        }
    }

    async fn note_truncate(&self, file_key: &str, new_size: u64, file_id: u64) {
        if self.layout_manager.layout_class_for(file_key)
            == crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            // scsi truncate is EXTENT RECLAIM, not the DS set_len fanout
            // — there is no stripe gate here (FlintTruncate stays the
            // files-layout authority; the extents machine is
            // FlintExtents'). Awaited: the SETATTR reply must not
            // outrun the recall, or a client could re-grant the range
            // it is about to lose and read its own stale extents back.
            if file_id == 0 {
                warn!(
                    "truncate of scsi file '{}' with unknown file_id — extents beyond \
                     {} leak until the reclaim sweep",
                    file_key, new_size
                );
                return;
            }
            let cb = self.callback_manager.get().cloned();
            reclaim_scsi_extents(&self.layout_manager, cb.as_ref(), file_key, file_id, new_size)
                .await;
            return;
        }
        let Some(placement) = self.layout_manager.placement_for(file_key) else {
            // Not striped — the MDS stub IS the file; nothing to push.
            return;
        };
        // Gate before fanning out: from here until every pinned DS
        // confirms, no fresh layout may expose the file.
        let gate = truncate_gate_key(&placement, file_key);
        self.layout_manager.mark_truncate_dirty(&gate, new_size);

        // F65: the gate above stops FRESH layouts, and that is all it
        // can do — a client that already holds one reads its stripes
        // straight from the DSes without the MDS ever being consulted.
        // So recall and revoke the outstanding ones, and do it HERE:
        // before the fanout, for the same reason the mark comes first.
        // A recall issued after the DSes are cut is decoration.
        //
        // This blocks the SETATTR/OPEN compound for up to one CB
        // round-trip per outstanding layout. That is deliberate — the
        // alternative is returning success to the client while its
        // peers can still read the bytes we just promised are gone —
        // and it is bounded by CallbackManager's per-call timeout.
        // The client issuing the truncate is recalled along with the
        // rest: excluding it would rest on the assumption that a
        // client never reads past a size it set itself, which is a
        // claim about client behaviour, not about this server.
        self.recall_layouts_for_truncate(&gate, new_size).await;

        let ok = truncate_fanout(
            &self.device_registry,
            &self.ds_control_clients,
            &self.export_fs_path,
            file_key,
            &placement,
            new_size,
        )
        .await;
        if ok {
            // Lifts the gate unless a DEEPER cut is still unconfirmed
            // (that one's retry task owns the gate then).
            self.layout_manager.clear_truncate_dirty_if(&gate, new_size);
            return;
        }

        warn!(
            "⏳ '{}' parked truncate-dirty — a pinned DS has not confirmed set_len({}); background retry armed",
            file_key, new_size
        );
        let registry = Arc::clone(&self.device_registry);
        let clients = Arc::clone(&self.ds_control_clients);
        let manager = Arc::clone(&self.layout_manager);
        let export = self.export_fs_path.clone();
        let key = file_key.to_string();
        tokio::spawn(async move {
            // Bounded backoff, unbounded duration: a DS that comes back
            // hours later still gets the cut; the gate keeps the file
            // safe (and its I/O eventually FailFast) meanwhile. The
            // placement is captured by value — it is immutable per
            // identity, so a concurrent RENAME can't stale it.
            let mut delay = Duration::from_millis(500);
            loop {
                tokio::time::sleep(delay).await;
                // Re-read the deepest pending size each round; the mark
                // may also have been lifted (file removed, or a deeper
                // concurrent truncate confirmed everywhere).
                let Some((_, min_size)) = manager.truncate_dirty_state(&gate) else {
                    return;
                };
                if truncate_fanout(&registry, &clients, &export, &key, &placement, min_size).await
                {
                    manager.clear_truncate_dirty_if(&gate, min_size);
                    info!(
                        "✂️ deferred stripe truncation for '{}' (set_len {}) confirmed on all pinned DSes",
                        key, min_size
                    );
                    return;
                }
                delay = (delay * 2).min(Duration::from_secs(10));
            }
        });
    }

    fn rename_preserves_data(&self, old_key: &str) -> bool {
        let self_ok = match self.layout_manager.placement_for(old_key) {
            // Legacy path-keyed pin: DS stripes live at the old path;
            // renaming would strand them (fresh readers get nothing).
            Some(p) => p.file_id != 0,
            // Unpinned: plain MDS-local file or a directory.
            None => true,
        };
        // A directory rename moves every child's path too — refuse if
        // any child is a legacy pin (identity-keyed children follow
        // via the note_rename prefix sweep).
        self_ok && !self.layout_manager.has_legacy_placements_under(old_key)
    }

    fn note_rename(&self, old_key: &str, new_key: &str) {
        if self.layout_manager.layout_class_for(old_key)
            == crate::pnfs::mds::layout::LayoutClass::Scsi
        {
            // Same volume: extents key on the inode and follow the file;
            // only the recall handles (keyed by path at grant time) need
            // re-keying, or a later reclaim recalls nothing and fences a
            // responsive client. Cross-volume: the bytes CANNOT follow —
            // they live in the old volume's lvol — and this hook runs
            // after the fs rename, too late to refuse. Scream.
            let vol = |k: &str| k.split('/').find(|c| !c.is_empty()).map(str::to_string);
            if vol(old_key) == vol(new_key) {
                let n = self.layout_manager.rekey_scsi_layouts(old_key, new_key);
                if n > 0 {
                    info!(
                        "scsi rename '{}' → '{}': re-keyed {} recall handle(s)",
                        old_key, new_key, n
                    );
                }
            } else {
                tracing::error!(
                    "cross-volume rename of scsi file '{}' → '{}': the extents stay in \
                     the old volume's lvol and are now STRANDED — the new name reads \
                     zeros via the (refused) MDS path; restore by renaming back",
                    old_key, new_key
                );
            }
            return;
        }
        match self.layout_manager.rename_placement(old_key, new_key) {
            Ok(Some(overwritten)) => {
                // Rename-over: the target's old pin is gone; reclaim
                // its stripes.
                if overwritten.file_id != 0 {
                    self.layout_manager.enqueue_stripe_cleanup(&overwritten, new_key);
                } else {
                    let rel = self.legacy_stripe_rel_path(new_key);
                    self.layout_manager.enqueue_legacy_cleanup(&overwritten, &rel);
                }
            }
            Ok(None) => {}
            Err(e) => {
                // rename_preserves_data() gates the op before the fs
                // rename, so this arm firing means a race or a bug —
                // loud, because the file's data is now stranded.
                warn!("💥 note_rename('{}' → '{}') failed AFTER fs rename: {}", old_key, new_key, e);
            }
        }
        // Directory rename: every child placement's path key moved
        // with it. No-op for file renames.
        let moved = self
            .layout_manager
            .rename_placements_under(old_key, new_key);
        if moved > 0 {
            info!(
                "Directory rename '{}' → '{}': re-keyed {} child placement(s)",
                old_key, new_key, moved
            );
        }
    }
}


#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::pnfs::mds::device::DeviceInfo;
    use crate::pnfs::config::LayoutPolicy;

    const CEILING: Duration = Duration::from_secs(90);

    fn ds(id: &str) -> DeviceInfo {
        DeviceInfo::new(id.to_string(), format!("{}:2049", id), vec![])
    }

    fn owner() -> LayoutOwner {
        LayoutOwner { client_id: 1, session_id: [0u8; 16], fsid: 1 }
    }

    /// The reclaim driver end to end over a real sqlite allocator, no
    /// callback manager (holders can never hear a recall): the
    /// unresponsive holder is FENCED and its extents QUARANTINE; a
    /// holder that already returned frees CLEAN. The model's fence/free
    /// split (LostFence's mitigation and the return-after-fence
    /// upgrade), driven by the code that will run on REMOVE/truncate.
    #[tokio::test]
    async fn scsi_reclaim_fences_the_unresponsive_and_frees_the_returned() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        lm.set_volume_geometry(
            "volA",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volA", 1 << 20).await.unwrap();

        // Client 7 holds a grant on file 42 and never answers.
        backend.extent_grant("volA", 42, 7, 0, 8192, true).await.unwrap().unwrap();
        let out = reclaim_scsi_extents(&lm, None, "volA/f", 42, 0)
            .await
            .expect("fence path converges");
        assert_eq!(out.quarantined_extents, 1, "unresponsive holder ⇒ quarantine");
        assert_eq!(out.freed_extents, 0);

        // Client 9 returned its layout before the reclaim: clean free.
        backend.extent_grant("volA", 43, 9, 0, 8192, true).await.unwrap().unwrap();
        backend.extent_layout_return("volA", 43, 9, 0, 8192).await.unwrap().unwrap();
        let out = reclaim_scsi_extents(&lm, None, "volA/g", 43, 0)
            .await
            .expect("clean path converges");
        assert_eq!(out.freed_extents, 1, "returned holder ⇒ clean free");
        assert_eq!(out.quarantined_extents, 0);
    }

    /// A block-layout file `{volume}/f` (inode 42) with one 8 KiB grant
    /// and one recall handle per client: the reclaim tests' start.
    async fn scsi_file_held_by(
        volume: &str,
        clients: &[u64],
    ) -> (Arc<dyn crate::state_backend::StateBackend>, Arc<LayoutManager>, Vec<[u8; 16]>) {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = Arc::new(LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        ));
        lm.set_volume_geometry(
            volume,
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena(volume, 1 << 20).await.unwrap();
        let mut sids = Vec::new();
        for (i, &client) in clients.iter().enumerate() {
            backend.extent_grant(volume, 42, client, i as u64 * 8192, 8192, true).await.unwrap().unwrap();
            let owner = LayoutOwner { client_id: client, session_id: [i as u8 + 1; 16], fsid: 1 };
            sids.push(lm.register_scsi_layout(owner, Vec::new(), &format!("{volume}/f"), IoMode::ReadWrite));
        }
        (backend, lm, sids)
    }

    /// What a client does with a recall it takes: finish its I/O, then
    /// LAYOUTRETURN [0, NFS4_UINT64_MAX), as Linux does — its rows drop
    /// and the handle goes.
    fn returns_after(
        backend: &Arc<dyn crate::state_backend::StateBackend>,
        lm: &Arc<LayoutManager>,
        volume: &str,
        client: u64,
        sid: [u8; 16],
        after: Duration,
    ) {
        let (backend, lm, volume) = (Arc::clone(backend), Arc::clone(lm), volume.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            backend
                .extent_layout_return(&volume, 42, client, 0, i64::MAX as u64)
                .await
                .unwrap()
                .unwrap();
            lm.take_scsi_layout(&sid);
        });
    }

    /// The bug: a client that took the recall and returned its layout a
    /// moment later — its I/O draining, as every writer's is — was
    /// fenced, because the reclaim revoked its handle on the answer and
    /// freed at once, finding the rows the return had not dropped yet.
    /// Waiting for the return frees its extents clean: no fence, no
    /// quarantine.
    #[tokio::test]
    async fn a_client_that_returns_after_taking_the_recall_is_not_fenced() {
        use crate::pnfs::mds::callback::ScsiRecallAnswer;
        let (backend, lm, sids) = scsi_file_held_by("volR", &[7]).await;
        let (b, l) = (Arc::clone(&backend), Arc::clone(&lm));
        let recall = move |_session: [u8; 16], sid: [u8; 16], _fh: Vec<u8>, from: u64| {
            assert_eq!(from, 0);
            returns_after(&b, &l, "volR", 7, sid, Duration::from_millis(50));
            async { ScsiRecallAnswer::Accepted }
        };
        assert_eq!(sids.len(), 1);
        let started = std::time::Instant::now();
        let out = reclaim_scsi_extents_with(&lm, Some(recall), Duration::from_secs(5), "volR/f", 42, 0)
            .await
            .expect("converges");
        assert_eq!((out.freed_extents, out.quarantined_extents), (1, 0), "freed clean, not fenced");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(lm.layout_count(), 0, "the client's own return took the handle");
    }

    /// Of two clients that took the recall, the one that never returns
    /// is revoked at the deadline and fenced; the one that returned is
    /// not, and its extent frees clean beside the other's quarantine.
    #[tokio::test]
    async fn a_client_that_takes_the_recall_and_never_returns_is_fenced_at_the_deadline() {
        use crate::pnfs::mds::callback::ScsiRecallAnswer;
        let (backend, lm, sids) = scsi_file_held_by("volS", &[7, 8]).await;
        let (b, l, returner) = (Arc::clone(&backend), Arc::clone(&lm), sids[0]);
        let recall = move |_session: [u8; 16], sid: [u8; 16], _fh: Vec<u8>, _from: u64| {
            if sid[4..] == returner[4..] {
                returns_after(&b, &l, "volS", 7, sid, Duration::from_millis(30));
            }
            async { ScsiRecallAnswer::Accepted }
        };
        let wait = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let out = reclaim_scsi_extents_with(&lm, Some(recall), wait, "volS/f", 42, 0)
            .await
            .expect("converges");
        assert!(started.elapsed() >= wait, "waited the deadline out: {:?}", started.elapsed());
        assert_eq!((out.freed_extents, out.quarantined_extents), (1, 1));
        assert_eq!(
            lm.check_scsi_stateid(&sids[1], 8, "volS/f"),
            Err(crate::pnfs::mds::layout::ScsiStateidRefusal::Revoked),
            "the silent client's layout is revoked"
        );
    }

    /// A client answering NOMATCHING_LAYOUT to a recall of the whole
    /// file holds nothing of it: the rows still on the books for it are
    /// stale, so they drop as its return would drop them, and there is
    /// neither a wait nor a fence.
    #[tokio::test]
    async fn a_client_with_no_layout_left_is_neither_waited_for_nor_fenced() {
        use crate::pnfs::mds::callback::ScsiRecallAnswer;
        let (_backend, lm, sids) = scsi_file_held_by("volN", &[7]).await;
        let recall =
            |_session: [u8; 16], _sid: [u8; 16], _fh: Vec<u8>, _from: u64| async { ScsiRecallAnswer::NoLayout };
        let started = std::time::Instant::now();
        let out = reclaim_scsi_extents_with(&lm, Some(recall), Duration::from_secs(5), "volN/f", 42, 0)
            .await
            .expect("converges");
        assert!(started.elapsed() < Duration::from_secs(1), "no wait: {:?}", started.elapsed());
        assert_eq!((out.freed_extents, out.quarantined_extents), (1, 0));
        assert_eq!(
            lm.check_scsi_stateid(&sids[0], 7, "volN/f"),
            Err(crate::pnfs::mds::layout::ScsiStateidRefusal::Revoked)
        );
    }

    /// Past a truncate point NOMATCHING is not taken as leave to drop the
    /// client's rows (one may sit on an extent that straddles the point,
    /// under a layout the client still holds below it): it is waited for
    /// like a recall taken, and fenced at the deadline if the rows stay.
    #[tokio::test]
    async fn no_layout_past_a_truncate_point_is_waited_for_not_dropped() {
        use crate::pnfs::mds::callback::ScsiRecallAnswer;
        let (_backend, lm, _sids) = scsi_file_held_by("volT", &[7]).await;
        let recall = |_session: [u8; 16], _sid: [u8; 16], _fh: Vec<u8>, from: u64| {
            assert_eq!(from, 4096);
            async { ScsiRecallAnswer::NoLayout }
        };
        let wait = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let out = reclaim_scsi_extents_with(&lm, Some(recall), wait, "volT/f", 42, 4096).await;
        assert!(started.elapsed() >= wait, "waited: {:?}", started.elapsed());
        assert!(out.as_ref().is_some_and(|o| o.freed_extents == 0), "fenced, not freed clean: {out:?}");
    }

    /// A recall the client refused, or that never reached it, is not
    /// waited on: revoked at once, and the free fences the holder.
    #[tokio::test]
    async fn a_failed_recall_is_fenced_without_waiting() {
        use crate::pnfs::mds::callback::ScsiRecallAnswer;
        let (_backend, lm, sids) = scsi_file_held_by("volF", &[7]).await;
        let recall = |_session: [u8; 16], _sid: [u8; 16], _fh: Vec<u8>, _from: u64| async {
            ScsiRecallAnswer::Failed("CB_LAYOUTRECALL BadStateId".into())
        };
        let started = std::time::Instant::now();
        let out = reclaim_scsi_extents_with(&lm, Some(recall), Duration::from_secs(5), "volF/f", 42, 0)
            .await
            .expect("converges");
        assert!(started.elapsed() < Duration::from_secs(1), "no wait: {:?}", started.elapsed());
        assert_eq!((out.freed_extents, out.quarantined_extents), (0, 1), "fenced");
        assert_eq!(
            lm.check_scsi_stateid(&sids[0], 7, "volF/f"),
            Err(crate::pnfs::mds::layout::ScsiStateidRefusal::Revoked)
        );
    }

    /// The reclaim's gate on its file: LAYOUTGETs are refused from the
    /// moment it begins (RECALLCONFLICT), a grant already past that
    /// check is waited for, other files are untouched, and the file
    /// opens again when the reclaim is done. A grant that never commits
    /// holds the reclaim up only to its deadline.
    #[tokio::test]
    async fn a_reclaim_keeps_new_grants_out_and_waits_for_those_in_flight() {
        let (_backend, lm, _sids) = scsi_file_held_by("volG", &[]).await;
        let far = || tokio::time::Instant::now() + Duration::from_secs(5);

        let in_flight = lm.enter_scsi_grant("volG", 42).expect("no reclaim yet");
        let begin = lm.begin_scsi_reclaim("volG", 42, far());
        tokio::pin!(begin);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut begin).await.is_err(),
            "the reclaim waits for the grant in flight"
        );
        assert!(lm.enter_scsi_grant("volG", 42).is_err(), "and refuses new ones meanwhile");
        let other = lm.enter_scsi_grant("volG", 43).expect("another file is not reclaimed");
        drop(in_flight);
        let reclaim = tokio::time::timeout(Duration::from_secs(1), begin)
            .await
            .expect("goes on once the grant commits");
        assert!(lm.enter_scsi_grant("volG", 42).is_err(), "refused for as long as it lasts");
        drop(reclaim);
        drop(other);
        let ticket = lm.enter_scsi_grant("volG", 42).expect("open again once it is done");

        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(150);
        let _stuck = lm.begin_scsi_reclaim("volG", 42, deadline).await;
        assert!(tokio::time::Instant::now() >= deadline, "a stuck grant holds it to the deadline");
        drop(ticket);
    }

    /// The functional-fence backstop: a fence during reclaim evicts the
    /// fenced client's host admission (durable rows) and converges the
    /// allow-list; the surviving client's admission is untouched. With a
    /// real (scripted) target attached the preempt CONFIRMS, so this
    /// reclaim now FREES the fenced holder's extent (the delivered flip)
    /// — the volA sibling above, fencing with no export attached
    /// (unconfirmed), is the quarantine side. Eviction itself is still a
    /// belt, never the freeing condition: CONFIRMED DELIVERY is.
    #[tokio::test]
    async fn scsi_reclaim_fence_evicts_the_fenced_hosts_admission() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        lm.set_volume_geometry(
            "volB",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volB", 1 << 20).await.unwrap();
        // The scripted NVMe/TCP target: the reclaim fence's PRIMARY arm
        // (reservation preempt) runs against it for real. The victim
        // (client 7) has its pr_key registered, kernel-style.
        let nvme = crate::pnfs::mds::resv_fence::tests::FakeNvmeTarget::spawn().await;
        nvme.state.lock().unwrap().registrants.push((7, [0xcc; 16], false));
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt)
                as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            nvme.addr.ip().to_string(),
            nvme.addr.port(),
            "/var/tmp".into(),
        ));
        reconciler.ensure("volB", Some(1 << 20)).await.unwrap();
        lm.attach_block_export(reconciler);

        // Two clients admitted; 7 will go unresponsive, 9 stays healthy.
        let h7 = crate::nvmeof_export::flint_host_nqn("node-7");
        let h9 = crate::nvmeof_export::flint_host_nqn("node-9");
        backend.block_host_admit("volB", 7, &h7, 0).await.unwrap().unwrap();
        backend.block_host_admit("volB", 9, &h9, 0).await.unwrap().unwrap();
        lm.block_export().unwrap().reconcile_hosts("volB").await.unwrap();

        backend.extent_grant("volB", 42, 7, 0, 8192, true).await.unwrap().unwrap();
        let out = reclaim_scsi_extents(&lm, None, "volB/f", 42, 0)
            .await
            .expect("fence path converges");
        assert_eq!(
            out.freed_extents, 1,
            "confirmed preempt ⇒ delivered ⇒ the reclaim frees (the flip)"
        );
        assert_eq!(out.quarantined_extents, 0, "no quarantine for a confirmed fence");

        let remaining = backend.block_hosts("volB").await.unwrap().unwrap();
        assert_eq!(remaining, vec![h9.clone()], "client 7's admission rows are gone");
        let nqn = crate::identity::block_volume_export_nqn("volB");
        let mut hosts = tgt.hosts_of(&nqn);
        hosts.sort();
        let mut want = vec![h9, crate::identity::block_mds_host_nqn()];
        want.sort();
        assert_eq!(hosts, want, "the tgt allow-list converged (fence lane always kept)");

        // The durable POSITIVE record was written for the fenced client
        // (survives ptpl loss + restart) and NOT for the healthy one.
        assert!(backend.block_is_fenced("volB", 7).await.unwrap().unwrap(), "7 fenced");
        assert!(!backend.block_is_fenced("volB", 9).await.unwrap().unwrap(), "9 healthy");
        assert_eq!(
            backend.block_fenced_all().await.unwrap().unwrap(),
            vec![("volB".to_string(), 7u64)],
            "startup would re-establish exactly this fence"
        );

        // The PRIMARY fence reached the target: victim key preempted,
        // MDS key holds EA-RO.
        let st = nvme.state.lock().unwrap();
        assert!(!st.registrants.iter().any(|(k, _, _)| *k == 7), "victim key preempted");
        assert!(
            st.registrants
                .iter()
                .any(|(k, _, h)| *k == crate::identity::BLOCK_MDS_PR_KEY && *h),
            "MDS key holds the reservation"
        );
        assert_eq!(st.rtype, crate::pnfs::mds::resv_fence::RTYPE_EA_REG_ONLY);
    }

    /// The admission guard: a fenced client's fresh LAYOUTGET must not
    /// re-admit it. Without the positive record, `admit_block_host`
    /// could not tell "fenced" from "never seen" (block_hosts is an
    /// absence either way) and would happily re-admit — undoing the
    /// eviction and letting the client reconnect its nvme session.
    #[tokio::test]
    async fn admit_block_host_refuses_a_fenced_client() {
        use crate::pnfs::handler_trait::PnfsOperations;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let registry = Arc::new(DeviceRegistry::new());
        let lm = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        ));
        lm.set_volume_geometry(
            "volG",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volG", 1 << 20).await.unwrap();
        let handler = PnfsOperationHandler::new(lm, registry, "/data/exports".into());
        let nqn = crate::nvmeof_export::flint_host_nqn("node-g");

        // Healthy: admits (no reconciler attached → records durably).
        handler.admit_block_host("volG", 5, &nqn).await.expect("healthy admit");

        // Fence it, then a fresh admit (its next LAYOUTGET) is refused.
        backend.block_fence_record("volG", 5, 0).await.unwrap().unwrap();
        let err = handler.admit_block_host("volG", 5, &nqn).await.unwrap_err();
        assert!(err.contains("fenced"), "got: {err}");

        // A DIFFERENT client on the same volume still admits.
        handler.admit_block_host("volG", 6, &nqn).await.expect("other client admits");

        // Clearing the fence re-opens admission (the release path).
        backend.block_unfence("volG", 5).await.unwrap().unwrap();
        handler.admit_block_host("volG", 5, &nqn).await.expect("re-admits after unfence");
    }

    /// The F5 regression the fence rig caught LIVE: a stage-time NODE
    /// attach puts the NQN on the desired list BEFORE the client's
    /// first LAYOUTGET, and the admission fast path then skipped the
    /// per-client row entirely — leaving the fence nothing to capture
    /// or evict, so the attach row kept the fenced NQN on the
    /// allow-list and the fenced client simply reconnected. The
    /// production order (attach → LAYOUTGET admit → fence) must end
    /// with the NQN fully off the desired list.
    #[tokio::test]
    async fn a_node_attach_must_not_swallow_the_per_client_admission_row() {
        use crate::pnfs::handler_trait::PnfsOperations;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let registry = Arc::new(DeviceRegistry::new());
        let lm = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        ));
        let handler = PnfsOperationHandler::new(lm, registry, "/data/exports".into());
        let nqn = crate::nvmeof_export::flint_host_nqn("node-h");

        // ControllerPublish's admission first, then the client's
        // LAYOUTGET-time admit with the NQN already desired.
        backend.block_node_attach("volH", &nqn, "node-h", 0).await.unwrap().unwrap();
        handler.admit_block_host("volH", 5, &nqn).await.expect("admit");

        // The fence captures the nqn — impossible without the
        // per-client row — and its eviction sweeps BOTH rows.
        let captured = backend.block_fence_record("volH", 5, 0).await.unwrap().unwrap();
        assert_eq!(captured, nqn, "fence must capture the nqn from the per-client row");
        let (evicted, remaining) =
            backend.block_host_evict("volH", 5).await.unwrap().unwrap();
        assert_eq!(evicted, vec![nqn.clone()]);
        assert!(
            remaining.is_empty(),
            "the attach row must not keep the fenced NQN desired: {remaining:?}"
        );
    }

    /// THE LEASE SWEEP, end to end against a real (scripted) target: a
    /// dead client's grant rows are fenced, bulk-returned, and the
    /// reservation auto-released — a live client on another volume is
    /// untouched, and an UNCONFIRMED fence (no reachable target) keeps
    /// its rows for the next tick.
    #[tokio::test]
    async fn lease_sweep_fences_revokes_and_releases_the_dead_client() {
        let nvme = crate::pnfs::mds::resv_fence::tests::FakeNvmeTarget::spawn().await;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let registry = Arc::new(DeviceRegistry::new());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        let _ = registry;
        for v in ["volS", "volT"] {
            lm.set_volume_geometry(
                v,
                crate::pnfs::mds::layout::VolumeGeometry {
                    stripe_size: 0,
                    stripe_width: 0,
                    layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
                },
            )
            .await;
            lm.register_extent_arena(v, 1 << 20).await.unwrap();
        }
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt)
                as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            nvme.addr.ip().to_string(),
            nvme.addr.port(),
            "/var/tmp".into(),
        ));
        reconciler.ensure("volS", Some(1 << 20)).await.unwrap();
        reconciler.ensure("volT", Some(1 << 20)).await.unwrap();
        lm.attach_block_export(reconciler);

        // Client 7 (DEAD): admitted + granted on volS. Client 9 (ALIVE):
        // admitted + granted on volT.
        let h7 = crate::nvmeof_export::flint_host_nqn("node-7");
        let h9 = crate::nvmeof_export::flint_host_nqn("node-9");
        backend.block_host_admit("volS", 7, &h7, 0).await.unwrap().unwrap();
        backend.block_host_admit("volT", 9, &h9, 0).await.unwrap().unwrap();
        backend.extent_grant("volS", 41, 7, 0, 8192, true).await.unwrap().unwrap();
        backend.extent_grant("volT", 42, 9, 0, 8192, true).await.unwrap().unwrap();
        // And a dead files-layout-style handle owner (no grant rows).
        lm.register_scsi_layout(
            crate::pnfs::mds::layout::LayoutOwner {
                client_id: 7,
                session_id: [0u8; 16],
                fsid: 1,
            },
            vec![1, 2, 3],
            "volS/f",
            IoMode::ReadWrite,
        );

        let swept = lease_sweep_pass(&lm, &|c| c == 9).await;
        assert_eq!(swept, 1, "exactly the dead pair swept");

        // Dead client 7: handle gone, rows gone, record cleared,
        // reservation released, host evicted.
        assert!(lm.owner_clients().is_empty() || !lm.owner_clients().contains(&7));
        let pairs = backend.block_grant_clients().await.unwrap().unwrap();
        assert_eq!(pairs, vec![("volT".to_string(), 9)], "only the live pair remains");
        assert!(!backend.block_is_fenced("volS", 7).await.unwrap().unwrap(), "auto-unfenced");
        {
            let st = nvme.state.lock().unwrap();
            assert!(!st.registrants.iter().any(|(_, _, h)| *h), "reservation released");
        }
        let hosts = backend.block_hosts("volS").await.unwrap().unwrap();
        assert!(hosts.is_empty(), "dead client's host evicted: {hosts:?}");

        // Live client 9 untouched.
        assert!(backend.block_hosts("volT").await.unwrap().unwrap().contains(&h9));

        // Replay: nothing left to sweep.
        assert_eq!(lease_sweep_pass(&lm, &|c| c == 9).await, 0);
    }

    /// The periodic reconcile pass repairs a tgt-ONLY restart: the tgt
    /// comes back with empty memory (no subsystems, no reservations —
    /// the ptpl-loss shape, since the fake persists nothing) while the
    /// MDS keeps running. One pass must rebuild the export chain from
    /// sqlite AND re-acquire the standing fence, marking it DELIVERED.
    #[tokio::test]
    async fn export_reconcile_pass_repairs_a_wiped_tgt_and_refences() {
        let nvme = crate::pnfs::mds::resv_fence::tests::FakeNvmeTarget::spawn().await;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        lm.set_volume_geometry(
            "volR",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volR", 1 << 20).await.unwrap();
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt)
                as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            nvme.addr.ip().to_string(),
            nvme.addr.port(),
            "/var/tmp".into(),
        ));
        reconciler.ensure("volR", Some(1 << 20)).await.unwrap();
        lm.attach_block_export(reconciler);

        // A live node attach + a fenced client (delivered via the real
        // preempt against the scripted target).
        let live = crate::nvmeof_export::flint_host_nqn("node-live");
        backend.block_node_attach("volR", &live, "node-live", 0).await.unwrap().unwrap();
        backend.block_host_admit("volR", 7, &crate::nvmeof_export::flint_host_nqn("node-dead"), 0)
            .await.unwrap().unwrap();
        backend.extent_grant("volR", 41, 7, 0, 8192, true).await.unwrap().unwrap();
        fence_block_client(&lm, "test", "volR", 7).await.unwrap();
        let nqn = crate::identity::block_volume_export_nqn("volR");
        assert!(tgt.hosts_of(&nqn).contains(&live));

        // The tgt restarts: memory wiped — subsystems gone AND the
        // reservation gone (ptpl-loss shape).
        tgt.subsystems.lock().unwrap().clear();
        {
            let mut st = nvme.state.lock().unwrap();
            st.registrants.clear();
            st.rtype = 0;
        }
        // Un-mark delivered so the pass's re-mark is observable.
        assert!(tgt.hosts_of(&nqn).is_empty(), "tgt is really empty");

        let (vols, refenced) = export_reconcile_pass(&lm, "reconcile").await;
        assert_eq!((vols, refenced), (1, 1));

        // Export chain rebuilt from sqlite: subsystem back, live node
        // re-admitted, fenced client still OUT, fence lane present.
        let hosts = tgt.hosts_of(&nqn);
        assert!(hosts.contains(&live), "live attach re-admitted: {hosts:?}");
        assert!(
            !hosts.contains(&crate::nvmeof_export::flint_host_nqn("node-dead")),
            "fenced client must stay evicted: {hosts:?}"
        );
        assert!(hosts.contains(&crate::identity::block_mds_host_nqn()));
        // The fence is re-acquired at the target.
        {
            let st = nvme.state.lock().unwrap();
            assert!(
                st.registrants.iter().any(|(k, _, h)| *k == crate::identity::BLOCK_MDS_PR_KEY && *h),
                "EA-RO re-acquired from the durable record"
            );
        }

        // A pass with no block export attached is a clean no-op.
        let bare = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        assert_eq!(export_reconcile_pass(&bare, "reconcile").await, (0, 0));
    }

    /// A HOSTED LEG HAS NO GEOMETRY, AND THE PASS MUST STILL SEE IT.
    ///
    /// Geometry is recorded at CreateVolume, on the composer. A target
    /// that merely holds a COPY of someone else's volume has none, so a
    /// pass whose subject was the geometry cache alone would drop the
    /// volume entirely and never converge its leg export — leaving the
    /// placed copy an lvol nobody can reach, and the composer's rebuild
    /// deferring forever on a destination that does not answer.
    ///
    /// It also has no SERVICEABLE volumes, which is a second early
    /// return the leg lane has to sit in front of.
    ///
    /// A/B: take either away and this shard converges nothing.
    #[tokio::test]
    async fn a_pass_converges_the_leg_export_of_a_volume_it_only_hosts() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt)
                as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            "10.0.0.9".into(),
            4420,
            "/var/tmp".into(),
        ));
        // This target hosts a copy of a volume composed elsewhere — no
        // geometry, no arena, no client-facing export. Just a leg.
        reconciler.host_leg("volHosted", 1 << 20, "node-far").await.unwrap();
        lm.attach_block_export(Arc::clone(&reconciler));
        assert!(lm.scsi_volumes().is_empty(), "no geometry for a volume we do not compose");

        // The leg export is what a pass must keep converged, so wipe it
        // the way a tgt restart would.
        let leg_nqn = crate::identity::block_leg_export_nqn("volHosted");
        tgt.subsystems.lock().unwrap().clear();
        export_reconcile_pass(&lm, "reconcile").await;

        assert_eq!(
            tgt.hosts_of(&leg_nqn),
            vec![crate::nvmeof_export::flint_host_nqn("node-far")],
            "the leg is offered again to the composer the record names"
        );
    }

    /// A SIBLING MUST ANSWER FOR A VOLUME IT DOES NOT OWN — the last of
    /// the four stacked defects that stranded runbq's client.
    ///
    /// The redirect lane asks every shard, recorded-first, because a
    /// composer death takes out precisely the shard the volume was
    /// created on. But the class gate read `volume_is_scsi`, which is
    /// the geometry cache, which is seeded from THIS shard's sqlite —
    /// and shards share nothing. So every survivor refused with "not
    /// block-class" for a volume that is emphatically block-class, and
    /// the fan-out bought nothing.
    ///
    /// The shape here is the survivor's exactly: no geometry row (this
    /// shard never ran the CreateVolume) and a seat naming somebody
    /// else. The payload assertion is the ADDRESS — the answer must be
    /// the seat holder's listener, never this shard's own, or the client
    /// re-dials the target that just died.
    ///
    /// A/B: drop the witness consult from the gate and this returns
    /// "volume 'volFar' is not block-class".
    #[tokio::test]
    async fn a_sibling_answers_the_attach_for_a_volume_only_the_witness_knows() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        lm.attach_block_export(Arc::new(
            crate::pnfs::mds::block_export::BlockExportReconciler::new(
                Arc::clone(&tgt) as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
                Arc::clone(&backend),
                "lvs_test".into(),
                "10.0.0.9".into(),
                4420,
                "/var/tmp".into(),
            ),
        ));

        // The volume lives at a peer: seated there, and that peer has
        // announced where it can be dialled. This shard knows neither
        // its geometry nor its extents — only the shared record.
        backend.block_target_register("node-survivor", "10.9.9.9", 4421, 0).await.unwrap().unwrap();
        backend.block_seat_volume("volFar", "node-survivor", 0, 120).await.unwrap().unwrap();
        assert!(!lm.volume_is_scsi("volFar"), "no geometry here — that is the whole premise");

        let info = attach_block_node(&lm, "test", "volFar", "node-w1").await.unwrap();

        assert_eq!(
            (info.traddr.as_str(), info.trsvcid),
            ("10.9.9.9", 4421),
            "the answer must be the SEAT HOLDER's listener, not this shard's"
        );
        assert_eq!(info.subnqn, crate::identity::block_volume_export_nqn("volFar"));
        assert_eq!(info.host_nqn, crate::nvmeof_export::flint_host_nqn("node-w1"));

        // This shard opened no door of its own: the volume is composed
        // elsewhere, and the admission it just wrote is what the
        // composer's own level-triggered pass builds from.
        assert!(
            tgt.subsystems.lock().unwrap().get(&info.subnqn).is_none(),
            "a shard must never build an export for a volume it does not serve"
        );
        let (removed, _) =
            backend.block_node_detach("volFar", &info.host_nqn).await.unwrap().unwrap();
        assert!(removed, "the admission is durable in the shared record, not just returned");

        // And the refusal still stands where it should: neither geometry
        // nor seat is a files-class volume, and it is still turned away.
        let err = attach_block_node(&lm, "test", "volNowhere", "node-w1").await.unwrap_err();
        assert!(err.contains("not block-class"), "{err}");
    }

    /// AN OUTAGE IS NOT A VERDICT — the §13 lesson applied to the class
    /// gate. `drop_leg` took an unreadable seat read for a confirmed
    /// no-seat and destroyed a live composed volume; the same shape here
    /// would report a block-class volume as files-class, and the csi-node
    /// would give up on a volume that is merely temporarily unreadable.
    ///
    /// So the gate fails CLOSED, and the two refusals must be
    /// distinguishable: an operator reading "not block-class" goes
    /// looking at the StorageClass, which is the wrong drawer entirely.
    /// Healing proves the refusal was the outage talking.
    #[tokio::test]
    async fn an_unreadable_witness_refuses_the_attach_rather_than_guessing_the_class() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let witness = Arc::new(crate::pnfs::mds::witness::fault::CuttableWitness::new(Arc::new(
            crate::pnfs::mds::witness::BackendWitness::new(Arc::clone(&backend)),
        )));
        lm.attach_block_export(Arc::new(
            crate::pnfs::mds::block_export::BlockExportReconciler::new(
                Arc::clone(&tgt) as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
                Arc::clone(&backend),
                "lvs_test".into(),
                "10.0.0.9".into(),
                4420,
                "/var/tmp".into(),
            )
            .with_witness(Arc::clone(&witness)
                as Arc<dyn crate::pnfs::mds::witness::CompositionWitness>),
        ));
        backend.block_target_register("node-survivor", "10.9.9.9", 4421, 0).await.unwrap().unwrap();
        backend.block_seat_volume("volFar", "node-survivor", 0, 120).await.unwrap().unwrap();

        witness.cut("volume_seat");
        let err = attach_block_node(&lm, "test", "volFar", "node-w1").await.unwrap_err();
        assert!(err.contains("unreadable"), "the outage must be named as one: {err}");
        assert!(
            !err.contains("not block-class"),
            "an outage reported as a class verdict sends the operator to the wrong drawer: {err}"
        );

        witness.heal("volume_seat");
        let info = attach_block_node(&lm, "test", "volFar", "node-w1").await.unwrap();
        assert_eq!(info.traddr, "10.9.9.9", "the refusal was the outage, not a standing no");
    }

    /// ONE TARGET'S OUTAGE IS NOT ANOTHER VOLUME'S OUTAGE.
    ///
    /// This is the obligation the CAS commit wrote down and left for the
    /// prober: once a seat can name someone else, "our target is down"
    /// stops being the same statement as "this volume is down". Two
    /// volumes here — one seated at this MDS's own (live) target, one
    /// seated at a peer that is not answering — and the pass must
    /// converge the first while leaving the second to the promotion
    /// path. Before the partitioning, a single condemned target skipped
    /// the WHOLE pass and this returns (0, 0).
    #[tokio::test]
    async fn a_condemned_peer_does_not_strand_the_volumes_seated_here() {
        let nvme = crate::pnfs::mds::resv_fence::tests::FakeNvmeTarget::spawn().await;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        for v in ["volMine", "volTheirs"] {
            lm.set_volume_geometry(
                v,
                crate::pnfs::mds::layout::VolumeGeometry {
                    stripe_size: 0,
                    stripe_width: 0,
                    layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
                },
            )
            .await;
            lm.register_extent_arena(v, 1 << 20).await.unwrap();
        }
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt) as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            nvme.addr.ip().to_string(),
            nvme.addr.port(),
            "/var/tmp".into(),
        ));
        // Ours, provisioned here. Theirs, seated at a peer registered at
        // a port nothing listens on — the "dead" socket shape.
        reconciler.ensure("volMine", Some(1 << 20)).await.unwrap();
        backend
            .block_target_register("node-peer", "127.0.0.1", 1, 0)
            .await
            .unwrap()
            .unwrap();
        backend.block_seat_volume("volTheirs", "node-peer", 0, 120).await.unwrap().unwrap();
        lm.attach_block_export(Arc::clone(&reconciler));

        // Condemn the peer: strikes far enough in the past that the
        // window has passed. The pass's own probe adds one more.
        let long_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            - 3600;
        for _ in 0..8 {
            reconciler.observe("node-peer", false, long_ago);
        }
        assert!(reconciler.reachability("node-peer").unwrap().is_unreachable());

        let (vols, _refenced) = export_reconcile_pass(&lm, "reconcile").await;
        assert_eq!(vols, 1, "the volume seated HERE was converged, not skipped");

        // And it really converged — the export chain is up for ours.
        let nqn = crate::identity::block_volume_export_nqn("volMine");
        assert!(
            tgt.hosts_of(&nqn).contains(&crate::identity::block_mds_host_nqn()),
            "the local volume's export converged despite the peer's outage"
        );
        // The stranded one was not converged through the dead peer.
        let theirs = crate::identity::block_volume_export_nqn("volTheirs");
        assert!(
            tgt.subsystems.lock().unwrap().get(&theirs).is_none(),
            "a volume seated elsewhere must not be built on THIS target"
        );
        // Its seat is untouched: promotion had no in-sync survivor to
        // elect, which is the correct answer for a single-copy volume.
        let seat = backend.block_volume_seat("volTheirs").await.unwrap().unwrap().unwrap();
        assert_eq!((seat.epoch, seat.composer.as_str()), (1, "node-peer"));
    }

    /// THE QUARANTINE SWEEP IS WIRED, AND IT RUNS AFTER THE RETRY.
    ///
    /// The allocator tests prove `sweep_quarantine_delivered` frees the
    /// right ranges and refuses the wrong ones; the model proves the
    /// predicate. Neither proves the sweep is CALLED, nor that it is
    /// called after the preempt retry in the same pass — and the
    /// ordering is the whole value. A range parked by a fence that had
    /// not landed becomes releasable the instant that retry confirms it;
    /// sweep-then-retry would re-check the same missing delivered bits
    /// the previous pass already found missing, free nothing, and make
    /// every release wait a full extra interval.
    ///
    /// So the fence here is UNDELIVERED when the pass begins (the target
    /// was unreachable at fence time), and the range is parked. Swap the
    /// two loops in `export_reconcile_pass` and this test fails with
    /// (1, 8192) still parked — verified, not assumed.
    #[tokio::test]
    async fn the_reconcile_pass_sweeps_quarantine_after_confirming_the_fence() {
        let nvme = crate::pnfs::mds::resv_fence::tests::FakeNvmeTarget::spawn().await;
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        lm.set_volume_geometry(
            "volQ",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volQ", 1 << 20).await.unwrap();

        // A client holds extents, and is fenced with NO block export
        // attached — rows-only, so nothing can confirm it. That is the
        // "tgt unreachable at fence time" world, and it is exactly what
        // makes the reclaim park instead of free.
        backend.extent_grant("volQ", 44, 7, 0, 8192, true).await.unwrap().unwrap();
        backend.block_fence_record("volQ", 7, 100).await.unwrap().unwrap();
        backend.extent_fence_client("volQ", 7).await.unwrap().unwrap();
        let out = backend
            .extent_reclaim_complete("volQ", 44, 0, 8192, 200)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.quarantined_extents, 1, "an unconfirmed fence must PARK the range");
        assert_eq!(out.freed_extents, 0);

        // Now the target is reachable again. Attach the export so the
        // pass's preempt retry has something to confirm against.
        let tgt = Arc::new(crate::pnfs::mds::block_export::tests::FakeTgt::new());
        let reconciler = Arc::new(crate::pnfs::mds::block_export::BlockExportReconciler::new(
            Arc::clone(&tgt)
                as Arc<dyn crate::nvmeof_export::SpdkRpcTransport + Send + Sync>,
            Arc::clone(&backend),
            "lvs_test".into(),
            nvme.addr.ip().to_string(),
            nvme.addr.port(),
            "/var/tmp".into(),
        ));
        reconciler.ensure("volQ", Some(1 << 20)).await.unwrap();
        lm.attach_block_export(reconciler);

        let (vols, refenced) = export_reconcile_pass(&lm, "reconcile").await;
        assert_eq!((vols, refenced), (1, 1), "the pass re-fenced the standing record");

        // ONE pass: the retry confirmed the fence AND the sweep released
        // the range it had parked.
        assert!(
            !backend.block_fence_delivered("volQ", 7, 300).await.unwrap().unwrap(),
            "the pass already marked it delivered, so a re-mark finds nothing to do"
        );
        let (ranges, bytes) = backend.block_sweep_quarantine("volQ").await.unwrap().unwrap();
        assert_eq!(
            (ranges, bytes),
            (0, 0),
            "NOTHING left for a second sweep — the pass already released it. A non-zero \
             here means the sweep ran BEFORE the retry and left the range parked for \
             another whole interval"
        );
    }

    /// An unreachable target leaves the fence UNCONFIRMED: the sweep
    /// must keep the dead client's rows (quarantine discipline) and
    /// retry, never bulk-return them.
    #[tokio::test]
    async fn lease_sweep_keeps_rows_while_the_fence_is_unconfirmed() {
        let backend: Arc<dyn crate::state_backend::StateBackend> =
            Arc::new(crate::state_backend::SqliteBackend::open_in_memory().unwrap());
        let lm = LayoutManager::new(
            Arc::new(DeviceRegistry::new()),
            LayoutPolicy::RoundRobin,
            8 * 1024 * 1024,
            Arc::clone(&backend),
        );
        lm.set_volume_geometry(
            "volU",
            crate::pnfs::mds::layout::VolumeGeometry {
                stripe_size: 0,
                stripe_width: 0,
                layout_class: crate::pnfs::mds::layout::LayoutClass::Scsi,
            },
        )
        .await;
        lm.register_extent_arena("volU", 1 << 20).await.unwrap();
        // NO block export attached: the fence is rows-only, never
        // confirmed at any target.
        backend.extent_grant("volU", 43, 7, 0, 8192, true).await.unwrap().unwrap();

        let swept = lease_sweep_pass(&lm, &|_| false).await;
        assert_eq!(swept, 0, "unconfirmed fence: nothing fully swept");
        let pairs = backend.block_grant_clients().await.unwrap().unwrap();
        assert_eq!(
            pairs,
            vec![("volU".to_string(), 7)],
            "rows KEPT for the next tick — bulk-returning on an unconfirmed fence \
             would be LostFence's corruption"
        );
        assert!(backend.block_is_fenced("volU", 7).await.unwrap().unwrap(), "fence stands");
    }

    /// Registry with `ids` registered + a handler whose layout manager
    /// has `file` pinned across all of them.
    fn pinned_handler(ids: &[&str], file: &str) -> (Arc<DeviceRegistry>, PnfsOperationHandler) {
        let registry = Arc::new(DeviceRegistry::new());
        for id in ids {
            registry.register(ds(id)).unwrap();
        }
        let mgr = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            LayoutPolicy::Stripe,
            8 * 1024 * 1024,
            crate::state_backend::memory_backend(),
        ));
        mgr.generate_layout(owner(), vec![1], file, 0, 16 * 1024 * 1024, IoMode::ReadWrite)
            .unwrap();
        let handler = PnfsOperationHandler::new(mgr, Arc::clone(&registry), "/data/exports".into());
        (registry, handler)
    }

    #[test]
    fn unpinned_file_is_served() {
        let (_registry, handler) = pinned_handler(&["ds-1"], "pinned.bin");
        assert_eq!(
            handler.fallback_io_disposition_bounded("never-layouted.bin", CEILING),
            FallbackIoDisposition::Serve,
            "files without a placement are MDS-local and must be served"
        );
    }

    #[test]
    fn healthy_but_unproxyable_fleet_fails_fast() {
        // F66: the healthy-fleet arm now PROXIES — but these devices
        // advertise no DsControl listener, and a Proxy answer against
        // an unproxyable fleet would Delay-loop the client forever on a
        // config gap. Pre-F66 behavior (FailFast) is the honest floor.
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        assert_eq!(
            handler.fallback_io_disposition_core("f.bin", CEILING, true),
            FallbackIoDisposition::FailFast
        );
    }

    /// F67 disposition tests: handler over a manager with a scripted
    /// stub binding and NO placement for the file.
    fn f67_handler(
        metas: &[(&str, u64, u64)],
    ) -> PnfsOperationHandler {
        use crate::pnfs::mds::stub_binding::{test_support::MemoryStubBinding, StubMeta};
        let registry = Arc::new(DeviceRegistry::new());
        let binding = Arc::new(MemoryStubBinding::default());
        for (key, len, blocks) in metas {
            binding
                .metas
                .lock()
                .unwrap()
                .insert(key.to_string(), StubMeta { len: *len, blocks: *blocks });
        }
        let mgr = Arc::new(LayoutManager::new_with_binding(
            Arc::clone(&registry),
            LayoutPolicy::Stripe,
            8 * 1024 * 1024,
            crate::state_backend::memory_backend(),
            binding as Arc<dyn crate::pnfs::mds::stub_binding::StubBinding>,
        ));
        PnfsOperationHandler::new(mgr, registry, "/data/exports".into())
    }

    #[test]
    fn f67_sparse_bindingless_stub_fails_fast_never_serves_zeros() {
        // Bytes claimed, zero blocks allocated, no binding anywhere:
        // either an all-holes native file (EIO is recoverable) or a
        // striped file whose binding was destroyed (Serve would be
        // silent corruption). Loud beats quiet.
        let handler = f67_handler(&[("orphan.bin", 1 << 30, 0)]);
        assert_eq!(
            handler.fallback_io_disposition_core("orphan.bin", CEILING, true),
            FallbackIoDisposition::FailFast
        );
    }

    #[test]
    fn f67_dense_bindingless_stub_still_serves() {
        // An MDS-native file: its data IS the stub. The pre-F67 Serve
        // answer stays — native files must keep working.
        let handler = f67_handler(&[("native.bin", 4096, 8)]);
        assert_eq!(
            handler.fallback_io_disposition_core("native.bin", CEILING, true),
            FallbackIoDisposition::Serve
        );
    }

    #[test]
    fn f67_absent_stub_serves() {
        // No stub at all (metadata-only ops, races with create):
        // nothing to protect, keep the permissive default.
        let handler = f67_handler(&[]);
        assert_eq!(
            handler.fallback_io_disposition_core("nothing.bin", CEILING, true),
            FallbackIoDisposition::Serve
        );
    }

    /// Registry whose devices DO advertise DsControl listeners — the
    /// proxy-ready shape a real fleet has (registration carries the
    /// control endpoint).
    fn proxyable_handler(ids: &[&str], file: &str) -> (Arc<DeviceRegistry>, PnfsOperationHandler) {
        let registry = Arc::new(DeviceRegistry::new());
        for id in ids {
            let mut d = ds(id);
            d.control_endpoint = Some(format!("{}:21491", id));
            registry.register(d).unwrap();
        }
        let mgr = Arc::new(LayoutManager::new(
            Arc::clone(&registry),
            LayoutPolicy::Stripe,
            8 * 1024 * 1024,
            crate::state_backend::memory_backend(),
        ));
        mgr.generate_layout(owner(), vec![1], file, 0, 16 * 1024 * 1024, IoMode::ReadWrite)
            .unwrap();
        let handler = PnfsOperationHandler::new(mgr, Arc::clone(&registry), "/data/exports".into());
        (registry, handler)
    }

    #[test]
    fn healthy_proxyable_fleet_proxies() {
        // F66's whole point: a healthy fleet answers fallback I/O by
        // APPLYING it, not by refusing it. The client this used to
        // "spring" with NFS4ERR_IO was a healthy one whose straggler
        // write got EIO surfaced to msync (the fsx failure).
        let (_registry, handler) = proxyable_handler(&["ds-1", "ds-2"], "f.bin");
        assert_eq!(
            handler.fallback_io_disposition_core("f.bin", CEILING, true),
            FallbackIoDisposition::Proxy
        );
    }

    #[test]
    fn kill_switch_restores_failfast() {
        let (_registry, handler) = proxyable_handler(&["ds-1", "ds-2"], "f.bin");
        assert_eq!(
            handler.fallback_io_disposition_core("f.bin", CEILING, false),
            FallbackIoDisposition::FailFast,
            "FLINT_MDS_FALLBACK_PROXY=off must restore pre-F66 behavior verbatim"
        );
    }

    #[test]
    fn outage_still_beats_the_proxy() {
        // A pinned DS down ⇒ the proxy CANNOT serve that slot's chunks;
        // the bounded Delay→FailFast ladder owns the file, proxy or no.
        let (registry, handler) = proxyable_handler(&["ds-1", "ds-2"], "f.bin");
        registry.update_status("ds-2", DeviceStatus::Offline).unwrap();
        assert_eq!(
            handler.fallback_io_disposition_core("f.bin", CEILING, true),
            FallbackIoDisposition::Delay
        );
        assert_eq!(
            handler.fallback_io_disposition_core("f.bin", Duration::ZERO, true),
            FallbackIoDisposition::FailFast
        );
    }

    // ── F66 hole resolution: the stub size is the only EOF authority ──

    #[test]
    fn assemble_zero_fills_holes_and_respects_stub_size() {
        // 100-byte file; read [40, 40+80) — only 60 bytes exist.
        // DS returned a 20-byte fragment at 40 and a hole after.
        let (data, eof) = assemble_fallback_read(
            &[(40, vec![7u8; 20])], 40, 80, 100,
        );
        assert_eq!(data.len(), 60, "capped at stub size, not at count");
        assert_eq!(&data[..20], &[7u8; 20][..]);
        assert_eq!(&data[20..], &vec![0u8; 40][..], "hole reads as zeros");
        assert!(eof);
    }

    #[test]
    fn assemble_read_past_eof_is_empty_eof() {
        let (data, eof) = assemble_fallback_read(&[], 200, 50, 100);
        assert!(data.is_empty());
        assert!(eof);
    }

    #[test]
    fn assemble_full_read_inside_file_no_eof() {
        let (data, eof) = assemble_fallback_read(
            &[(0, vec![1u8; 64])], 0, 64, 1000,
        );
        assert_eq!(data, vec![1u8; 64]);
        assert!(!eof, "64 of 1000 bytes is not EOF");
    }

    #[test]
    fn assemble_absent_stripe_is_all_zeros_not_error() {
        // The DS reported the whole chunk as a hole (absent stripe
        // file). The MDS serves zeros up to the stub size — the sparse
        // semantics tar --sparse depends on.
        let (data, eof) = assemble_fallback_read(&[(0, Vec::new())], 0, 100, 100);
        assert_eq!(data, vec![0u8; 100]);
        assert!(eof);
    }

    #[test]
    fn recent_outage_delays_then_ceiling_fails_fast() {
        let (registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        registry.update_status("ds-2", DeviceStatus::Offline).unwrap();
        // Outage just started (last_heartbeat ≈ now) → park the client.
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::Delay
        );
        // Same state past the ceiling (ZERO makes any outage "too long").
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", Duration::ZERO),
            FallbackIoDisposition::FailFast,
            "an outage past the ceiling must fail fast, not hang apps forever"
        );
    }

    /// The ceiling that bounds a fallback client's wait must survive an
    /// MDS restart.
    ///
    /// The gate's age lived in a process-local `Instant`, re-stamped by
    /// `load_placement_records` on every boot. So an MDS that bounced
    /// more often than the ceiling handed the same client `Delay`
    /// forever — the unbounded wait the ceiling exists to prevent, and
    /// invisible because each individual process saw a young gate.
    ///
    /// A restart is not progress. A gate armed before this process
    /// started is as old as it says it is.
    #[test]
    fn a_restart_does_not_re_arm_the_fallback_ceiling() {
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let placement = handler.layout_manager.placement_for("f.bin").unwrap();
        let gate = truncate_gate_key(&placement, "f.bin");

        // Freshly armed in this process: the client waits.
        handler.layout_manager.mark_truncate_dirty(&gate, 0);
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::Delay,
            "a gate armed a moment ago is inside the ceiling",
        );

        // Now the MDS restarts, an hour into the same parked truncate.
        let (_registry2, restarted) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let mut rec = restarted
            .layout_manager
            .placement_for("f.bin")
            .unwrap()
            .to_record("f.bin");
        rec.truncate_pending = Some(0);
        rec.truncate_since_unix =
            Some(crate::pnfs::mds::layout::unix_now_for_test() - 3600);
        restarted.layout_manager.load_placement_records(vec![rec]);

        assert_eq!(
            restarted.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::FailFast,
            "the gate has been dirty for an hour across the restart — a bounce \
             is not progress, and re-arming the ceiling lets a fallback client \
             be DELAYed without bound",
        );
    }

    #[test]
    fn degraded_device_is_not_an_outage() {
        // Degraded still serves I/O → fleet counts as healthy → the
        // fallback RPC is a trapped client → FailFast.
        let (registry, handler) = pinned_handler(&["ds-1"], "f.bin");
        registry.update_status("ds-1", DeviceStatus::Degraded).unwrap();
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::FailFast
        );
    }

    #[test]
    fn unregistered_device_anchors_outage_at_mds_boot() {
        // A pinned DS unknown to this MDS incarnation (boot grace /
        // blackhole re-register window): outage clock starts at
        // handler boot, so a fresh MDS parks fallbacks (Delay) and
        // escalates only after the ceiling.
        let (registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        registry.unregister("ds-2").unwrap();
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::Delay
        );
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", Duration::ZERO),
            FallbackIoDisposition::FailFast
        );
    }

    /// While a file is truncate-dirty its MDS-fallback I/O parks even
    /// though the fleet is healthy (the client is being refused
    /// layouts by design, not trapped) — and still escalates past the
    /// ceiling so an unreachable DS can't livelock the client.
    #[test]
    fn truncate_dirty_overrides_healthy_failfast_within_ceiling() {
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let p = handler.layout_manager.placement_for("f.bin").unwrap();
        let gate = truncate_gate_key(&p, "f.bin");
        handler.layout_manager.mark_truncate_dirty(&gate, 0);

        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::Delay,
            "dirty + healthy fleet must park, not spring the client into stale reads"
        );
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", Duration::ZERO),
            FallbackIoDisposition::FailFast
        );

        handler.layout_manager.clear_truncate_dirty_if(&gate, 0);
        assert_eq!(
            handler.fallback_io_disposition_bounded("f.bin", CEILING),
            FallbackIoDisposition::FailFast,
            "gate lifted + healthy fleet → back to the trap escape"
        );
    }

    /// LAYOUTGET on a truncate-dirty file must be refused TRYLATER —
    /// a fresh layout would expose stale stripe bytes beyond new EOF.
    #[test]
    fn layoutget_gated_while_truncate_dirty() {
        let (_registry, handler) = pinned_handler(&["ds-1"], "f.bin");
        let p = handler.layout_manager.placement_for("f.bin").unwrap();
        let gate = truncate_gate_key(&p, "f.bin");
        handler.layout_manager.mark_truncate_dirty(&gate, 0);

        let args = LayoutGetArgs {
            signal_layout_avail: false,
            layout_type: LayoutType::NfsV4_1Files,
            iomode: IoMode::Read,
            offset: 0,
            length: 4096,
            minlength: 4096,
            stateid: [0u8; 16],
            maxcount: 4096,
            filehandle: vec![1],
            file_key: "f.bin".to_string(),
            owner: owner(),
        };
        assert!(
            matches!(handler.layoutget(args.clone()), Err(LayoutGetError::TryLater)),
            "dirty file must gate LAYOUTGET"
        );

        handler.layout_manager.clear_truncate_dirty_if(&gate, 0);
        let res = handler.layoutget(args).expect("gate lifted → layouts flow again");
        assert_eq!(
            (res.layouts[0].offset, res.layouts[0].length),
            (0, NFS4_UINT64_MAX),
            "and a layout after the gate lifts is whole-file too"
        );
    }

    // ── What a LAYOUTGET grants ─────────────────────────────────────────

    const MIB: u64 = 1 << 20;

    /// A files-layout LAYOUTGET for `f.bin` from `client_id`, as the
    /// dispatcher builds it.
    fn lg(iomode: IoMode, offset: u64, length: u64, minlength: u64, client_id: u64) -> LayoutGetArgs {
        LayoutGetArgs {
            signal_layout_avail: false,
            layout_type: LayoutType::NfsV4_1Files,
            iomode,
            offset,
            length,
            minlength,
            stateid: [0u8; 16],
            maxcount: 4096,
            filehandle: vec![1],
            file_key: "f.bin".to_string(),
            owner: LayoutOwner { client_id, session_id: [0u8; 16], fsid: 1 },
        }
    }

    /// One past a range's last byte; a length of NFS4_UINT64_MAX runs
    /// through EOF, whatever the offset.
    fn range_end(offset: u64, length: u64) -> u64 {
        if length == NFS4_UINT64_MAX {
            u64::MAX
        } else {
            offset.saturating_add(length)
        }
    }

    /// RFC 8881 §18.43.3 Table 22: what a reply to `req` may be. The
    /// file's length is not known here, so each READ row is checked
    /// against the stricter RW bound beside it (no EOF clamp).
    fn assert_table_22(req: &LayoutGetArgs, l: &Layout) {
        let ctx = format!(
            "request {:?} [{}, +{}) minlength {} → reply {:?} [{}, +{})",
            req.iomode, req.offset, req.length, req.minlength, l.iomode, l.offset, l.length
        );
        assert!(l.offset <= req.offset, "the reply's offset MUST be <= a_off: {ctx}");
        if req.iomode == IoMode::ReadWrite {
            assert_eq!(l.iomode, IoMode::ReadWrite, "an RW request MUST get an RW layout: {ctx}");
        } else {
            assert!(matches!(l.iomode, IoMode::Read | IoMode::ReadWrite), "{ctx}");
        }
        match req.minlength {
            NFS4_UINT64_MAX => assert_eq!(l.length, NFS4_UINT64_MAX, "through EOF: {ctx}"),
            0 => assert!(l.length > 0, "a layout of any length, but not none: {ctx}"),
            m => {
                let need = req.offset.checked_add(m).expect("a valid request");
                assert!(range_end(l.offset, l.length) >= need, "must cover a_off + minlength: {ctx}");
            }
        }
    }

    /// READ and RW layouts cover the whole file, whatever was asked, so
    /// any later read or write of the file is already covered: no second
    /// LAYOUTGET, no new stateid for the client to treat as a fresh
    /// layout, and no DS I/O cut at the end of a page-sized layout. The
    /// requests are the shapes Linux sends: one page at a page-aligned
    /// offset (`filelayout_pg_init_read`/`_write`), through EOF (OPEN),
    /// past EOF, and minlength 0.
    #[test]
    fn layoutget_grants_the_whole_file_for_read_and_rw() {
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2", "ds-3", "ds-4"], "f.bin");
        let requests = [
            (0, 4096, 4096),
            (40 * MIB + 8192, 4096, 4096), // a column chunk, mid-stripe
            (55_287_808, 4096, 4096),      // an offset Linux asked for in the benchmark
            (40 * MIB, 8 * MIB, 4096),
            (1 << 40, MIB, 4096),          // far past EOF
            (0, NFS4_UINT64_MAX, 4096),    // OPEN's ask for a reader
            (0, NFS4_UINT64_MAX, NFS4_UINT64_MAX), // and for a writer
            (12 * MIB, NFS4_UINT64_MAX, NFS4_UINT64_MAX),
            (16 * MIB, NFS4_UINT64_MAX, 4096),
            (12 * MIB, 64 * 1024, 0),
        ];
        let mut client = 10;
        for iomode in [IoMode::Read, IoMode::ReadWrite] {
            for (offset, length, minlength) in requests {
                client += 1;
                let req = lg(iomode, offset, length, minlength, client);
                let res = handler.layoutget(req.clone()).expect("layout granted");
                assert_eq!(res.layouts.len(), 1);
                let l = &res.layouts[0];
                assert_eq!(
                    (l.offset, l.length),
                    (0, NFS4_UINT64_MAX),
                    "{iomode:?} [{offset}, +{length}) must be granted whole-file"
                );
                assert_eq!(l.iomode, iomode);
                assert_table_22(&req, l);
                // The stripe map is the placement's, untouched by the range.
                assert_eq!(l.stripe_width, 4);
                assert_eq!(l.stripe_unit, 8 * MIB);
                // What the manager holds is what went on the wire.
                let held = handler.layout_manager.get_layout(&res.stateid).expect("the grant is held");
                assert_eq!(held.iomode, iomode);
                assert_eq!(held.segments.len(), 4, "one segment per pinned DS");
                for s in &held.segments {
                    assert_eq!((s.offset, s.length, s.pattern_offset), (0, NFS4_UINT64_MAX, 0));
                }
            }
        }
    }

    /// A whole-file layout, READ or RW, is still recalled by a truncate,
    /// an RW one still counts its client as a writer, and either is still
    /// dropped by a LAYOUTRETURN of any range (Linux returns
    /// `[0, NFS4_UINT64_MAX)`; flint drops the whole stateid either way).
    #[test]
    fn a_whole_file_layout_is_recalled_and_returned_like_any_other() {
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let gate = truncate_gate_key(&handler.layout_manager.placement_for("f.bin").unwrap(), "f.bin");
        for (client, iomode) in [(30, IoMode::Read), (31, IoMode::ReadWrite)] {
            let res = handler.layoutget(lg(iomode, 24 * MIB, 4096, 4096, client)).unwrap();
            let key = crate::pnfs::mds::layout::state_key(&res.stateid);
            let writer = || handler.layout_manager.write_capable_holders(&gate).contains(&client);
            assert_eq!(writer(), iomode == IoMode::ReadWrite, "{iomode:?}");

            let recalled: Vec<_> = handler
                .layout_manager
                .recall_layouts_for_file(&gate)
                .into_iter()
                .map(|(_, sid, _)| crate::pnfs::mds::layout::state_key(&sid))
                .collect();
            assert!(recalled.contains(&key), "a truncate recalls the whole-file {iomode:?} layout");

            handler
                .layoutreturn(LayoutReturnArgs {
                    reclaim: false,
                    layout_type: LayoutType::NfsV4_1Files,
                    iomode,
                    return_type: LayoutReturnType::File {
                        offset: 24 * MIB,
                        length: 4096,
                        stateid: res.stateid,
                        layout_body: vec![],
                    },
                    client_id: client,
                    fsid: 1,
                })
                .expect("LAYOUTRETURN ok");
            assert!(handler.layout_manager.get_layout(&res.stateid).is_none());
            assert!(handler.layout_manager.layouts_for_client(client).is_empty());
            assert!(!writer(), "a returned {iomode:?} layout leaves no writer behind");
        }
    }

    /// Concurrent LAYOUTGETs, READ and RW at random offsets from eight
    /// clients, with a truncate arming the gate partway through in
    /// note_truncate's order: mark, then the recall scan. Every grant is
    /// whole-file, and none escapes both the gate and the recall (audit
    /// C6): whatever succeeded is in what the recall selected, nothing
    /// succeeds once the mark is armed, and a refused grant leaves
    /// nothing behind.
    #[test]
    fn concurrent_layoutgets_racing_a_truncate_are_whole_file_and_keep_the_gate() {
        use rand::{Rng, SeedableRng};
        use std::collections::{BTreeSet, HashSet};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        const THREADS: u64 = 8;
        const BEFORE_ARMING: usize = 400; // grants, across all threads
        const AFTER_ARMING: usize = 50; // attempts, per thread
        struct Grant {
            stateid: [u8; 16],
            iomode: IoMode,
            client: u64,
            asked_after_arming: bool,
        }

        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2", "ds-3", "ds-4"], "f.bin");
        let gate = truncate_gate_key(&handler.layout_manager.placement_for("f.bin").unwrap(), "f.bin");
        let granted = AtomicUsize::new(0);
        let armed = AtomicBool::new(false);

        let (grants, refused, recalled) = std::thread::scope(|s| {
            let workers: Vec<_> = (0..THREADS)
                .map(|t| {
                    let (handler, granted, armed) = (&handler, &granted, &armed);
                    s.spawn(move || {
                        let mut rng = rand::rngs::StdRng::seed_from_u64(0x1a70_0000 + t);
                        let client = 100 + t;
                        let (mut grants, mut refused, mut after) = (Vec::new(), 0usize, 0usize);
                        while after < AFTER_ARMING {
                            let iomode = if rng.gen_bool(0.7) { IoMode::Read } else { IoMode::ReadWrite };
                            let offset = rng.gen_range(0..256 * MIB) & !4095;
                            let (length, minlength) = match rng.gen_range(0..3) {
                                0 => (4096, 4096),
                                1 => (NFS4_UINT64_MAX, 4096),
                                _ => (8 * MIB, 0),
                            };
                            let req = lg(iomode, offset, length, minlength, client);
                            let asked_after_arming = armed.load(Ordering::SeqCst);
                            match handler.layoutget(req.clone()) {
                                Ok(res) => {
                                    let l = &res.layouts[0];
                                    assert_table_22(&req, l);
                                    assert_eq!((l.offset, l.length), (0, NFS4_UINT64_MAX));
                                    grants.push(Grant {
                                        stateid: res.stateid,
                                        iomode,
                                        client,
                                        asked_after_arming,
                                    });
                                    granted.fetch_add(1, Ordering::SeqCst);
                                }
                                Err(LayoutGetError::TryLater) => refused += 1,
                                Err(e) => panic!("unexpected refusal {e:?} for {req:?}"),
                            }
                            if asked_after_arming {
                                after += 1;
                            }
                        }
                        (grants, refused)
                    })
                })
                .collect();

            // Workers that died on an assertion never reach the quota;
            // stop waiting and let the join below report the failure.
            while granted.load(Ordering::SeqCst) < BEFORE_ARMING
                && !workers.iter().all(|w| w.is_finished())
            {
                std::thread::yield_now();
            }
            handler.layout_manager.mark_truncate_dirty(&gate, 0);
            armed.store(true, Ordering::SeqCst);
            let recalled: HashSet<_> = handler
                .layout_manager
                .recall_layouts_for_file(&gate)
                .into_iter()
                .map(|(_, sid, _)| crate::pnfs::mds::layout::state_key(&sid))
                .collect();

            let (mut grants, mut refused) = (Vec::new(), 0usize);
            for w in workers {
                let (g, r) = w.join().expect("worker");
                grants.extend(g);
                refused += r;
            }
            (grants, refused, recalled)
        });

        // Not vacuous: grants flowed before the mark, refusals after.
        assert!(grants.len() >= BEFORE_ARMING, "{} grants", grants.len());
        assert!(refused >= THREADS as usize * AFTER_ARMING, "{refused} refusals");
        assert!(grants.iter().any(|g| g.iomode == IoMode::Read));
        assert!(grants.iter().any(|g| g.iomode == IoMode::ReadWrite));

        for g in &grants {
            assert!(!g.asked_after_arming, "a LAYOUTGET asked after the mark was granted");
            assert!(
                recalled.contains(&crate::pnfs::mds::layout::state_key(&g.stateid)),
                "a grant escaped both the gate and the recall"
            );
            let held = handler.layout_manager.get_layout(&g.stateid).expect("granted layouts are held");
            assert_eq!(held.iomode, g.iomode);
            assert!(held.segments.iter().all(|s| (s.offset, s.length) == (0, NFS4_UINT64_MAX)));
        }

        // Refused grants left nothing: every layout held is a grant (or
        // pinned_handler's own), and every one of them was recalled.
        let held = handler.layout_manager.active_layouts();
        assert_eq!(held.len(), grants.len() + 1, "pinned_handler's layout plus the grants");
        for l in &held {
            assert!(recalled.contains(&crate::pnfs::mds::layout::state_key(&l.stateid)));
        }
        let mut writers: BTreeSet<u64> =
            grants.iter().filter(|g| g.iomode != IoMode::Read).map(|g| g.client).collect();
        writers.insert(owner().client_id);
        let holders: BTreeSet<u64> =
            handler.layout_manager.write_capable_holders(&gate).into_iter().collect();
        assert_eq!(holders, writers, "the per-file index matches the grants");

        // Once the cut confirms, layouts flow again, whole-file.
        assert!(handler.layout_manager.clear_truncate_dirty_if(&gate, 0));
        for iomode in [IoMode::Read, IoMode::ReadWrite] {
            let res = handler.layoutget(lg(iomode, 64 * MIB, 4096, 4096, 99)).unwrap();
            assert_eq!((res.layouts[0].offset, res.layouts[0].length), (0, NFS4_UINT64_MAX));
        }
    }

    // ── A LAYOUTGET from a client that holds a layout ───────────────────

    /// `lg` presenting `stateid`, as a client holding that layout sends it.
    fn lg_holding(iomode: IoMode, stateid: [u8; 16], client_id: u64) -> LayoutGetArgs {
        LayoutGetArgs { stateid, ..lg(iomode, 8 * MIB, 4096, 4096, client_id) }
    }

    fn return_file(handler: &PnfsOperationHandler, stateid: [u8; 16], iomode: IoMode, client_id: u64) {
        handler
            .layoutreturn(LayoutReturnArgs {
                reclaim: false,
                layout_type: LayoutType::NfsV4_1Files,
                iomode,
                return_type: LayoutReturnType::File {
                    offset: 0,
                    length: NFS4_UINT64_MAX,
                    stateid,
                    layout_body: vec![],
                },
                client_id,
                fsid: 1,
            })
            .expect("LAYOUTRETURN ok");
    }

    /// The box rig's overwrite-while-held phase: a writer opens a file
    /// that a reader on the same client holds a READ layout for, and the
    /// client asks for RW presenting that layout's stateid. The reply
    /// keeps the stateid's `other` and bumps its seqid (RFC 8881
    /// §12.5.3), so Linux takes it as the next version of the layout it
    /// holds. A new stateid is "an entirely new state ID" to Linux
    /// (`pnfs_layout_process`): it dropped the reply and sent the whole
    /// writeback through the MDS. One layout is held, now write-capable;
    /// a READ after it moves the seqid and nothing else; one
    /// LAYOUTRETURN ends it.
    #[test]
    fn a_layoutget_from_a_holder_extends_its_layout_under_the_same_stateid() {
        use crate::pnfs::mds::layout::{seqid_of, state_key};
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let gate = truncate_gate_key(&handler.layout_manager.placement_for("f.bin").unwrap(), "f.bin");
        let client = 40;
        let writer = || handler.layout_manager.write_capable_holders(&gate).contains(&client);

        let read = handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, client)).unwrap();
        assert_eq!(seqid_of(&read.stateid), 1);
        assert!(!writer());

        let rw = handler.layoutget(lg_holding(IoMode::ReadWrite, read.stateid, client)).unwrap();
        assert_eq!(state_key(&rw.stateid), state_key(&read.stateid), "the same layout stateid");
        assert_eq!(seqid_of(&rw.stateid), 2, "with its seqid bumped");
        let l = &rw.layouts[0];
        assert_eq!((l.offset, l.length, l.iomode), (0, NFS4_UINT64_MAX, IoMode::ReadWrite));
        assert_eq!((l.stripe_width, l.segments.len()), (2, 2));
        assert_eq!(handler.layout_manager.layouts_for_client(client).len(), 1, "one layout, extended");
        let held = handler.layout_manager.get_layout(&rw.stateid).unwrap();
        assert_eq!((held.stateid, held.iomode), (rw.stateid, IoMode::ReadWrite));
        assert!(writer(), "the extended layout is write-capable");

        let again = handler.layoutget(lg_holding(IoMode::Read, rw.stateid, client)).unwrap();
        assert_eq!(state_key(&again.stateid), state_key(&read.stateid));
        assert_eq!(seqid_of(&again.stateid), 3);
        assert_eq!(again.layouts[0].iomode, IoMode::Read, "a READ request gets a READ layout");
        assert!(writer(), "and does not take back the RW the client holds");

        return_file(&handler, again.stateid, IoMode::Any, client);
        assert!(handler.layout_manager.layouts_for_client(client).is_empty());
        assert!(!writer());
    }

    /// The return Linux sends when a writer closes while a reader on the
    /// same client still has the file open: RW only (`pnfs_roc` keeps
    /// READ segments while a READ open remains). The RW segments go and
    /// the READ ones stay, under the stateid with its seqid bumped, which
    /// the reply hands back (`lrs_present`); the layout is no longer
    /// write-capable. Returning an iomode the layout does not hold
    /// changes nothing and moves no seqid. The return that takes the last
    /// segments ends the layout, with no stateid in the reply, and ANY
    /// takes every iomode at once.
    #[test]
    fn a_layoutreturn_of_one_iomode_keeps_the_others() {
        use crate::pnfs::mds::layout::{seqid_of, state_key};
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let mgr = &handler.layout_manager;
        let gate = truncate_gate_key(&mgr.placement_for("f.bin").unwrap(), "f.bin");
        let client = 60;
        let writer = || mgr.write_capable_holders(&gate).contains(&client);
        let ret = |stateid, iomode| {
            handler
                .layoutreturn(LayoutReturnArgs {
                    reclaim: false,
                    layout_type: LayoutType::NfsV4_1Files,
                    iomode,
                    return_type: LayoutReturnType::File {
                        offset: 0,
                        length: NFS4_UINT64_MAX,
                        stateid,
                        layout_body: vec![],
                    },
                    client_id: client,
                    fsid: 1,
                })
                .expect("LAYOUTRETURN ok")
                .new_stateid
        };
        let held = |stateid| {
            let l = mgr.get_layout(&stateid).expect("held");
            let mut modes: Vec<_> = l.segments.iter().map(|s| s.iomode as u32).collect();
            modes.sort();
            (l.stateid, l.iomode, modes)
        };
        let (r, w) = (IoMode::Read as u32, IoMode::ReadWrite as u32);

        let read = handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, client)).unwrap().stateid;
        let rw = handler.layoutget(lg_holding(IoMode::ReadWrite, read, client)).unwrap().stateid;
        assert_eq!(held(rw), (rw, IoMode::ReadWrite, vec![r, r, w, w]), "a READ and an RW segment per DS");

        let kept = ret(rw, IoMode::ReadWrite).expect("the READ segments are still held");
        assert_eq!((state_key(&kept), seqid_of(&kept)), (state_key(&read), 3));
        assert_eq!(held(kept), (kept, IoMode::Read, vec![r, r]));
        assert!(!writer(), "no longer write-capable");
        assert_eq!(ret(kept, IoMode::ReadWrite), Some(kept), "no RW left to return: nothing moves");

        let rw = handler.layoutget(lg_holding(IoMode::ReadWrite, kept, client)).unwrap().stateid;
        assert_eq!(seqid_of(&rw), 4);
        let kept = ret(rw, IoMode::Read).expect("the RW segments are still held");
        assert_eq!(seqid_of(&kept), 5);
        assert_eq!(held(kept), (kept, IoMode::ReadWrite, vec![w, w]));
        assert!(writer());
        assert_eq!(ret(kept, IoMode::ReadWrite), None, "the last segments: the layout is gone");
        assert!(mgr.layouts_for_client(client).is_empty());
        assert!(!writer());

        let read = handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, client)).unwrap().stateid;
        let rw = handler.layoutget(lg_holding(IoMode::ReadWrite, read, client)).unwrap().stateid;
        assert_eq!(ret(rw, IoMode::Any), None, "ANY returns both");
        assert!(mgr.layouts_for_client(client).is_empty());
    }

    /// The stateids an extension refuses, each answered BAD_STATEID with
    /// the held layout left as it was: one held by another client, one
    /// for another file, one at a seqid the server never handed out, and
    /// one the server revoked. Linux answers BAD_STATEID by dropping its
    /// layout for the file and asking again with its OPEN stateid. A
    /// layout stateid the server has no record of at all reads as such
    /// an OPEN stateid, and gets a new layout.
    #[test]
    fn a_layoutget_presenting_a_layout_stateid_it_may_not_extend_is_bad_stateid() {
        use crate::pnfs::mds::layout::{seqid_of, state_key};
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let mgr = &handler.layout_manager;
        let client = 41;
        let held = handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, client)).unwrap().stateid;
        let elsewhere = mgr
            .generate_layout(
                LayoutOwner { client_id: client, session_id: [0u8; 16], fsid: 1 },
                vec![2],
                "g.bin",
                0,
                NFS4_UINT64_MAX,
                IoMode::Read,
            )
            .unwrap()
            .stateid;
        let mut ahead = held;
        ahead[0..4].copy_from_slice(&2u32.to_be_bytes());
        let unchanged = || {
            let l = mgr.get_layout(&held).expect("still held");
            assert_eq!((l.stateid, l.iomode), (held, IoMode::Read), "the held layout is unchanged");
        };

        for (what, presented, from) in [
            ("another client's", held, 42),
            ("another file's", elsewhere, client),
            ("a seqid ahead of the held one", ahead, client),
        ] {
            assert!(
                matches!(
                    handler.layoutget(lg_holding(IoMode::ReadWrite, presented, from)),
                    Err(LayoutGetError::BadStateId)
                ),
                "{what} stateid"
            );
            unchanged();
        }
        assert!(mgr.layouts_for_client(42).is_empty(), "nothing granted to the other client");

        assert!(mgr.revoke_layout(&held));
        assert!(matches!(
            handler.layoutget(lg_holding(IoMode::ReadWrite, held, client)),
            Err(LayoutGetError::BadStateId)
        ));
        assert!(mgr.get_layout(&held).is_none(), "a revoked layout is not put back");

        mgr.return_layout(&elsewhere).unwrap();
        let fresh = handler
            .layoutget(LayoutGetArgs { file_key: "g.bin".into(), ..lg_holding(IoMode::ReadWrite, elsewhere, client) })
            .unwrap();
        assert_ne!(state_key(&fresh.stateid), state_key(&elsewhere), "a returned stateid gets a new layout");
        assert_eq!(seqid_of(&fresh.stateid), 1);
    }

    /// An extension is gated like a new grant. The gate is checked
    /// before the grant and again with the held layout locked, and a
    /// refusal leaves the layout exactly as it was: the iomode, and the
    /// seqid that a recall's must be exactly one above. A client that
    /// presents a seqid from before a recall reached it is extended
    /// past the recall's.
    #[test]
    fn an_extension_is_gated_and_leaves_a_refused_layout_as_it_was() {
        use crate::pnfs::mds::layout::{seqid_of, state_key, GRANT_RACED_TRUNCATE};
        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2"], "f.bin");
        let mgr = &handler.layout_manager;
        let gate = truncate_gate_key(&mgr.placement_for("f.bin").unwrap(), "f.bin");
        let client = 50;
        let read = handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, client)).unwrap().stateid;
        let unchanged = || {
            let l = mgr.get_layout(&read).unwrap();
            assert_eq!((l.stateid, l.iomode), (read, IoMode::Read));
        };

        mgr.mark_truncate_dirty(&gate, 0);
        assert!(matches!(
            handler.layoutget(lg_holding(IoMode::ReadWrite, read, client)),
            Err(LayoutGetError::TryLater)
        ));
        unchanged();
        // Past layoutget's own check, as a request that passed it just
        // before the mark armed: the check under the lock refuses it.
        let owner = LayoutOwner { client_id: client, session_id: [0u8; 16], fsid: 1 };
        assert_eq!(
            mgr.grant_layout(&read, owner, vec![1], "f.bin", 0, NFS4_UINT64_MAX, IoMode::ReadWrite)
                .unwrap_err(),
            GRANT_RACED_TRUNCATE
        );
        unchanged();

        assert!(mgr.clear_truncate_dirty_if(&gate, 0));
        let recalled: Vec<_> =
            mgr.recall_layouts_for_file(&gate).into_iter().map(|(_, sid, _)| sid).collect();
        let at_recall = *recalled.iter().find(|s| state_key(s) == state_key(&read)).unwrap();
        assert_eq!(seqid_of(&at_recall), 2, "the recall carries one above what the client holds");
        let rw = handler.layoutget(lg_holding(IoMode::ReadWrite, read, client)).unwrap();
        assert_eq!(state_key(&rw.stateid), state_key(&read));
        assert_eq!(seqid_of(&rw.stateid), 3, "past the recall's seqid");
    }

    /// Clients holding READ layouts extend them, RW and READ at random,
    /// each presenting the stateid it last got back, while a truncate
    /// arms the gate in note_truncate's order: mark, the recall's scan
    /// and seqid bump, then the revoke. No extension escapes both the
    /// gate and the recall: every one that succeeded is covered by the
    /// recall, at a seqid below the one the recall sent (so the client
    /// holds exactly one less when the recall reaches it); none succeeds
    /// once the recall has run; and none puts a revoked layout back.
    #[test]
    fn extensions_racing_a_truncate_recall_are_recalled_or_refused() {
        use crate::pnfs::mds::layout::{seqid_of, state_key};
        use rand::{Rng, SeedableRng};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        const CLIENTS: u64 = 8;
        const BEFORE_ARMING: usize = 400; // extensions, across all clients
        const AFTER_RECALL: usize = 50; // attempts, per client
        struct Extension {
            stateid: [u8; 16],
            iomode: IoMode,
            asked_after_recall: bool,
        }

        let (_registry, handler) = pinned_handler(&["ds-1", "ds-2", "ds-3", "ds-4"], "f.bin");
        let gate = truncate_gate_key(&handler.layout_manager.placement_for("f.bin").unwrap(), "f.bin");
        let first: Vec<[u8; 16]> = (0..CLIENTS)
            .map(|t| handler.layoutget(lg(IoMode::Read, 0, NFS4_UINT64_MAX, 0, 200 + t)).unwrap().stateid)
            .collect();
        let extended = AtomicUsize::new(0);
        let recall_done = AtomicBool::new(false);

        let (extensions, refused, recalled) = std::thread::scope(|s| {
            let workers: Vec<_> = (0..CLIENTS)
                .map(|t| {
                    let (handler, extended, recall_done) = (&handler, &extended, &recall_done);
                    let mut stateid = first[t as usize];
                    s.spawn(move || {
                        let mut rng = rand::rngs::StdRng::seed_from_u64(0x57a7_0000 + t);
                        let (mut out, mut refused, mut after) = (Vec::new(), 0usize, 0usize);
                        while after < AFTER_RECALL {
                            let iomode = if rng.gen_bool(0.5) { IoMode::Read } else { IoMode::ReadWrite };
                            let asked_after_recall = recall_done.load(Ordering::SeqCst);
                            match handler.layoutget(lg_holding(iomode, stateid, 200 + t)) {
                                Ok(res) => {
                                    assert_eq!(state_key(&res.stateid), state_key(&stateid));
                                    assert_eq!(seqid_of(&res.stateid), seqid_of(&stateid) + 1);
                                    stateid = res.stateid;
                                    out.push(Extension { stateid, iomode, asked_after_recall });
                                    extended.fetch_add(1, Ordering::SeqCst);
                                }
                                Err(LayoutGetError::TryLater | LayoutGetError::BadStateId) => refused += 1,
                                Err(e) => panic!("unexpected refusal {e:?}"),
                            }
                            if asked_after_recall {
                                after += 1;
                            }
                        }
                        (out, refused)
                    })
                })
                .collect();

            while extended.load(Ordering::SeqCst) < BEFORE_ARMING
                && !workers.iter().all(|w| w.is_finished())
            {
                std::thread::yield_now();
            }
            let mgr = &handler.layout_manager;
            mgr.mark_truncate_dirty(&gate, 0);
            let recalled: HashMap<_, _> = mgr
                .recall_layouts_for_file(&gate)
                .into_iter()
                .map(|(_, sid, _)| (state_key(&sid), seqid_of(&sid)))
                .collect();
            recall_done.store(true, Ordering::SeqCst);
            for key in recalled.keys() {
                assert!(mgr.revoke_layout(key), "every recalled layout is still held until revoked");
            }

            let (mut extensions, mut refused) = (Vec::new(), 0usize);
            for w in workers {
                let (e, r) = w.join().expect("worker");
                extensions.extend(e);
                refused += r;
            }
            (extensions, refused, recalled)
        });

        // Not vacuous: extensions flowed before the mark, refusals after.
        assert!(extensions.len() >= BEFORE_ARMING, "{} extensions", extensions.len());
        assert!(refused >= CLIENTS as usize * AFTER_RECALL, "{refused} refusals");
        assert!(extensions.iter().any(|e| e.iomode == IoMode::Read));
        assert!(extensions.iter().any(|e| e.iomode == IoMode::ReadWrite));

        for e in &extensions {
            assert!(!e.asked_after_recall, "an extension asked after the recall was granted");
            let r = recalled.get(&state_key(&e.stateid)).expect("an extension escaped the recall");
            assert!(
                seqid_of(&e.stateid) < *r,
                "an extension at seqid {} landed after the recall sent {r}",
                seqid_of(&e.stateid)
            );
        }
        assert_eq!(recalled.len(), CLIENTS as usize + 1, "every client's layout, and pinned_handler's");
        assert_eq!(handler.layout_manager.layout_count(), 0, "no revoked layout was put back");
    }
}
