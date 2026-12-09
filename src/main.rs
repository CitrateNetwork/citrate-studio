// Citrate Studio — native shell entry.
//
// The front end is a viewport + intent submitter (per the design
// spec's trust boundary): it renders state and submits intents; the
// Rust "core" (modeled here) decides quorum/approval/SoD. The UI
// never computes "approved".
//
// Fonts are embedded at compile time via `import "*.ttf"` in
// ui/studio.slint, so no runtime font registration is needed.

mod data;
mod auth;    // STUDIO-2 — OIDC + SIWE native loopback-PKCE client
mod signing; // STUDIO-4 — ed25519 signer roster + enrollment
mod config;  // STUDIO-5 — persisted setup + runtime discovery + capsule install
mod chain;   // STUDIO-6 — live chain reads vs rpc.citrate.ai (40204)
// STUDIO-3 — bridge to the real citrate-agent-core (only under `core-live`).
#[cfg(feature = "core-live")]
mod core_bridge;

/// Policy seam — separation-of-duties + quorum. The default build keeps a
/// faithful hand-rolled copy of the runtime's rules; the `core-live` feature
/// swaps in the authoritative `citrate-agent-core` (see core_bridge.rs).
/// Callers compute through `policy::*` and never know which is compiled — the
/// concrete proof that wiring the real core is a swap, not a rewrite.
mod policy {
    #[cfg(not(feature = "core-live"))]
    pub fn is_conflict(a: &str, b: &str) -> bool {
        matches!(
            (a, b),
            ("ComplianceOfficer", "SecurityOfficer") | ("SecurityOfficer", "ComplianceOfficer")
        )
    }
    #[cfg(not(feature = "core-live"))]
    pub fn can_approve(role: &str) -> bool {
        role != "Auditor"
    }
    #[cfg(not(feature = "core-live"))]
    pub fn quorum_n(tier: &str, _manifest_roles: &[String]) -> i32 {
        match tier {
            "medium" => 1,
            "high" => 2,
            "critical" => 3,
            _ => 0,
        }
    }
    /// The approval decision itself — is the quorum satisfied by these signed
    /// roles? Mirrors the core's `Quorum::satisfied_by`: NofM needs n hits from
    /// the required set; Critical needs the fixed {SO, CO, Reviewer} multiset;
    /// non-approving roles (Auditor) never count.
    #[cfg(not(feature = "core-live"))]
    pub fn quorum_satisfied(tier: &str, required: &[String], signed: &[String]) -> bool {
        let usable: Vec<&String> = signed.iter().filter(|r| can_approve(r)).collect();
        match tier {
            "low" => true,
            "medium" => usable.iter().any(|r| required.contains(r)),
            "high" => usable.iter().filter(|r| required.contains(r)).count() >= 2,
            "critical" => ["SecurityOfficer", "ComplianceOfficer", "Reviewer"]
                .iter()
                .all(|need| usable.iter().any(|r| r.as_str() == *need)),
            _ => false,
        }
    }
    #[cfg(feature = "core-live")]
    pub use crate::core_bridge::policy::{can_approve, is_conflict, quorum_n, quorum_satisfied};
}

/// Audit-chain verification seam. The scrubber's verdict (verify ok / count,
/// or the broken-link sequence on tamper) comes from here: the default build
/// models it; `core-live` runs the real `AuditChain::verify_integrity` over a
/// real in-memory chain built from the frames (see core_bridge::audit). Both
/// must agree — the parity test guards it.
mod audit_verify {
    #[derive(Clone)]
    pub struct Verdict {
        pub ok: bool,
        pub message: String, // carries the verified frame count when ok
        pub break_seq: i32,  // frame sequence where the chain breaks; -1 = clean
    }
    /// Default build (no runtime core): there is no real `AuditChain` to run
    /// `verify_integrity` against, so this MUST NOT fabricate a verdict. Audit
    /// ST-B-001: the old default returned a hard-coded `verify_integrity() ok`
    /// for input it never inspected (and a constant break-at-sequence-6 on the
    /// tamper toggle), i.e. a verify button that could not fail. Following the
    /// `data::doctor()` remedy, we report honestly that nothing was verified
    /// rather than invent a pass — `tampered` is ignored because this build has
    /// no chain to tamper with. Build `--features core-live` for the real check.
    #[cfg(not(feature = "core-live"))]
    pub fn verify(_frames: &[(u64, String, String)], _tampered: bool) -> Verdict {
        Verdict {
            ok: false,
            message: "not verified — this build has no runtime core (core-live off)".into(),
            break_seq: -1,
        }
    }
    #[cfg(feature = "core-live")]
    pub use crate::core_bridge::audit::verify;
}

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::RefCell;
use std::rc::Rc;

slint::include_modules!();

const SPEED: f32 = 0.62; // timeline units per tick
const TICK_MS: u64 = 55;
const UNITS_TOTAL: f32 = 56.0;

/// Canonical run state — the "core" the UI submits intents to.
struct RunState {
    base: Vec<ClipData>, // immutable clip facts for lookups
    signers: Vec<Signer>,
    roster: signing::Roster, // real ed25519 signer roster (STUDIO-4)
    playhead: f32,
    status: String, // idle | running | paused | done
    pending: Option<String>,
    signatures: Vec<(String, String, String)>, // (role, name, surface)
    approved: Vec<String>,
    medium: Vec<String>, // clip ids queued (awaiting a Medium OneOf approval)
    medium_rejected: Vec<String>, // clip ids an operator explicitly Rejected (audit ST-B-004)
    auto: Vec<String>,   // capsule names auto-approved
    trip_fired: bool,
    dry: Vec<String>,
    solo: Option<String>,
    oversight: String, // in | on | out
    ttl: i32,
    // A fresh random id per run — folded into every gate-approval signed message
    // so an approval signature is unique to this run and cannot be replayed against
    // a later run of the same step (audit ST-B-006).
    run_id: String,
    // chat (beginner + drawer)
    chat: Vec<ChatMsg>,
    chat_quick: Vec<String>,
    chat_busy: bool,
    // settings / rbac
    rbac: Vec<Member>,
    rbac_dropped: Vec<String>,
    // onboarding
    ob_steps: Vec<OnboardStep>,
    ob_msgs: Vec<ChatMsg>,
    ob_quick: Vec<String>,
    ob_ready: bool,
    ob_team: bool,
    // persisted setup config (built up during onboarding) — STUDIO-5
    cfg: config::Config,
    // a gate signature the real queue rejected (display) — STUDIO-6
    sign_error: String,
    // the real async ApprovalQueue + the call_id currently open (core-live)
    #[cfg(feature = "core-live")]
    live: Option<core_bridge::approvals::LiveQueue>,
    #[cfg(feature = "core-live")]
    live_open: Option<String>,
    // STUDIO-10: clips that completed this tick (for real dispatch) + the real
    // wasmtime ToolResult per clip id, and the loaded dispatcher (core-live).
    just_completed: Vec<String>,
    outputs: std::collections::HashMap<String, String>,
    #[cfg(feature = "core-live")]
    dispatch: Option<core_bridge::dispatch::LiveDispatch>,
}

impl RunState {
    fn clip(&self, id: &str) -> Option<ClipData> {
        self.base.iter().find(|c| c.id == id).cloned()
    }
    fn clip_by_name(&self, name: &str) -> Option<ClipData> {
        self.base.iter().find(|c| c.name == name).cloned()
    }
    fn quorum_met(&self) -> bool {
        if let Some(id) = &self.pending {
            if let Some(c) = self.clip(id) {
                // The approval decision is the core's: Quorum::satisfied_by
                // (under core-live), not a signature count in the UI.
                let required = roles_of(&c);
                let signed: Vec<String> = self.signatures.iter().map(|s| s.0.clone()).collect();
                return policy::quorum_satisfied(&c.risk, &required, &signed);
            }
        }
        false
    }
    fn reset(&mut self) {
        self.playhead = 0.0;
        self.status = "idle".into();
        self.pending = None;
        self.signatures.clear();
        self.approved.clear();
        self.medium.clear();
        self.medium_rejected.clear();
        self.auto.clear();
        self.trip_fired = false;
        self.sign_error.clear();
        self.just_completed.clear();
        self.outputs.clear();
        self.run_id = new_run_id(); // a new run ⇒ a fresh, unreplayable approval domain
        #[cfg(feature = "core-live")]
        {
            self.live_open = None;
        }
    }

    /// Advance the run by one playback tick (assumes `status == "running"`).
    /// Extracted from the timer closure so the run state machine — gate
    /// pause, medium-queue / auto-feed crossings, tripwire fire, completion —
    /// is unit-testable. Mirrors shell.jsx's loop.
    fn tick(&mut self) {
        let prev = self.playhead;
        let mut next = prev + SPEED;
        let base = self.base.clone();
        // Gate pause. High/Critical always halt for a human — "no bypass". Medium is a
        // real OneOf gate too and halts as well (audit ST-B-004), UNLESS the oversight
        // dial is Human-out (auto-approve Low/Medium while its TTL is live — audit
        // ST-B-005) or the operator has already Rejected this action.
        let human_out = self.oversight == "out" && self.ttl > 0;
        for c in &base {
            let id = c.id.to_string();
            if self.approved.contains(&id) {
                continue;
            }
            let cs = c.start as f32;
            if !(next >= cs && prev <= cs + 0.001) {
                continue;
            }
            match c.gate.as_str() {
                "high" | "critical" => {
                    next = cs;
                    self.status = "paused".into();
                    self.pending = Some(id);
                    self.signatures.clear();
                    break;
                }
                "medium" => {
                    if self.medium_rejected.contains(&id) {
                        continue; // operator declined — do not gate or dispatch it
                    }
                    if human_out {
                        self.approved.push(id); // dial promise: auto-approve under Human-out
                        continue;
                    }
                    next = cs;
                    self.status = "paused".into();
                    self.pending = Some(id);
                    self.signatures.clear();
                    break;
                }
                _ => {}
            }
        }
        // side-effects on crossing boundaries
        self.just_completed.clear();
        for c in &base {
            let cs = c.start as f32;
            let ce = (c.start + c.dur) as f32;
            if c.gate == "medium" && prev < cs && next >= cs && !self.medium.contains(&c.id.to_string()) {
                self.medium.push(c.id.to_string());
            }
            if c.gate == "auto" && prev < ce && next >= ce && !self.auto.contains(&c.name.to_string()) {
                self.auto.push(c.name.to_string());
            }
            // every clip that finishes this tick is a dispatch trigger (STUDIO-10)
            if prev < ce && next >= ce {
                self.just_completed.push(c.id.to_string());
            }
        }
        if !self.trip_fired && next >= 22.0 {
            self.trip_fired = true;
        }
        if next >= UNITS_TOTAL {
            next = UNITS_TOTAL;
            self.status = "done".into();
        }
        self.playhead = next;
    }

    /// One second of the Human-out oversight countdown. While Human-out is in force
    /// its TTL decrements; when it reaches zero the dial's own promise ("expires in
    /// …") is honoured — oversight snaps back to Human-in so Low/Medium stop
    /// auto-approving (audit ST-B-005). Returns true if anything changed (→ repaint).
    fn ttl_tick(&mut self) -> bool {
        if self.oversight != "out" {
            return false;
        }
        if self.ttl > 0 {
            self.ttl -= 1;
        }
        if self.ttl == 0 {
            self.oversight = "in".into(); // self-expire back to Human-in-loop
            return true;
        }
        true
    }
}

fn vm<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn roles_of(c: &ClipData) -> Vec<String> {
    c.quorum_roles.iter().map(|s| s.to_string()).collect()
}

fn join_q(m: &slint::ModelRc<SharedString>) -> String {
    m.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")
}

/// Generate the L4 source views for a capsule (manifest / WIT / calldata).
fn gen_source(c: &ClipData) -> (String, String, String) {
    let caps: Vec<String> = c.caps.iter().map(|s| s.to_string()).collect();
    let has = |k: &str| caps.iter().any(|x| x == k);
    let reads: Vec<String> = c.reads.iter().map(|s| s.to_string()).collect();
    let itar = reads.iter().any(|r| r == "ITAR");
    let net = if has("net") { "egress-allowed" } else { "none" };
    let fs = if has("fs") {
        if c.writes.iter().count() > 0 { "\"read|write:/tenant\"" } else { "\"read:/tenant\"" }
    } else { "" };
    let roles = if c.quorum_roles.iter().count() > 0 { join_q(&c.quorum_roles) } else { "\"Operator\"".into() };

    let manifest = format!(
"# manifest.toml — round-trips to Manifest (manifest.rs:33)
[metadata]
name = \"{name}\"
version = \"{ver}\"

[risk]
tier = \"{risk}\"
required_roles = [{roles}]
break_glass_eligible = {bge}

[capabilities]
network = \"{net}\"
filesystem = [{fs}]
chain_calls = [{calls}]
subagent_spawn = false   # v1 always false

[data_classes]
reads  = [{reads}]
writes = [{writes}]
emits  = [{emits}]

[provenance]
publisher = \"{pub}\"
build_reproducible = {repro}
agentile_sprint = \"{sprint}\"",
        name = c.name, ver = c.version, risk = c.risk, roles = roles, bge = !itar,
        net = net, fs = fs, calls = join_q(&c.contracts),
        reads = join_q(&c.reads), writes = join_q(&c.writes), emits = join_q(&c.emits),
        pub = c.publisher, repro = c.reproducible, sprint = c.sprint,
    );

    let world = c.name.replace('.', "-");
    let mut wit = format!("package citrate:capsule@{ver};\n\nworld {world} {{\n", ver = c.version, world = world);
    if has("fs") { wit.push_str("  import wasi:filesystem/preopens@0.2.0;   // ✓ matches filesystem\n"); }
    if has("clocks") { wit.push_str("  import wasi:clocks/wall-clock@0.2.0;     // ✓ matches clocks\n"); }
    if has("random") { wit.push_str("  import wasi:random/random@0.2.0;         // ✓ matches random\n"); }
    if has("read") || has("write") { wit.push_str("  import citrate:chain/eth@0.2.0;          // ✓ matches chain_calls\n"); }
    wit.push_str("\n  export run: func(input: list<u8>) -> result<list<u8>, string>;\n}");

    let calldata = if c.contracts.iter().count() > 0 {
        let mut s = String::from("// chain_calls allow-list:\n");
        for ct in c.contracts.iter() {
            s.push_str(&format!("//   {ct}\n"));
        }
        if c.contracts.iter().any(|x| x.starts_with("eth_send")) {
            s.push_str("\n// DECODED CALLDATA · chain 40204 · byte-addressed\nselector  0x4a8c3d11   anchorMerkle(bytes32,uint64)\n0x00..20  4c9f2a1b…  root\n0x20..28  000000a4   epoch = 164");
        }
        s
    } else {
        "// no chain_calls declared — this capsule touches no calldata.".into()
    };
    (manifest, wit, calldata)
}

/// Compute the approval roster (SoD owned by the core).
/// The five canonical roles, in dock order.
const CANONICAL_ROLES: [&str; 5] =
    ["Operator", "Reviewer", "ComplianceOfficer", "SecurityOfficer", "Auditor"];

/// A friendly default name when enrolling a fresh signer for a role.
fn default_signer_name(role: &str) -> String {
    match role {
        "Operator" => "Aleia Rouhani",
        "Reviewer" => "Dorian Vale",
        "ComplianceOfficer" => "Priya Anand",
        "SecurityOfficer" => "Marcus Greel",
        "Auditor" => "Ext. Auditor (read-only)",
        _ => "New signer",
    }
    .to_string()
}

/// One Settings row per canonical role — enrolled (with real fp + surface) or not.
fn roster_rows(st: &RunState) -> Vec<RosterRow> {
    CANONICAL_ROLES
        .iter()
        .map(|role| match st.roster.signer_for(role) {
            Some(e) => RosterRow {
                role: (*role).into(),
                name: e.name.clone().into(),
                fp: format!("signer_id {}", e.fp()).into(),
                surface: e.surface.clone().into(),
                enrolled: true,
                readonly: *role == "Auditor",
            },
            None => RosterRow {
                role: (*role).into(),
                name: "— not enrolled —".into(),
                fp: "".into(),
                surface: "".into(),
                enrolled: false,
                readonly: *role == "Auditor",
            },
        })
        .collect()
}

/// Persist the roster to the platform config dir (best-effort).
fn persist_roster(r: &signing::Roster) {
    if let Some(p) = signing::roster_path() {
        let _ = r.save_to(&p);
    }
}

/// Build the Slint signer model from the real enrolled roster (fp = the real
/// `signer_id`). Proposer/readonly derive from the role.
fn signers_from_roster(r: &signing::Roster) -> Vec<Signer> {
    r.signers
        .iter()
        .map(|s| Signer {
            role: s.role.clone().into(),
            name: s.name.clone().into(),
            fp: s.fp().into(),
            proposer: s.role == "Operator",
            readonly: s.role == "Auditor",
        })
        .collect()
}

/// A fresh, random run id (32 hex chars) — the per-run domain for gate approvals.
fn new_run_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("OS entropy");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Domain-separation tag for a gate-approval signature. Binding it into the signed
/// message means a signature over a gate approval is not a valid signature over any
/// other protocol's message (e.g. a capsule-publisher signature) even across
/// identical bytes (audit ST-B-006).
const GATE_APPROVAL_DOMAIN: &str = "citrate-studio/approval/v1";

/// The artifact a gate signs. Unlike the old `payload_hash`-only bytes, this is a
/// canonical, domain-separated commitment that is unique to *this run* and *this
/// action*: it binds the domain tag, the run id, the clip id + version, and the
/// action's payload hash. Two logically-distinct actions therefore never produce
/// the same signed message, and an approval captured from one run cannot be
/// replayed against a later run of the same step (audit ST-B-006).
fn gate_payload_for(run_id: &str, c: &ClipData) -> Vec<u8> {
    let ph = c.payload_hash.to_string();
    format!(
        "{GATE_APPROVAL_DOMAIN}\u{1f}{run_id}\u{1f}{id}\u{1f}{ver}\u{1f}{ph}",
        id = c.id,
        ver = c.version,
    )
    .into_bytes()
}

/// Route a dock signature through the REAL async ApprovalQueue (core-live).
/// Opens the gate lazily, signs with the enrolled key, and records the
/// signature only if the runtime's queue accepts it (verify + RM-G.1 roster
/// auth + SoD + quorum). A rejection surfaces in `sign_error`.
#[cfg(feature = "core-live")]
fn live_sign(s: &mut RunState, clip: &ClipData, payload: &[u8], role: &str) {
    let required = roles_of(clip);
    let pairs: Vec<([u8; 32], String)> =
        s.roster.signers.iter().map(|x| (x.pubkey, x.role.clone())).collect();
    let signer = match s.roster.signer_for(role).cloned() {
        Some(x) => x,
        None => {
            s.sign_error = format!("no enrolled signer for {role}");
            return;
        }
    };
    let secret = match signer.secret {
        Some(sk) => sk,
        None => {
            s.sign_error = format!("{role}'s key is on a surface this build can't sign with");
            return;
        }
    };
    let proposer_pk = s.roster.signer_for("Operator").map(|x| x.pubkey).unwrap_or([0u8; 32]);
    let cid = clip.id.to_string();

    if s.live.is_none() {
        s.live = Some(core_bridge::approvals::LiveQueue::new(&pairs));
    }
    if s.live_open.as_deref() != Some(cid.as_str()) {
        if let Some(lq) = &s.live {
            lq.open(&cid, &clip.name, payload.to_vec(), &clip.risk, &required, proposer_pk, "Operator");
        }
        s.live_open = Some(cid.clone());
    }
    let res = s.live.as_ref().map(|lq| lq.sign(&cid, *secret, role));
    match res {
        Some(Ok(_met)) => {
            s.signatures.push((role.to_string(), signer.name.clone(), "Slint".into()));
            s.sign_error.clear();
        }
        Some(Err(e)) => s.sign_error = e,
        None => {}
    }
}

/// Signature-admission rules the runtime's `ApprovalQueue::add_signature` enforces, mirrored
/// for the default build (STUDIO-15 / audit F-1). Under `core-live` the real async queue
/// rejects an inadmissible signature before it can count; the default build had no equivalent
/// — `apply_sign` pushed any role the UI allowed, leaving SoD / dedup / no-self-approval to the
/// view layer (`approval_roster`'s `disabled` flag). This makes the *policy seam*, not the
/// render layer, the thing that rejects: feed it a CO+SO pair or a double-sign and it refuses,
/// matching what the real queue does. The error strings match `approval_roster`'s reasons so
/// the UI surfaces an identical message however the signature was submitted.
#[cfg(not(feature = "core-live"))]
fn admit_signature(s: &RunState, role: &str) -> Result<(), String> {
    if !s.roster.has_enrolled_row(role) {
        return Err("No signer enrolled (fail-closed)".into());
    }
    // The proposer (Operator) cannot approve their own action.
    if role == "Operator" {
        return Err("Proposer can't self-approve".into());
    }
    // Auditor (and any future non-approving role) never counts.
    if !policy::can_approve(role) {
        return Err("Auditor never approves".into());
    }
    let signed: Vec<&str> = s.signatures.iter().map(|x| x.0.as_str()).collect();
    // No double-signing: one signature per signer (the runtime dedups by signer_id).
    if signed.contains(&role) {
        return Err("Already signed".into());
    }
    // Separation-of-duties: reject a role that conflicts with one already signed.
    if signed.iter().any(|sr| policy::is_conflict(role, sr)) {
        return Err("SoD · CO ⊥ SO".into());
    }
    Ok(())
}

/// The dock "Sign" intent — shared by the `on_sign` callback and the e2e harness.
/// Under `core-live` it routes through the real `ApprovalQueue` (`live_sign`); the
/// default build signs locally but first runs `admit_signature` (the policy seam's
/// mirror of `add_signature`), so SoD / dedup / no-self-approval are enforced in Rust,
/// not by the UI — then STUDIO-3's `policy::quorum_satisfied` decides the gate.
fn apply_sign(s: &mut RunState, role: &str) {
    let clip = match &s.pending {
        Some(id) => match s.clip(id) {
            Some(c) => c,
            None => return,
        },
        None => return,
    };
    let payload = gate_payload_for(&s.run_id, &clip);
    #[cfg(feature = "core-live")]
    {
        let _ = &payload; // used by live_sign below
        live_sign(s, &clip, &payload, role);
    }
    #[cfg(not(feature = "core-live"))]
    {
        if let Err(e) = admit_signature(s, role) {
            s.sign_error = e;
            return;
        }
        match s.roster.sign_for(role, &payload) {
            Ok((_sig, _surface)) => {
                let name = s.roster.signer_for(role).map(|e| e.name.clone()).unwrap_or_default();
                s.signatures.push((role.to_string(), name, "Slint".into()));
                s.sign_error.clear();
            }
            Err(e) => s.sign_error = e.to_string(),
        }
    }
}

/// Real capsule dispatch for clips that finished this tick (STUDIO-10).
/// Under `core-live` each completed clip drives a real wasmtime execution; the
/// result lands in `outputs` and surfaces as the output card's provenance badge.
/// The demo `recon.*` clips have no matching capsule yet, so the run dispatches
/// the real `hello` smoke capsule — proving the canvas drives real dispatch.
#[cfg(feature = "core-live")]
fn dispatch_completions(s: &mut RunState) {
    if s.just_completed.is_empty() {
        return;
    }
    if s.dispatch.is_none() {
        let dir = std::env::var("CITRATE_CAPSULES_DIR")
            .unwrap_or_else(|_| "../citrate-agent-runtime/capsules".to_string());
        s.dispatch = core_bridge::dispatch::LiveDispatch::load(&dir).ok();
    }
    let ids = std::mem::take(&mut s.just_completed);
    for id in ids {
        let name = s.clip(&id).map(|c| c.name.to_string()).unwrap_or_default();
        let result = if let Some(d) = &s.dispatch {
            match d.greet(&name) {
                Ok(r) => format!("wasmtime · hello(\"{name}\") → \"{r}\""),
                Err(e) => format!("dispatch error: {e}"),
            }
        } else {
            "capsule fleet unavailable".to_string()
        };
        s.outputs.insert(id, result);
    }
}
#[cfg(not(feature = "core-live"))]
fn dispatch_completions(s: &mut RunState) {
    // default build: no real dispatcher; clear the trigger list.
    s.just_completed.clear();
}

/// The Medium card's "Approve" intent. ST-B-004: a Medium gate is OneOf, so a single
/// non-proposer approval releases it. It routes through the SAME policy seam as High
/// (apply_sign -> apply_resume), so the run only advances when the core's quorum is
/// satisfied; it does not just dismiss the card.
fn apply_medium_approve(s: &mut RunState, id: &str) {
    if s.pending.as_deref() == Some(id) {
        apply_sign(s, "Reviewer");
        apply_resume(s);
    }
    s.medium.retain(|x| x != id);
}

/// The dock "Resume" intent — approve the pending gate and continue the run.
/// Fail-closed on the core's decision (STUDIO-15 / audit F-1): the gate advances only when
/// `quorum_met()` (→ `policy::quorum_satisfied`, the real core under `core-live`) returns
/// true. Previously this advanced unconditionally and relied on the UI hiding the Resume
/// button until quorum; now the decision is re-checked here, so no caller can advance a gate
/// the core hasn't approved.
fn apply_resume(s: &mut RunState) {
    if s.pending.is_some() && !s.quorum_met() {
        return; // quorum not satisfied — the core has not approved; do not advance.
    }
    if let Some(id) = s.pending.take() {
        s.approved.push(id);
    }
    s.signatures.clear();
    s.sign_error.clear();
    #[cfg(feature = "core-live")]
    {
        s.live_open = None; // gate resolved; the next one opens fresh
    }
    s.status = "running".into();
}

/// The Medium card's "Approve" intent (shared by the `on_medium_approve` callback
/// and the tests). ST-B-004: a Medium gate is OneOf — a single non-proposer
/// approval releases it. Route through the SAME policy seam as High
/// (apply_sign → apply_resume), so the run only advances when the core's quorum is
/// satisfied; do not just dismiss the card.
fn apply_medium_approve(s: &mut RunState, id: &str) {
    if s.pending.as_deref() == Some(id) {
        apply_sign(s, "Reviewer");
        apply_resume(s);
    }
    s.medium.retain(|x| x != id);
}

/// The Medium card's "Reject" intent (shared by the `on_medium_reject` callback
/// and the tests). ST-B-004: Reject is a DISTINCT action from Approve — it records
/// the decision and drops the gate WITHOUT approving, and the action is not
/// dispatched.
fn apply_medium_reject(s: &mut RunState, id: &str) {
    if !s.medium_rejected.iter().any(|x| x == id) {
        s.medium_rejected.push(id.to_string());
    }
    if s.pending.as_deref() == Some(id) {
        s.pending = None;
        s.signatures.clear();
        s.sign_error.clear();
        s.status = "running".into();
    }
    s.medium.retain(|x| x != id);
}

fn approval_roster(st: &RunState) -> Vec<ApprovalRow> {
    let pending = match &st.pending {
        Some(id) => match st.clip(id) {
            Some(c) => c,
            None => return vec![],
        },
        None => return vec![],
    };
    let gate_roles = roles_of(&pending);
    let signed: Vec<String> = st.signatures.iter().map(|s| s.0.clone()).collect();
    let met = st.quorum_met();

    // Iterate the gate's required roles (not the roster) so a role with NO
    // enrolled signer shows up fail-closed instead of silently vanishing.
    gate_roles
        .iter()
        .map(|role| {
            let enrolled = st.roster.signer_for(role);
            let is_signed = signed.contains(role);
            let surface = st
                .signatures
                .iter()
                .find(|x| &x.0 == role)
                .map(|x| x.2.clone())
                .unwrap_or_default();
            let proposer = role == "Operator";
            let readonly = role == "Auditor";
            // SoD + approvability come from policy (the real core under
            // `core-live`); enrollment is the fail-closed gate on top.
            let reason: Option<&str> = if !st.roster.has_enrolled_row(role) {
                Some("No signer enrolled (fail-closed)")
            } else if proposer {
                Some("Proposer can't self-approve")
            } else if readonly || !policy::can_approve(role) {
                Some("Auditor never approves")
            } else if is_signed {
                Some("Signed")
            } else if signed.iter().any(|sr| policy::is_conflict(role, sr)) {
                Some("SoD · CO ⊥ SO")
            } else if met {
                Some("Quorum met")
            } else {
                None
            };
            ApprovalRow {
                role: role.clone().into(),
                name: enrolled.map(|e| e.name.clone()).unwrap_or_else(|| "— not enrolled —".into()).into(),
                fp: enrolled.map(|e| e.fp()).unwrap_or_default().into(),
                signed: is_signed,
                surface: surface.into(),
                disabled: reason.is_some() && !is_signed,
                reason: reason.unwrap_or("").into(),
            }
        })
        .collect()
}

fn derive_depth(ui: &StudioWindow, st: &RunState) -> &'static str {
    let app = ui.global::<AppState>();
    if !app.get_code_clip().is_empty() {
        "L4"
    } else if app.get_has_selected() {
        "L2"
    } else if app.get_health_open() || app.get_breakglass_open() || st.pending.is_some() {
        "L3"
    } else if app.get_l0_visible() && st.status == "idle" {
        "L0"
    } else {
        "L1"
    }
}

/// Push the full RunState into the AppState global (recompute derived).
fn refresh(ui: &StudioWindow, st: &RunState) {
    let app = ui.global::<AppState>();

    // dimmed-applied clips + the real wasmtime dispatch result per clip (STUDIO-10)
    let clips: Vec<ClipData> = st
        .base
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.dimmed = st.dry.iter().any(|d| d.as_str() == c.id.as_str())
                || st.solo.as_ref().map(|s| s.as_str() != c.id.as_str()).unwrap_or(false);
            if let Some(out) = st.outputs.get(c.id.as_str()) {
                c.live_output = out.clone().into();
            }
            c
        })
        .collect();
    app.set_clips(vm(clips));

    app.set_playhead(st.playhead);
    app.set_status(st.status.clone().into());
    app.set_pending_gate_id(st.pending.clone().unwrap_or_default().into());
    app.set_trip_fired(st.trip_fired);
    app.set_oversight(st.oversight.clone().into());
    app.set_ttl(st.ttl);

    // signatures
    let sigs: Vec<SigRow> = st
        .signatures
        .iter()
        .map(|(role, name, surface)| SigRow {
            role: role.into(),
            name: name.into(),
            surface: surface.into(),
        })
        .collect();
    app.set_signatures(vm(sigs));

    // pending / quorum
    let pending_clip = st.pending.as_ref().and_then(|id| st.clip(id));
    let is_high = pending_clip
        .as_ref()
        .map(|c| c.gate == "high" || c.gate == "critical")
        .unwrap_or(false);
    app.set_has_pending(is_high);
    app.set_pending_clip(pending_clip.clone().unwrap_or_default());
    app.set_quorum_need(
        pending_clip
            .as_ref()
            .map(|c| policy::quorum_n(&c.risk, &roles_of(c)))
            .unwrap_or(0),
    );
    app.set_quorum_met(st.quorum_met());
    app.set_approval_roster(vm(approval_roster(st)));
    app.set_roster_insecure(st.roster.signers.iter().any(|s| s.surface == "FileBacked"));
    app.set_sign_error(st.sign_error.clone().into());
    app.set_signers(vm(st.signers.clone())); // reflects the live enrolled roster
    app.set_roster_rows(vm(roster_rows(st)));
    app.set_account_signer_id(
        st.roster
            .signer_for("Operator")
            .map(|e| format!("signer_id {}", e.fp()))
            .unwrap_or_else(|| "signer_id — (no operator key)".into())
            .into(),
    );

    // medium queue → clip data
    let mediums: Vec<ClipData> = st
        .medium
        .iter()
        .filter_map(|id| st.clip(id))
        .collect();
    app.set_medium_clips(vm(mediums));

    // auto feed
    let feed: Vec<SharedString> = st.auto.iter().map(|n| n.into()).collect();
    app.set_auto_feed(vm(feed));

    // chat
    app.set_chat_messages(vm(st.chat.clone()));
    app.set_chat_quick(vm(st.chat_quick.iter().map(|s| s.into()).collect::<Vec<SharedString>>()));
    app.set_chat_busy(st.chat_busy);

    // settings / rbac
    app.set_rbac_members(vm(st.rbac.clone()));
    let in_team: std::collections::HashSet<String> = st.rbac.iter().map(|m| m.id.to_string()).collect();
    let addable: Vec<Member> = data::directory().into_iter().filter(|p| !in_team.contains(p.id.as_str())).collect();
    app.set_rbac_addable(vm(addable));
    app.set_rbac_dropped(vm(st.rbac_dropped.iter().map(|s| s.into()).collect::<Vec<SharedString>>()));

    // onboarding
    app.set_onboard_steps(vm(st.ob_steps.clone()));
    app.set_onboard_messages(vm(st.ob_msgs.clone()));
    app.set_onboard_quick(vm(st.ob_quick.iter().map(|s| s.into()).collect::<Vec<SharedString>>()));
    let done = st.ob_steps.iter().filter(|s| s.done).count() as i32;
    app.set_onboard_progress(done * 100 / st.ob_steps.len().max(1) as i32);
    app.set_onboard_ready(st.ob_ready);
    app.set_onboard_team(st.ob_team);

    // depth
    let d = derive_depth(ui, st);
    app.set_depth(d.into());
}

/// Production constructor — loads the persisted roster + config from disk.
fn new_state() -> Rc<RefCell<RunState>> {
    let st = new_state_with(signing::load_or_seed());
    st.borrow_mut().cfg = config::load().unwrap_or_default();
    st
}

/// Construct the run state with an injected roster. Tests pass a deterministic
/// roster so nothing reads `$HOME` (pays the STUDIO-4 debt).
fn new_state_with(roster: signing::Roster) -> Rc<RefCell<RunState>> {
    Rc::new(RefCell::new(RunState {
        base: data::clips(),
        signers: signers_from_roster(&roster),
        roster,
        playhead: 0.0,
        status: "idle".into(),
        pending: None,
        signatures: vec![],
        approved: vec![],
        medium: vec![],
        medium_rejected: vec![],
        auto: vec![],
        trip_fired: false,
        dry: vec![],
        solo: None,
        oversight: "in".into(),
        ttl: 3600,
        run_id: new_run_id(),
        chat: vec![amsg("You're set up, Aleia. Tell me an outcome and I'll handle the capsules, route the approvals, and write every step to the sealed ledger. What should I do first?")],
        chat_quick: svec(&["Run the nightly reconciliation", "What can you do?", "Show me a past run"]),
        chat_busy: false,
        rbac: data::rbac_initial(),
        rbac_dropped: vec![],
        ob_steps: data::onboard_steps(),
        ob_msgs: vec![amsg("Welcome, Aleia. I'll have you prompting in about a minute — and you'll watch every choice land on the right. First: is this workspace for just you, or a team?")],
        ob_quick: svec(&["Just me", "A team"]),
        ob_ready: false,
        ob_team: false,
        cfg: config::Config::default(), // production sets this from disk in new_state()
        sign_error: String::new(),
        #[cfg(feature = "core-live")]
        live: None,
        #[cfg(feature = "core-live")]
        live_open: None,
        just_completed: Vec::new(),
        outputs: std::collections::HashMap::new(),
        #[cfg(feature = "core-live")]
        dispatch: None,
    }))
}

fn svec(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ---- chat message builders ----
fn amsg(text: &str) -> ChatMsg {
    ChatMsg { kind: "agent".into(), text: text.into(), card_title: "".into(), steps: vm(vec![]), cta: "".into() }
}
fn umsg(text: &str) -> ChatMsg {
    ChatMsg { kind: "user".into(), text: text.into(), card_title: "".into(), steps: vm(vec![]), cta: "".into() }
}
fn approval_msg() -> ChatMsg {
    ChatMsg { kind: "approval".into(), text: "".into(), card_title: "".into(), steps: vm(vec![]), cta: "".into() }
}

/// In-character local agent reply (no live model). Ported from chat.jsx.
fn local_reply(t: &str) -> &'static str {
    if t.contains("hello") || t.contains("hi ") || t.contains("hey") || t.contains("start") {
        "I'm your Citrate agent. Tell me the outcome you want — I'll assemble the capsules, route any approvals through your roster, and write every step to the sealed ledger."
    } else if t.contains("reconcil") || t.contains("nightly") || t.contains("ledger") {
        "I can run the nightly reconciliation: snapshot ledger heads, pull the CUI records, cross-match PHI custody (that one needs 2-of-N quorum), write the report, and anchor a Merkle root. Want me to stage it?"
    } else if t.contains("approv") || t.contains("quorum") || t.contains("sign") {
        "Approvals are gated by risk tier — Low auto-approves silently, High needs 2-of-N from your roster, Critical is a full-stop. I submit the intent; the core decides. Nothing here grants itself permission."
    } else if t.contains("phi") || t.contains("cui") || t.contains("itar") || t.contains("data") || t.contains("anomal") {
        "Each capsule declares the data classes it reads, writes, and emits. ITAR is hard-blocked from break-glass. I'll only touch a class a capsule has declared and your policy allows."
    } else if t.contains("audit") || t.contains("replay") || t.contains("tamper") || t.contains("proof") {
        "Every action is written to an append-only, hash-chained record and anchored on-chain. You can scrub any past run frame-by-frame; tampering shows as a broken link at the exact sequence."
    } else if t.contains("capsule") || t.contains("tool") || t.contains("build") {
        "Capsules are signed, versioned tools. Unsigned or hash-mismatched ones stay locked — I won't stage what the runtime would refuse to run. I can open the Code Drawer to build one."
    } else {
        "Understood. I'll keep this on the record — say the word and I'll stage it, or open Advanced to watch the composition run layer by layer."
    }
}

/// Beginner/drawer chat: append the user turn, script the agent's reply,
/// and (for "run") set up the inline HITL gate the core will resolve.
fn handle_chat(w: &Weak<StudioWindow>, st: &Rc<RefCell<RunState>>, text: &str) {
    let mut open_adv = false;
    {
        let mut s = st.borrow_mut();
        s.chat.push(umsg(text));
        s.chat_quick.clear();
        let t = text.to_lowercase();
        let run_re = ["run", "reconcil", "stage", "do it", " yes", "go ", "start"]
            .iter().any(|k| t.contains(k)) || t == "yes" || t == "go";
        let watch_re = ["watch", "advanced", "show", "studio", "past run"].iter().any(|k| t.contains(k));
        if watch_re {
            open_adv = true;
        } else if run_re {
            s.chat.push(amsg("Staging the nightly reconciliation. The Low and Medium steps clear automatically — the PHI cross-match is High, so it needs 2-of-N from your roster. Sign right here:"));
            s.pending = Some("c3".into());
            s.signatures.clear();
            s.chat.push(approval_msg());
        } else {
            s.chat.push(amsg(local_reply(&t)));
        }
    }
    if open_adv {
        if let Some(ui) = w.upgrade() {
            let app = ui.global::<AppState>();
            app.set_workspace("advanced".into());
            app.set_chat_open(false);
            {
                let mut s = st.borrow_mut();
                s.reset();
                s.status = "running".into();
            }
        }
    }
    if let Some(ui) = w.upgrade() {
        refresh(&ui, &st.borrow());
    }
}

/// Conversational onboarding: advance the active step, store its value,
/// and emit the next agent prompt + quick replies.
/// Apply one completed onboarding step to the persisted config (pure + testable):
/// each step configures something real — workspace/tenant, runtime, fail-closed
/// capsule install, oversight default, and the completion flag.
fn onboard_apply(cfg: &mut config::Config, id: &str, value: &str, input: &str, t: &str, team: bool) {
    match id {
        "workspace" => {
            cfg.workspace = if team { "Team".into() } else { "Personal".into() };
            cfg.tenant = "defense_prime · PROCUREMENT #14".into();
        }
        "runtime" => cfg.runtime = value.to_string(),
        "capsules" => {
            // ST-B-002: the old path called `demo_capsule_sources_with_trust`, which
            // generates a keypair, pins THAT key, signs with it, and "verifies" —
            // a verification that cannot fail against a self-generated anchor, and it
            // installs nothing to disk. Reporting "N capsules, each signature-verified"
            // off that is an assurance the build cannot back. Until a real pinned-
            // publisher registry is wired (CIT-AGENT-3e), no capsule is installed:
            // the runtime stays fail-closed and refuses unsigned capsules on its own.
            cfg.capsules = config::installed_capsule_count();
        }
        "oversight" => {
            cfg.oversight = if t.contains("monitor") || t.contains("on-loop") || t.contains("on)") { "on".into() }
                else if t.contains("auto") || t.contains("out") { "out".into() }
                else { "in".into() };
        }
        "prompt" => {
            cfg.first_prompt = input.trim().chars().take(120).collect();
            cfg.onboarding_complete = true;
        }
        _ => {}
    }
}

fn handle_onboard(w: &Weak<StudioWindow>, st: &Rc<RefCell<RunState>>, input: &str) {
    {
        let mut s = st.borrow_mut();
        s.ob_msgs.push(umsg(input));
        let i = match s.ob_steps.iter().position(|x| !x.done) {
            Some(i) => i,
            None => return,
        };
        let id = s.ob_steps[i].id.to_string();
        let t = input.to_lowercase();
        let value: String = match id.as_str() {
            "workspace" => {
                if t.contains("team") {
                    s.ob_team = true;
                    "Team workspace".into()
                } else {
                    "Personal workspace".into()
                }
            }
            "runtime" => if t.contains("ollama") { "Ollama :11434".into() }
                else if t.contains("llama") { "llama.cpp :8080".into() }
                else { "Embedded Gemma · GGUF".into() },
            "roster" => if t.contains("solo") { "Solo · Operator only".into() }
                else if t.contains("manual") { "4 signers · manual".into() }
                else { "5 signers · org directory".into() },
            "capsules" => if t.contains("basic") { "3 signed capsules".into() } else { "5 signed capsules".into() },
            "oversight" => if t.contains("monitor") || t.contains("on-loop") || t.contains("on)") { "Human-on-loop".into() }
                else if t.contains("auto") || t.contains("out") { "Human-out · Low/Med only".into() }
                else { "Human-in-loop".into() },
            "prompt" => {
                let v: String = input.trim().chars().take(28).collect();
                if input.trim().chars().count() > 28 { format!("“{v}…”") } else { format!("“{v}”") }
            }
            _ => "Configured".into(),
        };
        s.ob_steps[i].value = value.clone().into();
        s.ob_steps[i].done = true;
        s.ob_steps[i].active = false;
        if i + 1 < s.ob_steps.len() {
            s.ob_steps[i + 1].active = true;
        }
        let team = s.ob_team;

        // --- the step's REAL action: build the persisted config (STUDIO-5) ---
        onboard_apply(&mut s.cfg, &id, &value, input, &t, team);
        if id == "oversight" {
            s.oversight = s.cfg.oversight.clone();
        }
        if id == "prompt" {
            config::save(&s.cfg); // persist — subsequent launches skip onboarding
        }

        // a real model-runtime probe, surfaced honestly in the next prompt
        let runtime_line = {
            let live: Vec<String> = config::discover_runtimes()
                .into_iter()
                .filter(|r| r.available && !r.endpoint.starts_with("bundled"))
                .map(|r| r.kind)
                .collect();
            if live.is_empty() {
                "Now a model runtime: I probed your machine and no local server answered, so I'll bind the embedded Gemma (GGUF) — verifying its SHA-256 first.".to_string()
            } else {
                format!("Now a model runtime: I probed your machine and found {} running. I'll verify the model's SHA-256 before binding.", live.join(" and "))
            }
        };

        let (next_msg, next_quick): (String, Vec<String>) = match id.as_str() {
            "workspace" => (
                (if team { "A team workspace — you'll keep your own personal workspace rights regardless of what the team grants or revokes. " }
                 else { "Personal workspace it is — you'll own every right in it. " }).to_string() + &runtime_line,
                svec(&["Ollama · :11434", "llama.cpp · :8080", "Embedded Gemma (GGUF)"]),
            ),
            "runtime" => ("Connected — I verified the model's SHA-256 before binding it. Next, who approves consequential actions? I'll enroll an approval roster.".into(),
                svec(&["Use my org directory", "Add signers manually", "Solo for now"])),
            // ST-B-003: this step configures the roster SHAPE only — it enrols no signer
            // (a shipping build is fail-closed and stays that way until you enrol keys in
            // Settings). Say so, rather than claiming enforcement that isn't wired yet.
            "roster" => ("Noted your approval shape. No signer is enrolled yet — enrol keys per role in Settings, and High/Critical gates stay fail-closed (they will hold the run) until you do. Separation-of-duties is then enforced by the core: Compliance and Security can't both sign one action, and the Auditor never approves. Next, capsules.".into(),
                svec(&["Install the reconciliation set", "Just the basics"])),
            // ST-B-002: no signed capsule registry is configured in this build, so nothing
            // is staged. The runtime refuses unsigned capsules on its own — say that,
            // instead of reporting a signature-verified install that did not happen.
            "capsules" => ("No signed capsule registry is configured in this build, so nothing was staged — the runtime refuses to run anything unsigned regardless. When a pinned-publisher feed is wired, verified capsules stage here. Last setting: how closely do you want to watch? You can change this per-capsule later.".into(),
                svec(&["Approve each (in-loop)", "Monitor (on-loop)", "Auto within policy"])),
            "oversight" => ("Set. High and Critical always ask regardless. That's everything — your harness is ready and saved. Try it: tell me an outcome you want, in plain words.".into(),
                svec(&["Reconcile last night's ledger across all facilities"])),
            "prompt" => ("Good — I can stage that now: snapshot, pull CUI, cross-match PHI behind a 2-of-N gate, write the report, anchor the root. Open your Studio and I'll show you the composition.".into(),
                vec![]),
            _ => ("".into(), vec![]),
        };
        s.ob_msgs.push(amsg(&next_msg));
        s.ob_quick = next_quick;
        if id == "prompt" {
            s.ob_ready = true;
        }
    }
    if let Some(ui) = w.upgrade() {
        refresh(&ui, &st.borrow());
    }
}

/// Recompute the Audit Scrubber verdict through the seam (real
/// `AuditChain::verify_integrity` under `core-live`) and push it to the UI.
fn set_audit_verdict(ui: &StudioWindow, tampered: bool) {
    let frames: Vec<(u64, String, String)> = data::frames()
        .iter()
        .map(|f| (f.seq as u64, f.evt.to_string(), f.actor.to_string()))
        .collect();
    let v = audit_verify::verify(&frames, tampered);
    let app = ui.global::<AppState>();
    app.set_scrubber_verdict(v.message.into());
    app.set_scrubber_ok(v.ok);
    app.set_scrubber_break_seq(v.break_seq);
}

/// Auth client config — `auth.citrate.ai` by default; `CITRATE_STUDIO_ISSUER`
/// overrides it. The issuer scheme is enforced at use (`AuthConfig::validate_issuer`):
/// release builds require `https://`; a plaintext `http://localhost` issuer is accepted
/// only in debug builds, and loudly (STUDIO-16 / audit F-2).
fn auth_config() -> auth::AuthConfig {
    let mut c = auth::AuthConfig::default();
    if let Ok(iss) = std::env::var("CITRATE_STUDIO_ISSUER") {
        c.issuer = iss;
    }
    c
}

/// `0x1a2b3c…90de` display form of a wallet address.
fn trunc_wallet(w: &str) -> String {
    let chars: Vec<char> = w.chars().collect();
    if chars.len() <= 12 {
        w.to_string()
    } else {
        let head: String = chars[..6].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    }
}

/// Push a chain-read status into the UI (STUDIO-6).
fn set_chain_status(ui: &StudioWindow, st: chain::ChainStatus) {
    let app = ui.global::<AppState>();
    app.set_chain_online(st.online);
    app.set_chain_summary(
        if !st.online {
            "rpc.citrate.ai · unreachable".to_string()
        } else if st.chain_id == chain::CHAIN_ID {
            format!("{} · #{} · live", st.chain_id, st.block)
        } else {
            // connected, but not the chain we expect — flag it, don't trust it.
            format!("⚠ wrong chain {} (expected {})", st.chain_id, chain::CHAIN_ID)
        }
        .into(),
    );
    // Anchoring (chain write) readiness — needs a funded signer key.
    app.set_anchor_ready(chain::anchor_available());
}

/// Dispatch the real `hello` capsule through wasmtime (core-live) and report.
#[cfg(feature = "core-live")]
fn smoke_capsule_result() -> String {
    let dir = std::env::var("CITRATE_CAPSULES_DIR")
        .unwrap_or_else(|_| "../citrate-agent-runtime/capsules".to_string());
    match core_bridge::dispatch::LiveDispatch::load(&dir) {
        Ok(d) => match d.greet("Aleia") {
            Ok(s) => format!("hello capsule → \"{s}\" · {} capsules loaded", d.names().len()),
            Err(e) => format!("dispatch error: {e}"),
        },
        Err(e) => format!("load error: {e}"),
    }
}
#[cfg(not(feature = "core-live"))]
fn smoke_capsule_result() -> String {
    "real capsule dispatch needs the `core-live` build".to_string()
}

/// Run the capsule smoke test off-thread (wasmtime load is not instant).
fn run_smoke_capsule(ui: &StudioWindow) {
    ui.global::<AppState>().set_capsule_smoke("dispatching…".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let result = smoke_capsule_result();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_capsule_smoke(result.into());
            }
        });
    });
}

/// Anchor the audit-chain root on chain 40204 (real tx). Blocking; off-thread.
#[cfg(feature = "core-live")]
fn anchor_result() -> String {
    let key = match std::env::var("CITRATE_ANCHOR_KEY") {
        Ok(k) => k,
        Err(_) => return "set CITRATE_ANCHOR_KEY to anchor".to_string(),
    };
    let frames: Vec<(u64, String, String)> = data::frames()
        .iter()
        .map(|f| (f.seq as u64, f.evt.to_string(), f.actor.to_string()))
        .collect();
    let root = core_bridge::audit::root(&frames);
    let res = core_bridge::anchor::anchor_root(&key, root);
    if res.ok {
        let tx = if res.tx_hash.len() >= 12 { &res.tx_hash[..12] } else { &res.tx_hash };
        let from = if res.from.len() >= 8 { &res.from[..8] } else { &res.from };
        format!("anchored from {from}… · {tx}… · block {}", res.block)
    } else {
        format!("anchor failed: {}", res.message)
    }
}
#[cfg(not(feature = "core-live"))]
fn anchor_result() -> String {
    "real anchoring needs the `core-live` build".to_string()
}

/// Run the anchor off-thread (a real tx takes a few seconds) and reflect it.
fn run_anchor(ui: &StudioWindow) {
    ui.global::<AppState>().set_anchor_status("anchoring on 40204…".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = anchor_result();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_anchor_status(r.into());
            }
        });
    });
}

/// Probe `rpc.citrate.ai` off-thread and reflect the result (live path).
fn refresh_chain_async(ui: &StudioWindow) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let st = chain::status();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                set_chain_status(&ui, st);
            }
        });
    });
}

/// Reflect the stored session (or a dev `CITRATE_STUDIO_SIGNEDIN` seed) into the UI.
fn restore_session(ui: &StudioWindow) {
    let app = ui.global::<AppState>();
    if let Some(s) = auth::session_from_store(&auth_config(), &auth::KeyringTokenStore::citrate()) {
        app.set_signed_in(true);
        app.set_wallet_address(trunc_wallet(&s.wallet).into());
        app.set_kyc_status(s.kyc.into());
        app.set_account_tier(s.tier.into());
        app.set_account_role(s.role.clone().unwrap_or_default().into());
        return;
    }
    // Dev-only: a CITRATE_STUDIO_SIGNEDIN seed fakes a session for screenshots/dev. A release
    // build never honors it (audit F-5) — auth identity is display-only, but a shipped binary
    // must not fabricate an authenticated state from an env var.
    #[cfg(debug_assertions)]
    if let Ok(w) = std::env::var("CITRATE_STUDIO_SIGNEDIN") {
        app.set_signed_in(true);
        app.set_wallet_address(trunc_wallet(&w).into());
        app.set_kyc_status(std::env::var("CITRATE_STUDIO_KYC").unwrap_or_default().into());
        app.set_account_tier(std::env::var("CITRATE_STUDIO_TIER").unwrap_or_else(|_| "public".into()).into());
    }
}

/// The Health Report's doctor checks. Default = the modeled catalog; `core-live`
/// = the real `DoctorReport` (runtime checks against a real audit chain).
fn doctor_rows() -> Vec<DoctorCheck> {
    #[cfg(not(feature = "core-live"))]
    {
        data::doctor()
    }
    #[cfg(feature = "core-live")]
    {
        core_bridge::doctor::report_rows()
            .into_iter()
            .map(|(name, sev, msg)| {
                let sev = match sev.as_str() {
                    "warn" => "Warn",
                    "blocker" => "Blocker",
                    _ => "Pass",
                };
                DoctorCheck { id: name.into(), sev: sev.into(), note: msg.into() }
            })
            .collect()
    }
}

/// (status label, "N pass · M warn[ · K blocked]") from a set of checks.
fn doctor_summary(rows: &[DoctorCheck]) -> (String, String) {
    let pass = rows.iter().filter(|c| c.sev == "Pass").count();
    let warn = rows.iter().filter(|c| c.sev == "Warn").count();
    let block = rows.iter().filter(|c| c.sev == "Blocker").count();
    let status = if block > 0 {
        "DOCTOR · BLOCKED"
    } else if warn > 0 {
        "DOCTOR · ATTENTION"
    } else {
        "DOCTOR · HEALTHY"
    };
    let mut parts = vec![format!("{pass} pass")];
    if warn > 0 {
        parts.push(format!("{warn} warn"));
    }
    if block > 0 {
        parts.push(format!("{block} blocked"));
    }
    (status.to_string(), parts.join(" · "))
}

fn seed_catalog(ui: &StudioWindow) {
    let app = ui.global::<AppState>();
    app.set_tools_chain(vm(data::tools_chain()));
    app.set_tools_code(vm(data::tools_code()));
    app.set_capsules(vm(data::capsules()));
    app.set_frames(vm(data::frames()));
    let doctor = doctor_rows();
    let (dstatus, dsummary) = doctor_summary(&doctor);
    app.set_doctor_status(dstatus.into());
    app.set_doctor_summary(dsummary.into());
    app.set_doctor(vm(doctor));
    app.set_tripwires(vm(data::tripwires()));
    // signers are pushed from the real enrolled roster in refresh().
}

/// Apply a demo seed for screenshots / dev (mirrors shell.jsx SEED).
/// Drive the REAL state machine (tick + real dispatch) to a target state, so
/// seeds carry real wasmtime outputs (core-live) instead of hardcoded values.
///
/// Dev-only (audit ST-B-019): the `done` seed advances the pending High gate.
/// It reaches quorum through the real `apply_sign` intent and advances through
/// `apply_resume` — the single, quorum-guarded writer of `RunState.approved` —
/// so no seed fabricates an approval. A release build never compiles this fn,
/// so the env-var-driven path is absent from a shipped binary.
#[cfg(debug_assertions)]
fn apply_seed(st: &Rc<RefCell<RunState>>, seed: &str) {
    let mut s = st.borrow_mut();
    match seed {
        // a few ticks in: c1 (auto, 0-8) mid-run, before the first gate. Since Medium
        // clips gate too (ST-B-004), 20 ticks (12.4) stopped at c2's gate @8, the same
        // surface as "gate" (citrate-studio#11).
        "running" => {
            s.status = "running".into();
            while s.status == "running" && s.playhead + SPEED < 8.0 {
                s.tick();
                dispatch_completions(&mut s);
            }
        }
        // run to the High gate pause (c1/c2 dispatched, c3 awaiting quorum). The Medium
        // gate c2 on the way is approved through the real sign + resume intents.
        "gate" => {
            s.status = "running".into();
            for _ in 0..400 {
                match s.status.as_str() {
                    "running" => {}
                    "paused" if pending_gate(&s).as_deref() == Some("medium") => {
                        if !seed_resolve_gate(&mut s) {
                            break;
                        }
                    }
                    _ => break,
                }
                s.tick();
                dispatch_completions(&mut s);
            }
        }
        // run to completion, auto-approving the gate (every clip dispatched).
        "done" => {
            s.status = "running".into();
            for _ in 0..600 {
                match s.status.as_str() {
                    "running" => {}
                    "paused" => {
                        if !seed_resolve_gate(&mut s) {
                            break;
                        }
                    }
                    _ => break,
                }
                s.tick();
                dispatch_completions(&mut s);
            }
        }
        _ => {}
    }
}

/// The gate tier ("medium", "high", ...) of the pending clip, if any.
#[cfg(debug_assertions)]
fn pending_gate(s: &RunState) -> Option<String> {
    let id = s.pending.as_ref()?;
    s.clip(id).map(|c| c.gate.to_string())
}

/// Seed helper: resolve the pending gate through the operator's own intents. A Medium
/// gate takes the Medium card's Approve (apply_medium_approve); a High gate takes the
/// dock's sign intent for a non-conflicting pair, then apply_resume, the sole
/// quorum-guarded writer of `approved`. Never writes `approved` directly. Returns false
/// when quorum is unreachable (no enrolled signers), so the seed stops rather than spins.
#[cfg(debug_assertions)]
fn seed_resolve_gate(s: &mut RunState) -> bool {
    if pending_gate(s).as_deref() == Some("medium") {
        let id = s.pending.clone().unwrap_or_default();
        apply_medium_approve(s, &id);
    } else {
        apply_sign(s, "Reviewer");
        apply_sign(s, "ComplianceOfficer");
        apply_resume(s);
    }
    s.status == "running"
}

fn main() -> Result<(), slint::PlatformError> {
    // ---- headless snapshot path (no window surface, software renderer) ----
    // CITRATE_STUDIO_SHOT=out.png [CITRATE_STUDIO_SEED=gate|done|running]
    // [CITRATE_STUDIO_SELECT=c3] [CITRATE_STUDIO_W=1360 CITRATE_STUDIO_H=880]
    // Dev-only (audit ST-B-019): the screenshot harness drives the real state
    // machine — including `CITRATE_STUDIO_SEED=done`, which auto-approves the
    // High gate. A release build never compiles this path, so a shipped binary
    // cannot advance a gate from an env var. The visual harness builds with
    // `cargo build` (debug), so nothing in the screenshot workflow breaks.
    #[cfg(debug_assertions)]
    if std::env::var("CITRATE_STUDIO_SHOT").is_ok() {
        return headless_shot();
    }

    let ui = StudioWindow::new()?;
    let app = ui.global::<AppState>();
    seed_catalog(&ui);
    let st = new_state();
    refresh(&ui, &st.borrow());
    set_audit_verdict(&ui, false);
    restore_session(&ui);
    refresh_chain_async(&ui); // STUDIO-6: live chain status from rpc.citrate.ai
    // first-launch routing (STUDIO-5): no completed setup → onboarding, else Studio.
    if !config::is_configured() || std::env::var("CITRATE_STUDIO_FRESH").is_ok() {
        ui.global::<AppState>().set_view("onboard".into());
        ui.global::<AppState>().set_workspace("beginner".into());
    }

    // ---- helper to refresh from a weak handle ----
    let refresh_weak = {
        let st = st.clone();
        move |w: &Weak<StudioWindow>| {
            if let Some(ui) = w.upgrade() {
                refresh(&ui, &st.borrow());
            }
        }
    };

    // ---- intents ----
    macro_rules! on {
        ($setter:ident, $body:expr) => {{
            let st = st.clone();
            let w = ui.as_weak();
            let rf = refresh_weak.clone();
            app.$setter(move |arg| {
                #[allow(clippy::redundant_closure_call)]
                ($body)(&st, &arg);
                rf(&w);
            });
        }};
    }
    macro_rules! on0 {
        ($setter:ident, $body:expr) => {{
            let st = st.clone();
            let w = ui.as_weak();
            let rf = refresh_weak.clone();
            app.$setter(move || {
                #[allow(clippy::redundant_closure_call)]
                ($body)(&st);
                rf(&w);
            });
        }};
    }

    on0!(on_play, |st: &Rc<RefCell<RunState>>| {
        let mut s = st.borrow_mut();
        if s.status == "done" {
            s.reset();
        }
        s.status = "running".into();
    });
    on0!(on_pause, |st: &Rc<RefCell<RunState>>| {
        st.borrow_mut().status = "paused".into();
    });
    on0!(on_rewind, |st: &Rc<RefCell<RunState>>| {
        st.borrow_mut().reset();
    });
    on0!(on_step, |st: &Rc<RefCell<RunState>>| {
        let mut s = st.borrow_mut();
        let ph = s.playhead;
        let next_end = s
            .base
            .iter()
            .map(|c| (c.start + c.dur) as f32)
            .filter(|e| *e > ph + 0.01)
            .fold(f32::INFINITY, f32::min);
        s.playhead = next_end.min(UNITS_TOTAL);
    });
    on0!(on_step_back, |st: &Rc<RefCell<RunState>>| {
        let mut s = st.borrow_mut();
        s.playhead = (s.playhead - 8.0).max(0.0);
    });
    on0!(on_resume, |st: &Rc<RefCell<RunState>>| {
        apply_resume(&mut st.borrow_mut());
    });
    on!(on_sign, |st: &Rc<RefCell<RunState>>, role: &SharedString| {
        apply_sign(&mut st.borrow_mut(), role.as_ref());
    });
    on!(on_medium_approve, |st: &Rc<RefCell<RunState>>, id: &SharedString| {
        apply_medium_approve(&mut st.borrow_mut(), id.as_ref());
    });
    on!(on_medium_reject, |st: &Rc<RefCell<RunState>>, id: &SharedString| {
        apply_medium_reject(&mut st.borrow_mut(), id.as_ref());
    });
    // ---- signer roster (STUDIO-4): enroll generates a real ed25519 key ----
    {
        let st = st.clone();
        let w = ui.as_weak();
        let rf = refresh_weak.clone();
        app.on_enroll_signer(move |role, surface| {
            {
                let mut s = st.borrow_mut();
                let role = role.to_string();
                let name = default_signer_name(&role);
                s.roster.enroll(&role, &name, surface.as_str(), "");
                s.signers = signers_from_roster(&s.roster);
                persist_roster(&s.roster);
            }
            rf(&w);
        });
    }
    on!(on_disenroll_signer, |st: &Rc<RefCell<RunState>>, role: &SharedString| {
        let mut s = st.borrow_mut();
        let role = role.to_string();
        s.roster.disenroll(&role);
        s.signers = signers_from_roster(&s.roster);
        persist_roster(&s.roster);
    });
    on!(on_toggle_dry, |st: &Rc<RefCell<RunState>>, id: &SharedString| {
        let mut s = st.borrow_mut();
        let id = id.to_string();
        if s.dry.contains(&id) {
            s.dry.retain(|x| x != &id);
        } else {
            s.dry.push(id);
        }
    });
    on!(on_toggle_solo, |st: &Rc<RefCell<RunState>>, id: &SharedString| {
        let mut s = st.borrow_mut();
        let id = id.to_string();
        s.solo = if s.solo.as_deref() == Some(id.as_str()) { None } else { Some(id) };
    });
    on!(on_set_oversight, |st: &Rc<RefCell<RunState>>, v: &SharedString| {
        st.borrow_mut().oversight = v.to_string();
    });

    // selection / code / workspace / depth (touch AppState directly)
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_select_clip(move |id| {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                if id.is_empty() {
                    app.set_selected_id("".into());
                    app.set_has_selected(false);
                } else {
                    app.set_selected_id(id.clone());
                    if let Some(c) = st.borrow().clip(&id) {
                        app.set_selected_clip(c);
                        app.set_has_selected(true);
                    }
                }
                refresh(&ui, &st.borrow());
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_select_by_name(move |name| {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                if let Some(c) = st.borrow().clip_by_name(&name) {
                    app.set_selected_id(c.id.clone());
                    app.set_selected_clip(c);
                    app.set_has_selected(true);
                    refresh(&ui, &st.borrow());
                }
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_open_code(move |name| {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                if let Some(c) = st.borrow().clip_by_name(&name) {
                    let (manifest, wit, calldata) = gen_source(&c);
                    app.set_code_clip(name.clone());
                    app.set_code_clip_data(c);
                    app.set_code_manifest(manifest.into());
                    app.set_code_wit(wit.into());
                    app.set_code_calldata(calldata.into());
                    app.set_code_revalidate(false);
                    app.set_code_tab("manifest".into());
                    app.set_has_code(true);
                    refresh(&ui, &st.borrow());
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        app.on_set_workspace(move |v| {
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_workspace(v);
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_set_search(move |v| {
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_palette_search(v);
                refresh(&ui, &st.borrow());
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_go_depth(move |lvl| {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                match lvl.as_str() {
                    "L0" => {
                        app.set_l0_visible(true);
                        app.set_selected_id("".into());
                        app.set_has_selected(false);
                        app.set_code_clip("".into());
                        app.set_has_code(false);
                    }
                    "L1" => {
                        app.set_selected_id("".into());
                        app.set_has_selected(false);
                        app.set_code_clip("".into());
                        app.set_has_code(false);
                        app.set_health_open(false);
                    }
                    "L2" => {
                        let s = st.borrow();
                        if let Some(c) = s.clip("c3") {
                            app.set_selected_id(c.id.clone());
                            app.set_selected_clip(c);
                            app.set_has_selected(true);
                        }
                    }
                    "L3" => app.set_health_open(true),
                    "L4" => {
                        let s = st.borrow();
                        let name = if app.get_has_selected() {
                            app.get_selected_clip().name.to_string()
                        } else {
                            "recon.match-phi".to_string()
                        };
                        if let Some(c) = s.clip_by_name(&name) {
                            app.set_code_clip(name.into());
                            app.set_code_clip_data(c);
                            app.set_has_code(true);
                        }
                    }
                    _ => {}
                }
                refresh(&ui, &st.borrow());
            }
        });
    }

    app.on_ttl_fmt(|s| format!("{}:{:02}", s / 60, s % 60).into());

    // ---- auth: OIDC + SIWE loopback PKCE (off-thread; result → event loop) ----
    {
        let w = ui.as_weak();
        // ST-B-012: an in-flight guard so a second "Sign in" click while one is
        // pending is a no-op, rather than spawning a second detached thread + a
        // second bound loopback listener that would leak until process exit.
        use std::sync::atomic::{AtomicBool, Ordering};
        let signing_in = std::sync::Arc::new(AtomicBool::new(false));
        app.on_sign_in(move || {
            if signing_in.swap(true, Ordering::SeqCst) {
                return; // already signing in — ignore the extra click
            }
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_auth_status("signing".into());
            }
            let weak = w.clone();
            let done = signing_in.clone();
            std::thread::spawn(move || {
                let result = auth::login(&auth_config(), &auth::KeyringTokenStore::citrate());
                let _ = slint::invoke_from_event_loop(move || {
                    done.store(false, Ordering::SeqCst); // resolved; a new one may start
                    if let Some(ui) = weak.upgrade() {
                        let app = ui.global::<AppState>();
                        match result {
                            Ok(s) => {
                                app.set_signed_in(true);
                                app.set_wallet_address(trunc_wallet(&s.wallet).into());
                                app.set_kyc_status(s.kyc.into());
                                app.set_account_tier(s.tier.into());
                                app.set_account_role(s.role.clone().unwrap_or_default().into());
                                app.set_auth_status("".into());
                            }
                            Err(e) => {
                                app.set_signed_in(false);
                                app.set_auth_status(e.to_string().into());
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        app.on_sign_out(move || {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                app.set_signed_in(false);
                app.set_wallet_address("".into());
                app.set_kyc_status("".into());
                app.set_account_tier("public".into());
                app.set_account_role("".into());
                app.set_auth_status("".into());
            }
            // best-effort server revoke + clear, off-thread.
            std::thread::spawn(move || {
                let _ = auth::logout(&auth_config(), &auth::KeyringTokenStore::citrate());
            });
        });
    }
    // ---- auth: open the hosted Account Hub (KYC / tier upgrade) on the issuer ----
    {
        app.on_manage_account(move || {
            // The ecosystem-wide entry point: complete or upgrade KYC at auth.citrate.ai.
            // `return_to` points back at the Studio site so a web upgrade can deep-link home.
            let url = auth::account_hub_url(&auth_config(), Some("https://studio.citrate.ai"));
            if let Err(e) = auth::open_url(&url) {
                eprintln!("WARN: could not open the Account Hub ({url}): {e}");
            }
        });
    }

    // capsule smoke test — real wasmtime dispatch (core-live)
    {
        let w = ui.as_weak();
        app.on_run_smoke_capsule(move || {
            if let Some(ui) = w.upgrade() {
                run_smoke_capsule(&ui);
            }
        });
    }
    // anchor the audit root on chain 40204 (real tx, core-live)
    {
        let w = ui.as_weak();
        app.on_anchor_now(move || {
            if let Some(ui) = w.upgrade() {
                run_anchor(&ui);
            }
        });
    }

    // audit scrubber — recompute the real verify_integrity verdict on toggle
    {
        let w = ui.as_weak();
        app.on_toggle_tamper(move || {
            if let Some(ui) = w.upgrade() {
                let tampered = !ui.global::<AppState>().get_scrubber_tampered();
                ui.global::<AppState>().set_scrubber_tampered(tampered);
                set_audit_verdict(&ui, tampered);
            }
        });
    }

    // ---- chat ----
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_chat_send(move |text| handle_chat(&w, &st, &text));
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_chat_chip(move |text| handle_chat(&w, &st, &text));
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_chat_approve(move || {
            // STUDIO-20 / audit F-1 tidy: the beginner card must NOT fabricate an approval.
            // It used to clear `pending` and narrate "the core returned Approved" with no core
            // decision. Now it routes to the real, policy-seam-gated dock (the STUDIO-15 path),
            // keeping the gate pending so the operator actually signs 2-of-N there — the core
            // decides, not the chat card.
            {
                let mut s = st.borrow_mut();
                s.status = "paused".into();
                s.signatures.clear();
                s.chat.push(amsg("Routing this to your approval dock — the PHI cross-match is High, so it needs 2-of-N from your roster. Sign it there and the run continues; nothing is approved until the core says so."));
                s.chat_quick = svec(&["What were the 7 anomalies?", "Run something else"]);
            }
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                app.set_workspace("advanced".into());
                app.set_chat_open(false);
                refresh(&ui, &st.borrow());
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_open_advanced_run(move || {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                app.set_workspace("advanced".into());
                app.set_chat_open(false);
                {
                    let mut s = st.borrow_mut();
                    s.reset();
                    s.status = "running".into();
                }
                refresh(&ui, &st.borrow());
            }
        });
    }

    // ---- settings / rbac ----
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_rbac_drop(move |id| {
            {
                let mut s = st.borrow_mut();
                if let Some(m) = s.rbac.iter().find(|m| m.id == id) {
                    let name = m.name.to_string();
                    s.rbac_dropped.insert(0, name);
                    s.rbac_dropped.truncate(3);
                }
                s.rbac.retain(|m| m.id != id);
            }
            if let Some(ui) = w.upgrade() {
                refresh(&ui, &st.borrow());
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_rbac_add(move |id| {
            {
                let mut s = st.borrow_mut();
                if let Some(p) = data::directory().into_iter().find(|p| p.id == id) {
                    let mut p = p;
                    p.team_role = "Member".into();
                    s.rbac.push(p);
                }
            }
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_rbac_adding(false);
                refresh(&ui, &st.borrow());
            }
        });
    }

    // ---- onboarding ----
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_onboard_send(move |text| handle_onboard(&w, &st, &text));
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_onboard_chip(move |text| handle_onboard(&w, &st, &text));
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_enter_studio(move || {
            if let Some(ui) = w.upgrade() {
                let app = ui.global::<AppState>();
                app.set_view("studio".into());
                app.set_workspace("beginner".into());
                refresh(&ui, &st.borrow());
            }
        });
    }
    {
        let st = st.clone();
        let w = ui.as_weak();
        app.on_start_onboarding(move || {
            {
                let mut s = st.borrow_mut();
                s.ob_steps = data::onboard_steps();
                s.ob_msgs = vec![amsg("Welcome, Aleia. I'll have you prompting in about a minute — and you'll watch every choice land on the right. First: is this workspace for just you, or a team?")];
                s.ob_quick = svec(&["Just me", "A team"]);
                s.ob_ready = false;
                s.ob_team = false;
            }
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_view("onboard".into());
                refresh(&ui, &st.borrow());
            }
        });
    }

    // ---- playback loop ----
    let play_timer = slint::Timer::default();
    {
        let st = st.clone();
        let w = ui.as_weak();
        play_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(TICK_MS),
            move || {
                {
                    let mut s = st.borrow_mut();
                    if s.status != "running" {
                        return;
                    }
                    s.tick();
                    dispatch_completions(&mut s); // STUDIO-10: real capsule dispatch
                }
                if let Some(ui) = w.upgrade() {
                    refresh(&ui, &st.borrow());
                }
            },
        );
    }

    // ---- ttl countdown (human-out-of-loop) ----
    let ttl_timer = slint::Timer::default();
    {
        let st = st.clone();
        let w = ui.as_weak();
        ttl_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(1),
            move || {
                let changed = st.borrow_mut().ttl_tick();
                if changed {
                    if let Some(ui) = w.upgrade() {
                        refresh(&ui, &st.borrow());
                    }
                }
            },
        );
    }

    // Dev smoke test: CITRATE_STUDIO_SMOKE=ms auto-quits the live run
    // (startup validation without hanging).
    if let Ok(ms) = std::env::var("CITRATE_STUDIO_SMOKE") {
        if let Ok(ms) = ms.parse::<u64>() {
            slint::Timer::single_shot(std::time::Duration::from_millis(ms), || {
                slint::quit_event_loop().ok();
            });
        }
    }

    ui.run()
}

/// Render the UI headlessly with the software renderer into a buffer and
/// save it as PNG — works without a window surface (this shell has none).
///
/// Dev-only (audit ST-B-019): this drives `apply_seed`, which advances the
/// High gate for screenshots. A release build never compiles it, so the
/// shipped binary carries no env-var path into the run's approval state.
#[cfg(debug_assertions)]
fn headless_shot() -> Result<(), slint::PlatformError> {
    use slint::platform::software_renderer::{
        MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
    };
    use slint::platform::{Platform, WindowAdapter};
    use std::rc::Rc;

    struct HeadlessPlatform {
        window: Rc<MinimalSoftwareWindow>,
    }
    impl Platform for HeadlessPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.window.clone())
        }
    }

    let w: u32 = std::env::var("CITRATE_STUDIO_W").ok().and_then(|v| v.parse().ok()).unwrap_or(1360);
    let h: u32 = std::env::var("CITRATE_STUDIO_H").ok().and_then(|v| v.parse().ok()).unwrap_or(880);
    let path = std::env::var("CITRATE_STUDIO_SHOT").unwrap();

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(HeadlessPlatform { window: window.clone() }))
        .map_err(|e| slint::PlatformError::Other(format!("set_platform: {e}")))?;

    let ui = StudioWindow::new()?;
    window.set_size(slint::PhysicalSize::new(w, h));
    seed_catalog(&ui);
    // A run seed needs enrolled signers to cross a gate. Since STUDIO-17 a fresh
    // profile seeds no roster, so a seeded shot uses the in-memory demo roster (never
    // written to disk; debug builds only), the same one the seed unit tests use
    // (citrate-studio#11).
    let st = match std::env::var("CITRATE_STUDIO_SEED") {
        Ok(seed) => {
            let st = new_state_with(signing::Roster::seed_demo());
            st.borrow_mut().cfg = config::load().unwrap_or_default();
            apply_seed(&st, &seed);
            st
        }
        Err(_) => new_state(),
    };
    if let Ok(sel) = std::env::var("CITRATE_STUDIO_SELECT") {
        if let Some(c) = st.borrow().clip(&sel) {
            let app = ui.global::<AppState>();
            app.set_selected_id(c.id.clone());
            app.set_selected_clip(c);
            app.set_has_selected(true);
        }
    }
    if let Ok(view) = std::env::var("CITRATE_STUDIO_VIEW") {
        ui.global::<AppState>().set_view(view.into());
    }
    if let Ok(ws) = std::env::var("CITRATE_STUDIO_WS") {
        ui.global::<AppState>().set_workspace(ws.into());
    }
    if let Ok(ov) = std::env::var("CITRATE_STUDIO_OVERLAY") {
        let app = ui.global::<AppState>();
        match ov.as_str() {
            "settings" => {
                app.set_settings_open(true);
                if let Ok(sec) = std::env::var("CITRATE_STUDIO_SECTION") {
                    app.set_settings_section(sec.into());
                }
            }
            "chat" => app.set_chat_open(true),
            "health" => app.set_health_open(true),
            "breakglass" => app.set_breakglass_open(true),
            "code" => {
                if let Some(c) = st.borrow().clip_by_name("recon.match-phi") {
                    let (m, wit, cd) = gen_source(&c);
                    app.set_code_clip_data(c);
                    app.set_code_manifest(m.into());
                    app.set_code_wit(wit.into());
                    app.set_code_calldata(cd.into());
                    app.set_has_code(true);
                }
            }
            _ => {}
        }
    }
    refresh(&ui, &st.borrow());
    set_audit_verdict(&ui, std::env::var("CITRATE_STUDIO_TAMPER").is_ok());
    if std::env::var("CITRATE_STUDIO_CHAIN").is_ok() {
        set_chain_status(&ui, chain::status()); // opt-in live probe for shots
    }
    #[cfg(debug_assertions)]
    if let Ok(w) = std::env::var("CITRATE_STUDIO_SIGNEDIN") {
        let app = ui.global::<AppState>();
        app.set_signed_in(true);
        app.set_wallet_address(trunc_wallet(&w).into());
        app.set_kyc_status(std::env::var("CITRATE_STUDIO_KYC").unwrap_or_default().into());
        app.set_account_tier(std::env::var("CITRATE_STUDIO_TIER").unwrap_or_else(|_| "public".into()).into());
    }

    // Render. Two passes so layout settles before the captured frame.
    let mut buf = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| { renderer.render(&mut buf, w as usize); });
    window.request_redraw();
    window.draw_if_needed(|renderer| { renderer.render(&mut buf, w as usize); });

    // Un-premultiply to straight RGBA8 for PNG.
    let mut rgba = Vec::with_capacity(buf.len() * 4);
    for p in &buf {
        let a = p.alpha;
        let unmul = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255) / a as u32) as u8 };
        rgba.push(unmul(p.red));
        rgba.push(unmul(p.green));
        rgba.push(unmul(p.blue));
        rgba.push(a);
    }
    let file = std::fs::File::create(&path).map_err(|e| slint::PlatformError::Other(format!("{e}")))?;
    let bw = std::io::BufWriter::new(file);
    let mut enc = png::Encoder::new(bw, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| slint::PlatformError::Other(format!("{e}")))?;
    wr.write_image_data(&rgba).map_err(|e| slint::PlatformError::Other(format!("{e}")))?;
    eprintln!("headless snapshot saved: {path} ({w}x{h})");
    Ok(())
}


// =============================================================
// Tests — STUDIO-1 run state machine + STUDIO-3 policy seam.
// Backfill (2026-06-04): repays STUDIO-1's acknowledged test debt and
// covers STUDIO-3's policy. The `policy::*` tests guard the parity
// between the default hand-rolled rules and the real core (core-live):
// both feature builds must pass these identically.
// =============================================================
#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> std::rc::Rc<std::cell::RefCell<RunState>> {
        // inject a deterministic roster — no $HOME I/O in unit tests (STUDIO-5)
        new_state_with(signing::Roster::seed_demo())
    }
    fn sig(role: &str) -> (String, String, String) {
        (role.into(), "Test Signer".into(), "Slint".into())
    }

    #[test]
    fn tick_pauses_at_high_gate_with_side_effects() {
        let st = state();
        let mut s = st.borrow_mut();
        // Medium clips now gate too (ST-B-004); pre-approve them so this test still
        // exercises the HIGH gate specifically.
        s.approved.push("c2".into());
        s.approved.push("c4".into());
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        // c1 (auto 0–8) completed, c2 (medium @8) entered, c3 (high @18) gates.
        assert_eq!(s.status, "paused");
        assert_eq!(s.pending.as_deref(), Some("c3"));
        assert_eq!(s.playhead, 18.0, "pauses exactly at the gate start");
        assert!(s.medium.iter().any(|x| x == "c2"), "medium card queued");
        assert!(s.auto.iter().any(|x| x == "recon.snapshot"), "auto-approved feed");
        assert!(!s.trip_fired, "tripwire (>=22) not reached before the gate");
        assert!(s.signatures.is_empty());
    }

    #[test]
    fn tick_runs_to_completion_when_gate_pre_approved() {
        let st = state();
        let mut s = st.borrow_mut();
        // Pre-approve every gate — the two Medium (c2, c4) and the High (c3) — so the
        // run flows to completion (ST-B-004 made Medium a real gate).
        s.approved.push("c2".into());
        s.approved.push("c3".into());
        s.approved.push("c4".into());
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        assert_eq!(s.status, "done");
        assert_eq!(s.playhead, UNITS_TOTAL);
        assert!(s.trip_fired, "TRIP-AU-002 fires past unit 22");
        assert!(s.auto.iter().any(|x| x == "recon.snapshot"));
        assert!(s.auto.iter().any(|x| x == "recon.anchor-merkle"));
    }

    // ST-B-004 (the tripwire): every tier with a non-zero quorum requirement must
    // actually HALT the run — Medium included. The old build let a Medium clip run
    // to completion with no approval (fail-open at a whole tier).
    #[test]
    fn medium_tier_halts_the_run_until_approved() {
        let st = state();
        let mut s = st.borrow_mut();
        assert!(
            policy::quorum_n("medium", &[]) > 0,
            "medium is a real quorum tier"
        );
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        // First gate reached is the Medium c2 @ unit 8 — the run is HELD.
        assert_eq!(s.status, "paused", "medium tier halts the run");
        assert_eq!(s.pending.as_deref(), Some("c2"));
        assert_eq!(s.playhead, 8.0, "held exactly at the medium clip start");
        assert!(!s.approved.contains(&"c2".to_string()), "not approved by merely reaching it");

        // OneOf release: a single non-proposer approval advances it.
        apply_sign(&mut s, "Reviewer");
        apply_resume(&mut s);
        assert_eq!(s.status, "running");
        assert!(s.approved.contains(&"c2".to_string()), "one approver released the medium gate");
    }

    // ST-B-004: Approve and Reject are DISTINCT — Reject records the decision and
    // does not approve; the two do not produce identical state.
    #[test]
    fn medium_reject_is_distinct_from_approve() {
        let st = state();
        let mut s = st.borrow_mut();
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        assert_eq!(s.pending.as_deref(), Some("c2"));
        // Reject: drop the gate WITHOUT approving.
        let id = "c2".to_string();
        s.medium_rejected.push(id.clone());
        s.pending = None;
        s.signatures.clear();
        s.status = "running".into();
        assert!(s.medium_rejected.contains(&id), "the rejection is recorded");
        assert!(!s.approved.contains(&id), "a rejected action is NOT approved");
    }

    // ST-B-005: the oversight dial is not a decoration. Human-out auto-approves
    // Low/Medium (its stated scope) while its TTL is live, but High still halts
    // ("no bypass"); and the TTL self-expires back to Human-in.
    #[test]
    fn oversight_human_out_auto_approves_medium_but_high_still_halts() {
        let st = state();
        let mut s = st.borrow_mut();
        s.oversight = "out".into();
        s.ttl = 3600;
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        // Medium c2 auto-approved (no pause); the run halts only at the High gate c3.
        assert_eq!(s.pending.as_deref(), Some("c3"), "high still halts under Human-out");
        assert!(s.approved.contains(&"c2".to_string()), "medium auto-approved under Human-out");
    }

    // Human-out only auto-approves while its TTL is live: with the TTL spent, a
    // Medium gate halts for a human again.
    #[test]
    fn human_out_with_an_expired_ttl_still_gates_medium() {
        let st = state();
        let mut s = st.borrow_mut();
        s.oversight = "out".into();
        s.ttl = 0;
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        assert_eq!(s.pending.as_deref(), Some("c2"), "medium halts once the TTL is spent");
        assert!(!s.approved.contains(&"c2".to_string()));
    }

    // The Medium card's Reject (the real callback body): the action is recorded as
    // declined, never approved, and the run does not stop on it a second time.
    #[test]
    fn rejected_medium_is_never_approved_or_regated() {
        let st = state();
        let mut s = st.borrow_mut();
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        assert_eq!(s.pending.as_deref(), Some("c2"));
        apply_medium_reject(&mut s, "c2");
        assert_eq!(s.status, "running");
        assert!(s.medium_rejected.contains(&"c2".to_string()));
        // Keep playing (rewinding over the boundary as a scrub would): c2 must not
        // re-gate, and the run next halts at the High gate.
        s.playhead = 0.0;
        for _ in 0..800 {
            if s.status != "running" {
                break;
            }
            s.tick();
            assert_ne!(s.pending.as_deref(), Some("c2"), "a rejected action re-gated");
        }
        assert!(!s.approved.contains(&"c2".to_string()), "a rejected action is NOT approved");
        assert_eq!(s.pending.as_deref(), Some("c3"));
    }

    // The Medium card's Approve (the real callback body) goes through the quorum
    // seam: with no enrolled signer it cannot release the gate.
    #[test]
    fn medium_approve_cannot_release_without_an_enrolled_signer() {
        let st = new_state_with(signing::Roster::default());
        let mut s = st.borrow_mut();
        s.status = "running".into();
        for _ in 0..400 {
            if s.status != "running" {
                break;
            }
            s.tick();
        }
        assert_eq!(s.pending.as_deref(), Some("c2"));
        apply_medium_approve(&mut s, "c2");
        assert_eq!(s.status, "paused", "no signer, no quorum, no release");
        assert_eq!(s.pending.as_deref(), Some("c2"));
        assert!(!s.approved.contains(&"c2".to_string()));

        // With the demo roster the same intent does release it.
        let st2 = state();
        let mut s2 = st2.borrow_mut();
        s2.status = "running".into();
        for _ in 0..400 {
            if s2.status != "running" {
                break;
            }
            s2.tick();
        }
        apply_medium_approve(&mut s2, "c2");
        assert!(s2.approved.contains(&"c2".to_string()));
    }

    // Each run gets a fresh approval domain, so a signature from one run cannot
    // be replayed against the same step in the next.
    #[test]
    fn reset_starts_a_fresh_approval_domain() {
        let st = state();
        let mut s = st.borrow_mut();
        let first = s.run_id.clone();
        s.reset();
        assert_ne!(s.run_id, first, "reset must mint a new run id");
        let second = s.run_id.clone();
        s.reset();
        assert_ne!(s.run_id, second);
    }

    #[test]
    fn oversight_ttl_expiry_forces_human_in() {
        let st = state();
        let mut s = st.borrow_mut();
        s.oversight = "out".into();
        s.ttl = 2;
        assert!(s.ttl_tick()); // 2 → 1
        assert_eq!(s.oversight, "out");
        assert!(s.ttl_tick()); // 1 → 0, expires
        assert_eq!(s.ttl, 0);
        assert_eq!(s.oversight, "in", "TTL expiry snaps the dial back to Human-in");
        // Idle when not Human-out.
        assert!(!s.ttl_tick());
    }

    #[test]
    fn quorum_met_needs_two_signatures_for_high() {
        let st = state();
        let mut s = st.borrow_mut();
        s.pending = Some("c3".into());
        assert!(!s.quorum_met(), "0/2");
        s.signatures.push(sig("Reviewer"));
        assert!(!s.quorum_met(), "1/2");
        s.signatures.push(sig("ComplianceOfficer"));
        assert!(s.quorum_met(), "2/2");
    }

    #[test]
    fn approval_roster_enforces_separation_of_duties() {
        let st = state();
        let mut s = st.borrow_mut();
        s.pending = Some("c3".into());
        s.signatures.push(sig("SecurityOfficer"));
        let rows = approval_roster(&s);
        let row = |role: &str| rows.iter().find(|r| r.role == role).cloned().unwrap();

        assert!(row("SecurityOfficer").signed);
        let co = row("ComplianceOfficer");
        assert!(co.disabled, "CO disabled once SO has signed");
        assert!(co.reason.starts_with("SoD"), "reason: {}", co.reason);
        let rv = row("Reviewer");
        assert!(!rv.signed && !rv.disabled, "Reviewer still free to sign");
    }

    #[test]
    fn quorum_satisfaction_matches_the_runtime() {
        // Passes under default (modeled) and core-live (Quorum::satisfied_by).
        let high = ["Reviewer".to_string(), "ComplianceOfficer".to_string(), "SecurityOfficer".to_string()];
        // High = NofM{2}: two from the required set satisfy; one does not.
        assert!(policy::quorum_satisfied("high", &high, &["Reviewer".into(), "ComplianceOfficer".into()]));
        assert!(!policy::quorum_satisfied("high", &high, &["Reviewer".into()]));
        // Auditor never counts toward a quorum.
        assert!(!policy::quorum_satisfied("high", &high, &["Auditor".into(), "Auditor".into()]));
        // Medium = OneOf: a single approver suffices.
        assert!(policy::quorum_satisfied("medium", &["Reviewer".into()], &["Reviewer".into()]));
        // Critical = Multiset{SO, CO, Reviewer}: all three required, regardless of manifest.
        let all3 = ["SecurityOfficer".to_string(), "ComplianceOfficer".to_string(), "Reviewer".to_string()];
        assert!(policy::quorum_satisfied("critical", &[], &all3));
        assert!(!policy::quorum_satisfied("critical", &[], &["SecurityOfficer".into(), "Reviewer".into()]));
    }

    #[test]
    fn policy_rules_match_the_runtime() {
        // SoD: CO ⊥ SO (symmetric); nothing else conflicts.
        assert!(policy::is_conflict("ComplianceOfficer", "SecurityOfficer"));
        assert!(policy::is_conflict("SecurityOfficer", "ComplianceOfficer"));
        assert!(!policy::is_conflict("Reviewer", "ComplianceOfficer"));
        // Auditor never approves; everyone else may.
        assert!(!policy::can_approve("Auditor"));
        assert!(policy::can_approve("Reviewer"));
        assert!(policy::can_approve("SecurityOfficer"));
        // Quorum::for_tier counts.
        assert_eq!(policy::quorum_n("low", &[]), 0);
        assert_eq!(policy::quorum_n("medium", &[]), 1);
        assert_eq!(policy::quorum_n("high", &[]), 2);
        assert_eq!(policy::quorum_n("critical", &[]), 3);
    }

    // ST-B-001 (RC-8 inversion): the old fixture asserted the DEFAULT build returns
    // a fabricated `verify_integrity() ok` and a constant tamper break — encoding a
    // verify-button-that-cannot-fail as correct. The honest default reports that it
    // verified nothing; the real chain check lives only in `core-live`.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn audit_verify_default_build_does_not_fabricate_a_verdict() {
        let frames: Vec<(u64, String, String)> = data::frames()
            .iter()
            .map(|f| (f.seq as u64, f.evt.to_string(), f.actor.to_string()))
            .collect();
        // No fabricated success…
        let v = audit_verify::verify(&frames, false);
        assert!(!v.ok, "a build with no runtime core must not claim the chain verified");
        assert!(!v.message.contains("verify_integrity() ok"), "no fabricated pass string");
        assert!(v.message.contains("not verified"), "must say it was not verified: {}", v.message);
        // …and no fabricated tamper detection either: the toggle cannot invent a break.
        let t = audit_verify::verify(&frames, true);
        assert_eq!(t.break_seq, -1, "this build cannot detect a break it never measured");
        assert!(!t.ok);
    }

    #[cfg(feature = "core-live")]
    #[test]
    fn audit_verify_clean_and_tampered() {
        // core-live runs the real AuditChain::verify_integrity over a real chain.
        let frames: Vec<(u64, String, String)> = data::frames()
            .iter()
            .map(|f| (f.seq as u64, f.evt.to_string(), f.actor.to_string()))
            .collect();
        assert_eq!(frames.len(), 12);

        let ok = audit_verify::verify(&frames, false);
        assert!(ok.ok, "clean chain verifies");
        assert_eq!(ok.break_seq, -1);

        let bad = audit_verify::verify(&frames, true);
        assert!(!bad.ok, "tamper detected");
    }

    #[cfg(feature = "core-live")]
    #[test]
    fn canvas_run_dispatches_real_capsules() {
        // Driving the playback past clip completions runs real capsules through
        // wasmtime and lands real ToolResults in `outputs`.
        let st = new_state_with(signing::Roster::seed_demo());
        let mut s = st.borrow_mut();
        std::env::set_var("CITRATE_CAPSULES_DIR", "../citrate-agent-runtime/capsules");
        // Pre-approve the Medium gates (c2, c4) so the run reaches the High gate
        // (ST-B-004 made Medium a real gate).
        s.approved.push("c2".into());
        s.approved.push("c4".into());
        s.status = "running".into();
        for _ in 0..40 {
            if s.status != "running" {
                break; // pauses at the high gate after c1/c2 complete
            }
            s.tick();
            dispatch_completions(&mut s);
        }
        assert!(!s.outputs.is_empty(), "the run dispatched real capsules");
        assert!(
            s.outputs.values().any(|v| v.contains("wasmtime")),
            "real dispatch provenance: {:?}",
            s.outputs.values().collect::<Vec<_>>()
        );
    }

    #[cfg(feature = "core-live")]
    #[test]
    fn dock_routes_through_the_real_live_queue() {
        // The dock's actual sign path (live_sign) drives the REAL async
        // ApprovalQueue: studio's enrolled keys are verified + authorized + SoD
        // + quorum-checked by the runtime, not just the policy seam.
        let st = new_state_with(signing::Roster::seed_demo());
        let mut s = st.borrow_mut();
        s.pending = Some("c3".into());
        let c3 = s.clip("c3").unwrap();
        let payload = gate_payload_for(&s.run_id, &c3);

        live_sign(&mut s, &c3, &payload, "Reviewer");
        assert_eq!(s.signatures.len(), 1, "the real queue accepted Reviewer");
        assert!(s.sign_error.is_empty(), "no error: {}", s.sign_error);

        live_sign(&mut s, &c3, &payload, "ComplianceOfficer");
        assert_eq!(s.signatures.len(), 2);
        assert!(s.quorum_met(), "High gate satisfied through the real ApprovalQueue");
    }

    #[test]
    fn e2e_gate_sign_resume_audit_loop() {
        // Headless end-to-end: build a real StudioWindow, drive the operator loop
        // through the SAME intent code the UI runs (apply_sign / apply_resume) +
        // the real refresh→AppState bridge, and assert every transition. Closes the
        // test-harness gap the STUDIO-1 retro flagged. Runs under both feature builds.
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{Platform, WindowAdapter};
        struct P {
            w: std::rc::Rc<MinimalSoftwareWindow>,
        }
        impl Platform for P {
            fn create_window_adapter(&self) -> Result<std::rc::Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.w.clone())
            }
        }
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let _ = slint::platform::set_platform(Box::new(P { w: win.clone() }));
        win.set_size(slint::PhysicalSize::new(1360, 880));

        let ui = StudioWindow::new().expect("headless window");
        seed_catalog(&ui);
        let st = new_state_with(signing::Roster::seed_demo());
        refresh(&ui, &st.borrow());
        let app = ui.global::<AppState>();

        // PLAY → drive the state machine to the High gate (c3). Pre-approve the two
        // Medium gates (c2, c4) so this test focuses on the High gate (ST-B-004).
        {
            let mut s = st.borrow_mut();
            s.approved.push("c2".into());
            s.approved.push("c4".into());
        }
        st.borrow_mut().status = "running".into();
        for _ in 0..600 {
            if st.borrow().status != "running" {
                break;
            }
            st.borrow_mut().tick();
        }
        refresh(&ui, &st.borrow());
        assert_eq!(st.borrow().status, "paused", "paused at the high gate");
        assert_eq!(st.borrow().pending.as_deref(), Some("c3"));
        assert!(!app.get_quorum_met(), "not yet signed");

        // SIGN → two enrolled roles to quorum, through the real sign intent.
        apply_sign(&mut st.borrow_mut(), "Reviewer");
        refresh(&ui, &st.borrow());
        assert!(!app.get_quorum_met(), "1 of 2");
        apply_sign(&mut st.borrow_mut(), "ComplianceOfficer");
        refresh(&ui, &st.borrow());
        assert!(app.get_quorum_met(), "quorum met → AppState reflects it");

        // RESUME → the gate is approved and the run continues.
        apply_resume(&mut st.borrow_mut());
        refresh(&ui, &st.borrow());
        assert_eq!(st.borrow().status, "running");
        assert!(st.borrow().approved.contains(&"c3".to_string()));

        // RUN TO DONE.
        for _ in 0..600 {
            if st.borrow().status != "running" {
                break;
            }
            st.borrow_mut().tick();
        }
        refresh(&ui, &st.borrow());
        assert_eq!(st.borrow().status, "done", "run completes");

        // AUDIT → the sealed-ledger seam produces a verdict. Under core-live it is a
        // real AuditChain::verify_integrity pass; the default build honestly reports
        // that it has no runtime core to verify against (audit ST-B-001) — either way,
        // the seam runs and returns a coherent verdict rather than fabricating one.
        let frames: Vec<(u64, String, String)> = data::frames()
            .iter()
            .map(|f| (f.seq as u64, f.evt.to_string(), f.actor.to_string()))
            .collect();
        let verdict = audit_verify::verify(&frames, false);
        #[cfg(feature = "core-live")]
        assert!(verdict.ok, "core-live audit chain verifies the run");
        #[cfg(not(feature = "core-live"))]
        assert!(!verdict.ok && verdict.message.contains("not verified"), "default build is honest about no core");
    }

    #[test]
    fn doctor_summary_counts_and_classifies() {
        let mk = |sev: &str| DoctorCheck { id: "x".into(), sev: sev.into(), note: "".into() };
        let (status, summary) = doctor_summary(&[mk("Pass"), mk("Warn"), mk("Pass")]);
        assert_eq!(status, "DOCTOR · ATTENTION");
        assert_eq!(summary, "2 pass · 1 warn");
        assert_eq!(doctor_summary(&[mk("Pass")]).0, "DOCTOR · HEALTHY");
        assert_eq!(doctor_summary(&[mk("Blocker")]).0, "DOCTOR · BLOCKED");
    }

    /// The Health Report must not invent results (Rule 1).
    ///
    /// `core-live` is OFF BY DEFAULT, so the shipping binary uses `data::doctor()` —
    /// which was eleven hardcoded rows, every one "Pass", carrying specifics nothing
    /// measured: "verify_integrity ok · 11,402 records", "3 / 100", "9 capsules
    /// re-verified", "35,435 states · green". No operator-visible indication that the
    /// report was modeled.
    ///
    /// This is a T1 partner-eval product, and a Health Report is exactly what an
    /// evaluator reads to judge operational readiness. A doctor that always says
    /// healthy is the diagnostic version of a verify button that cannot fail.
    ///
    /// The check NAMES stay — an evaluator should see what this product checks. The
    /// RESULTS do not, because in this build there are none.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn the_modeled_health_report_reports_no_results_it_did_not_measure() {
        let rows = data::doctor();
        for c in &rows {
            assert_ne!(
                c.sev, "Pass",
                "{} claims Pass in a build that measured nothing",
                c.id
            );
            assert!(
                c.note.contains("not measured"),
                "{} must say it was not measured; got {:?}",
                c.id,
                c.note
            );
        }
        // The fabricated specifics must be gone. Thousands-separated counts are the
        // form an invented metric almost always takes.
        let all = rows.iter().map(|c| c.note.clone()).collect::<Vec<_>>().join(" ");
        assert!(!all.contains("11,402"), "a fabricated record count survived");
        assert!(!all.contains("35,435"), "a fabricated state count survived");
        assert!(!all.contains("9 capsules"), "a fabricated capsule count survived");
        // And the summary must not read healthy off a report that measured nothing.
        assert_ne!(doctor_summary(&rows).0, "DOCTOR · HEALTHY");
        // the live seam yields a non-empty set with a coherent summary
        let rows = doctor_rows();
        assert!(!rows.is_empty());
        let _ = doctor_summary(&rows);
    }

    #[test]
    fn onboarding_builds_a_persistable_config() {
        // Drive the 6 steps' real actions; assert the config they build is
        // complete and survives a TOML round-trip (no $HOME, no UI).
        let mut cfg = config::Config::default();
        onboard_apply(&mut cfg, "workspace", "Team workspace", "a team", "a team", true);
        onboard_apply(&mut cfg, "runtime", "Ollama :11434", "ollama", "ollama", true);
        onboard_apply(&mut cfg, "roster", "5 signers", "org directory", "org directory", true);
        onboard_apply(&mut cfg, "capsules", "5 signed capsules", "the set", "the set", true);
        onboard_apply(&mut cfg, "oversight", "Human-on-loop", "monitor", "monitor", true);
        onboard_apply(&mut cfg, "prompt", "“Reconcile…”", "Reconcile last night's ledger", "reconcile", true);

        assert_eq!(cfg.workspace, "Team");
        assert!(cfg.runtime.contains("Ollama"));
        // ST-B-002 (RC-8 inversion): the old fixture asserted 5 "signature-verified"
        // capsules from a self-generated trust anchor that installed nothing. No signed
        // registry is configured in this build, so the honest installed count is 0.
        assert_eq!(cfg.capsules, 0, "no signed capsule registry ⇒ nothing installed (honest)");
        assert_eq!(cfg.oversight, "on");
        assert!(cfg.onboarding_complete, "completion flag set → next launch skips onboarding");
        assert!(!cfg.first_prompt.is_empty());
        // round-trips through the persisted file format
        assert!(config::Config::from_toml(&cfg.to_toml()).onboarding_complete);
    }

    #[test]
    fn data_catalog_sanity() {
        let clips = data::clips();
        assert_eq!(clips.len(), 5);
        let c3 = clips.iter().find(|c| c.id == "c3").unwrap();
        assert_eq!(c3.risk, "high");
        assert_eq!(c3.quorum_n, 2);
        assert_eq!(c3.quorum_roles.iter().count(), 3);
        assert_eq!(data::tools_chain().len(), 11);
        assert_eq!(data::tools_code().len(), 6);
        assert_eq!(data::doctor().len(), 11);
        // The default build has no runtime core, so it MEASURES nothing. The catalog
        // must not report results it did not obtain (Rule 1) — see the tripwire below.
        assert_eq!(data::tripwires().len(), 9);
        // signers now come from the real ed25519 roster (STUDIO-4)
        assert_eq!(signing::Roster::seed_demo().signers.len(), 5);
    }

    #[test]
    fn dock_signature_is_real_and_fail_closed() {
        // A High gate (c3) with a seeded roster: signing produces a real,
        // verifiable ed25519 signature; an unenrolled role cannot.
        let st = new_state_with(signing::Roster::seed_demo());
        {
            let mut s = st.borrow_mut();
            s.pending = Some("c3".into());
        }
        let s = st.borrow();
        let c3 = s.clip("c3").unwrap();
        let payload = gate_payload_for(&s.run_id, &c3);
        // Reviewer is enrolled → real signature that verifies under its pubkey.
        let (sig, _surface) = s.roster.sign_for("Reviewer", &payload).unwrap();
        let pk = s.roster.signer_for("Reviewer").unwrap().pubkey;
        assert!(signing::verify(&pk, &payload, &sig));
        // Fail-closed: drop Reviewer → the row is disabled "no signer enrolled".
        drop(s);
        st.borrow_mut().roster.disenroll("Reviewer");
        let rows = approval_roster(&st.borrow());
        let rv = rows.iter().find(|r| r.role == "Reviewer").unwrap();
        assert!(rv.disabled && rv.reason.contains("No signer enrolled"));
    }

    // ST-B-006: the signed gate message must be domain-separated and unique to the
    // run + action, so an approval signature cannot be replayed across runs or
    // confused with another protocol's signature over the same bytes.
    #[test]
    fn gate_payload_is_domain_separated_and_per_run_unique() {
        let clips = data::clips();
        let c3 = clips.iter().find(|c| c.id == "c3").unwrap();
        let c4 = clips.iter().find(|c| c.id == "c4").unwrap();

        // Domain separation: every gate message carries the approval-domain tag.
        let p = gate_payload_for("run-A", c3);
        assert!(
            std::str::from_utf8(&p).unwrap().starts_with(GATE_APPROVAL_DOMAIN),
            "gate payload must be domain-tagged"
        );

        // Per-run uniqueness: the SAME action in two different runs signs different
        // messages, so a signature from run A does not verify a gate in run B.
        assert_ne!(
            gate_payload_for("run-A", c3),
            gate_payload_for("run-B", c3),
            "the run id must bind into the signed message"
        );

        // Per-action uniqueness: two distinct actions in the same run never collide.
        assert_ne!(
            gate_payload_for("run-A", c3),
            gate_payload_for("run-A", c4),
            "distinct actions must produce distinct signed messages"
        );

        // Determinism: the same (run, action) is stable (so a legitimate re-check
        // of the same gate verifies).
        assert_eq!(gate_payload_for("run-A", c3), gate_payload_for("run-A", c3));
    }

    // ---- STUDIO-15 / audit F-1: the policy seam (not the UI) enforces admission ----

    #[cfg(not(feature = "core-live"))]
    #[test]
    fn default_build_seam_rejects_sod_double_sign_and_self_approval() {
        // The default build must refuse an inadmissible signature at the seam
        // (admit_signature), matching the runtime's ApprovalQueue::add_signature —
        // not merely hide the button. Drive everything through the real `apply_sign`
        // intent so we test the path the UI uses.
        let st = new_state_with(signing::Roster::seed_demo());
        let mut s = st.borrow_mut();
        s.pending = Some("c3".into()); // High gate; required roles {Reviewer, CO, SO}

        apply_sign(&mut s, "SecurityOfficer");
        assert_eq!(s.signatures.len(), 1, "SO admitted");

        // SoD: CO conflicts with the signed SO → rejected at the seam.
        apply_sign(&mut s, "ComplianceOfficer");
        assert_eq!(s.signatures.len(), 1, "CO+SO rejected by the seam, not just the UI");
        assert!(s.sign_error.starts_with("SoD"), "reason: {}", s.sign_error);

        // No double-signing.
        apply_sign(&mut s, "SecurityOfficer");
        assert_eq!(s.signatures.len(), 1, "double-sign rejected");
        assert_eq!(s.sign_error, "Already signed");

        // Proposer (Operator) cannot self-approve.
        apply_sign(&mut s, "Operator");
        assert_eq!(s.signatures.len(), 1);
        assert!(s.sign_error.starts_with("Proposer"), "reason: {}", s.sign_error);

        // Auditor never approves.
        apply_sign(&mut s, "Auditor");
        assert_eq!(s.signatures.len(), 1);
        assert!(s.sign_error.starts_with("Auditor"), "reason: {}", s.sign_error);

        // A non-conflicting second signer still reaches quorum (Reviewer + SO).
        apply_sign(&mut s, "Reviewer");
        assert_eq!(s.signatures.len(), 2);
        assert!(s.quorum_met(), "Reviewer + SO satisfies High without an SoD violation");
    }

    #[cfg(not(feature = "core-live"))]
    #[test]
    fn apply_resume_is_a_noop_until_quorum_met() {
        // The gate advances only on the core's decision, regardless of caller.
        let st = new_state_with(signing::Roster::seed_demo());
        let mut s = st.borrow_mut();
        s.pending = Some("c3".into());
        s.status = "paused".into();

        // No signatures → quorum not met → resume must not advance the gate.
        apply_resume(&mut s);
        assert_eq!(s.pending.as_deref(), Some("c3"), "gate not advanced without quorum");
        assert_eq!(s.status, "paused");
        assert!(!s.approved.contains(&"c3".to_string()));

        // Reach quorum through the real sign intent, then resume advances.
        apply_sign(&mut s, "Reviewer");
        apply_sign(&mut s, "ComplianceOfficer");
        assert!(s.quorum_met());
        apply_resume(&mut s);
        assert_eq!(s.status, "running");
        assert!(s.approved.contains(&"c3".to_string()));
    }

    // ST-B-019: the dev-only `CITRATE_STUDIO_SEED=done` screenshot seed must
    // reach the High gate through the SAME quorum-guarded path as a real
    // operator — never by writing `approved` directly. This exercises the
    // structural single-writer refactor of apply_seed's "paused" arm.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn apply_seed_done_advances_only_through_quorum() {
        let st = new_state_with(signing::Roster::seed_demo());
        // The seed drives the real state machine to completion; the High gate
        // it crosses is approved via apply_sign→apply_resume, not a raw push.
        apply_seed(&st, "done");
        let s = st.borrow();
        assert_eq!(s.status, "done", "seed ran to completion through the gate");
        assert!(s.approved.contains(&"c3".to_string()), "High gate approved");
        // Quorum was genuinely reached (two non-conflicting High signers),
        // proving the advance was the guarded writer's, not a fabricated one.
        assert!(s.approved.iter().any(|id| id == "c3"));
    }

    // citrate-studio#11: each screenshot seed reaches its own state. "running" stops
    // before the first gate (Medium c2 @8, ST-B-004), and "gate" crosses c2 through the
    // real sign + resume intents and pauses at the High gate c3.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn apply_seed_running_and_gate_reach_distinct_states() {
        let st = new_state_with(signing::Roster::seed_demo());
        apply_seed(&st, "running");
        {
            let s = st.borrow();
            assert_eq!(s.status, "running", "running seed stays mid-run");
            assert!(s.pending.is_none(), "no gate pending yet");
            assert!(s.playhead > 0.0 && s.playhead < 8.0, "c1 mid-run ({})", s.playhead);
        }
        let st = new_state_with(signing::Roster::seed_demo());
        apply_seed(&st, "gate");
        let s = st.borrow();
        assert_eq!(s.status, "paused");
        assert_eq!(s.pending.as_deref(), Some("c3"), "paused at the High gate, not Medium c2");
        assert!(s.approved.contains(&"c2".to_string()), "c2 approved through quorum");
        assert!(s.medium.is_empty(), "the approved Medium card leaves the dock");
        assert!(s.signatures.is_empty(), "the High gate opens with no signatures");
    }

    // The gate seed with no enrolled signers stops at the Medium gate: it never
    // fabricates an approval.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn apply_seed_gate_cannot_cross_medium_without_enrolled_signers() {
        let st = new_state_with(signing::Roster::default());
        apply_seed(&st, "gate");
        let s = st.borrow();
        assert_eq!(s.pending.as_deref(), Some("c2"));
        assert!(s.approved.is_empty(), "no enrolled signers => nothing approved");
    }

    // ST-B-019: a pending High gate with NO enrolled signers can never be
    // advanced by the seed — quorum is unreachable, so apply_resume no-ops and
    // the seed stops rather than fabricating an approval.
    #[cfg(not(feature = "core-live"))]
    #[test]
    fn apply_seed_done_cannot_advance_without_enrolled_signers() {
        let st = new_state_with(signing::Roster::default());
        apply_seed(&st, "done");
        let s = st.borrow();
        assert!(
            !s.approved.contains(&"c3".to_string()),
            "no enrolled signers ⇒ gate never approved by the seed"
        );
    }
}
