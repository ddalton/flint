//! identity — the single vocabulary for Flint volume identity.
//!
//! Phase 0 of `docs/plans/identity-unification.md` (audit + contract; NO
//! behavior change). An RWX/ROX volume has three identities that share
//! string shapes today and are disambiguated ad-hoc at ~25 sites; every
//! P1 in the aliasing class (637be1c ×6, d7490de, c879bc3) was one of
//! those sites guessing wrong. This module defines the canonical types,
//! the one handle parser, and the one naming surface. Call sites converge
//! here in Phase 1; until then the historical owners (`orphan_sweep`,
//! `replica_sync`, `hot_rejoin`, `nvmeof_export`, `snapshot_models`) keep
//! their bodies and this module DELEGATES, so there is exactly one
//! implementation of every rule from day one — no drift window.
//!
//! The three identities, precisely:
//!  - **Storage identity** (`storage_id`, shaped `pvc-<uuid>`): what lvols,
//!    NQNs, raids, epoch snapshots, and replica records derive from.
//!  - **User attachment handle**: the user PV's volumeHandle — the SAME
//!    string as the storage id. For RWO it names the block consumer; for
//!    RWX/ROX it names NFS clients that have NO block path. Context-free
//!    RPCs cannot tell these apart from the string alone — that ambiguity
//!    is what [`VolumeRef`] + a role resolver exist to remove.
//!  - **NFS backing handle** (`nfs-server-<storage_id>`): the synthetic
//!    PV's volumeHandle behind an RWX volume's NFS server pod — the
//!    server's own block attachment. Minted once (rwx_nfs.rs), currently
//!    re-parsed ad-hoc in ≥6 files.

use crate::snapshot::snapshot_models::SnapshotInfo;

/// Who an SPDK object belongs to, per flint naming conventions.
/// (Owned here since Phase 4; `orphan_sweep` re-exports it.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// Owned by a PV-backed volume; the String is the volume id as
    /// embedded in the name (NOT yet resolved via `storage_id_of_handle`).
    Pv(String),
    /// Inline ephemeral volume — no PV exists by design.
    Ephemeral,
}

// ---------------------------------------------------------------------------
// Handles
// ---------------------------------------------------------------------------

/// Prefix of the synthetic NFS backing PV's volumeHandle. The ONLY marker
/// distinguishing the backing attachment from user handles on the wire.
pub const NFS_BACKING_PREFIX: &str = "nfs-server-";

/// Mint the backing handle for an RWX volume's NFS server PV
/// (rwx_nfs.rs `create_nfs_server_pod`; the same PV also carries
/// `originalVolumeId=<storage_id>` in volumeAttributes).
pub fn backing_handle(storage_id: &str) -> String {
    format!("{}{}", NFS_BACKING_PREFIX, storage_id)
}

/// `Some(storage_id)` iff `handle` is an NFS backing handle. The one
/// inverse of [`backing_handle`]; Phase 1 retires both the scattered
/// `strip_prefix("nfs-server-")` sites and ControllerPublish/NodeStage's
/// parallel `originalVolumeId` context lookups in favor of this.
pub fn parse_backing_handle(handle: &str) -> Option<&str> {
    handle.strip_prefix(NFS_BACKING_PREFIX)
}

/// Storage identity of any volumeHandle: strips one backing prefix, passes
/// user handles through. Same rule as `replica_sync::record_pv_name` (the
/// storage id is also the user PV's name — PV name == volumeHandle for
/// user PVs, which is why records/annotations resolve through this).
pub fn storage_id_of_handle(handle: &str) -> &str {
    handle.strip_prefix(NFS_BACKING_PREFIX).unwrap_or(handle)
}

/// NAME of the synthetic backing PV behind an RWX volume's NFS server pod
/// (minted in rwx_nfs.rs alongside [`backing_pvc_name`]). Note the
/// asymmetry: the backing PV's *name* is `flint-nfs-pv-<storage_id>` but
/// its *volumeHandle* is `nfs-server-<storage_id>` — unlike user PVs,
/// where name == handle. Resolving a backing PV by its handle 404s.
pub fn backing_pv_name(storage_id: &str) -> String {
    format!("flint-nfs-pv-{}", storage_id)
}

/// PVC counterpart of [`backing_pv_name`] (namespaced, same asymmetry).
pub fn backing_pvc_name(storage_id: &str) -> String {
    format!("flint-nfs-pvc-{}", storage_id)
}

/// The Kubernetes PV name for ANY volumeHandle: user handles pass through
/// (PV name == volumeHandle), backing handles map to the synthetic PV's
/// name. THE resolver for PV get/patch by handle. F32 root cause: the
/// block-device annotation writer patched the PV *named by the raw
/// handle*, which does not exist for backing volumes (`nfs-server-…` vs
/// `flint-nfs-pv-…`), so `chert.us/ublk-id` never persisted and abrupt
/// csi-node restarts re-minted the ublk device under the hash-fallback id
/// while the nfs pod's mount stayed pinned to the dead device.
pub fn pv_name_of_handle(handle: &str) -> String {
    match parse_backing_handle(handle) {
        Some(storage_id) => backing_pv_name(storage_id),
        None => handle.to_string(),
    }
}

// ---------------------------------------------------------------------------
// The typed identity domains (F45 rec 2 — the compile-time class removal)
// ---------------------------------------------------------------------------
//
// F44, F45/B1+B2, F46, F47 and F51 all landed the same way: the right
// helper called with the wrong domain's string. Both domains are shaped
// like plain ids, every helper took `&str`, so the wrong call compiled,
// ran, and silently named an object that does not exist. The CI lint
// cannot see which domain flows into a correct helper call — only the
// type system can. These two newtypes make the domains distinct types;
// the conversion between them exists in exactly one place
// ([`StorageId::of_handle`]), and deliberately NEITHER type derefs to
// `str` — an implicit coercion would let them satisfy legacy `&str`
// parameters and forfeit the compile-time proof.
//
// Tranche 1 (this change) retypes the helpers where the domains CROSS:
// the replica-leg export family, raid naming, loopback teardown, and the
// name-based lvol matcher. The derived-id namespaces (`lvol_name`,
// `volume_nqn`, epoch/snapshot naming) follow in a later tranche.

/// The INNER identity domain: `pvc-<uuid>`, never carrying the
/// `nfs-server-` wrapper prefix. Replica legs, their lvols, heads, epochs
/// and leg exports are all inner-domain objects (the F46 unification).
/// Construction NORMALIZES via [`storage_id_of_handle`], so holding a
/// `StorageId` is itself the proof the wrapper prefix is gone — helpers
/// taking one no longer re-normalize at run time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StorageId(String);

impl StorageId {
    /// THE wrapper→inner conversion — the one place the `nfs-server-`
    /// prefix is stripped. Total: user handles and record ids pass
    /// through unchanged, backing handles lose exactly one prefix.
    pub fn of_handle(handle: &str) -> Self {
        StorageId(storage_id_of_handle(handle).to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StorageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The OUTER identity domain: a volumeHandle exactly as staged/attached —
/// either a user handle (textually equal to the storage id) or the
/// `nfs-server-<id>` backing handle. Held VERBATIM: constructing one never
/// strips or adds the prefix. Which handle stages a given object is a
/// per-object decision (an RWX volume's raid assembles under the BACKING
/// handle; consumer exports under the user handle) — a parameter of this
/// type forces that decision to be visible at the call site instead of
/// implicit in a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StagedHandle(String);

impl StagedHandle {
    /// Hold a volumeHandle verbatim (either shape).
    pub fn new(handle: impl Into<String>) -> Self {
        StagedHandle(handle.into())
    }

    /// The backing handle for a volume — the NFS server pod's own block
    /// attachment (`nfs-server-<id>`).
    pub fn backing_for(storage_id: &StorageId) -> Self {
        StagedHandle(backing_handle(storage_id.as_str()))
    }

    /// The user handle for a volume (textually the storage id).
    pub fn user(storage_id: &StorageId) -> Self {
        StagedHandle(storage_id.as_str().to_string())
    }

    pub fn is_backing(&self) -> bool {
        self.0.starts_with(NFS_BACKING_PREFIX)
    }

    /// Cross into the inner domain (the one conversion, delegated).
    pub fn storage_id(&self) -> StorageId {
        StorageId::of_handle(&self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StagedHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which staging domain a volume's SERVING raid was assembled under — the
/// per-volume decision S2's in-place RWX admission makes explicit. An RWX
/// volume's raid assembles under the BACKING handle on the NFS server's
/// node (`raid_nfs-server-<id>`); an RWO volume's under the user handle on
/// its consumer (`raid_<id>`). Carried by the admission/reconcile configs
/// (default `User`, so every existing RWO path is unchanged) instead of a
/// parameter on every call, and converted to a handle in exactly one
/// place ([`StagedDomain::handle_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StagedDomain {
    #[default]
    User,
    NfsBacking,
}

impl StagedDomain {
    /// The staged handle of this domain for a volume.
    pub fn handle_for(&self, sid: &StorageId) -> StagedHandle {
        match self {
            StagedDomain::User => StagedHandle::user(sid),
            StagedDomain::NfsBacking => StagedHandle::backing_for(sid),
        }
    }
}

// ---------------------------------------------------------------------------
// Role + VolumeRef
// ---------------------------------------------------------------------------

/// What kind of consumers a volume's USER handle fronts. Resolved from PV
/// access modes (the d7490de source of truth); `NfsShared` covers both RWX
/// (read-write clients) and ROX (`read_only`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Block,
    NfsShared { read_only: bool },
}

/// A volumeHandle, parsed. Constructed once at each RPC entry (Phase 1),
/// passed by value everywhere after — no site re-derives role or identity
/// from the raw string.
///
/// Resolution order (the contract; Phase 1 wires steps 2–3):
///  1. `nfs-server-` prefix → `NfsBacking` (never consults the resolver);
///  2. volume_context role hint (`disk.chert.us/role`, Phase 2);
///  3. the cached role resolver (PV access modes → per-RPC failure
///     default, documented in the Phase-0 audit's matrix);
///  4. default `Block` — fencing semantics preserved (the c879bc3 choice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeRef {
    /// RWO volume, or any bare handle whose PV says RWO — full block path.
    Block { storage_id: String },
    /// User RWX/ROX handle — attachments are NFS clients; NO block path.
    NfsShared { storage_id: String, read_only: bool },
    /// `nfs-server-<id>` backing handle — the NFS server's own block
    /// attachment (stage/export/raid live under THIS handle on the
    /// server's node).
    NfsBacking { storage_id: String },
}

impl VolumeRef {
    /// Parse a volumeHandle. `role_for` is consulted only for bare (user)
    /// handles — backing handles self-identify by prefix.
    pub fn from_handle(handle: &str, role_for: impl FnOnce(&str) -> Role) -> Self {
        if let Some(storage_id) = parse_backing_handle(handle) {
            return VolumeRef::NfsBacking { storage_id: storage_id.to_string() };
        }
        match role_for(handle) {
            Role::Block => VolumeRef::Block { storage_id: handle.to_string() },
            Role::NfsShared { read_only } => {
                VolumeRef::NfsShared { storage_id: handle.to_string(), read_only }
            }
        }
    }

    /// The one conversion to storage identity (== user PV name).
    pub fn storage_id(&self) -> &str {
        match self {
            VolumeRef::Block { storage_id }
            | VolumeRef::NfsShared { storage_id, .. }
            | VolumeRef::NfsBacking { storage_id } => storage_id,
        }
    }

    /// Typed storage identity — already inner-domain by construction
    /// (`from_handle` stripped any backing prefix into the variant).
    pub fn sid(&self) -> StorageId {
        StorageId::of_handle(self.storage_id())
    }

    /// Whether THIS attachment owns a block data path (connect, fence,
    /// stage, raid, target lifecycle). `false` is exactly the c879bc3 /
    /// d7490de "departing party is an NFS client" case: no target
    /// removal, no disconnect, unmount-only unstage.
    pub fn has_block_path(&self) -> bool {
        !matches!(self, VolumeRef::NfsShared { .. })
    }

    pub fn is_backing(&self) -> bool {
        matches!(self, VolumeRef::NfsBacking { .. })
    }

    /// The backing handle for this volume (whatever identity we hold).
    pub fn backing_handle(&self) -> String {
        backing_handle(self.storage_id())
    }
}

/// Audit finding L1: ControllerExpand arrives on the user handle. For a
/// shared (RWX/ROX) volume the filesystem lives under the NFS server's
/// backing attachment — the block-expand path here would grow the lvols
/// while the fs stays small (a half-applied operation the resizer then
/// retries forever via the dead-end client-side NodeExpand, L3). Refuse
/// loudly until server-side expansion exists. Backing handles are
/// driver-managed and never provisioner-resized — refused likewise.
/// Returns the refusal reason, or None when the block expand path is
/// correct (RWO).
pub fn expand_refusal(vref: &VolumeRef) -> Option<&'static str> {
    match vref {
        VolumeRef::Block { .. } => None,
        // v1.21.0: writable shared volumes are orchestrated — the controller
        // grows the backing chain (replica lvols → raid → server-node fs)
        // itself; see ControllerExpandVolume's NfsShared arm.
        VolumeRef::NfsShared { read_only: false, .. } => None,
        VolumeRef::NfsShared { read_only: true, .. } => Some(
            "read-only shared (ROX) NFS volume — readers hold no writable \
             filesystem to grow",
        ),
        VolumeRef::NfsBacking { .. } => Some(
            "NFS backing volume — driver-orchestrated: expand the parent RWX \
             PVC instead; the driver grows the backing chain itself",
        ),
    }
}

// ---------------------------------------------------------------------------
// Naming — every derived name is minted here (or delegated to its current
// owner until Phase 1 moves the body). Grep-lint target: `format!("vol_`,
// `format!("nqn.`, `format!("raid_`, `format!("epoch-`, `format!("snap_`,
// `format!("lvs_` outside this module (Phase 4 CI lint).
// ---------------------------------------------------------------------------

/// NQN namespace all volume-scoped exports live under (consumer/loopback
/// `:volume:<id>`, replica `:volume:<id>_<i>`, alias `:volume:<id>:replica:<i>`).
/// The dead-controller reaper and orphan sweep key on this prefix.
pub const VOLUME_NQN_PREFIX: &str = "nqn.2024-11.com.flint:volume:";

/// SPDK's lvol name limit: `SPDK_LVOL_NAME_MAX` is 64 bytes with the
/// terminator.
pub const SPDK_LVOL_NAME_USABLE: usize = 63;

/// The longest storage id (= CreateVolume name = PV name) that every lvol
/// name minted below still fits: the hot-rejoin head
/// `vol_<id>_replica_<i>_hr` with a one-digit index is 4 + id + 9 + 1 + 3
/// bytes. At this length an epoch name keeps 10 digits of sequence and a
/// single-replica user snapshot its 10-digit timestamp. Kubernetes names
/// PVs `pvc-<uuid>` (40 bytes). csi-sanity (2026-10-28) found longer names
/// failing CreateVolume with INTERNAL once SPDK refused the lvol (EINVAL),
/// after other legs of the same volume had been made; CreateVolume now
/// refuses them before any work.
pub const MAX_STORAGE_ID_LEN: usize = 46;

/// The replica count the naming budget covers: a one-digit leg index.
pub const MAX_REPLICAS: u32 = 9;

/// Why `name` cannot become a storage id, or `None` when it can. The
/// alphabet is what the name parsers read back unambiguously: `_` splits
/// the replica and snapshot suffixes (`vol_<id>_replica_<i>`,
/// `snap_<vol>_<n>`), so an id holding `_replica_3` would read as another
/// volume's leg, and the orphan sweep condemns by that reading. The
/// backing-handle prefix is the driver's own (an RWX volume's NFS server
/// stages under it) and resolves to a different storage id. Kubernetes PV
/// names (DNS subdomains under `pvc-`) always pass.
pub fn storage_id_refusal(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("name is required".to_string());
    }
    if name.len() > MAX_STORAGE_ID_LEN {
        return Some(format!(
            "name is {} bytes; this driver supports at most {MAX_STORAGE_ID_LEN} (the SPDK lvol \
             names derived from it are limited to {SPDK_LVOL_NAME_USABLE} bytes)",
            name.len()
        ));
    }
    if let Some(c) = name.chars().find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '.')) {
        return Some(format!(
            "name {name:?} holds {c:?}; this driver accepts ASCII letters, digits, '-' and '.' \
             (the lvol, NQN and epoch names derived from it are parsed back)"
        ));
    }
    if parse_backing_handle(name).is_some() {
        return Some(format!(
            "name {name:?} starts with {NFS_BACKING_PREFIX:?}, which this driver reserves for the \
             NFS backing volumes of RWX volumes"
        ));
    }
    None
}

/// Single/primary lvol for a volume: `vol_<id>` (driver.rs, clone paths,
/// minimal_disk_service). Also applied to replica volume ids — a replica
/// lvol is `lvol_name(replica_volume_id(vol, i))`.
pub fn lvol_name(volume_id: &str) -> String {
    format!("vol_{}", volume_id)
}

/// Per-replica volume id: `<vol>_replica_<i>` — embedded in lvol names,
/// replica export NQNs, and record bookkeeping. Replica legs are
/// inner-domain objects (F46), so the owner is a [`StorageId`].
pub fn replica_volume_id(volume_id: &StorageId, replica_index: usize) -> String {
    format!("{}_replica_{}", volume_id, replica_index)
}

/// Replica lvol name: `vol_<vol>_replica_<i>`.
pub fn replica_lvol_name(volume_id: &StorageId, replica_index: usize) -> String {
    lvol_name(&replica_volume_id(volume_id, replica_index))
}

/// Hot-rejoin esnap-clone head lvol: `vol_<vol>_replica_<i>_hr`.
pub fn hr_head_lvol_name(volume_id: &StorageId, replica_index: usize) -> String {
    format!("vol_{}_replica_{}_hr", volume_id, replica_index)
}

/// Hot-rejoin localization pad export id: `<vol>_hrpad<i>`.
pub fn hrpad_export_id(volume_id: &StorageId, replica_index: usize) -> String {
    format!("{}_hrpad{}", volume_id, replica_index)
}

/// Raid bdev name: `raid_<staging_handle>`. NOTE: keyed on the STAGING
/// handle, not the storage id — an RWX volume's raid assembles on the NFS
/// server's node under the BACKING handle (`raid_nfs-server-pvc-…`).
/// The typed parameter is the point: callers must decide WHICH handle
/// stages this raid and say so ([`StagedHandle::backing_for`] /
/// [`StagedHandle::user`] / verbatim [`StagedHandle::new`]) instead of
/// passing an ambiguous string (node_agent health monitor, d7490de).
pub fn raid_name(staging_handle: &StagedHandle) -> String {
    format!("raid_{}", staging_handle)
}

/// Common-epoch snapshot: `epoch-<vol>-<seq>` (replica_sync §5).
pub fn epoch_snapshot_name(volume_id: &str, seq: u64) -> String {
    format!("epoch-{}-{}", volume_id, seq)
}

/// Strict "is it ours" epoch parser — `Some(seq)` only for THIS volume's
/// epochs (alignment/tombstone reaping must never touch foreign names).
pub fn epoch_seq(volume_id: &str, name: &str) -> Option<u64> {
    crate::replica_sync::epoch_seq(volume_id, name)
}

/// User (CSI) snapshot: `snap_<vol>_<suffix>` (snapshot_csi; suffix is the
/// §11-clamped timestamp/id, strictly u64).
pub fn user_snapshot_name(volume_id: &str, suffix: u64) -> String {
    format!("snap_{}_{}", volume_id, suffix)
}

/// Strict "is it ours" user-snapshot parser (twin of [`epoch_seq`]).
pub fn user_snapshot_ts(volume_id: &str, name: &str) -> Option<u64> {
    crate::replica_sync::user_snapshot_ts(volume_id, name)
}

/// Transient clone-source snapshot: `temp_pvc_clone_<new_volume_id>`
/// (volume-from-volume path; named for the NEW volume, deleted after the
/// clone detaches — the dashboard's lone legitimate "unknown" owner).
pub fn temp_clone_snapshot_name(new_volume_id: &str) -> String {
    format!("temp_pvc_clone_{}", new_volume_id)
}

/// CSI snapshot name of the snapshot a replicated PVC clone is restored
/// from: `clone-<new_volume_id>`. The snapshot itself is a user snapshot of
/// the SOURCE (`snap_<source>_<suffix>`, the multi-replica path), named
/// from this, so a provisioner retry of the clone finds the same copies.
pub fn clone_snapshot_request_name(new_volume_id: &str) -> String {
    format!("clone-{}", new_volume_id)
}

/// Consumer/loopback export subsystem NQN: `…:volume:<export_id>`. The
/// export id is a volume id OR a replica/pad id — same namespace.
pub fn volume_nqn(export_id: &str) -> String {
    format!("{}{}", VOLUME_NQN_PREFIX, export_id)
}

/// Replica export NQN: `…:volume:<vol>_<i>` (the `export_replica`
/// convention; also what hot rejoin swaps namespaces under).
///
/// The inner (storage-id) domain BY TYPE: replica legs — their lvols,
/// heads, and epochs — are inner-domain objects, so their exports are too,
/// no matter which handle the caller holds. Before F46/F45-S3 (2026-07-27)
/// stage-side assembly minted leg exports from the STAGED wrapper handle
/// while catch-up minted from the record id, and any name-keyed matcher
/// over legs was guessing which domain it would find; the fix normalized
/// at run time. The [`StorageId`] parameter moves that proof to compile
/// time — construction is where the normalization happened. Transition:
/// nodes upgraded mid-flight may still hold wrapper-shaped leg exports;
/// `nvmeof_export::resolve_replica_export_nqn` is the read-both belt that
/// adopts them.
pub fn replica_export_nqn(volume_id: &StorageId, replica_index: usize) -> String {
    format!("{}{}_{}", VOLUME_NQN_PREFIX, volume_id, replica_index)
}

/// The pre-unification wrapper-domain leg export NQN
/// (`…:volume:nfs-server-<pv>_<i>`) — the shape stage-side assembly minted
/// before F46. Exists ONLY so transition belts and teardown hygiene can
/// find and retire old exports; never mint under it.
pub fn legacy_replica_export_nqn(volume_id: &StorageId, replica_index: usize) -> String {
    format!("{}{}{}_{}", VOLUME_NQN_PREFIX, NFS_BACKING_PREFIX, volume_id, replica_index)
}

/// Alias replica NQN: `…:volume:<vol>:replica:<i>` (multi-replica publish
/// context; classify_subsystem_nqn's third shape).
pub fn replica_alias_nqn(volume_id: &StorageId, replica_index: usize) -> String {
    format!("{}{}:replica:{}", VOLUME_NQN_PREFIX, volume_id, replica_index)
}

/// Hot-rejoin E_f export NQN: `…:hotrejoin:<vol>` — deliberately NOT under
/// `:volume:` (kept out of the dead-controller reaper's namespace).
pub fn hotrejoin_export_nqn(volume_id: &StorageId) -> String {
    format!("nqn.2024-11.com.flint:hotrejoin:{}", volume_id)
}

/// pnfs-block (scsi layout) per-volume export NQN: `…:block:<vol>` —
/// same reasoning as hotrejoin's namespace choice, doubled: NOT under
/// `:volume:` so no volume-family sweep (dead-controller reaper, F49
/// loss-detector, replica reconciles) ever classifies or resurrects it,
/// and consumed by KERNEL initiators on many nodes at once, which no
/// `:volume:` lifecycle rule models. The volume id here is the pNFS
/// volume directory name (the PVC volume), not a StorageId — block
/// volumes never enter the wrapper/inner domain split.
pub fn block_volume_export_nqn(volume_id: &str) -> String {
    format!("nqn.2024-11.com.flint:block:{}", volume_id)
}

/// pnfs-block LEG export NQN: `…:leg:<vol>` — how a NON-composer target
/// offers its copy of a volume to the composer that mirrors onto it.
///
/// A separate namespace from `:block:` on purpose. The `:block:` export
/// is what KERNEL clients dial and its allow-list is the admission
/// boundary for them; this one is dialled only by another flint target,
/// its allow-list holds exactly the current composer, and it is the
/// thing `EvictAtLeg` removes a deposed composer from. Sharing one NQN
/// would make those two admission decisions one decision, and they are
/// not: a client admitted to read a volume has no business reaching the
/// leg, and a composer mirroring onto the leg is not a client.
///
/// A target exports its leg only while it is NOT the composer. The
/// composer's own copy is claimed by the raid module, which takes an
/// exclusive write open — an export of the same lvol would fail that
/// claim with EPERM (the file tier's `drop_stale_local_exports` exists
/// for exactly that collision).
pub fn block_leg_export_nqn(volume_id: &str) -> String {
    format!("nqn.2024-11.com.flint:leg:{}", volume_id)
}

/// Per-node initiator host NQN: `…:node:<node>` (what makes host fencing
/// possible; fencing only ever removes hosts under this prefix).
pub fn node_host_nqn(node_name: &str) -> String {
    format!("nqn.2024-11.com.flint:node:{}", node_name)
}

/// The NVMe host ID that MUST accompany [`node_host_nqn`].
///
/// THE KERNEL ENFORCES A PAIRING WE WERE NOT SUPPLYING. nvme-fabrics keys
/// a host on (hostnqn, hostid) and refuses any connect that reuses a
/// hostnqn with a different hostid:
///
///   nvme_fabrics: found same hostnqn nqn.2024-11.com.flint:node:<n>
///                 but different hostid <uuid>
///   Failed to write to /dev/nvme-fabrics: Invalid argument
///
/// Both connect paths (`node_agent`'s volume attach and
/// `pnfs_block_session`'s block session) passed `-q` with a STABLE host
/// NQN and no `-I` at all, so nvme-cli supplied a hostid of its own —
/// auto-generated into `/etc/nvme/hostid` INSIDE THE CONTAINER, which is
/// ephemeral. Every csi-node restart therefore minted a new hostid while
/// the kernel still held live controllers under the old one, and from
/// that moment every new attach on that node failed for as long as any
/// older connection survived. Measured on runbo: a pNFS DS held
/// `ebbb7c76-…` from before a helm upgrade, the restarted container
/// offered `7a2f8556-…`, and the block volume could not mount.
///
/// Derived from the host NQN rather than the node name so the kernel's
/// own rule holds by construction — same NQN, same hostid, in every
/// caller, across restarts, with nothing persisted.
pub fn host_id_for_nqn(host_nqn: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    // Domain-separated: this hash names an NVMe host identity and must not
    // collide with any other derived id should one ever share the input.
    h.update(b"flint:nvme-hostid:v1:");
    h.update(host_nqn.as_bytes());
    let digest = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // RFC 4122 version/variant bits, so the result is a well-formed UUID —
    // the kernel parses this field as one and rejects what it cannot read.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

/// The MDS's own NVMe host identity — the reservation fence lane
/// (`resv_fence.rs`). Deliberately NOT under `:node:`: host eviction
/// only ever removes `:node:` hosts, so the fence lane's admission is
/// structurally outside its own reach, and `block_export::desired_hosts`
/// includes it unconditionally so no reconcile pass sweeps it either.
pub fn block_mds_host_nqn() -> String {
    "nqn.2024-11.com.flint:mds:resv-fence".to_string()
}

/// The MDS's reservation key (ASCII "flint_md"). Client keys are NFSv4
/// client ids (epoch-derived u64s); a collision with this constant would
/// need an epoch of exactly 2024-06-14 AND ~2×10⁹ minted clients, and
/// `fence_preempt` refuses `victim == ours` outright as the belt.
pub const BLOCK_MDS_PR_KEY: u64 = 0x666c_696e_745f_6d64;

/// The MDS's NVMe Host Identifier. DETERMINISTIC on purpose: the target
/// binds registrations to (hostid, key), so a random id would strand
/// the previous registration on every MDS restart and grow the
/// registrant list without bound.
pub const BLOCK_MDS_HOST_ID: [u8; 16] = *b"flint-mds-resvfn";

/// SPDK initiator controller name for an attached subsystem:
/// `nvme_<nqn with ':' and '.' → '_'>`; its first namespace bdev is
/// `<name>n1` (driver.rs consumer attach, hot_rejoin E_f attach, and the
/// disk service's "not local storage" filter all assume this rule).
pub fn initiator_controller_name(nqn: &str) -> String {
    format!("nvme_{}", nqn.replace(':', "_").replace('.', "_"))
}

/// LVS name minted at disk init: `lvs_<node>_<pci with ':' '.' → '-'>`
/// (minimal_disk_service). The Disk CR name is `<node>_<sanitized pci>`,
/// so this equals [`lvs_name_for_disk`] of the CR name.
pub fn lvs_name(node_name: &str, pci_address: &str) -> String {
    format!("lvs_{}_{}", node_name, pci_address.replace(':', "-").replace('.', "-"))
}

/// LVS name from a Disk CR name / disk_ref: `lvs_<disk_ref>`
/// (controller_operator replacement path, replica records).
pub fn lvs_name_for_disk(disk_ref: &str) -> String {
    format!("lvs_{}", disk_ref)
}

// ---------------------------------------------------------------------------
// Naming — the inverse direction. Given a bare lvol name, which volume id
// minted it and under which shape? The dashboard's disk↔volume join and
// orphan classification key on this: an lvol whose parsed owner is a live
// PV is provisioned storage, not an orphan. Strict inverse of the
// constructors above — a name no constructor could have produced returns
// None (and is a genuine orphan candidate).
// ---------------------------------------------------------------------------

/// The lvol-name shape that matched in [`lvol_owner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LvolKind {
    /// `vol_<id>` — single/primary volume lvol.
    Primary,
    /// `vol_<vol>_replica_<i>` or the `_hr` rejoin head.
    Replica,
    /// `epoch-<vol>-<seq>` — engine common-epoch snapshot.
    EpochSnapshot,
    /// `snap_<vol>_<suffix>` — user (CSI) snapshot.
    UserSnapshot,
    /// `temp_pvc_clone_<new_vol>` — transient clone source, named for the
    /// NEW volume (which may not exist yet mid-provision).
    CloneSource,
}

/// Parse the owning volume id out of an lvol name. Longest/most-specific
/// shape wins; numeric suffixes are required where the constructors mint
/// them, so `vol_x_replica_zz` is NOT a replica of `x` (it is `Primary`
/// of the id `x_replica_zz`, exactly as `lvol_name` would mint it).
pub fn lvol_owner(name: &str) -> Option<(&str, LvolKind)> {
    fn all_digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }
    if let Some(rest) = name.strip_prefix("epoch-") {
        // epoch-<vol>-<seq>: the seq is everything after the LAST '-'
        let (vol, seq) = rest.rsplit_once('-')?;
        return (all_digits(seq) && !vol.is_empty()).then_some((vol, LvolKind::EpochSnapshot));
    }
    if let Some(rest) = name.strip_prefix("temp_pvc_clone_") {
        // Checked before `snap_`/`vol_`: contains neither prefix, but keep
        // the most-specific literal first on principle.
        return (!rest.is_empty()).then_some((rest, LvolKind::CloneSource));
    }
    if let Some(rest) = name.strip_prefix("snap_") {
        let (vol, suffix) = rest.rsplit_once('_')?;
        return (all_digits(suffix) && !vol.is_empty()).then_some((vol, LvolKind::UserSnapshot));
    }
    if let Some(rest) = name.strip_prefix("vol_") {
        if rest.is_empty() {
            return None;
        }
        let core = rest.strip_suffix("_hr").unwrap_or(rest);
        if let Some((vol, idx)) = core.rsplit_once("_replica_") {
            if all_digits(idx) && !vol.is_empty() {
                return Some((vol, LvolKind::Replica));
            }
        }
        // Not a replica shape (including a stray `_hr` with no replica
        // core): the whole remainder is the primary volume id.
        return Some((rest, LvolKind::Primary));
    }
    None
}

// ---------------------------------------------------------------------------
// Role resolution (Phase 1) — the ONE place a bare handle's role comes from.
// ---------------------------------------------------------------------------

/// Per-volume role cache. Volume ids are UUIDs (never reused) and PV
/// access modes are immutable, so entries are valid for the volume's
/// lifetime — `remove` at DeleteVolume is memory hygiene, not
/// correctness. Only successful resolutions are cached ("never trust a
/// cached zero": an unreadable PV is re-tried on every RPC).
#[derive(Clone, Default)]
pub struct RoleCache(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Role>>>);

impl RoleCache {
    pub fn get(&self, storage_id: &str) -> Option<Role> {
        self.0.lock().unwrap().get(storage_id).copied()
    }
    pub fn put(&self, storage_id: &str, role: Role) {
        self.0.lock().unwrap().insert(storage_id.to_string(), role);
    }
    pub fn remove(&self, storage_id: &str) {
        self.0.lock().unwrap().remove(storage_id);
    }
}

/// PV unreadable — the caller applies its documented per-RPC default:
/// [`RoleResolveError::default_block`] (RWO fencing semantics, the
/// c879bc3 choice) everywhere except NodeUnstage, which falls back to
/// findmnt mount-state sniffing first (the d7490de choice).
pub struct RoleResolveError {
    pub handle: String,
    pub reason: String,
}

impl RoleResolveError {
    pub fn default_block(&self) -> VolumeRef {
        VolumeRef::Block { storage_id: self.handle.clone() }
    }
}

/// The cached role resolver — replaces every site-local
/// `pv_access_modes`/findmnt/`is_shared_nfs_consumer` heuristic.
#[derive(Clone)]
pub struct RoleResolver {
    kube_client: kube::Client,
    cache: RoleCache,
}

impl RoleResolver {
    pub fn new(kube_client: kube::Client) -> Self {
        Self { kube_client, cache: RoleCache::default() }
    }

    /// Pure mapping from PV access modes to a role. MUST reproduce the
    /// shipped c879bc3/d7490de predicate exactly: shared ⇔ the modes
    /// contain ReadWriteMany or ReadOnlyMany (flint's only shared
    /// implementation is the NFS path).
    pub fn role_from_modes<S: AsRef<str>>(modes: &[S]) -> Role {
        let mut rwm = false;
        let mut rom = false;
        for m in modes {
            match m.as_ref() {
                "ReadWriteMany" => rwm = true,
                "ReadOnlyMany" => rom = true,
                _ => {}
            }
        }
        if rwm {
            Role::NfsShared { read_only: false }
        } else if rom {
            Role::NfsShared { read_only: true }
        } else {
            Role::Block
        }
    }

    /// Resolve a STORAGE ID (== user PV name). Cache → PV access modes.
    /// `Err(reason)` when the PV is unreadable — caller applies its
    /// per-RPC default; the miss is NOT cached.
    pub async fn resolve(&self, storage_id: &str) -> Result<Role, String> {
        self.resolve_present(storage_id)
            .await?
            .ok_or_else(|| format!("PersistentVolume {storage_id} not found"))
    }

    /// [`resolve`](Self::resolve), telling an absent PV (`Ok(None)`, a
    /// 404) from one the API could not read (`Err`: unreachable, 5xx,
    /// forbidden, timeout). A caller with a fallback for a deleted PV must
    /// not take it for an unreadable one.
    pub async fn resolve_present(&self, storage_id: &str) -> Result<Option<Role>, String> {
        if let Some(role) = self.cache.get(storage_id) {
            return Ok(Some(role));
        }
        use k8s_openapi::api::core::v1::PersistentVolume;
        let pvs: kube::Api<PersistentVolume> = kube::Api::all(self.kube_client.clone());
        let Some(pv) = pvs.get_opt(storage_id).await.map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let modes = pv
            .spec
            .as_ref()
            .and_then(|s| s.access_modes.clone())
            .unwrap_or_default();
        let role = Self::role_from_modes(&modes);
        self.cache.put(storage_id, role);
        Ok(Some(role))
    }

    /// Resolve a full volumeHandle to a [`VolumeRef`]. Backing handles
    /// self-identify by prefix and never touch the API.
    pub async fn volume_ref(&self, handle: &str) -> Result<VolumeRef, RoleResolveError> {
        if let Some(storage_id) = parse_backing_handle(handle) {
            return Ok(VolumeRef::NfsBacking { storage_id: storage_id.to_string() });
        }
        match self.resolve(handle).await {
            Ok(Role::Block) => Ok(VolumeRef::Block { storage_id: handle.to_string() }),
            Ok(Role::NfsShared { read_only }) => {
                Ok(VolumeRef::NfsShared { storage_id: handle.to_string(), read_only })
            }
            Err(reason) => Err(RoleResolveError { handle: handle.to_string(), reason }),
        }
    }

    /// Deletion-time hygiene (see [`RoleCache`]).
    pub fn invalidate(&self, storage_id: &str) {
        self.cache.remove(storage_id);
    }
}

// ---------------------------------------------------------------------------
// Role hint (Phase 2) — CreateVolume stamps the canonical role into
// volume_context; context-carrying RPCs seed the resolver cache from it so
// the later context-free RPCs (ControllerUnpublish, NodeUnstage) classify
// without an API read. Old volumes without the hint resolve identically
// through the resolver — the hint is an optimization, never a
// compatibility surface.
// ---------------------------------------------------------------------------

/// volume_context / PV volumeAttributes key carrying the canonical role.
pub const ROLE_CONTEXT_KEY: &str = "disk.chert.us/role";

const ROLE_BLOCK_VALUE: &str = "block";
const ROLE_NFS_SHARED_VALUE: &str = "nfs-shared";
const ROLE_NFS_SHARED_RO_VALUE: &str = "nfs-shared-ro";

/// Wire encoding of a role. Total — every role has exactly one encoding.
pub fn role_context_value(role: Role) -> &'static str {
    match role {
        Role::Block => ROLE_BLOCK_VALUE,
        Role::NfsShared { read_only: false } => ROLE_NFS_SHARED_VALUE,
        Role::NfsShared { read_only: true } => ROLE_NFS_SHARED_RO_VALUE,
    }
}

/// Inverse of [`role_context_value`]. Unknown values → `None` (treated
/// as "no hint": a future encoding must degrade to the resolver, never
/// to a guessed role).
pub fn parse_role_hint(value: &str) -> Option<Role> {
    match value {
        ROLE_BLOCK_VALUE => Some(Role::Block),
        ROLE_NFS_SHARED_VALUE => Some(Role::NfsShared { read_only: false }),
        ROLE_NFS_SHARED_RO_VALUE => Some(Role::NfsShared { read_only: true }),
        _ => None,
    }
}

/// The role hint carried in an RPC's volume_context, if any.
pub fn role_hint_from_context(
    ctx: &std::collections::HashMap<String, String>,
) -> Option<Role> {
    ctx.get(ROLE_CONTEXT_KEY).and_then(|v| parse_role_hint(v))
}

/// Canonical role from CSI volume_capabilities at CreateVolume time.
/// MUST agree with [`RoleResolver::role_from_modes`] under the k8s
/// translation (RWX ↔ MULTI_NODE_MULTI_WRITER, ROX ↔
/// MULTI_NODE_READER_ONLY) — the hint and the resolver are two encodings
/// of one fact, and the seed path depends on them never disagreeing.
/// Mirrors CreateVolume's shipped `is_rwx`/`is_rox` predicates exactly;
/// read-write wins over read-only, like `role_from_modes`.
pub fn role_from_csi_capabilities(caps: &[crate::csi::VolumeCapability]) -> Role {
    use crate::csi::volume_capability::access_mode::Mode;
    let mut rwx = false;
    let mut rox = false;
    for cap in caps {
        if let Some(am) = &cap.access_mode {
            if am.mode == Mode::MultiNodeMultiWriter as i32 {
                rwx = true;
            } else if am.mode == Mode::MultiNodeReaderOnly as i32 {
                rox = true;
            }
        }
    }
    if rwx {
        Role::NfsShared { read_only: false }
    } else if rox {
        Role::NfsShared { read_only: true }
    } else {
        Role::Block
    }
}

impl RoleResolver {
    /// Seed the cache from a context-carried role hint (ControllerPublish
    /// / NodeStage fast path). Only ever called with the canonical
    /// CreateVolume-stamped role, which by construction equals what
    /// `resolve` would compute from the PV — so seeding can never change
    /// a classification, only skip the API read that produces it.
    pub fn seed(&self, storage_id: &str, role: Role) {
        self.cache.put(storage_id, role);
    }
}

// ---------------------------------------------------------------------------
// Parsers — ownership classification (delegated to current owners; bodies
// move here in Phase 1 and the owners re-point).
// ---------------------------------------------------------------------------

/// Inverse of [`raid_name`]: the staging handle a raid bdev belongs to
/// (`raid_<handle>`), `None` for foreign bdevs. Mirrors the health
/// monitor's historical `strip_prefix` exactly (no emptiness check).
pub fn parse_raid_name(bdev_name: &str) -> Option<&str> {
    bdev_name.strip_prefix("raid_")
}

/// Classify a local lvol name to its owner (`None` = not flint-shaped,
/// never touched). Covers `vol_*` (+replica/hr suffixes), `epoch-*`,
/// `snap_*`, `temp_pvc_clone_*`, `eph_*`. Returns the id AS EMBEDDED —
/// resolve through [`storage_id_of_handle`] before PV lookups.
pub fn classify_lvol(name: &str) -> Option<Owner> {
    if let Some(rest) = name.strip_prefix("vol_") {
        if rest.is_empty() {
            return None;
        }
        return Some(Owner::Pv(strip_replica_suffix(rest).to_string()));
    }
    if let Some(rest) = name.strip_prefix("epoch-") {
        // epoch-<vol>-<seq>: vol itself contains '-', so split at the
        // LAST '-' and require a strictly numeric, non-empty tail.
        let (vol, seq) = rest.rsplit_once('-')?;
        if vol.is_empty() || seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some(Owner::Pv(vol.to_string()));
    }
    if let Some(rest) = name.strip_prefix("snap_") {
        // snap_<vol>_<suffix>, suffix strictly u64-parseable (the §11
        // clamp guarantees it; anything else is not ours).
        let (vol, suffix) = rest.rsplit_once('_')?;
        if vol.is_empty() || suffix.parse::<u64>().is_err() {
            return None;
        }
        return Some(Owner::Pv(vol.to_string()));
    }
    if let Some(rest) = name.strip_prefix("temp_pvc_clone_") {
        if rest.is_empty() {
            return None;
        }
        return Some(Owner::Pv(rest.to_string()));
    }
    if name.strip_prefix("eph_").is_some_and(|r| !r.is_empty()) {
        return Some(Owner::Ephemeral);
    }
    None
}

/// Does this lvol name belong to `volume_id`? Resolves BOTH sides through
/// [`storage_id_of_handle`], so an NFS backing handle and its user volume
/// agree, and returns false for ephemerals and non-flint names.
///
/// F51: teardown must find a leg by NAME — a catch-up rebuild gives the leg
/// a new uuid under the same name, and `epoch-<vol>-<n>` snapshots have no
/// recorded uuid anywhere. The queried volume is a typed [`StorageId`]
/// (normalized at construction); the PARSED side still resolves through
/// [`storage_id_of_handle`] because lvol names can embed either shape.
pub fn lvol_belongs_to(name: &str, volume_id: &StorageId) -> bool {
    match classify_lvol(name) {
        Some(Owner::Pv(id)) => storage_id_of_handle(&id) == volume_id.as_str(),
        _ => false,
    }
}

/// Classify a subsystem NQN to its owning volume id (unresolved). Covers
/// all three export shapes: `:volume:<id>` (consumer/loopback),
/// `:volume:<id>_<i>` and `:volume:<id>:replica:<i>` (replica exports),
/// plus the replica/hrpad embedded-owner ids.
pub fn classify_subsystem_nqn(nqn: &str) -> Option<String> {
    let rest = nqn.strip_prefix(VOLUME_NQN_PREFIX)?;
    if rest.is_empty() {
        return None;
    }
    let base = match rest.split_once(":replica:") {
        // `:volume:<id>:replica:<i>` — <id> may itself be a replica
        // volume id, so strip that suffix too.
        Some((id, _)) => strip_replica_suffix(id),
        None => {
            // `<vol>_replica_<i>` replica volume ids and `<vol>_hrpad<i>`
            // localization pad ids embed their owner — try those whole
            // suffixes before the bare `_<digits>` replica index
            // (`:volume:<id>_<i>`); plain PV-backed ids (`pvc-<uuid>`,
            // `nfs-server-…`, `csi-…`) contain none of them.
            let stripped = strip_replica_suffix(rest);
            let stripped = if stripped != rest { stripped } else { strip_hrpad_suffix(rest) };
            if stripped != rest {
                stripped
            } else {
                match rest.rsplit_once('_') {
                    Some((id, idx))
                        if !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        strip_replica_suffix(id)
                    }
                    _ => rest,
                }
            }
        }
    };
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

/// The NQN a volume's loopback export is SERVED under on its consumer
/// node: always the inner (storage id) domain, because stage mints the
/// loopback family from the storage id (F47). For an RWO handle the two
/// domains are the same; for an NFS backing handle `nfs-server-<id>` it is
/// `…:volume:<id>`, never `…:volume:nfs-server-<id>`. Boot rehydrate used
/// the handle's own domain and so saw every RWX backing export as missing.
pub fn loopback_export_nqn(volume_handle: &str) -> String {
    volume_nqn(storage_id_of_handle(volume_handle))
}

/// The loopback-subsystem NQNs NodeUnstage's lost-cleanup-data belt must
/// sweep for a staged handle, both id domains (F47, the loopback edition of
/// F44's `per_replica_controller_prefixes`): the loopback family is
/// uniformly INNER-minted at stage (`create_nvmeof_block_device` keys on
/// the storage id), while teardown is keyed on the STAGED handle — so a
/// single staged-domain derivation was a silent wrong-domain no-op on
/// every RWX server node (docs/f47-loopback-export-teardown-domain.md §3c).
/// For RWO the domains collapse and this returns one NQN. The parameter is
/// a typed [`StagedHandle`] — this helper is exactly the place where BOTH
/// domains of one handle matter, so it takes the outer one and crosses
/// itself.
pub fn loopback_teardown_nqns(staged_volume_id: &StagedHandle) -> Vec<String> {
    let staged = volume_nqn(staged_volume_id.as_str());
    let inner = volume_nqn(staged_volume_id.storage_id().as_str());
    if inner == staged {
        vec![staged]
    } else {
        vec![staged, inner]
    }
}

/// True when a subsystem NQN is a replica-family export: a leg
/// (`…:volume:<id>_<i>`, canonical inner or legacy wrapper id), an alias
/// (`…:volume:<id>:replica:<i>`), or a localization pad
/// (`…:volume:<id>_hrpad<i>`). These are consumed by a remote SPDK raid
/// and owned by the replica reconcile / catch-up / hot-rejoin passes —
/// NEVER by the kernel-facing loopback registry: the #1 loss-detector
/// re-creates registry entries with stable-ns loopback semantics (wrong
/// for legs), and a registry-resurrected leg export claims the lvol
/// against its own raid's assembly (F49,
/// docs/f49-local-leg-export-squatter.md).
pub fn is_replica_export_nqn(nqn: &str) -> bool {
    let Some(rest) = nqn.strip_prefix(VOLUME_NQN_PREFIX) else {
        return false;
    };
    if rest.contains(":replica:") {
        return true;
    }
    if strip_hrpad_suffix(rest) != rest {
        return true;
    }
    match rest.rsplit_once('_') {
        Some((id, idx)) => {
            !id.is_empty() && !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// `<vol>_replica_<i>` → `<vol>` (replica volume ids embed their owner).
/// Also the hot-rejoin head shape `<vol>_replica_<i>_hr` (Tier-2 7b-1's
/// esnap-clone head lvol): the live run 2026-07-02 caught the sweep
/// deleting a serving raid leg because the `_hr` tail failed the digits
/// check and the WHOLE name was then treated as an (absent) PV name —
/// the exact wrong-delete this parser exists to prevent.
fn strip_replica_suffix(id: &str) -> &str {
    if let Some((base, idx)) = id.rsplit_once("_replica_") {
        let idx = idx.strip_suffix("_hr").unwrap_or(idx);
        if !base.is_empty() && !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) {
            return base;
        }
    }
    id
}

/// `<vol>_hrpad<i>` → `<vol>` (Tier-2 7b-1's localization pad export id,
/// [`hrpad_export_id`] — the pad's subsystem is live for the whole
/// backfill and must never read as an absent-PV orphan).
fn strip_hrpad_suffix(id: &str) -> &str {
    if let Some((base, idx)) = id.rsplit_once("_hrpad") {
        if !base.is_empty() && !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) {
            return base;
        }
    }
    id
}

/// Owner volume id of a snapshot lvol name (`snap_…`/`epoch-…`), `None`
/// for foreign shapes. Canonical Option form of the legacy
/// `SnapshotInfo::volume_id_from_snapshot_name` ("unknown" sentinel).
pub fn snapshot_owner(snapshot_name: &str) -> Option<String> {
    match SnapshotInfo::volume_id_from_snapshot_name(snapshot_name) {
        s if s == "unknown" => None,
        s => Some(s),
    }
}

// ---------------------------------------------------------------------------
// Tests — the live-shape corpus (fixtures mirror live RPC/SPDK output; the
// lvol-counter lesson) + agreement with the legacy owners.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Real ids from the runj cluster (v1.5.0 validation window).
    const VOL: &str = "pvc-a6846916-3267-404e-bb22-72d820652299";
    const NODE: &str = "runj-aws-1";
    const PCI: &str = "0000:00:1f.0";

    /// Shorthand typed constructors — every use is an explicit domain
    /// assertion, same as production call sites.
    fn sid(s: &str) -> StorageId {
        StorageId::of_handle(s)
    }
    fn sh(s: &str) -> StagedHandle {
        StagedHandle::new(s)
    }

    #[test]
    fn every_lvol_name_fits_at_the_longest_storage_id() {
        let id = format!("pvc-{}", "a".repeat(MAX_STORAGE_ID_LEN - 4));
        assert_eq!(storage_id_refusal(&id), None);
        let last = (MAX_REPLICAS - 1) as usize;
        for name in [
            lvol_name(&id),
            replica_lvol_name(&sid(&id), last),
            hr_head_lvol_name(&sid(&id), last),
            epoch_snapshot_name(&id, 9_999_999_999),
            // single-replica snapshots take the 10-digit unix seconds
            user_snapshot_name(&id, 9_999_999_999),
            temp_clone_snapshot_name(&id),
        ] {
            assert!(name.len() <= SPDK_LVOL_NAME_USABLE, "{name} is {} bytes", name.len());
        }
        // The bound is the hr head's, not a round number: one byte more
        // and it no longer fits.
        let over = format!("{id}a");
        assert!(hr_head_lvol_name(&sid(&over), last).len() > SPDK_LVOL_NAME_USABLE);
        assert!(storage_id_refusal(&over).unwrap().contains("at most 46"));
    }

    #[test]
    fn a_storage_id_is_refused_when_its_derived_names_would_misparse() {
        assert_eq!(storage_id_refusal(VOL), None);
        assert_eq!(storage_id_refusal("Sanity-Vol.1-CCB0BC82"), None);
        assert_eq!(storage_id_refusal("").as_deref(), Some("name is required"));
        // `_replica_3` would read back as leg 3 of pvc-x — and the orphan
        // sweep condemns by that reading.
        let leg = "pvc-x_replica_3";
        assert!(storage_id_refusal(leg).unwrap().contains("'_'"));
        assert_eq!(classify_lvol(&lvol_name(leg)), Some(Owner::Pv("pvc-x".into())));
        for bad in ["a/b", "a b", "a:b", "pvc~m1", "vol\u{e9}"] {
            assert!(storage_id_refusal(bad).is_some(), "{bad:?} accepted");
        }
        assert!(storage_id_refusal(&backing_handle("pvc-x")).unwrap().contains("reserves"));
    }

    // -- the typed domains (F45 rec 2) ---------------------------------------

    #[test]
    fn storage_id_construction_is_the_one_normalization() {
        // Inner ids pass through; wrapper handles lose exactly one prefix.
        assert_eq!(sid(VOL).as_str(), VOL);
        assert_eq!(sid(&backing_handle(VOL)).as_str(), VOL);
        // Idempotent: constructing from an already-inner id changes nothing.
        assert_eq!(sid(sid(&backing_handle(VOL)).as_str()), sid(VOL));
    }

    #[test]
    fn staged_handles_are_verbatim_and_cross_once() {
        let user = StagedHandle::user(&sid(VOL));
        let backing = StagedHandle::backing_for(&sid(VOL));
        assert_eq!(user.as_str(), VOL);
        assert_eq!(backing.as_str(), backing_handle(VOL));
        assert!(!user.is_backing());
        assert!(backing.is_backing());
        // Both cross to the same inner identity.
        assert_eq!(user.storage_id(), backing.storage_id());
        // Verbatim: construction never strips the prefix.
        assert_eq!(sh(&backing_handle(VOL)).as_str(), backing_handle(VOL));
    }

    /// THE class the types kill (F44/F45-B1+B2/F46): a leg export minted
    /// from whichever handle the caller held. Both roads into a StorageId
    /// now yield the identical NQN — and passing a StagedHandle to
    /// [`replica_export_nqn`] no longer compiles at all.
    #[test]
    fn leg_exports_are_domain_stable_by_construction() {
        assert_eq!(
            replica_export_nqn(&sid(VOL), 1),
            replica_export_nqn(&sid(&backing_handle(VOL)), 1),
        );
    }

    /// The deliberate asymmetry survives the types: raids key on the
    /// staging handle VERBATIM (an RWX raid is `raid_nfs-server-…`), so the
    /// StagedHandle parameter must never normalize.
    #[test]
    fn raid_names_keep_the_wrapper_through_the_type() {
        assert_eq!(raid_name(&sh(VOL)), format!("raid_{}", VOL));
        assert_eq!(
            raid_name(&StagedHandle::backing_for(&sid(VOL))),
            format!("raid_nfs-server-{}", VOL),
        );
    }

    // -- handles ------------------------------------------------------------

    #[test]
    fn backing_handle_round_trip() {
        let backing = backing_handle(VOL);
        assert_eq!(backing, format!("nfs-server-{}", VOL));
        assert_eq!(parse_backing_handle(&backing), Some(VOL));
        assert_eq!(parse_backing_handle(VOL), None);
        assert_eq!(storage_id_of_handle(&backing), VOL);
        assert_eq!(storage_id_of_handle(VOL), VOL);
    }

    #[test]
    fn storage_id_agrees_with_record_pv_name() {
        for h in [VOL, "nfs-server-pvc-123", "pvc-123", "csi-ephemeral-x"] {
            assert_eq!(
                storage_id_of_handle(h),
                crate::replica_sync::record_pv_name(h),
                "divergence from record_pv_name for {h}"
            );
        }
    }

    /// Pinned: exactly ONE prefix is stripped. A hypothetical doubly
    /// prefixed handle is not a shape we mint; this documents (not
    /// endorses) current behavior.
    #[test]
    fn storage_id_strips_a_single_prefix() {
        assert_eq!(storage_id_of_handle("nfs-server-nfs-server-pvc-x"), "nfs-server-pvc-x");
    }

    /// F32 regression: the PV name for a BACKING handle is the synthetic
    /// PV's name, never the handle itself. The old code patched
    /// `persistentvolumes/<handle>` — a 404 for backing volumes — so the
    /// `chert.us/ublk-id` annotation silently never persisted and
    /// rehydration fell back to the hash id, re-minting the ublk device
    /// out from under the nfs pod's mount (drill 3.3b, testflnt2).
    #[test]
    fn f32_pv_name_of_backing_handle_is_the_synthetic_pv() {
        let backing = backing_handle(VOL);
        assert_eq!(pv_name_of_handle(&backing), format!("flint-nfs-pv-{}", VOL));
        assert_ne!(
            pv_name_of_handle(&backing),
            backing,
            "resolving a backing PV by its raw handle is the F32 404"
        );
        // User handles: PV name == volumeHandle, pass through untouched.
        assert_eq!(pv_name_of_handle(VOL), VOL);
    }

    /// The helper pair must agree with the literal names rwx_nfs mints
    /// (create_nfs_server_pod). If either side changes shape, staged
    /// backing volumes lose their annotations again.
    #[test]
    fn backing_pv_pvc_names_match_rwx_mint_shapes() {
        assert_eq!(backing_pv_name(VOL), format!("flint-nfs-pv-{}", VOL));
        assert_eq!(backing_pvc_name(VOL), format!("flint-nfs-pvc-{}", VOL));
        // Round trip: handle → PV name → storage id embedded intact.
        let pv = pv_name_of_handle(&backing_handle(VOL));
        assert_eq!(pv.strip_prefix("flint-nfs-pv-"), Some(VOL));
    }

    // -- lvol_owner: strict inverse of every lvol-name constructor ----------

    #[test]
    fn lvol_owner_round_trips_every_constructor() {
        assert_eq!(lvol_owner(&lvol_name(VOL)), Some((VOL, LvolKind::Primary)));
        assert_eq!(lvol_owner(&replica_lvol_name(&sid(VOL), 0)), Some((VOL, LvolKind::Replica)));
        assert_eq!(lvol_owner(&replica_lvol_name(&sid(VOL), 12)), Some((VOL, LvolKind::Replica)));
        assert_eq!(lvol_owner(&hr_head_lvol_name(&sid(VOL), 1)), Some((VOL, LvolKind::Replica)));
        assert_eq!(
            lvol_owner(&epoch_snapshot_name(VOL, 135)),
            Some((VOL, LvolKind::EpochSnapshot))
        );
        assert_eq!(
            lvol_owner(&user_snapshot_name(VOL, 68366263527245013)),
            Some((VOL, LvolKind::UserSnapshot))
        );
        assert_eq!(
            lvol_owner(&temp_clone_snapshot_name(VOL)),
            Some((VOL, LvolKind::CloneSource))
        );
    }

    /// The seq/suffix positions the constructors mint as numbers must be
    /// numeric to match — otherwise the name falls through to the less
    /// specific shape (or none), never to a wrong owner.
    #[test]
    fn lvol_owner_rejects_non_minted_shapes() {
        assert_eq!(lvol_owner("uring_nvme3n1"), None);
        assert_eq!(lvol_owner("raid_pvc-x"), None);
        assert_eq!(lvol_owner("epoch-"), None);
        assert_eq!(lvol_owner("epoch-pvc-x-notdigits"), None);
        assert_eq!(lvol_owner("snap_pvc-x_beta"), None);
        assert_eq!(lvol_owner("vol_"), None);
        // Non-numeric replica index is not a replica; it reads as a primary
        // lvol of that literal id, exactly as lvol_name would mint it.
        assert_eq!(
            lvol_owner("vol_pvc-x_replica_zz"),
            Some(("pvc-x_replica_zz", LvolKind::Primary))
        );
    }

    /// Volume ids are `pvc-<uuid>` — dashes inside the id must not confuse
    /// the epoch rsplit, and the parse agrees with the strict per-volume
    /// parsers used by reaping.
    #[test]
    fn lvol_owner_agrees_with_strict_parsers() {
        let epoch = epoch_snapshot_name(VOL, 130);
        assert_eq!(lvol_owner(&epoch), Some((VOL, LvolKind::EpochSnapshot)));
        assert_eq!(epoch_seq(VOL, &epoch), Some(130));

        let snap = user_snapshot_name(VOL, 42);
        assert_eq!(lvol_owner(&snap), Some((VOL, LvolKind::UserSnapshot)));
        assert_eq!(user_snapshot_ts(VOL, &snap), Some(42));
    }

    // -- VolumeRef ----------------------------------------------------------

    #[test]
    fn backing_handles_never_consult_the_resolver() {
        let r = VolumeRef::from_handle(&backing_handle(VOL), |_| {
            panic!("resolver must not run for backing handles")
        });
        assert_eq!(r, VolumeRef::NfsBacking { storage_id: VOL.into() });
        assert!(r.has_block_path(), "the server's attachment IS the block path");
        assert!(r.is_backing());
        assert_eq!(r.storage_id(), VOL);
    }

    #[test]
    fn bare_handle_role_resolution() {
        let block = VolumeRef::from_handle(VOL, |_| Role::Block);
        assert_eq!(block, VolumeRef::Block { storage_id: VOL.into() });
        assert!(block.has_block_path());

        let rwx = VolumeRef::from_handle(VOL, |_| Role::NfsShared { read_only: false });
        assert_eq!(rwx, VolumeRef::NfsShared { storage_id: VOL.into(), read_only: false });
        assert!(!rwx.has_block_path(), "RWX clients have no block path (c879bc3)");

        let rox = VolumeRef::from_handle(VOL, |_| Role::NfsShared { read_only: true });
        assert!(!rox.has_block_path());
        assert_eq!(rox.backing_handle(), backing_handle(VOL));
    }

    // -- naming: exact live shapes + agreement with legacy owners -----------

    #[test]
    fn mints_match_live_shapes() {
        assert_eq!(lvol_name(VOL), format!("vol_{VOL}"));
        assert_eq!(replica_volume_id(&sid(VOL), 0), format!("{VOL}_replica_0"));
        assert_eq!(replica_lvol_name(&sid(VOL), 2), format!("vol_{VOL}_replica_2"));
        assert_eq!(raid_name(&sh(VOL)), format!("raid_{VOL}"));
        assert_eq!(
            raid_name(&sh(&backing_handle(VOL))),
            format!("raid_nfs-server-{VOL}"),
            "RWX raid keys on the BACKING handle"
        );
        assert_eq!(epoch_snapshot_name(VOL, 12), format!("epoch-{VOL}-12"));
        assert_eq!(user_snapshot_name(VOL, 1719872000), format!("snap_{VOL}_1719872000"));
        assert_eq!(temp_clone_snapshot_name(VOL), format!("temp_pvc_clone_{VOL}"));
        assert_eq!(volume_nqn(VOL), format!("nqn.2024-11.com.flint:volume:{VOL}"));
        assert_eq!(replica_alias_nqn(&sid(VOL), 1), format!("nqn.2024-11.com.flint:volume:{VOL}:replica:1"));
        // Live LVS from runj: lvs_runj-aws-1_0000-00-1f-0
        assert_eq!(lvs_name(NODE, PCI), "lvs_runj-aws-1_0000-00-1f-0");
        assert_eq!(lvs_name_for_disk("runj-aws-1_0000-00-1f-0"), "lvs_runj-aws-1_0000-00-1f-0");
        assert_eq!(
            initiator_controller_name(&volume_nqn(VOL)),
            format!("nvme_nqn_2024-11_com_flint_volume_{VOL}"),
            "disk service filters local-storage scans on this prefix"
        );
    }

    #[test]
    fn mints_agree_with_legacy_owners() {
        assert_eq!(epoch_snapshot_name(VOL, 7), crate::replica_sync::epoch_name(VOL, 7));
        assert_eq!(hr_head_lvol_name(&sid(VOL), 1), crate::hot_rejoin::head_lvol_name(&sid(VOL), 1));
        assert_eq!(hr_head_lvol_name(&sid(VOL), 1), format!("vol_{VOL}_replica_1_hr"));
        assert_eq!(hrpad_export_id(&sid(VOL), 1), crate::hot_rejoin::pad_export_volume_id(&sid(VOL), 1));
        assert_eq!(hrpad_export_id(&sid(VOL), 1), format!("{VOL}_hrpad1"));
        assert_eq!(replica_export_nqn(&sid(VOL), 0), crate::hot_rejoin::replica_export_nqn(&sid(VOL), 0));
        assert_eq!(replica_export_nqn(&sid(VOL), 0), format!("nqn.2024-11.com.flint:volume:{VOL}_0"));
        // F46/F45-S3 unification: leg exports are inner-domain no matter
        // which handle mints them — the wrapper handle yields the SAME nqn.
        assert_eq!(
            replica_export_nqn(&sid(&backing_handle(VOL)), 1),
            replica_export_nqn(&sid(VOL), 1),
            "leg export mint normalizes the staged wrapper handle"
        );
        assert_eq!(
            legacy_replica_export_nqn(&sid(VOL), 1),
            format!("nqn.2024-11.com.flint:volume:nfs-server-{VOL}_1"),
            "legacy shape is the pre-F46 wrapper mint, from either handle"
        );
        assert_eq!(legacy_replica_export_nqn(&sid(&backing_handle(VOL)), 1), legacy_replica_export_nqn(&sid(VOL), 1));
        assert_eq!(hotrejoin_export_nqn(&sid(VOL)), crate::hot_rejoin::ef_export_nqn(&sid(VOL)));
        assert_eq!(hotrejoin_export_nqn(&sid(VOL)), format!("nqn.2024-11.com.flint:hotrejoin:{VOL}"));
        assert_eq!(node_host_nqn(NODE), crate::nvmeof_export::flint_host_nqn(NODE));
        assert_eq!(node_host_nqn(NODE), format!("nqn.2024-11.com.flint:node:{NODE}"));
        assert_eq!(
            initiator_controller_name(&hotrejoin_export_nqn(&sid(VOL))),
            crate::hot_rejoin::ef_controller_name(&sid(VOL)),
            "E_f controller naming is the general initiator rule"
        );
    }

    // -- parsers: classification corpus over every live shape ---------------

    #[test]
    fn lvol_classification_corpus() {
        let cases: &[(&str, Option<Owner>)] = &[
            (&lvol_name(VOL), Some(Owner::Pv(VOL.into()))),
            (&replica_lvol_name(&sid(VOL), 2), Some(Owner::Pv(VOL.into()))),
            (&hr_head_lvol_name(&sid(VOL), 1), Some(Owner::Pv(VOL.into()))),
            // Backing-handle-derived lvol id stays UNRESOLVED (orphan_sweep
            // resolves via record_pv_name at lookup time, not parse time).
            ("vol_nfs-server-pvc-rwx", Some(Owner::Pv("nfs-server-pvc-rwx".into()))),
            (&epoch_snapshot_name(VOL, 12), Some(Owner::Pv(VOL.into()))),
            (&user_snapshot_name(VOL, 1719872000), Some(Owner::Pv(VOL.into()))),
            (&temp_clone_snapshot_name("pvc-new"), Some(Owner::Pv("pvc-new".into()))),
            ("eph_abc123", Some(Owner::Ephemeral)),
            ("Nvme0n1", None),
            ("vol_", None),
            ("epoch-pvc-x-notdigits", None),
        ];
        for (name, want) in cases {
            assert_eq!(&classify_lvol(name), want, "classify_lvol({name})");
        }
    }

    /// AUDIT FINDING L4 (phase-0 audit doc): the controller_operator
    /// replacement lvol `vol_<vol>_<timestamp>` classifies to a
    /// nonexistent-PV owner. Pinned here as CURRENT behavior — the
    /// orphan-sweep interaction is a Phase-1 fix-as-found item, and this
    /// test is the tripwire that must be UPDATED when it lands.
    #[test]
    fn replacement_lvol_shape_is_misclassified_today() {
        assert_eq!(
            classify_lvol(&format!("vol_{}_1719872000", VOL)),
            Some(Owner::Pv(format!("{}_1719872000", VOL)))
        );
    }

    #[test]
    fn nqn_classification_corpus() {
        let cases: &[(String, Option<&str>)] = &[
            (volume_nqn(VOL), Some(VOL)),
            (replica_export_nqn(&sid(VOL), 0), Some(VOL)),
            (replica_alias_nqn(&sid(VOL), 1), Some(VOL)),
            // Replica-volume-id and pad export ids embed their owner.
            (volume_nqn(&replica_volume_id(&sid(VOL), 1)), Some(VOL)),
            (volume_nqn(&hrpad_export_id(&sid(VOL), 1)), Some(VOL)),
            // Backing-handle export id stays unresolved (raw), like lvols.
            (volume_nqn("nfs-server-pvc-a"), Some("nfs-server-pvc-a")),
            // Outside the :volume: namespace ⇒ never touched.
            (hotrejoin_export_nqn(&sid(VOL)), None),
            (node_host_nqn(NODE), None),
            ("nqn.2025-05.io.spdk:lvol-something".into(), None),
        ];
        for (nqn, want) in cases {
            assert_eq!(
                classify_subsystem_nqn(nqn).as_deref(),
                *want,
                "classify_subsystem_nqn({nqn})"
            );
        }
    }

    #[test]
    fn strict_ours_parsers() {
        assert_eq!(epoch_seq(VOL, &epoch_snapshot_name(VOL, 42)), Some(42));
        assert_eq!(epoch_seq("pvc-other", &epoch_snapshot_name(VOL, 42)), None);
        assert_eq!(epoch_seq(VOL, "epoch-pvc-x-"), None);
        assert_eq!(user_snapshot_ts(VOL, &user_snapshot_name(VOL, 99)), Some(99));
        assert_eq!(user_snapshot_ts("pvc-other", &user_snapshot_name(VOL, 99)), None);
    }

    // -- role resolution ------------------------------------------------

    /// L1 contract cell: expansion is a Block-only path today. Shared
    /// user handles and backing handles refuse loudly instead of
    /// half-applying (lvols grown, fs untouched, resizer looping on the
    /// L3 dead end).
    #[test]
    fn expand_refusal_matches_the_matrix() {
        assert!(expand_refusal(&VolumeRef::Block { storage_id: VOL.into() }).is_none());
        // v1.21.0: writable RWX passes — ControllerExpandVolume orchestrates
        // the backing chain (it is NOT the client-side block path).
        assert!(expand_refusal(&VolumeRef::NfsShared { storage_id: VOL.into(), read_only: false })
            .is_none());
        assert!(expand_refusal(&VolumeRef::NfsShared { storage_id: VOL.into(), read_only: true })
            .is_some());
        assert!(expand_refusal(&VolumeRef::NfsBacking { storage_id: VOL.into() }).is_some());
    }

    /// The pure mapping must reproduce the shipped c879bc3/d7490de
    /// predicate cell-for-cell: shared ⇔ RWM || ROM present.
    #[test]
    fn role_from_modes_reproduces_the_shipped_predicate() {
        use RoleResolver as R;
        let cases: &[(&[&str], Role)] = &[
            (&["ReadWriteOnce"], Role::Block),
            (&[], Role::Block),
            (&["ReadWriteMany"], Role::NfsShared { read_only: false }),
            (&["ReadOnlyMany"], Role::NfsShared { read_only: true }),
            // RWM wins over ROM (read-write capability dominates).
            (&["ReadOnlyMany", "ReadWriteMany"], Role::NfsShared { read_only: false }),
            (&["ReadWriteOnce", "ReadWriteMany"], Role::NfsShared { read_only: false }),
            (&["ReadWriteOnce", "ReadOnlyMany"], Role::NfsShared { read_only: true }),
            (&["ReadWriteOncePod"], Role::Block),
        ];
        for (modes, want) in cases {
            assert_eq!(&R::role_from_modes(modes), want, "modes {:?}", modes);
            // Agreement with the literal predicate the sites shipped with.
            let legacy_shared = modes.iter().any(|m| *m == "ReadWriteMany" || *m == "ReadOnlyMany");
            assert_eq!(
                matches!(R::role_from_modes(modes), Role::NfsShared { .. }),
                legacy_shared,
                "divergence from the c879bc3 predicate for {:?}",
                modes
            );
        }
    }

    #[test]
    fn role_cache_semantics() {
        let cache = RoleCache::default();
        assert_eq!(cache.get(VOL), None);
        cache.put(VOL, Role::NfsShared { read_only: false });
        assert_eq!(cache.get(VOL), Some(Role::NfsShared { read_only: false }));
        cache.remove(VOL);
        assert_eq!(cache.get(VOL), None, "invalidation is deletion-only and total");
    }

    #[test]
    fn resolve_error_default_is_block_fencing() {
        let err = RoleResolveError { handle: VOL.into(), reason: "pv unreadable".into() };
        let vref = err.default_block();
        assert_eq!(vref, VolumeRef::Block { storage_id: VOL.into() });
        assert!(vref.has_block_path(), "unreadable PV ⇒ RWO fencing semantics (c879bc3)");
    }

    // -- role hint (Phase 2) ---------------------------------------------

    #[test]
    fn role_hint_round_trips_every_role() {
        for role in [
            Role::Block,
            Role::NfsShared { read_only: false },
            Role::NfsShared { read_only: true },
        ] {
            assert_eq!(parse_role_hint(role_context_value(role)), Some(role));
        }
        assert_eq!(parse_role_hint("nfs"), None, "unknown encodings degrade to no-hint");
        assert_eq!(parse_role_hint(""), None);
    }

    #[test]
    fn role_hint_from_context_reads_the_canonical_key() {
        let mut ctx = std::collections::HashMap::new();
        assert_eq!(role_hint_from_context(&ctx), None);
        ctx.insert(ROLE_CONTEXT_KEY.to_string(), "nfs-shared".to_string());
        assert_eq!(role_hint_from_context(&ctx), Some(Role::NfsShared { read_only: false }));
        ctx.insert(ROLE_CONTEXT_KEY.to_string(), "garbage".to_string());
        assert_eq!(role_hint_from_context(&ctx), None);
    }

    /// The seed-path invariant: capability-derived role (what CreateVolume
    /// stamps) must equal the modes-derived role (what the resolver reads
    /// off the PV) under the k8s access-mode translation.
    #[test]
    fn capability_role_agrees_with_modes_role_under_k8s_translation() {
        use crate::csi::volume_capability::access_mode::Mode;
        use crate::csi::{volume_capability::AccessMode, VolumeCapability};

        fn cap(mode: Mode) -> VolumeCapability {
            VolumeCapability {
                access_mode: Some(AccessMode { mode: mode as i32 }),
                access_type: None,
            }
        }

        // (CSI capabilities at CreateVolume, PV access modes the resolver sees)
        let pairs: &[(&[VolumeCapability], &[&str])] = &[
            (&[cap(Mode::SingleNodeWriter)], &["ReadWriteOnce"]),
            (&[cap(Mode::MultiNodeMultiWriter)], &["ReadWriteMany"]),
            (&[cap(Mode::MultiNodeReaderOnly)], &["ReadOnlyMany"]),
            (
                &[cap(Mode::MultiNodeMultiWriter), cap(Mode::MultiNodeReaderOnly)],
                &["ReadWriteMany", "ReadOnlyMany"],
            ),
            (&[], &[]),
        ];
        for (caps, modes) in pairs {
            assert_eq!(
                role_from_csi_capabilities(caps),
                RoleResolver::role_from_modes(modes),
                "hint/resolver divergence for modes {:?}",
                modes
            );
        }
    }

    #[test]
    fn seed_matches_resolver_cache_semantics() {
        let cache = RoleCache::default();
        cache.put(VOL, Role::NfsShared { read_only: false });
        // seed() is cache.put by definition — the hint can only ever
        // pre-fill what resolve() would compute.
        assert_eq!(cache.get(VOL), Some(Role::NfsShared { read_only: false }));
    }

    #[test]
    fn raid_name_round_trip() {
        assert_eq!(parse_raid_name(&raid_name(&sh(VOL))), Some(VOL));
        assert_eq!(
            parse_raid_name(&raid_name(&sh(&backing_handle(VOL)))),
            Some(backing_handle(VOL).as_str()),
            "RWX raids parse back to the BACKING handle, resolution is the caller's job"
        );
        assert_eq!(parse_raid_name("Nvme0n1"), None);
    }

    /// Phase-4 lint: every identity-shaped name is minted by THIS module.
    /// A naming `format!` anywhere else in production code is a new
    /// aliasing surface — the exact anti-pattern the unification retired.
    /// Test modules are exempt (fixtures legitimately spell out shapes);
    /// deliberate exceptions carry an `identity-lint: allow` comment on
    /// the same line and are documented in the Phase-0 audit.
    #[test]
    fn no_naming_mints_outside_identity() {
        let patterns = [
            "format!(\"vol_",
            "format!(\"raid_",
            "format!(\"epoch-",
            "format!(\"snap_",
            "format!(\"lvs_",
            "format!(\"nfs-server-",
            "format!(\"nqn.2024-11",
            "format!(\"temp_pvc_clone_",
        ];
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        walk(&src_dir, &mut files);
        assert!(files.len() > 20, "source walk looks broken: {} files", files.len());

        let mut violations = Vec::new();
        for f in files {
            if f.file_name().is_some_and(|n| n == "identity.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            // Convention (verified per file at conversion time): unit-test
            // modules sit at the END of a file behind `#[cfg(test)]`.
            let prod = match text.find("#[cfg(test)]") {
                Some(i) => &text[..i],
                None => &text[..],
            };
            for (lineno, line) in prod.lines().enumerate() {
                if line.contains("identity-lint: allow") {
                    continue;
                }
                for pat in &patterns {
                    if line.contains(pat) {
                        violations.push(format!("{}:{}: {}", f.display(), lineno + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "naming mints outside identity.rs (mint via identity:: instead):\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn snapshot_owner_wraps_the_unknown_sentinel() {
        assert_eq!(snapshot_owner(&user_snapshot_name(VOL, 123)).as_deref(), Some(VOL));
        assert_eq!(snapshot_owner(&epoch_snapshot_name(VOL, 3)).as_deref(), Some(VOL));
        assert_eq!(snapshot_owner(&temp_clone_snapshot_name("pvc-x")), None);
        assert_eq!(snapshot_owner("garbage"), None);
        // Agreement with the legacy String form.
        for name in [user_snapshot_name(VOL, 1).as_str(), "garbage"] {
            let legacy = SnapshotInfo::volume_id_from_snapshot_name(name);
            match snapshot_owner(name) {
                Some(id) => assert_eq!(id, legacy),
                None => assert_eq!(legacy, "unknown"),
            }
        }
    }

    /// F49: the loss-detector registry must never adopt replica-family
    /// exports — this predicate is the seed's filter, so every shape a leg
    /// export can take must classify true and every loopback shape false.
    #[test]
    fn replica_export_nqn_classifier_covers_every_leg_shape() {
        // Leg exports, canonical (inner) and legacy (wrapper) domains.
        assert!(is_replica_export_nqn(&replica_export_nqn(&sid(VOL), 0)));
        assert!(is_replica_export_nqn(&replica_export_nqn(&sid(VOL), 12)));
        assert!(is_replica_export_nqn(&legacy_replica_export_nqn(&sid(VOL), 1)));
        assert!(is_replica_export_nqn(&replica_export_nqn(&sid(&backing_handle(VOL)), 1)));
        // Alias and pad shapes.
        assert!(is_replica_export_nqn(&replica_alias_nqn(&sid(VOL), 2)));
        assert!(is_replica_export_nqn(&volume_nqn(&hrpad_export_id(&sid(VOL), 3))));
        // Loopback/consumer exports — the registry's legitimate domain.
        assert!(!is_replica_export_nqn(&volume_nqn(VOL)));
        assert!(!is_replica_export_nqn(&volume_nqn(&backing_handle(VOL))));
        // Not flint volume NQNs at all.
        assert!(!is_replica_export_nqn(&hotrejoin_export_nqn(&sid(VOL))));
        assert!(!is_replica_export_nqn("nqn.2014-08.org.nvmexpress:uuid:whatever"));
    }

    /// F51: DeleteVolume's teardown sweep finds a volume's lvols by NAME,
    /// because the UUID recorded on the PV goes stale the moment catch-up
    /// rebuilds a leg. Every shape the volume owns must match, every shape
    /// it does not must not — this predicate authorises deletion.
    #[test]
    fn lvol_ownership_matches_by_name_across_rebuilds_and_domains() {
        // The two shapes F51 leaked: a replica leg (any index, whatever its
        // uuid became) and the epoch snapshots catch-up leaves behind.
        assert!(lvol_belongs_to(&replica_lvol_name(&sid(VOL), 0), &sid(VOL)));
        assert!(lvol_belongs_to(&replica_lvol_name(&sid(VOL), 12), &sid(VOL)));
        assert!(lvol_belongs_to(&epoch_snapshot_name(VOL, 1), &sid(VOL)));
        assert!(lvol_belongs_to(&epoch_snapshot_name(VOL, 4096), &sid(VOL)));
        // Plain volume lvol and the operation-scoped scratch head.
        assert!(lvol_belongs_to(&format!("vol_{VOL}"), &sid(VOL)));
        assert!(lvol_belongs_to(&crate::hot_rejoin::head_lvol_name(&sid(VOL), 1), &sid(VOL)));

        // Both id domains resolve to the same storage id, so an RWX volume
        // owns lvols named under its backing handle and vice versa.
        assert!(lvol_belongs_to(&replica_lvol_name(&sid(&backing_handle(VOL)), 0), &sid(VOL)));
        assert!(lvol_belongs_to(&replica_lvol_name(&sid(VOL), 0), &sid(&backing_handle(VOL))));

        // A DIFFERENT volume's lvols must never be swept — this is the
        // predicate that authorises a delete, so a false positive here is
        // data loss, not a leak.
        let other = "pvc-00000000-0000-0000-0000-000000000000";
        assert!(!lvol_belongs_to(&replica_lvol_name(&sid(other), 0), &sid(VOL)));
        assert!(!lvol_belongs_to(&epoch_snapshot_name(other, 1), &sid(VOL)));
        // Prefix collision: a volume whose id merely STARTS with ours.
        assert!(!lvol_belongs_to(&replica_lvol_name(&sid(&format!("{VOL}-extra")), 0), &sid(VOL)));

        // Ephemerals are lease-owned, not PV-owned, and foreign names are
        // invisible.
        assert!(!lvol_belongs_to("eph_csi-0123abcd", &sid(VOL)));
        assert!(!lvol_belongs_to("some_other_bdev", &sid(VOL)));
        assert!(!lvol_belongs_to("", &sid(VOL)));
    }

    /// F47: NodeUnstage's lost-cleanup-data belt must sweep the loopback
    /// NQN in BOTH id domains for a wrapper-staged (RWX) volume — the mint
    /// is inner-domain, so the staged-only derivation was a silent no-op —
    /// and exactly one for RWO where the domains collapse.
    #[test]
    fn loopback_teardown_sweeps_both_domains_for_wrapper_handles() {
        let rwo = loopback_teardown_nqns(&sh(VOL));
        assert_eq!(rwo, vec![volume_nqn(VOL)]);

        let staged = backing_handle(VOL); // "nfs-server-<pv>"
        let rwx = loopback_teardown_nqns(&sh(&staged));
        assert_eq!(rwx, vec![volume_nqn(&staged), volume_nqn(VOL)]);
    }

    /// The served loopback NQN is the inner one in both shapes, and it is
    /// one of the NQNs unstage sweeps. Boot rehydrate derived it from the
    /// RWX backing handle instead, so it never found the live export and
    /// tried to add the lvol to a second subsystem every minute (bench5
    /// drill 3.2, 2026-10-22: "already claimed: type exclusive_write").
    #[test]
    fn the_served_loopback_nqn_is_the_inner_one() {
        assert_eq!(loopback_export_nqn(VOL), volume_nqn(VOL));
        let staged = backing_handle(VOL); // "nfs-server-<pv>"
        assert_eq!(loopback_export_nqn(&staged), volume_nqn(VOL));
        assert_ne!(loopback_export_nqn(&staged), volume_nqn(&staged));
        assert!(loopback_teardown_nqns(&sh(&staged)).contains(&loopback_export_nqn(&staged)));
    }

    /// THE HOSTID IS PART OF THE HOST IDENTITY, and the kernel says so.
    ///
    /// nvme-fabrics keys a host on (hostnqn, hostid). Two flint connect
    /// paths shared the NQN and let nvme-cli invent the id per container,
    /// so a csi-node restart made every later attach on that node fail
    /// against any surviving controller. These assertions pin exactly the
    /// property the kernel enforces.
    #[test]
    fn a_host_nqn_maps_to_one_stable_hostid() {
        let nqn = node_host_nqn("runbo-aws-3");

        // Deterministic: this is the whole point — it must survive a
        // container restart, which is where the real id used to change.
        assert_eq!(host_id_for_nqn(&nqn), host_id_for_nqn(&nqn));

        // Distinct nodes must NOT collide, or two hosts would be one host
        // to the target's allow-list and fencing.
        assert_ne!(host_id_for_nqn(&nqn), host_id_for_nqn(&node_host_nqn("runbo-aws-2")));

        // Well-formed UUID: the kernel parses this field and rejects what
        // it cannot read. 8-4-4-4-12, version 4, RFC 4122 variant.
        let id = host_id_for_nqn(&nqn);
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12], "{id}");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "{id}");
        assert_eq!(parts[2].chars().next().unwrap(), '4', "version nibble: {id}");
        assert!(matches!(parts[3].chars().next().unwrap(), '8' | '9' | 'a' | 'b'), "variant: {id}");
    }

    /// A stand-in API server: every request gets `status` with a
    /// Kubernetes `Status` body (`reason`), until the test ends.
    async fn fake_apiserver(status: u16, reason: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut got = Vec::new();
                    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got.extend_from_slice(&buf[..n]),
                        }
                    }
                    let body = format!(
                        r#"{{"kind":"Status","apiVersion":"v1","metadata":{{}},"status":"Failure","message":"{reason}","reason":"{reason}","code":{status}}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn resolver_at(url: &str) -> RoleResolver {
        crate::install_crypto_provider();
        let config = kube::Config::new(url.parse().unwrap());
        RoleResolver::new(kube::Client::try_from(config).unwrap())
    }

    #[tokio::test]
    async fn an_absent_pv_is_none_and_an_unreadable_one_is_an_error() {
        // 404: the PV is gone (NodeUnstage's mount-state fallback).
        let r = resolver_at(&fake_apiserver(404, "NotFound").await);
        assert_eq!(r.resolve_present("pvc-gone").await, Ok(None));
        assert!(r.resolve("pvc-gone").await.is_err(), "resolve keeps its contract");
        // 500 and 403: the API could not say. Never None.
        let r = resolver_at(&fake_apiserver(500, "InternalError").await);
        assert!(r.resolve_present("pvc-x").await.is_err());
        let r = resolver_at(&fake_apiserver(403, "Forbidden").await);
        assert!(r.resolve_present("pvc-x").await.is_err());
        // Nothing listening.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert!(resolver_at(&dead).resolve_present("pvc-x").await.is_err());
        // A cached role never asks.
        let r = resolver_at(&dead);
        r.cache.put("pvc-c", Role::NfsShared { read_only: false });
        assert_eq!(r.resolve_present("pvc-c").await, Ok(Some(Role::NfsShared { read_only: false })));
    }
}

