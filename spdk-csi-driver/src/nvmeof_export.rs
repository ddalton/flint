//! Convergent NVMe-oF export helpers (phase 0 fix).
//!
//! Every export site used to issue `nvmf_create_subsystem` /
//! `nvmf_subsystem_add_ns` / `nvmf_subsystem_add_listener` blindly and only
//! tolerated duplicates by matching an "already exists" error string that
//! SPDK never emits (duplicates return `-32602 Invalid parameters`). Any
//! partially-created export therefore poisoned every subsequent attempt and
//! NodeStage retry loops could never converge
//! (docs/phase0-hazard-repro-2026-06-10.md, bugs 2-3).
//!
//! This module replaces that with check-then-act against the live subsystem
//! state: each step inspects what exists and only issues the mutating RPC
//! when needed. On a mutate failure the state is re-read once so a concurrent
//! creator counts as success.

use async_trait::async_trait;
use serde_json::{json, Value};

pub type RpcError = Box<dyn std::error::Error + Send + Sync>;

/// The host fence converged its allow-list but could not confirm that
/// every Flint host outside it is disconnected: a controller of one is
/// still live, or the probe could not tell. Typed apart from every other
/// export error so that a caller holding a stronger exclusion — the
/// pNFS reservation preempt, which shuts out every non-registrant at the
/// target per command — can go on past exactly this failure and no
/// other. `ensure_export` returns it before the namespace and listener
/// steps, so a caller that goes on must not assume those converged.
#[derive(Debug)]
pub struct FenceNotConfirmed(pub String);

impl std::fmt::Display for FenceNotConfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FenceNotConfirmed {}

/// Transport over which SPDK JSON-RPCs are issued; implemented for the local
/// unix-socket path (node agent) and the node-agent HTTP proxy (driver).
#[async_trait]
pub trait SpdkRpcTransport: Sync {
    async fn rpc(&self, payload: &Value) -> Result<Value, RpcError>;
}

/// Host NQN a Flint node uses for every NVMe-oF initiator connection
/// (SPDK `bdev_nvme_attach_controller hostnqn` and kernel `nvme connect -q`).
/// Predictable per-node identity is what makes host fencing possible — the
/// default initiator NQNs are random per boot/controller.
pub fn flint_host_nqn(node_name: &str) -> String {
    crate::identity::node_host_nqn(node_name)
}

/// Prefix identifying host NQNs managed by Flint. Fencing only ever removes
/// hosts under this prefix, so admin-added host entries are left alone.
pub const FLINT_HOST_NQN_PREFIX: &str = "nqn.2024-11.com.flint:node:";

/// Whether NVMe-oF host fencing is enabled (default on). Set
/// FLINT_NVMF_FENCING=disabled for mixed-version clusters during upgrade —
/// old drivers connect with random host NQNs that a fenced subsystem rejects.
pub fn fencing_enabled() -> bool {
    !std::env::var("FLINT_NVMF_FENCING")
        .map(|v| v.eq_ignore_ascii_case("disabled") || v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

/// F47 (§4b): true when every listener of a live subsystem is a loopback
/// address — such a subsystem has exactly ONE possible consumer, the node
/// it lives on, so that node's own unstage may delete it regardless of
/// cross-node VolumeAttachment ownership (the F9 guard's reasoning exists
/// for remote-consumable exports). A subsystem with NO listeners is
/// unreachable by anyone and counts as local-only too: deletion cannot
/// sever a consumer that cannot connect. Listener entries may carry the
/// address flat or nested under "address" (SPDK version differences —
/// same tolerance as the loss-detector's seed pass).
pub fn subsystem_is_local_only(subsystem: &serde_json::Value) -> bool {
    let Some(listeners) = subsystem.get("listen_addresses").and_then(|l| l.as_array()) else {
        return true;
    };
    listeners.iter().all(|l| {
        let addr = l.get("address").unwrap_or(l);
        matches!(
            addr.get("traddr").and_then(|t| t.as_str()),
            Some("127.0.0.1") | Some("::1")
        )
    })
}

/// Desired state of one replica/volume export.
pub struct ExportSpec<'a> {
    pub nqn: &'a str,
    pub bdev_name: &'a str,
    /// Alternate names the namespace may already be registered under
    /// (e.g. lvol alias vs uuid). Any match counts as "already exported".
    pub bdev_aliases: &'a [&'a str],
    pub trtype: &'a str,
    pub traddr: &'a str,
    pub trsvcid: u16,
    /// Host NQNs allowed to connect (fencing, doc §3). Semantics:
    /// - `None`: legacy wide-open export (`allow_any_host: true`).
    /// - `Some(list)`: default-closed; exactly these Flint hosts are
    ///   admitted. Flint-managed hosts not in the list are removed (the
    ///   fence flip on restage); non-Flint host entries are preserved.
    ///   `Some(&[])` means nobody may connect (unattached volume).
    pub allowed_hosts: Option<&'a [String]>,
    /// Deterministic namespace identity `(uuid, nguid)`, for exports a
    /// KERNEL initiator consumes (the loopback raid export): the kernel
    /// verifies namespace identity on reconnect, and a rebuilt raid bdev
    /// gets a fresh UUID — without pinning, an in-place repair (phase-6
    /// layer 2) presents a "different" namespace and the initiator
    /// refuses to reattach. `None` = SPDK default (bdev UUID), correct
    /// for replica exports whose backing lvol identity is stable.
    pub ns_identity: Option<(&'a str, &'a str)>,
    /// Reservation persist-through-power-loss file for the namespace.
    /// MANDATORY for pnfs-block exports (design doc §5), and not for the
    /// restart-durability reason alone — RIG-PROVEN: the ≥6.x kernel's
    /// `nvme_pr_register` sets CPTPL=PERSIST unconditionally, and SPDK
    /// answers INVALID_FIELD on a non-PTPL-capable namespace, so a
    /// blocklayout client cannot register its reservation key AT ALL
    /// against a namespace created without this — every I/O silently
    /// degrades to the (refused) MDS path. `None` = raid-leg/loopback
    /// exports, whose consumers never issue PR commands.
    pub ptpl_file: Option<&'a str>,
    /// Controller-ID band for this subsystem, `(min, max)`.
    ///
    /// THE KERNEL REQUIRES CNTLIDS TO BE UNIQUE WITHIN A SUBSYSTEM, and
    /// two independent spdk-tgt processes both start at 1. A replicated
    /// volume's targets export the SAME subsystem NQN, so the moment a
    /// client holds a controller from one of them, a controller from
    /// the other is refused:
    ///
    ///   nvme nvme1: Duplicate cntlid 1 with nvme0,
    ///               subsys nqn.…:block:repvol, rejecting
    ///
    /// which is measured, not predicted. That refusal is what forces a
    /// failover to disconnect before it can connect — and disconnecting
    /// takes the client's NAMESPACE with it, so a mounted filesystem is
    /// left holding a device that no longer exists. Disjoint bands are
    /// what let the survivor join as a second PATH instead.
    ///
    /// `None` = SPDK's default (1..0xFFEF), correct for every export
    /// only one target can ever serve.
    pub cntlid_band: Option<(u16, u16)>,
}

/// Width of one target's controller-ID band. Generous on purpose: a
/// band is exhausted only by that many *concurrent live controllers*
/// from one target for one volume, and SPDK reuses ids as controllers
/// go away.
const CNTLID_BAND: u32 = 4096;

/// The cntlid band `me` must use for a volume served by `members`.
///
/// Derived, never assigned: every target computes the same answer from
/// the composition record it already reads, so no target has to ask
/// another one — which matters, because MDS shards share nothing and
/// the whole point is to survive a peer being dead.
///
/// The member SET is what a volume was created with and does not change
/// when the seat moves, so a target's band is stable for the life of
/// the volume. Sorting makes the assignment order-independent.
///
/// `None` for a single-member volume (nothing to collide with) and for
/// a member index that would run past the spec's 0xFFEF ceiling — both
/// mean "SPDK's default range", which is what every export used before
/// this existed.
pub fn cntlid_band_for(members: &[String], me: &str) -> Option<(u16, u16)> {
    let mut sorted: Vec<&str> = members.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() < 2 {
        return None;
    }
    let idx = sorted.iter().position(|m| *m == me)? as u32;
    let min = 1 + idx * CNTLID_BAND;
    let max = min + CNTLID_BAND - 1;
    if max > 0xFFEF {
        return None;
    }
    Some((min as u16, max as u16))
}

/// Deterministic UUID for a volume's COMPOSITION BDEV (the raid1), which
/// is a different object from its namespace and needs its own stable id.
///
/// THE BUG THIS EXISTS FOR, measured on runbo (2026-08-15). SPDK writes
/// the reservation's persist-through-power-loss record with the BDEV's
/// uuid in it:
///
///   {"ptpl":true,…,"bdev_uuid":"7328d947-0cce-4472-b77b-f552202f39ef",…}
///
/// `bdev_raid_create` mints a RANDOM uuid when the caller does not supply
/// one, and flint supplied none — so every spdk-tgt restart rebuilt the
/// composition under a NEW bdev uuid while the ptpl file on disk still
/// named the old one. `nvmf_subsystem_add_ns` then refused the namespace
/// (`Code=-32602 Invalid parameters`) forever, which meant the export was
/// never completed, which meant no listener was ever added — the target
/// answered its RPC socket but nothing was on 4420, and every client got
/// connection-refused at the address the MDS was handing out. A promoted
/// survivor could not serve at all.
///
/// [`stable_ns_identity`] already promises the NAMESPACE is "stable
/// across raid rebuilds and spdk-tgt restarts"; that promise was defeated
/// one layer down, by the bdev the namespace is built on.
///
/// Domain-separated from the namespace identity on purpose: these are two
/// objects, and giving them one id would make a future collision look
/// like a coincidence rather than a bug. sha2 rather than DefaultHasher
/// because this value must be reproducible across Rust releases — a
/// SipHash whose output moves would strand every existing volume's
/// reservation on the next toolchain bump.
pub fn stable_raid_uuid(volume_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"flint:raid-bdev-uuid:v1:");
    h.update(volume_id.as_bytes());
    let d = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC4122 variant
    uuid::Uuid::from_bytes(b).to_string()
}

/// Deterministic (UUID, NGUID) for a volume's kernel-facing namespace,
/// stable across raid rebuilds and spdk-tgt restarts. UUID is RFC4122-
/// shaped; NGUID is the same 16 bytes as 32 hex chars.
pub fn stable_ns_identity(volume_id: &str) -> (String, String) {
    use std::hash::{Hash, Hasher};
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    ("flint-ns-id-a", volume_id).hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    ("flint-ns-id-b", volume_id).hash(&mut h2);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&h1.finish().to_be_bytes());
    bytes[8..].copy_from_slice(&h2.finish().to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC4122 variant
    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    (uuid, hex)
}

/// The same 16 identity bytes as raw bytes — the pnfs-block class uses
/// them THREE ways at once, deliberately: as the namespace NGUID on
/// `nvmf_subsystem_add_ns`, as the GETDEVICEINFO deviceid, and as the
/// EUI64-form designator inside the scsi device address. One identity
/// means the kernel's blocklayout device matching (v6.11: designator
/// bytes vs the namespace's NGUID) succeeds by construction, and a
/// deviceid resolves back to its volume by scanning volume geometry
/// (restart-proof: nothing has to be remembered).
pub fn scsi_device_id(volume_id: &str) -> [u8; 16] {
    let (_, hex) = stable_ns_identity(volume_id);
    let mut bytes = [0u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .expect("stable_ns_identity emits valid hex");
    }
    bytes
}

/// Fetch the subsystem record for `nqn`, or None if it does not exist.
/// SPDK returns `-19 No such device` for a missing nqn; that is not an error
/// here.
pub async fn get_subsystem(
    rpc: &dyn SpdkRpcTransport,
    nqn: &str,
) -> Result<Option<Value>, RpcError> {
    let payload = json!({
        "method": "nvmf_get_subsystems",
        "params": { "nqn": nqn }
    });
    match rpc.rpc(&payload).await {
        Ok(response) => {
            let sub = response
                .get("result")
                .and_then(|r| r.as_array())
                .and_then(|subs| subs.first())
                .cloned();
            Ok(sub)
        }
        // Missing subsystem surfaces as an RPC error (-19); treat any lookup
        // failure as "absent" — the subsequent create will surface real
        // transport problems.
        Err(_) => Ok(None),
    }
}

fn ns_matches(ns: &Value, spec: &ExportSpec<'_>) -> bool {
    ns_matches_names(ns, spec.bdev_name, spec.bdev_aliases)
}

fn ns_matches_names(ns: &Value, bdev_name: &str, aliases: &[&str]) -> bool {
    let name = ns.get("bdev_name").and_then(|b| b.as_str()).unwrap_or("");
    let uuid = ns.get("uuid").and_then(|u| u.as_str()).unwrap_or("");
    name == bdev_name || uuid == bdev_name || aliases.iter().any(|a| *a == name || *a == uuid)
}

fn subsystem_holds_ns(sub: &Value, bdev_name: &str, aliases: &[&str]) -> bool {
    sub.get("namespaces")
        .and_then(|n| n.as_array())
        .map(|nss| nss.iter().any(|ns| ns_matches_names(ns, bdev_name, aliases)))
        .unwrap_or(false)
}

fn subsystem_ns_empty(sub: &Value) -> bool {
    sub.get("namespaces").and_then(|n| n.as_array()).map(|n| n.is_empty()).unwrap_or(true)
}

/// F46/F45-S3 transition belt: which NQN should this node's export of a
/// replica leg SERVE under right now?
///
/// The canonical shape is the inner-domain [`identity::replica_export_nqn`].
/// But a node running pre-unification code may already export the leg under
/// the legacy wrapper shape with a live consumer attached through it —
/// re-minting canonically then fails claim-shaped (`nvmf_subsystem_add_ns
/// -32602`, the F46 wedge in mirror image), and migrating the namespace
/// would sever that consumer mid-I/O. So: serve whichever subsystem already
/// holds the leg's namespace, mint canonically when neither does, and retire
/// an EMPTY legacy shell when found (the F46 fingerprint: a wrapper
/// subsystem whose namespace was long since claimed by its inner sibling —
/// left standing, it convinces name-keyed probes the head is "exported to
/// somebody else" and wedges assembly forever).
pub async fn resolve_replica_export_nqn(
    rpc: &dyn SpdkRpcTransport,
    volume_id: &str,
    replica_index: usize,
    bdev_name: &str,
    bdev_aliases: &[&str],
) -> Result<String, RpcError> {
    // The belt is the one deliberate both-domains boundary: callers hold
    // whatever handle their path gave them, and resolution starts by
    // crossing into the inner domain exactly once.
    let sid = crate::identity::StorageId::of_handle(volume_id);
    let canonical = crate::identity::replica_export_nqn(&sid, replica_index);
    let legacy = crate::identity::legacy_replica_export_nqn(&sid, replica_index);

    if let Some(sub) = get_subsystem(rpc, &canonical).await? {
        if subsystem_holds_ns(&sub, bdev_name, bdev_aliases) {
            retire_empty_shell(rpc, &legacy).await;
            return Ok(canonical);
        }
    }
    if let Some(sub) = get_subsystem(rpc, &legacy).await? {
        if subsystem_holds_ns(&sub, bdev_name, bdev_aliases) {
            tracing::info!(
                nqn = %legacy,
                "adopting legacy wrapper-domain leg export — a live consumer may be \
                 attached through it; canonical takes over on the next fresh mint"
            );
            return Ok(legacy);
        }
        if subsystem_ns_empty(&sub) {
            retire_empty_shell(rpc, &legacy).await;
        }
        // A legacy subsystem holding a DIFFERENT namespace is not ours to
        // touch — fall through and let ensure_export converge canonically.
    }
    Ok(canonical)
}

/// Best-effort delete of an empty leg-export shell. Empty = no namespace =
/// nothing any initiator can do I/O through, so deletion cannot sever a
/// data path; a connected controller (if any) was already dead weight.
async fn retire_empty_shell(rpc: &dyn SpdkRpcTransport, nqn: &str) {
    let Ok(Some(sub)) = get_subsystem(rpc, nqn).await else { return };
    if !subsystem_ns_empty(&sub) {
        return;
    }
    // The guard's question for subsystem deletion is "does it still serve a
    // consumer" — answered by the empty-namespace read above: no namespace,
    // no data path. A concurrent pre-F46 driver re-minting this shape during
    // a mixed-version roll loses the race benignly (its ensure retries and
    // recreates).
    let delete = json!({ "method": "nvmf_delete_subsystem", "params": { "nqn": nqn } }); // guarded-destroy-lint: allow
    match rpc.rpc(&delete).await {
        Ok(_) => tracing::info!(nqn, "retired empty leg-export shell (F46 residue)"),
        Err(e) => tracing::debug!(nqn, error = %e, "empty-shell retire failed (continuing)"),
    }
}

/// Make sure the target has an nvmf transport of `trtype` before a listener
/// of that type is added: SPDK refuses a listener whose transport does not
/// exist. TCP needs nothing, because the image's startup config creates it
/// (`docker/Dockerfile.spdk`, `/etc/spdk/config.json`). Anything else
/// (RDMA, for `FLINT_LEG_TRANSPORT=rdma`) is created here, on demand: a
/// restarted spdk-tgt comes back with only what that config creates, and an
/// export is the moment one is first needed again. No state records that it
/// was made; the target is asked each time.
///
/// Creation failing is an ERROR, never a fall back to TCP. The usual cause
/// is a target that sees no RDMA device: no card, no RDMA driver on the
/// host, or no verbs provider in the image.
pub async fn ensure_transport(rpc: &dyn SpdkRpcTransport, trtype: &str) -> Result<(), RpcError> {
    if trtype.eq_ignore_ascii_case("tcp") {
        return Ok(());
    }
    let want = trtype.to_uppercase();
    if transport_present(rpc, &want).await? {
        return Ok(());
    }
    let create = json!({ "method": "nvmf_create_transport", "params": { "trtype": want } });
    if let Err(e) = rpc.rpc(&create).await {
        // Two exports can race to create it, and SPDK refuses the second.
        // Whatever the refusal says, a transport that now exists is converged.
        if !transport_present(rpc, &want).await? {
            return Err(format!(
                "nvmf transport {} could not be created: {} (does spdk-tgt see an RDMA device on this node?)",
                want, e
            )
            .into());
        }
    }
    Ok(())
}

async fn transport_present(rpc: &dyn SpdkRpcTransport, want: &str) -> Result<bool, RpcError> {
    let response = rpc
        .rpc(&json!({ "method": "nvmf_get_transports" }))
        .await
        .map_err(|e| format!("nvmf_get_transports: {}", e))?;
    Ok(response
        .get("result")
        .and_then(|r| r.as_array())
        .map(|ts| {
            ts.iter().any(|t| {
                t.get("trtype").and_then(|v| v.as_str()).is_some_and(|v| v.eq_ignore_ascii_case(want))
            })
        })
        .unwrap_or(false))
}

fn listener_matches(listener: &Value, spec: &ExportSpec<'_>) -> bool {
    let addr = listener.get("address").unwrap_or(listener);
    let get = |k: &str| addr.get(k).and_then(|v| v.as_str()).unwrap_or("");
    get("trtype").eq_ignore_ascii_case(spec.trtype)
        && get("traddr") == spec.traddr
        && get("trsvcid") == spec.trsvcid.to_string()
}

/// Bring the export described by `spec` into existence, converging from any
/// partial state. Safe to call repeatedly and concurrently with itself.
pub async fn ensure_export(
    rpc: &dyn SpdkRpcTransport,
    spec: &ExportSpec<'_>,
) -> Result<(), RpcError> {
    // ---- subsystem ----
    let mut subsystem = get_subsystem(rpc, spec.nqn).await?;
    if subsystem.is_none() {
        let mut create = json!({
            "method": "nvmf_create_subsystem",
            "params": {
                "nqn": spec.nqn,
                "allow_any_host": spec.allowed_hosts.is_none(),
                "serial_number": serial_for_nqn(spec.nqn),
                "model_number": "SPDK CSI Volume"
            }
        });
        // Only when asked. The band is set at CREATE and cannot be
        // changed afterwards, so an existing subsystem keeps whatever
        // range it was born with — which is why the composer's own
        // export has to be created with it rather than repaired into it.
        if let Some((min, max)) = spec.cntlid_band {
            create["params"]["min_cntlid"] = json!(min);
            create["params"]["max_cntlid"] = json!(max);
        }
        if let Err(e) = rpc.rpc(&create).await {
            // Lost a race with a concurrent creator? Re-read before failing.
            subsystem = get_subsystem(rpc, spec.nqn).await?;
            if subsystem.is_none() {
                return Err(format!("Failed to create subsystem {}: {}", spec.nqn, e).into());
            }
        } else {
            subsystem = get_subsystem(rpc, spec.nqn).await?;
        }
    }

    // ---- host fencing ----
    if let Some(allowed) = spec.allowed_hosts {
        converge_hosts(rpc, spec.nqn, subsystem.as_ref(), allowed).await?;
    }

    // ---- namespace ----
    let namespaces = subsystem
        .as_ref()
        .and_then(|s| s.get("namespaces"))
        .and_then(|n| n.as_array())
        .cloned()
        .unwrap_or_default();

    let ns_present = namespaces.iter().any(|ns| ns_matches(ns, spec));
    if !ns_present {
        // A namespace pointing at a *different* bdev means the lvol was
        // re-created while a stale export lingered; remove it so the add
        // below can take its place at a free nsid.
        for ns in &namespaces {
            if !ns_matches(ns, spec) {
                if let Some(nsid) = ns.get("nsid").and_then(|n| n.as_u64()) {
                    let remove = json!({
                        "method": "nvmf_subsystem_remove_ns",
                        "params": { "nqn": spec.nqn, "nsid": nsid }
                    });
                    // Best effort; the add below is what must succeed.
                    let _ = rpc.rpc(&remove).await;
                }
            }
        }
        // Contract R3, construction half (F43 doc #7): this is the ONE
        // add_ns path that executes over the local unix socket instead of
        // the node agent's guarded /api/spdk/rpc boundary — and it is
        // reached from exactly the post-restart rehydration flows the
        // stale-ublk hazard targets. Probe before admitting a second
        // writer: SPDK itself accepts an add_ns over a ublk-served bdev
        // silently (ublk never claims; nvmf's legacy claim checks only
        // claim_type != NONE). Guarded only when the namespace is actually
        // being ADDED — an already-matching namespace above is a no-op.
        if crate::guarded_destroy::construction_guard_enabled() {
            let probe = |req: Value| async move { rpc.rpc(&req).await };
            match crate::guarded_destroy::bdev_identity_and_bytes(&probe, spec.bdev_name).await {
                Ok(Some((forms, _))) => {
                    match crate::guarded_destroy::ublk_consumer_of(&probe, &forms).await {
                        Ok(Some(id)) => {
                            return Err(format!(
                                "guarded_construct: refusing nvmf_subsystem_add_ns over {} — \
                                 ublk disk {} is live on this bdev right now; a second writer \
                                 would corrupt silently (F43 doc §6.4). Stop the stale ublk \
                                 disk first",
                                spec.bdev_name, id
                            )
                            .into());
                        }
                        Ok(None) => {}
                        // No ublk support ⇒ no ublk consumer.
                        Err(e) if e.contains("Method not found") => {}
                        Err(e) => {
                            return Err(format!(
                                "guarded_construct: ublk probe inconclusive for {}: {} — \
                                 failing closed (F37: never admit a writer blind)",
                                spec.bdev_name, e
                            )
                            .into());
                        }
                    }
                }
                Ok(None) => {} // bdev absent — the add below fails naturally
                Err(e) => {
                    return Err(format!(
                        "guarded_construct: identity probe inconclusive for {}: {} — failing \
                         closed (F37: never admit a writer blind)",
                        spec.bdev_name, e
                    )
                    .into());
                }
            }
        }

        let mut ns_obj = json!({ "bdev_name": spec.bdev_name });
        if let Some((uuid, nguid)) = spec.ns_identity {
            ns_obj["uuid"] = json!(uuid);
            ns_obj["nguid"] = json!(nguid);
        }
        if let Some(ptpl) = spec.ptpl_file {
            ns_obj["ptpl_file"] = json!(ptpl);
        }
        let add = json!({
            "method": "nvmf_subsystem_add_ns",
            "params": {
                "nqn": spec.nqn,
                "namespace": ns_obj
            }
        });
        if let Err(e) = rpc.rpc(&add).await {
            // Re-verify: a concurrent ensure_export may have added it.
            let current = get_subsystem(rpc, spec.nqn).await?;
            let present = current
                .as_ref()
                .and_then(|s| s.get("namespaces"))
                .and_then(|n| n.as_array())
                .map(|nss| nss.iter().any(|ns| ns_matches(ns, spec)))
                .unwrap_or(false);
            if !present {
                return Err(format!(
                    "Failed to add namespace {} to {}: {}",
                    spec.bdev_name, spec.nqn, e
                )
                .into());
            }
        }
    }

    // ---- listener ----
    let listeners = subsystem
        .as_ref()
        .and_then(|s| s.get("listen_addresses"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();

    let listener_present = listeners.iter().any(|l| listener_matches(l, spec));
    if !listener_present {
        ensure_transport(rpc, spec.trtype).await?;
        let add = json!({
            "method": "nvmf_subsystem_add_listener",
            "params": {
                "nqn": spec.nqn,
                "listen_address": {
                    "trtype": spec.trtype.to_uppercase(),
                    "traddr": spec.traddr,
                    "trsvcid": spec.trsvcid.to_string(),
                    "adrfam": "ipv4"
                }
            }
        });
        if let Err(e) = rpc.rpc(&add).await {
            let current = get_subsystem(rpc, spec.nqn).await?;
            let present = current
                .as_ref()
                .and_then(|s| s.get("listen_addresses"))
                .and_then(|l| l.as_array())
                .map(|ls| ls.iter().any(|l| listener_matches(l, spec)))
                .unwrap_or(false);
            if !present {
                return Err(format!(
                    "Failed to add listener {}:{} to {}: {}",
                    spec.traddr, spec.trsvcid, spec.nqn, e
                )
                .into());
            }
        }
    }

    Ok(())
}

/// Converge the subsystem's admitted-host state onto `allowed` (fencing,
/// doc §3): default-closed, exactly the listed Flint hosts admitted. Only
/// hosts under FLINT_HOST_NQN_PREFIX are ever removed. Then polls until no
/// Flint host outside `allowed` has a controller left — SPDK's disconnect
/// on host removal is asynchronous, and the §3 fence is only real once the
/// old consumer's qpairs are torn down — and fails if that is not
/// confirmed in time.
async fn converge_hosts(
    rpc: &dyn SpdkRpcTransport,
    nqn: &str,
    subsystem: Option<&Value>,
    allowed: &[String],
) -> Result<(), RpcError> {
    // allow_any_host must be off for the host list to mean anything.
    let any_host = subsystem
        .and_then(|s| s.get("allow_any_host"))
        .and_then(|a| a.as_bool())
        .unwrap_or(true);
    if any_host {
        let disable = json!({
            "method": "nvmf_subsystem_allow_any_host",
            "params": { "nqn": nqn, "allow_any_host": false }
        });
        rpc.rpc(&disable)
            .await
            .map_err(|e| format!("Failed to disable allow_any_host on {}: {}", nqn, e))?;
    }

    let current_hosts: Vec<String> = subsystem
        .and_then(|s| s.get("hosts"))
        .and_then(|h| h.as_array())
        .map(|hosts| {
            hosts
                .iter()
                .filter_map(|h| h.get("nqn").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Add missing allowed hosts first (avoid a window with nobody admitted
    // during a same-consumer re-stage).
    for host in allowed {
        if !current_hosts.contains(host) {
            let add = json!({
                "method": "nvmf_subsystem_add_host",
                "params": { "nqn": nqn, "host": host }
            });
            if let Err(e) = rpc.rpc(&add).await {
                // Duplicate from a concurrent ensure counts as success.
                let now = get_subsystem(rpc, nqn).await?;
                let present = now
                    .as_ref()
                    .and_then(|s| s.get("hosts"))
                    .and_then(|h| h.as_array())
                    .map(|hs| hs.iter().any(|h| h.get("nqn").and_then(|n| n.as_str()) == Some(host)))
                    .unwrap_or(false);
                if !present {
                    return Err(format!("Failed to add host {} to {}: {}", host, nqn, e).into());
                }
            }
        }
    }

    // Fence out Flint hosts that are no longer allowed (the restage flip).
    let mut removed: Vec<&str> = Vec::new();
    for host in &current_hosts {
        if host.starts_with(FLINT_HOST_NQN_PREFIX) && !allowed.contains(host) {
            let remove = json!({
                "method": "nvmf_subsystem_remove_host",
                "params": { "nqn": nqn, "host": host }
            });
            match rpc.rpc(&remove).await {
                Ok(_) => removed.push(host),
                Err(e) => return Err(format!("Failed to remove host {} from {}: {}", host, nqn, e).into()),
            }
        }
    }

    // Post-fence verification: no controller of a Flint host outside
    // `allowed` may remain. That is the hosts just removed, and any Flint
    // host that connected while the subsystem admitted any host: it is in
    // no host list, so nothing above removes it, and turning
    // allow_any_host off disconnects nobody. Fail closed: only a probe
    // that succeeds and lists no such controller passes. A failed probe
    // or a reply without a controller list counts as still connected and
    // costs a retry; at the bound the caller's attach fails.
    let mut seen = String::new();
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let ctrlrs = json!({
            "method": "nvmf_subsystem_get_controllers",
            "params": { "nqn": nqn }
        });
        seen = match rpc.rpc(&ctrlrs).await {
            Ok(resp) => match resp.get("result").and_then(|r| r.as_array()) {
                Some(cs) => {
                    let fenced: Vec<&str> = cs
                        .iter()
                        .filter_map(|c| c.get("hostnqn").and_then(|h| h.as_str()))
                        .filter(|h| is_fenced_host(h, allowed))
                        .collect();
                    if fenced.is_empty() {
                        return Ok(());
                    }
                    format!("live controllers of {:?}", fenced)
                }
                None => "a controller probe reply with no controller list".to_string(),
            },
            Err(e) => format!("a failed controller probe ({})", e),
        };
    }
    Err(Box::new(FenceNotConfirmed(format!(
        "Fence on {} not confirmed after 10s (removed {:?}): {}",
        nqn, removed, seen
    ))))
}

/// A host the fence must keep out: a Flint host not in `allowed`.
/// Non-Flint hosts are outside the fence's scope.
fn is_fenced_host(host: &str, allowed: &[String]) -> bool {
    host.starts_with(FLINT_HOST_NQN_PREFIX) && !allowed.iter().any(|a| a == host)
}

/// Local unix-socket transport (node agent side).
#[async_trait]
impl SpdkRpcTransport for crate::minimal_disk_service::MinimalDiskService {
    async fn rpc(&self, payload: &Value) -> Result<Value, RpcError> {
        self.call_spdk_rpc(payload).await
    }
}

/// Node-agent HTTP proxy transport (driver/controller side).
pub struct NodeAgentTransport<'a> {
    pub driver: &'a crate::driver::SpdkCsiDriver,
    pub node_name: &'a str,
}

#[async_trait]
impl SpdkRpcTransport for NodeAgentTransport<'_> {
    async fn rpc(&self, payload: &Value) -> Result<Value, RpcError> {
        self.driver
            .call_node_agent(self.node_name, "/api/spdk/rpc", payload)
            .await
    }
}

/// Stable serial number derived from the NQN, so retries don't mint a new
/// serial each attempt (the previous code used the wall clock).
fn serial_for_nqn(nqn: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    nqn.hash(&mut hasher);
    format!("SPDK{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Scripted transport: records calls, returns canned responses per method.
    struct FakeRpc {
        calls: Mutex<Vec<Value>>,
        subsystem: Mutex<Option<Value>>,
        fail_methods: Vec<&'static str>,
        /// Rows served by `bdev_get_bdevs` (matched on name/uuid/aliases).
        bdevs: Vec<Value>,
        /// Disks served by `ublk_get_disks` — seeds the construction guard.
        ublk_disks: Vec<Value>,
        /// nvmf transports the target holds. TCP from the start, as the
        /// image's startup config makes it.
        transports: Mutex<Vec<String>>,
        /// Knob: `nvmf_create_transport` fails and creates nothing (a node
        /// whose spdk-tgt sees no RDMA device).
        no_rdma_device: bool,
        /// Knob: another export creates the transport just before ours, so
        /// ours is refused although the transport now exists.
        lose_create_race: bool,
    }

    impl FakeRpc {
        fn new(subsystem: Option<Value>) -> Self {
            Self {
                calls: Mutex::new(vec![]),
                subsystem: Mutex::new(subsystem),
                fail_methods: vec![],
                bdevs: vec![],
                ublk_disks: vec![],
                transports: Mutex::new(vec!["TCP".to_string()]),
                no_rdma_device: false,
                lose_create_race: false,
            }
        }

        fn method_index(&self, method: &str) -> Option<usize> {
            self.calls.lock().unwrap().iter().position(|c| c["method"] == method)
        }

        fn method_calls(&self, method: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c["method"] == method)
                .count()
        }
    }

    #[async_trait]
    impl SpdkRpcTransport for FakeRpc {
        async fn rpc(&self, payload: &Value) -> Result<Value, RpcError> {
            self.calls.lock().unwrap().push(payload.clone());
            let method = payload["method"].as_str().unwrap();
            if self.fail_methods.contains(&method) {
                return Err("SPDK RPC error: Code=-32602 Msg=Invalid parameters".into());
            }
            match method {
                "nvmf_get_subsystems" => {
                    let sub = self.subsystem.lock().unwrap();
                    match &*sub {
                        Some(s) => Ok(json!({ "result": [s] })),
                        None => Err("Code=-19 Msg=No such device".into()),
                    }
                }
                "nvmf_create_subsystem" => {
                    *self.subsystem.lock().unwrap() = Some(json!({
                        "nqn": payload["params"]["nqn"],
                        "namespaces": [],
                        "listen_addresses": []
                    }));
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_add_ns" => {
                    let mut sub = self.subsystem.lock().unwrap();
                    if let Some(s) = sub.as_mut() {
                        let nss = s["namespaces"].as_array_mut().unwrap();
                        if nss
                            .iter()
                            .any(|n| n["bdev_name"] == payload["params"]["namespace"]["bdev_name"])
                        {
                            return Err("Code=-32602 Msg=Invalid parameters".into());
                        }
                        nss.push(json!({
                            "nsid": nss.len() + 1,
                            "bdev_name": payload["params"]["namespace"]["bdev_name"]
                        }));
                    }
                    Ok(json!({ "result": 1 }))
                }
                "nvmf_get_transports" => {
                    let ts: Vec<Value> = self
                        .transports
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|t| json!({ "trtype": t }))
                        .collect();
                    Ok(json!({ "result": ts }))
                }
                "nvmf_create_transport" => {
                    let t = payload["params"]["trtype"].as_str().unwrap().to_string();
                    if self.no_rdma_device {
                        return Err("Code=-32603 Msg=Transport type 'RDMA' create failed".into());
                    }
                    let mut ts = self.transports.lock().unwrap();
                    let had = ts.contains(&t);
                    if !had {
                        ts.push(t.clone());
                    }
                    if had || self.lose_create_race {
                        return Err(format!("Code=-32603 Msg=Transport type '{}' already exists", t).into());
                    }
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_add_listener" => {
                    // Faithful to SPDK: no transport, no listener.
                    let tr = payload["params"]["listen_address"]["trtype"].as_str().unwrap_or("");
                    if !self.transports.lock().unwrap().iter().any(|t| t.eq_ignore_ascii_case(tr)) {
                        return Err(format!("Code=-32602 Msg=Unable to find transport {}", tr).into());
                    }
                    let mut sub = self.subsystem.lock().unwrap();
                    if let Some(s) = sub.as_mut() {
                        let ls = s["listen_addresses"].as_array_mut().unwrap();
                        let new = &payload["params"]["listen_address"];
                        if ls.iter().any(|l| {
                            l["traddr"] == new["traddr"] && l["trsvcid"] == new["trsvcid"]
                        }) {
                            return Err("Code=-32602 Msg=Invalid parameters".into());
                        }
                        ls.push(new.clone());
                    }
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_remove_ns" => Ok(json!({ "result": true })),
                "nvmf_subsystem_allow_any_host" => {
                    let mut sub = self.subsystem.lock().unwrap();
                    if let Some(s) = sub.as_mut() {
                        s["allow_any_host"] = payload["params"]["allow_any_host"].clone();
                    }
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_add_host" => {
                    let mut sub = self.subsystem.lock().unwrap();
                    if let Some(s) = sub.as_mut() {
                        let hosts = s["hosts"].as_array_mut().unwrap();
                        hosts.push(json!({ "nqn": payload["params"]["host"] }));
                    }
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_remove_host" => {
                    let mut sub = self.subsystem.lock().unwrap();
                    if let Some(s) = sub.as_mut() {
                        let hosts = s["hosts"].as_array_mut().unwrap();
                        hosts.retain(|h| h["nqn"] != payload["params"]["host"]);
                    }
                    Ok(json!({ "result": true }))
                }
                "nvmf_subsystem_get_controllers" => Ok(json!({ "result": [] })),
                "bdev_get_bdevs" => {
                    let name = payload["params"]["name"].as_str().unwrap_or("");
                    let hit: Vec<Value> = self
                        .bdevs
                        .iter()
                        .filter(|b| {
                            b["name"] == name
                                || b["uuid"] == name
                                || b["aliases"]
                                    .as_array()
                                    .map(|a| a.iter().any(|x| x == name))
                                    .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    Ok(json!({ "result": hit }))
                }
                "ublk_get_disks" => Ok(json!({ "result": self.ublk_disks })),
                _ => Ok(json!({ "result": null })),
            }
        }
    }

    fn spec<'a>() -> ExportSpec<'a> {
        ExportSpec {
            nqn: "nqn.2024-11.com.flint:volume:test_1",
            bdev_name: "11111111-2222-3333-4444-555555555555",
            bdev_aliases: &[],
            trtype: "TCP",
            traddr: "10.0.0.2",
            trsvcid: 4420,
            allowed_hosts: None,
            ns_identity: None,
            ptpl_file: None,
            cntlid_band: None,
        }
    }

    #[tokio::test]
    async fn creates_everything_from_scratch() {
        let rpc = FakeRpc::new(None);
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_create_subsystem"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 1);
    }

    fn rdma_spec<'a>() -> ExportSpec<'a> {
        ExportSpec { trtype: "rdma", traddr: "192.168.50.1", ..spec() }
    }

    /// A TCP export is exactly what it was before RDMA: the transport is
    /// the startup config's, and the target is not even asked about it.
    #[tokio::test]
    async fn a_tcp_export_never_touches_transports() {
        let rpc = FakeRpc::new(None);
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_get_transports"), 0);
        assert_eq!(rpc.method_calls("nvmf_create_transport"), 0);
    }

    #[tokio::test]
    async fn an_rdma_export_creates_its_transport_before_its_listener() {
        let rpc = FakeRpc::new(None);
        ensure_export(&rpc, &rdma_spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_create_transport"), 1);
        let created = rpc.method_index("nvmf_create_transport").unwrap();
        let listened = rpc.method_index("nvmf_subsystem_add_listener").unwrap();
        assert!(created < listened, "the listener went up before its transport");
        let calls = rpc.calls.lock().unwrap();
        let add = calls.iter().find(|c| c["method"] == "nvmf_subsystem_add_listener").unwrap();
        assert_eq!(add["params"]["listen_address"]["trtype"], "RDMA");
        assert_eq!(add["params"]["listen_address"]["traddr"], "192.168.50.1");
        let create = calls.iter().find(|c| c["method"] == "nvmf_create_transport").unwrap();
        assert_eq!(create["params"]["trtype"], "RDMA");
    }

    #[tokio::test]
    async fn an_existing_rdma_transport_is_not_created_again() {
        let rpc = FakeRpc::new(None);
        rpc.transports.lock().unwrap().push("RDMA".into());
        ensure_export(&rpc, &rdma_spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_create_transport"), 0);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 1);
    }

    /// Two exports racing on a fresh target: the loser's create is refused,
    /// but the transport exists, so its export converges anyway.
    #[tokio::test]
    async fn losing_the_create_race_still_converges() {
        let mut rpc = FakeRpc::new(None);
        rpc.lose_create_race = true;
        ensure_export(&rpc, &rdma_spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_create_transport"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 1);
    }

    /// No RDMA device: an error naming the cause, and NO listener of any
    /// kind (no quiet TCP export in its place).
    #[tokio::test]
    async fn no_rdma_device_is_an_error_and_adds_no_listener() {
        let mut rpc = FakeRpc::new(None);
        rpc.no_rdma_device = true;
        let e = ensure_export(&rpc, &rdma_spec()).await.unwrap_err().to_string();
        assert!(e.contains("could not be created") && e.contains("RDMA device"), "{}", e);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 0);
    }

    /// THE BANDS MUST BE DISJOINT, and both targets must reach the same
    /// assignment without talking to each other — a peer that can be
    /// asked is a peer that can be dead.
    ///
    /// The kernel refuses a second controller whose cntlid duplicates
    /// one already in the subsystem ("Duplicate cntlid 1 with nvme0 …,
    /// rejecting"), and two spdk-tgt processes both start at 1. That
    /// refusal is what forces a failover to disconnect before it
    /// connects, which costs any mount on the volume its device.
    #[test]
    fn cntlid_bands_are_disjoint_order_independent_and_absent_for_single_copy() {
        let members = vec!["rig-b".to_string(), "rig-a".to_string()];
        let a = cntlid_band_for(&members, "rig-a").expect("a member gets a band");
        let b = cntlid_band_for(&members, "rig-b").expect("a member gets a band");
        assert!(
            a.1 < b.0 || b.1 < a.0,
            "the bands overlap — a duplicate cntlid is exactly what this prevents: {a:?} {b:?}"
        );
        // Same record, either order, same answer: the two targets never
        // compare notes.
        let reversed = vec!["rig-a".to_string(), "rig-b".to_string()];
        assert_eq!(cntlid_band_for(&reversed, "rig-a"), Some(a));
        assert_eq!(cntlid_band_for(&reversed, "rig-b"), Some(b));
        // Inside the spec's range.
        assert!(a.0 >= 1 && b.1 <= 0xFFEF, "{a:?} {b:?}");
        // A single-copy volume has nothing to collide with, and a
        // non-member gets NOTHING rather than somebody else's band.
        assert_eq!(cntlid_band_for(&["solo".to_string()], "solo"), None);
        assert_eq!(cntlid_band_for(&members, "rig-c"), None);
    }

    #[test]
    fn stable_ns_identity_is_deterministic_and_well_formed() {
        let (u1, g1) = stable_ns_identity("pvc-abc");
        let (u2, g2) = stable_ns_identity("pvc-abc");
        assert_eq!((u1.clone(), g1.clone()), (u2, g2));
        assert_ne!(stable_ns_identity("pvc-other").0, u1);
        // RFC4122 shape: 8-4-4-4-12, version 4, variant bits.
        let parts: Vec<&str> = u1.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'));
        assert!("89ab".contains(&parts[3][0..1]));
        // NGUID = same 16 bytes, 32 hex chars, no dashes.
        assert_eq!(g1.len(), 32);
        assert_eq!(g1, u1.replace('-', ""));
    }

    #[tokio::test]
    async fn pinned_ns_identity_reaches_add_ns() {
        let rpc = FakeRpc::new(None);
        let (uuid, nguid) = stable_ns_identity("test_1");
        let s = ExportSpec { ns_identity: Some((&uuid, &nguid)), ..spec() };
        ensure_export(&rpc, &s).await.unwrap();
        let calls = rpc.calls.lock().unwrap();
        let add = calls
            .iter()
            .find(|c| c["method"] == "nvmf_subsystem_add_ns")
            .expect("add_ns issued");
        assert_eq!(add["params"]["namespace"]["uuid"], json!(uuid));
        assert_eq!(add["params"]["namespace"]["nguid"], json!(nguid));
        // Unpinned spec omits both (SPDK default = bdev identity).
        let rpc2 = FakeRpc::new(None);
        ensure_export(&rpc2, &spec()).await.unwrap();
        let calls2 = rpc2.calls.lock().unwrap();
        let add2 = calls2
            .iter()
            .find(|c| c["method"] == "nvmf_subsystem_add_ns")
            .unwrap();
        assert!(add2["params"]["namespace"].get("uuid").is_none());
    }

    #[tokio::test]
    async fn fully_present_is_a_noop() {
        let rpc = FakeRpc::new(Some(json!({
            "nqn": "nqn.2024-11.com.flint:volume:test_1",
            "namespaces": [{ "nsid": 1, "bdev_name": "11111111-2222-3333-4444-555555555555" }],
            "listen_addresses": [{ "trtype": "TCP", "traddr": "10.0.0.2", "trsvcid": "4420" }]
        })));
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_create_subsystem"), 0);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 0);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 0);
    }

    /// The exact state the live repro produced: subsystem + namespace exist
    /// (previous partial attempt), listener missing. The old code failed
    /// permanently on add_ns; convergent code must skip the ns and add only
    /// the listener.
    #[tokio::test]
    async fn converges_from_ns_present_listener_missing() {
        let rpc = FakeRpc::new(Some(json!({
            "nqn": "nqn.2024-11.com.flint:volume:test_1",
            "namespaces": [{ "nsid": 1, "bdev_name": "11111111-2222-3333-4444-555555555555" }],
            "listen_addresses": []
        })));
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 0);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 1);
    }

    /// Inverse partial state: listener present, namespace missing.
    #[tokio::test]
    async fn converges_from_listener_present_ns_missing() {
        let rpc = FakeRpc::new(Some(json!({
            "nqn": "nqn.2024-11.com.flint:volume:test_1",
            "namespaces": [],
            "listen_addresses": [{ "trtype": "TCP", "traddr": "10.0.0.2", "trsvcid": "4420" }]
        })));
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_listener"), 0);
    }

    /// Fence flip on restage: previous consumer's Flint host is removed,
    /// the new consumer admitted, allow_any_host turned off, and a non-Flint
    /// (admin-added) host entry preserved.
    #[tokio::test]
    async fn fences_out_previous_consumer() {
        let rpc = FakeRpc::new(Some(json!({
            "nqn": "nqn.2024-11.com.flint:volume:test_1",
            "allow_any_host": true,
            "hosts": [
                { "nqn": "nqn.2024-11.com.flint:node:old-node" },
                { "nqn": "nqn.2014-08.org.example:admin-host" }
            ],
            "namespaces": [{ "nsid": 1, "bdev_name": "11111111-2222-3333-4444-555555555555" }],
            "listen_addresses": [{ "trtype": "TCP", "traddr": "10.0.0.2", "trsvcid": "4420" }]
        })));
        let allowed = vec![flint_host_nqn("new-node")];
        let mut s = spec();
        s.allowed_hosts = Some(&allowed);
        ensure_export(&rpc, &s).await.unwrap();

        assert_eq!(rpc.method_calls("nvmf_subsystem_allow_any_host"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_host"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_remove_host"), 1);
        let sub = rpc.subsystem.lock().unwrap();
        let hosts: Vec<String> = sub.as_ref().unwrap()["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["nqn"].as_str().unwrap().to_string())
            .collect();
        assert!(hosts.contains(&flint_host_nqn("new-node")));
        assert!(hosts.contains(&"nqn.2014-08.org.example:admin-host".to_string()));
        assert!(!hosts.contains(&flint_host_nqn("old-node")));
    }

    /// Stale namespace from a re-created lvol gets replaced.
    #[tokio::test]
    async fn replaces_stale_namespace() {
        let rpc = FakeRpc::new(Some(json!({
            "nqn": "nqn.2024-11.com.flint:volume:test_1",
            "namespaces": [{ "nsid": 1, "bdev_name": "99999999-old-old-old-999999999999" }],
            "listen_addresses": [{ "trtype": "TCP", "traddr": "10.0.0.2", "trsvcid": "4420" }]
        })));
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_subsystem_remove_ns"), 1);
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 1);
    }

    /// F43 doc #7, the local-transport half: the rehydration flows call
    /// ensure_export over the unix socket, bypassing the node agent's
    /// guarded boundary — the pre-add probe here is their only defense
    /// against admitting a second writer over a ublk-served bdev.
    #[tokio::test]
    async fn refuses_add_ns_over_ublk_served_bdev() {
        let mut rpc = FakeRpc::new(None);
        rpc.bdevs = vec![json!({
            "name": "lvs/vol1", "uuid": "11111111-2222-3333-4444-555555555555",
            "aliases": ["lvs/vol1"], "num_blocks": 262144, "block_size": 4096
        })];
        // A stale ublk disk still serves the bdev — by ALIAS, not the uuid
        // the spec spells (the F36 name-agnostic lesson).
        rpc.ublk_disks = vec![json!({ "id": 5, "bdev_name": "lvs/vol1" })];
        let err = ensure_export(&rpc, &spec())
            .await
            .expect_err("must refuse a second writer");
        assert!(err.to_string().contains("guarded_construct"), "{err}");
        assert!(err.to_string().contains("ublk disk 5"), "{err}");
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 0, "add_ns must not fire");
    }

    #[tokio::test]
    async fn add_ns_proceeds_when_no_ublk_disk_serves_the_bdev() {
        let mut rpc = FakeRpc::new(None);
        rpc.bdevs = vec![json!({
            "name": "lvs/vol1", "uuid": "11111111-2222-3333-4444-555555555555",
            "aliases": ["lvs/vol1"], "num_blocks": 262144, "block_size": 4096
        })];
        rpc.ublk_disks = vec![json!({ "id": 5, "bdev_name": "some-other-bdev" })];
        ensure_export(&rpc, &spec()).await.unwrap();
        assert_eq!(rpc.method_calls("nvmf_subsystem_add_ns"), 1);
    }

    // ── F46 transition belt: resolve_replica_export_nqn ─────────────────

    /// Per-NQN fake (the FakeRpc above models a single subsystem; the belt
    /// reasons about the canonical/legacy PAIR).
    struct SubsByNqn {
        subs: Mutex<std::collections::HashMap<String, Value>>,
        deletes: Mutex<Vec<String>>,
    }

    impl SubsByNqn {
        fn new(entries: &[(&str, Value)]) -> Self {
            Self {
                subs: Mutex::new(
                    entries.iter().map(|(n, s)| (n.to_string(), s.clone())).collect(),
                ),
                deletes: Mutex::new(vec![]),
            }
        }
    }

    #[async_trait]
    impl SpdkRpcTransport for SubsByNqn {
        async fn rpc(&self, payload: &Value) -> Result<Value, RpcError> {
            match payload["method"].as_str().unwrap() {
                "nvmf_get_subsystems" => {
                    let nqn = payload["params"]["nqn"].as_str().unwrap();
                    match self.subs.lock().unwrap().get(nqn) {
                        Some(s) => Ok(json!({ "result": [s] })),
                        None => Err("Code=-19 Msg=No such device".into()),
                    }
                }
                "nvmf_delete_subsystem" => {
                    let nqn = payload["params"]["nqn"].as_str().unwrap().to_string();
                    self.subs.lock().unwrap().remove(&nqn);
                    self.deletes.lock().unwrap().push(nqn);
                    Ok(json!({ "result": true }))
                }
                m => panic!("belt should not issue {m}"),
            }
        }
    }

    const VOL: &str = "pvc-5574462a";
    const HEAD: &str = "faa78582-aaaa-bbbb-cccc-000000000001";

    fn ns_sub(nqn: &str, bdev: &str) -> (String, Value) {
        (nqn.to_string(), json!({ "nqn": nqn, "namespaces": [{ "nsid": 1, "bdev_name": bdev }] }))
    }
    fn empty_sub(nqn: &str) -> (String, Value) {
        (nqn.to_string(), json!({ "nqn": nqn, "namespaces": [] }))
    }

    /// The exact run-3 F46 state: inner subsystem holds the head, wrapper
    /// sibling is an empty shell. The belt must serve canonically AND
    /// retire the shell that was wedging name-keyed probes.
    #[tokio::test]
    async fn f46_state_resolves_canonical_and_retires_the_shell() {
        let canonical = crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1);
        let legacy = crate::identity::legacy_replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1);
        let inner = ns_sub(&canonical, HEAD);
        let shell = empty_sub(&legacy);
        let rpc = SubsByNqn::new(&[(&inner.0, inner.1.clone()), (&shell.0, shell.1.clone())]);

        // Staged (wrapper) handle in, canonical nqn out — domain normalized.
        let staged = crate::identity::backing_handle(VOL);
        let nqn = resolve_replica_export_nqn(&rpc, &staged, 1, HEAD, &[]).await.unwrap();
        assert_eq!(nqn, canonical);
        assert_eq!(*rpc.deletes.lock().unwrap(), vec![legacy], "the F46 shell must be retired");
    }

    /// Mid-upgrade: the leg is still served by a pre-unification wrapper
    /// export with a live consumer attached through it. Adopt — re-minting
    /// canonically would fail claim-shaped and migrating would sever I/O.
    #[tokio::test]
    async fn live_legacy_export_is_adopted_not_fought() {
        let legacy = crate::identity::legacy_replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1);
        let serving = ns_sub(&legacy, HEAD);
        let rpc = SubsByNqn::new(&[(&serving.0, serving.1.clone())]);

        let nqn = resolve_replica_export_nqn(&rpc, VOL, 1, HEAD, &[]).await.unwrap();
        assert_eq!(nqn, legacy, "must adopt the serving legacy export");
        assert!(rpc.deletes.lock().unwrap().is_empty(), "adoption must not delete anything");
    }

    /// Fresh node: nothing exists — mint canonically; a legacy subsystem
    /// holding a FOREIGN namespace is not ours to touch.
    #[tokio::test]
    async fn fresh_mint_is_canonical_and_foreign_legacy_ns_is_left_alone() {
        let rpc = SubsByNqn::new(&[]);
        let nqn = resolve_replica_export_nqn(&rpc, VOL, 1, HEAD, &[]).await.unwrap();
        assert_eq!(nqn, crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1));

        let legacy = crate::identity::legacy_replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1);
        let foreign = ns_sub(&legacy, "some-other-bdev");
        let rpc = SubsByNqn::new(&[(&foreign.0, foreign.1.clone())]);
        let nqn = resolve_replica_export_nqn(&rpc, VOL, 1, HEAD, &[]).await.unwrap();
        assert_eq!(nqn, crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle(VOL), 1));
        assert!(rpc.deletes.lock().unwrap().is_empty(), "foreign ns must survive");
    }

    // ── F47: local-only subsystem detection (F9 guard exception) ────────

    /// A subsystem whose every listener is loopback is deletable by its own
    /// node's unstage regardless of VA ownership; any remote listener keeps
    /// the guard. Both SPDK listener encodings (flat and nested under
    /// "address") must be understood, and no listeners at all counts as
    /// local-only (nobody can be severed).
    #[test]
    fn local_only_subsystem_detection() {
        let flat = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "trtype": "TCP", "traddr": "127.0.0.1", "trsvcid": "4420" }]
        });
        assert!(subsystem_is_local_only(&flat));

        let nested = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "address": { "traddr": "127.0.0.1" }, "trtype": "TCP" }]
        });
        assert!(subsystem_is_local_only(&nested));

        let v6 = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "traddr": "::1" }]
        });
        assert!(subsystem_is_local_only(&v6));

        let remote = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "traddr": "172.31.15.167" }]
        });
        assert!(!subsystem_is_local_only(&remote));

        // Mixed: one remote listener makes it remote-consumable.
        let mixed = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "traddr": "127.0.0.1" }, { "traddr": "10.0.0.7" }]
        });
        assert!(!subsystem_is_local_only(&mixed));

        // No listeners (empty or missing key): unreachable, local-only.
        let empty = serde_json::json!({ "nqn": "nqn.x", "listen_addresses": [] });
        assert!(subsystem_is_local_only(&empty));
        let missing = serde_json::json!({ "nqn": "nqn.x" });
        assert!(subsystem_is_local_only(&missing));

        // A listener with no readable traddr is NOT provably loopback.
        let unreadable = serde_json::json!({
            "nqn": "nqn.x",
            "listen_addresses": [{ "trtype": "TCP" }]
        });
        assert!(!subsystem_is_local_only(&unreadable));
    }

    /// THE COMPOSITION BDEV'S UUID MUST SURVIVE A TGT RESTART.
    ///
    /// SPDK writes this uuid into the reservation's ptpl file and then
    /// validates it on the next `nvmf_subsystem_add_ns`. When it was left
    /// unset, `bdev_raid_create` minted a random one per restart, the
    /// on-disk record named a bdev that no longer existed, add_ns refused
    /// (-32602) forever, and the export never got a listener — a promoted
    /// survivor answered its RPC socket and nothing else.
    #[test]
    fn the_composition_bdev_uuid_is_deterministic_and_its_own() {
        let a = stable_raid_uuid("pvc-1");

        // The whole point: same volume, same uuid, restart after restart.
        assert_eq!(a, stable_raid_uuid("pvc-1"));
        assert_ne!(a, stable_raid_uuid("pvc-2"), "distinct volumes must not share one");

        // NOT the namespace identity. Two objects, two ids — sharing one
        // would make a future collision look like a coincidence.
        let (ns_uuid, ns_nguid) = stable_ns_identity("pvc-1");
        assert_ne!(a, ns_uuid, "the bdev id is not the namespace id");
        assert_ne!(a.replace('-', ""), ns_nguid);

        // Well-formed UUID: SPDK decodes this field and rejects what it
        // cannot parse (spdk_json_decode_uuid).
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12], "{a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "{a}");
        assert_eq!(parts[2].chars().next().unwrap(), '4', "version nibble: {a}");
        assert!(matches!(parts[3].chars().next().unwrap(), '8' | '9' | 'a' | 'b'), "variant: {a}");
    }

    /// Scripted `nvmf_subsystem_get_controllers` for the post-fence drain
    /// check: replies are served in order and the last one repeats. Every
    /// other method succeeds.
    struct DrainRpc {
        replies: Vec<Result<Value, &'static str>>,
        polls: Mutex<usize>,
    }

    impl DrainRpc {
        fn new(replies: Vec<Result<Value, &'static str>>) -> Self {
            Self { replies, polls: Mutex::new(0) }
        }

        fn polls(&self) -> usize {
            *self.polls.lock().unwrap()
        }
    }

    #[async_trait]
    impl SpdkRpcTransport for DrainRpc {
        async fn rpc(&self, payload: &Value) -> Result<Value, RpcError> {
            if payload["method"] != "nvmf_subsystem_get_controllers" {
                return Ok(json!({ "result": true }));
            }
            let mut n = self.polls.lock().unwrap();
            let reply = self.replies[(*n).min(self.replies.len() - 1)].clone();
            *n += 1;
            reply.map_err(|e| e.into())
        }
    }

    const DRAIN_NQN: &str = "nqn.2024-11.com.flint:volume:pvc-fence_1";

    /// The fence's own failure, typed: the pNFS preempt goes on past
    /// this kind and no other, so the kind is part of the contract.
    fn not_confirmed(r: &Result<(), RpcError>) -> bool {
        r.as_ref().is_err_and(|e| e.downcast_ref::<FenceNotConfirmed>().is_some())
    }

    fn fence_subsystem(allow_any_host: bool, hosts: &[String]) -> Value {
        json!({
            "nqn": DRAIN_NQN,
            "allow_any_host": allow_any_host,
            "hosts": hosts.iter().map(|h| json!({ "nqn": h })).collect::<Vec<_>>(),
        })
    }

    fn controllers_of(hosts: &[&str]) -> Result<Value, &'static str> {
        Ok(json!({
            "result": hosts
                .iter()
                .enumerate()
                .map(|(i, h)| json!({ "cntlid": i + 1, "hostnqn": h }))
                .collect::<Vec<_>>()
        }))
    }

    /// A probe that fails says nothing about the old consumer's
    /// controllers, so it must not confirm the fence: the old code read
    /// the error as "none connected" and let a zombie keep writing a leg
    /// the new raid configures (FlintCatchupT rev 9, OracleTrustLagANL).
    #[tokio::test(start_paused = true)]
    async fn a_failed_controller_probe_does_not_confirm_the_fence() {
        let (old, new) = (flint_host_nqn("node-x"), flint_host_nqn("node-y"));
        let rpc = DrainRpc::new(vec![Err("Code=-32603 Msg=Internal error")]);
        let t0 = tokio::time::Instant::now();
        let r = converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(false, &[old])), &[new]).await;
        assert!(not_confirmed(&r), "a failed probe confirmed the fence: {r:?}");
        assert_eq!(rpc.polls(), 20, "the bound is 20 probes");
        assert!(t0.elapsed() >= Duration::from_millis(9_500), "{:?}", t0.elapsed());
    }

    /// The same for a reply that carries no controller list.
    #[tokio::test(start_paused = true)]
    async fn a_reply_without_a_controller_list_does_not_confirm_the_fence() {
        let (old, new) = (flint_host_nqn("node-x"), flint_host_nqn("node-y"));
        let rpc = DrainRpc::new(vec![Ok(json!({ "jsonrpc": "2.0" }))]);
        let r = converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(false, &[old])), &[new]).await;
        assert!(not_confirmed(&r), "a reply without a controller list confirmed the fence: {r:?}");
    }

    /// A Flint host that connected while the subsystem admitted any host
    /// is in no host list, so nothing removes it, and turning
    /// allow_any_host off disconnects nobody (SPDK
    /// spdk_nvmf_subsystem_set_allow_any_host only flips the flag). Its
    /// live controller must fail the fence.
    #[tokio::test(start_paused = true)]
    async fn a_flint_host_admitted_by_allow_any_host_fails_the_fence() {
        let (old, new) = (flint_host_nqn("node-x"), flint_host_nqn("node-y"));
        let rpc = DrainRpc::new(vec![controllers_of(&[&old])]);
        let r = converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(true, &[])), &[new]).await;
        assert!(not_confirmed(&r), "a stray Flint controller survived the fence: {r:?}");
    }

    /// The ordinary flip: the removed host's controller is gone by the
    /// second probe.
    #[tokio::test(start_paused = true)]
    async fn a_removed_hosts_controller_that_drains_passes_the_fence() {
        let (old, new) = (flint_host_nqn("node-x"), flint_host_nqn("node-y"));
        let rpc = DrainRpc::new(vec![controllers_of(&[&old, &new]), controllers_of(&[&new])]);
        converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(false, &[old])), &[new])
            .await
            .expect("drained on the second probe");
        assert_eq!(rpc.polls(), 2);
    }

    /// Nothing to fence: one successful probe, no wait.
    #[tokio::test(start_paused = true)]
    async fn nothing_to_fence_passes_without_waiting() {
        let new = flint_host_nqn("node-y");
        let rpc = DrainRpc::new(vec![controllers_of(&[&new])]);
        let t0 = tokio::time::Instant::now();
        converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(false, &[new.clone()])), &[new])
            .await
            .expect("nothing to fence");
        assert!(rpc.polls() <= 1, "{} probes", rpc.polls());
        assert_eq!(t0.elapsed(), Duration::ZERO, "no wait when nothing is fenced");
    }

    /// Non-Flint hosts stay out of the fence's scope, as before.
    #[tokio::test(start_paused = true)]
    async fn a_non_flint_hosts_controller_does_not_fail_the_fence() {
        let new = flint_host_nqn("node-y");
        let foreign = "nqn.2014-08.org.nvmexpress:uuid:00000000-0000-0000-0000-000000000001";
        let rpc = DrainRpc::new(vec![controllers_of(&[foreign, &new])]);
        converge_hosts(&rpc, DRAIN_NQN, Some(&fence_subsystem(false, &[new.clone()])), &[new])
            .await
            .expect("a non-Flint host is out of scope");
    }
}
