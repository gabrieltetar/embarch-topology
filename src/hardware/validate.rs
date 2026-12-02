//! Live board-identity validation — formerly `embarch-core`'s own
//! `board_gate.rs` (`embarch-core` decision 22). One implementation,
//! multiple call sites (decision 8): `embarch-core`'s
//! `hardware::flash`/`reset` and `study.rs`'s dev-bench handshake call
//! exactly the functions here, and so does `embarch-topology`'s own CLI —
//! there is no second, independently-reasoned copy of this logic anywhere in
//! the suite to disagree with it.
//! (The local web UI this crate's binary used to also serve is retired,
//! 2026-08-24 — decision 5.)
//!
//! Fails closed in every branch — an unenrolled or now-mismatched probe
//! blocks the operation entirely, never a guess. **Every constructed
//! [`TopologyMismatch`] is durably logged** (`alert.rs`) before the
//! structured error is even returned, so the record exists regardless of
//! what the caller does with the `Err` it gets back — that is decision 12's
//! claim, and it holds. **As of decision 34, that is every failure point in
//! this gate, not just two of seven.** `validate_known_timed` used to return
//! a plain, un-logged, non-downcastable `anyhow::Error` from its
//! probe-open, `check_target_powered`, `attach`, core-select and
//! hardware-ID-read steps, distinct from the two branches that already
//! called [`raise`] (probe absent from `Lister::list_all()`, and a
//! hardware-ID compare that doesn't match). All seven now call [`raise`],
//! each with a `reason` naming which step failed and why — an unpowered
//! board, a busy or permission-denied probe, and a hardware-ID mismatch are
//! different facts and read as different facts in the log. **What this does
//! not yet give a caller a structural way to tell apart:** every one of the
//! five newly-routed failures sets `live_hardware_id: None`, the same value
//! the pre-existing "probe not enumerated at all" branch sets — so
//! `embarch-core`'s current binary `kind` classifier
//! (`"not_attached"` vs `"mismatch"`, that crate's decision 59) will read an
//! attached-but-stuck probe as `"not_attached"` too. Decision 34 records
//! that as a known, deliberately out-of-scope gap: whether `embarch-core`
//! needs a third `kind` value is that crate's question, not this crate's.
//! The live push that used to accompany the alert log was retired
//! 2026-08-25 (decision 19) — `embarch-ui` polls the same log through
//! `embarch-core`'s `GET /alerts` instead.
//!
//! **What this does not close on its own** (decision 8's own
//! "real gap" note): confirming the enrolled
//! JTAG-capable probe is still attached and matches proves the *debug
//! connection* to a role's chip is genuine. It does not, by itself, prove
//! that some other currently-detected link (`super::port::detect`'s
//! dev-bench serial port, say) is wired to that *same physical chip* rather
//! than a different board that happens to share the role's VID heuristic.
//!
//! **That gap is closed as of 2026-08-25, and this comment used to say it
//! could not be.** It said the fix "would need the link's own protocol to
//! carry a hardware ID (a firmware-level change, outside what this crate can
//! add on its own)" — the first half was exactly right and the second half
//! was the wrong conclusion to draw from it. `embarch-study-designer`'s
//! `HelloAck` now carries dev-bench's self-reported chip ID
//! (`embarch-core` decision 35), and this crate supplies the
//! piece that makes it usable: [`super::compare_self_reported`], which is
//! chip knowledge and therefore belongs here rather than in Core. A
//! firmware protocol change being outside this crate's reach never meant the
//! *comparison* was.
//!
//! `validate_role` itself is unchanged, and still the strongest check
//! available at the moment it runs — it re-verifies the enrolled debug
//! connection every time, which is what `embarch-core`'s dev-bench handshake
//! calls before ever opening the link. What is new is that the handshake now
//! also checks the *other* end against what this returned.

use anyhow::{Context, Result};
use probe_rs::probe::list::Lister;
use probe_rs::Permissions;
use serde::Serialize;

use super::alert::{self, Alert};
use super::enrollment::{self, EnrolledBoard};
use super::hardware_id;

/// One currently-attached debug probe, as `probe-rs` sees it right now —
/// not persisted anywhere, unlike [`EnrolledBoard`]. What the UI/CLI shows a
/// human *before* they enroll, so "plug in only the board you mean to
/// enroll" (this module's own `enroll` error) is something they can check
/// ahead of time rather than discover from a failed submission.
#[derive(Debug, Clone, Serialize)]
pub struct AttachedProbe {
    pub identifier: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial_number: Option<String>,
}

/// No real target this suite has ever run against senses below roughly
/// 1.6V on its normal supply/reference rail (the nRF54L15's own lowest
/// operating voltage) — placeholder-but-concrete, same posture as every
/// other hardware-unvalidated constant in this crate's design doc, chosen
/// to sit comfortably below any real target's operating range while
/// staying well above genuine unpowered leakage/noise (typically well
/// under 0.3V on an open, unpowered pin).
const UNPOWERED_VOLTAGE_THRESHOLD_V: f32 = 1.0;

/// Best-effort early diagnosis for an attach that's about to fail because
/// the board genuinely has no power — the single most common real-world
/// cause behind probe-rs's own generic "target did not respond," confirmed
/// against a real incident (`embarch-core` decision 26).
/// Reads the probe's own sensed target-voltage pin
/// (`Probe::get_target_voltage`) if it has one; not every probe type
/// supports this (`Ok(None)`), in which case — same as a plausible-looking
/// reading — this can't help, and the caller just proceeds to attach
/// normally. Only a suspiciously-low reading short-circuits, with a
/// message naming the actual likely cause up front rather than leaving a
/// human to guess from `attach()`'s own generic ARM/access-port error
/// chain.
pub fn check_target_powered(probe: &mut probe_rs::probe::Probe) -> Result<()> {
    if let Ok(Some(voltage)) = probe.get_target_voltage() {
        if voltage < UNPOWERED_VOLTAGE_THRESHOLD_V {
            anyhow::bail!(
                "target appears unpowered — the probe senses only {voltage:.2}V on its target-\
                 voltage pin, too low for a real supply rail; check the board's power/USB \
                 connection, then retry"
            );
        }
    }
    Ok(())
}

/// Every debug probe `probe-rs` currently enumerates, live — the same
/// enumeration [`enroll`] itself refuses to proceed past more than one of.
pub fn list_attached_probes() -> Vec<AttachedProbe> {
    Lister::new()
        .list_all()
        .into_iter()
        .map(|p| AttachedProbe {
            identifier: p.identifier.clone(),
            vendor_id: p.vendor_id,
            product_id: p.product_id,
            serial_number: p.serial_number.clone(),
        })
        .collect()
}

/// A live check found the enrolled board isn't there, or isn't what was
/// recorded — downcast an `anyhow::Error` from [`validate_role`]/
/// [`validate_serial`] to this to get the structured fields and the
/// fix-it URL (decision 12), the same idiom
/// [`super::port::NotFound`] already established for "no guessing" errors
/// in this crate.
#[derive(Debug)]
pub struct TopologyMismatch {
    pub role: String,
    pub probe_serial: String,
    pub chip: String,
    pub recorded_hardware_id: String,
    /// `None` when the enrolled probe isn't currently attached at all —
    /// not found in `Lister::list_all()` — a mismatch either way, just not
    /// one with a live hardware ID to show. **Also `None`, as of decision
    /// 34, for every step of "open and read the board" that fails before a
    /// live hardware ID is ever obtained** (`.open()`, `check_target_powered`,
    /// `.attach()`, core-select, `hardware_id::read`) — those used to skip
    /// this type entirely (see the module header's history); they now
    /// reach it too, distinguished from each other and from "not attached"
    /// only by `reason`'s text, not by this field. A caller that needs a
    /// structural (not string-parsed) answer to "was the probe even there"
    /// cannot get one from this field alone.
    pub live_hardware_id: Option<String>,
    pub reason: String,
    pub fix_it_url: String,
}

impl std::fmt::Display for TopologyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "topology-mismatch: {} — fix it at {}",
            self.reason, self.fix_it_url
        )
    }
}

impl std::error::Error for TopologyMismatch {}

fn raise(
    known: &EnrolledBoard,
    probe_serial: &str,
    recorded_hardware_id: &str,
    live_hardware_id: Option<String>,
    reason: String,
) -> anyhow::Error {
    let alert = Alert::from_validation(
        known,
        probe_serial.to_string(),
        recorded_hardware_id.to_string(),
        live_hardware_id.clone(),
        reason.clone(),
    );
    if let Err(e) = alert::record(&alert) {
        // A logging failure must never mask the real mismatch underneath it
        // — surface both, but still return the mismatch as the actual error.
        tracing::error!("failed to durably log a topology mismatch: {e:?}");
    }
    anyhow::Error::new(TopologyMismatch {
        role: known.role.clone(),
        probe_serial: probe_serial.to_string(),
        chip: known.chip.clone(),
        recorded_hardware_id: recorded_hardware_id.to_string(),
        live_hardware_id,
        reason,
        fix_it_url: alert::fix_it_url(),
    })
}

/// No board is enrolled under this role (or serial) yet — a normal,
/// expected state (decision 7's "declared facts can be unset"),
/// not a bug. Downcastable so a caller — `embarch-core`'s new `POST
/// /validate` (`embarch-core` decision 28) — can tell it apart from a genuine
/// [`TopologyMismatch`] or an unrelated I/O error and answer with a `404`
/// rather than a `500`, the same "no guessing" idiom [`super::port::NotFound`]
/// already established for this crate's other structured errors.
#[derive(Debug)]
pub struct NotEnrolled {
    pub role: String,
}

impl std::fmt::Display for NotEnrolled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no board enrolled under role '{}' — enroll it first with `embarch-api enroll-probe` (MCP `enroll_probe`) or the UI's \
             Topology tab, with only this board's probe attached",
            self.role
        )
    }
}

impl std::error::Error for NotEnrolled {}

/// The role exists and names a board type, but **no probe is bound to it**
/// (`embarch-ui` decision 45) — so there is nothing to read an identity
/// through. Distinct from [`NotEnrolled`] (the role is not set up at all)
/// and from [`TopologyMismatch`] (something was read and disagreed): this
/// is "the half that would answer has not been declared yet", and a caller
/// that folded it into either of the others would either invent a bench
/// problem or hide a setup step.
#[derive(Debug)]
pub struct NoProbeBound {
    pub role: String,
    /// The board type in the role, so the message can name what is waiting
    /// for a probe rather than just the role.
    pub board: String,
}

impl std::fmt::Display for NoProbeBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let board = if self.board.is_empty() { "no board type" } else { self.board.as_str() };
        write!(
            f,
            "role '{}' holds {} but no probe — drop a probe on it before anything can read its              identity",
            self.role, board
        )
    }
}

impl std::error::Error for NoProbeBound {}

/// A live `validate` call's full result: the enrolled record — whose own
/// `confirmed_at_utc_ms` names *enrolment* time, unmoving until someone
/// re-enrolls — paired with `validated_at_utc_ms`, the instant *this* live
/// check ran and succeeded. Added alongside [`validate_serial`]/
/// [`validate_role`] rather than in place of them (topology decision 26):
/// those two keep returning a bare [`EnrolledBoard`] so `embarch-core`'s
/// existing call sites (`hardware::flash`/`reset`, the dev-bench handshake)
/// go on compiling unchanged — this crate is linked live, in-process, not
/// over the wire, so a signature change here is a same-instant break for
/// every consumer, not a rollout. [`validate_serial_timed`]/
/// [`validate_role_timed`] are the opt-in for a caller that wants the
/// second timestamp, starting with this crate's own CLI.
#[derive(Debug, Clone, Serialize)]
pub struct Validation {
    /// The enrolled record `validate` re-checked. Its own
    /// `confirmed_at_utc_ms` is enrolment time, not this check.
    pub board: EnrolledBoard,
    /// UTC milliseconds since the epoch, read the instant this live check's
    /// hardware-ID compare passed — i.e. *now*, not when the record was
    /// made.
    pub validated_at_utc_ms: u64,
    /// How many times the identity gate halted the core to read the ID (topology/067): 0 when
    /// the core was already halted or the family reads without halting. Added after the
    /// type shipped; `Validation` only serializes, so no payload has to load without it.
    pub halts: u32,
}

fn validate_known_timed(known: EnrolledBoard) -> Result<(EnrolledBoard, u64, u32)> {
    // The probe half, or the reason there is nothing to validate. Both
    // fields are written together by `enroll`, so a row carrying one
    // without the other is hand-edited — named as such rather than
    // defaulted into an empty serial nothing will ever match.
    let (serial, recorded_hardware_id) = match (&known.probe_serial, &known.hardware_id) {
        (Some(serial), Some(id)) => (serial.clone(), id.clone()),
        (None, _) => {
            return Err(anyhow::Error::new(NoProbeBound {
                role: known.role.clone(),
                board: known.name.clone(),
            }))
        }
        (Some(_), None) => {
            return Err(anyhow::Error::new(NoProbeBound {
                role: known.role.clone(),
                board: known.name.clone(),
            })
            .context(
                "the enrollment row has a probe but no recorded hardware ID; re-enrol the role",
            ))
        }
    };
    let lister = Lister::new();
    let probe_info = match lister
        .list_all()
        .into_iter()
        .find(|p| p.serial_number.as_deref() == Some(serial.as_str()))
    {
        Some(p) => p,
        None => {
            return Err(raise(
                &known,
                &serial,
                &recorded_hardware_id,
                None,
                format!(
                    "probe '{}' enrolled as {} is not currently attached",
                    serial, enrolled_as(&known)
                ),
            ))
        }
    };

    let mut probe = match probe_info.open() {
        Ok(probe) => probe,
        Err(e) => {
            return Err(raise(
                &known,
                &serial,
                &recorded_hardware_id,
                None,
                format!(
                    "probe '{}' enrolled as {} is attached but could not be opened ({e}) \
                     — another process may be holding it, the OS may be denying permission, or \
                     it may be a half-wedged debug probe; close other tools that might have it \
                     open, or unplug and replug it, then retry",
                    serial, enrolled_as(&known)
                ),
            ))
        }
    };
    if let Err(e) = check_target_powered(&mut probe) {
        return Err(raise(
            &known,
            &serial,
            &recorded_hardware_id,
            None,
            format!("can't validate {}: {e}", enrolled_as(&known)),
        ));
    }
    let mut session = match super::attach::attach(probe, known.chip.as_str(), Permissions::default()) {
        Ok(session) => session,
        Err(e) => {
            return Err(raise(
                &known,
                &serial,
                &recorded_hardware_id,
                None,
                format!(
                    "probe '{}' enrolled as {} opened but failed to attach to chip '{}' \
                     ({e})",
                    serial, enrolled_as(&known), known.chip
                ),
            ))
        }
    };
    let mut core = match session.core(0) {
        Ok(core) => core,
        Err(e) => {
            return Err(raise(
                &known,
                &serial,
                &recorded_hardware_id,
                None,
                format!(
                    "probe '{}' enrolled as {} attached to chip '{}' but failed to select \
                     core 0 ({e})",
                    serial, enrolled_as(&known), known.chip
                ),
            ))
        }
    };
    let (live_hardware_id, halts) = match hardware_id::read_counted(&mut core, &known.chip) {
        Ok(read) => read,
        Err(e) => {
            return Err(raise(
                &known,
                &serial,
                &recorded_hardware_id,
                None,
                format!(
                    "probe '{}' enrolled as {} attached to chip '{}' but failed to read \
                     its hardware ID ({e})",
                    serial, enrolled_as(&known), known.chip
                ),
            ))
        }
    };
    drop(core);
    drop(session);

    if live_hardware_id != recorded_hardware_id {
        return Err(raise(
            &known,
            &serial,
            &recorded_hardware_id,
            Some(live_hardware_id.clone()),
            format!(
                "probe '{}' is enrolled as {} (chip '{}') with hardware ID '{}', but the \
                 attached chip now reports '{live_hardware_id}' — re-enroll if this is deliberate",
                serial, enrolled_as(&known), known.chip, recorded_hardware_id
            ),
        ));
    }

    // Read *after* the compare above passes — this names the instant the
    // live check succeeded, not when the attach/read attempt merely began.
    let validated_at_utc_ms = enrollment::now_utc_ms();
    Ok((known, validated_at_utc_ms, halts))
}

/// Validate by the probe's own USB serial number — `embarch-core`'s
/// `hardware::flash`/`reset` path, once it has already resolved which
/// attached probe a call means.
pub fn validate_serial(serial: &str) -> Result<EnrolledBoard> {
    validate_serial_timed(serial).map(|v| v.board)
}

/// How a message names what a probe is enrolled as: its role, or for a
/// bench board ([`enrollment::NO_ROLE`], decision 41) the board's name.
fn enrolled_as(known: &EnrolledBoard) -> String {
    if known.role == enrollment::NO_ROLE {
        format!("bench board '{}'", known.name)
    } else {
        format!("role '{}'", known.role)
    }
}

/// Same live check as [`validate_serial`], additionally reporting when it
/// ran (topology decision 26) — see [`Validation`].
pub fn validate_serial_timed(serial: &str) -> Result<Validation> {
    let known = enrollment::find(serial)?.with_context(|| {
        format!(
            "probe '{serial}' is not enrolled — enroll it first with `embarch-api enroll-probe` (MCP \
             `enroll_probe`) or the UI's Topology tab, with only this board's probe attached"
        )
    })?;
    let (board, validated_at_utc_ms, halts) = validate_known_timed(known)?;
    Ok(Validation { board, validated_at_utc_ms, halts })
}

/// The caller asked for one chip and the probe is enrolled against another
/// (topology decision 44): the probe has moved to a board of a different
/// family. Raised by [`check_requested_chip`] **before the probe is
/// opened**, so it never reads as a failed identity read on the old chip's
/// target description. Downcastable like [`TopologyMismatch`]; not an alert,
/// because nothing was read and nothing disagreed about silicon.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestedChipMismatch {
    pub probe_serial: String,
    /// The enrolled row's board name, chip and role (empty for a bench board).
    pub enrolled_name: String,
    pub enrolled_chip: String,
    pub enrolled_role: String,
    pub requested_chip: String,
}

impl std::fmt::Display for RequestedChipMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let as_ = if self.enrolled_role == enrollment::NO_ROLE {
            format!("bench board '{}'", self.enrolled_name)
        } else {
            format!("role '{}' (board '{}')", self.enrolled_role, self.enrolled_name)
        };
        write!(
            f,
            "chip-mismatch: probe '{}' is enrolled as {} with chip '{}', but this call is for chip \
             '{}' — the probe has probably moved to another board. Nothing was attached. Re-enroll \
             this probe (`enroll_probe`, with only it attached) for the new board; that replaces \
             its current row ({}) and displaces any row already holding the role you enroll it \
             under on another probe",
            self.probe_serial, as_, self.enrolled_chip, self.requested_chip, as_
        )
    }
}

impl std::error::Error for RequestedChipMismatch {}

/// Compares the chip a caller asks for with the enrolled row's, by name,
/// ignoring ASCII case and surrounding whitespace (decision 44). Pure: no
/// probe, no store. An empty name on either side is "not declared" and
/// passes, as today — the identity gate still decides.
pub fn check_requested_chip(
    known: &EnrolledBoard,
    requested_chip: &str,
) -> std::result::Result<(), RequestedChipMismatch> {
    let (enrolled, requested) = (known.chip.trim(), requested_chip.trim());
    if enrolled.is_empty() || requested.is_empty() || enrolled.eq_ignore_ascii_case(requested) {
        return Ok(());
    }
    Err(RequestedChipMismatch {
        probe_serial: known.probe_serial.clone().unwrap_or_default(),
        enrolled_name: known.name.clone(),
        enrolled_chip: known.chip.clone(),
        enrolled_role: known.role.clone(),
        requested_chip: requested_chip.to_string(),
    })
}

/// [`validate_serial_timed`] preceded by [`check_requested_chip`]: the
/// enrolled row is found, the requested chip compared, and only then is the
/// probe opened. Additive — `validate_serial*` keep their signature and
/// meaning (decision 44).
pub fn validate_serial_for_chip(serial: &str, requested_chip: &str) -> Result<Validation> {
    let known = enrollment::find(serial)?.with_context(|| {
        format!(
            "probe '{serial}' is not enrolled — enroll it first with `embarch-api enroll-probe` (MCP \
             `enroll_probe`) or the UI's Topology tab, with only this board's probe attached"
        )
    })?;
    check_requested_chip(&known, requested_chip).map_err(anyhow::Error::new)?;
    let (board, validated_at_utc_ms, halts) = validate_known_timed(known)?;
    Ok(Validation { board, validated_at_utc_ms, halts })
}

/// Validate by enrollment `role` rather than by serial — for a link that
/// isn't itself a probe-rs-recognized debug probe at all (dev-bench's UART
/// bridge chip; see `super::port`'s own doc comment). `embarch-core`'s
/// dev-bench handshake calls this before ever opening the link.
pub fn validate_role(role: &str) -> Result<EnrolledBoard> {
    validate_role_timed(role).map(|v| v.board)
}

/// Same live check as [`validate_role`], additionally reporting when it ran
/// (topology decision 26) — see [`Validation`].
pub fn validate_role_timed(role: &str) -> Result<Validation> {
    let known = enrollment::find_by_role(role)?
        .ok_or_else(|| anyhow::Error::new(NotEnrolled { role: role.to_string() }))?;
    let (board, validated_at_utc_ms, halts) = validate_known_timed(known)?;
    Ok(Validation { board, validated_at_utc_ms, halts })
}

/// The rule both [`enroll`] below and `embarch-core::resolve_probe`
/// (`embarch-core/src/hardware.rs`) apply to pick one attached debug probe
/// out of everything `probe-rs` currently enumerates: an explicit
/// `probe_serial` finds that one probe or fails naming it; omitted, exactly
/// one attached probe is required — the only sane default when there is no
/// other way to tell which one a caller means.
///
/// Takes the already-enumerated list rather than calling [`Lister`] itself
/// (topology decision 33) — the difference between a rule that can have a
/// unit test and one that cannot, since neither of the two copies this
/// reconciles was testable before. `action` is a present-tense verb naming
/// what the caller is about to do with the picked probe (`"enroll"`,
/// `"flash"`, `"reset"`, …): it appears in the multi-probe refusal below, so
/// a caller keeps its own flavor of that message without a second copy of
/// this function — decision 33's own note on why one fixed wording did not
/// win outright.
///
/// Zero probes is checked first and unconditionally, ahead of the serial
/// lookup: it is a stronger, more specific diagnosis than "no probe matches
/// that serial" regardless of whether a serial was given, and it is the one
/// case worth naming the likely cause of (a real incident behind the usbipd
/// hint — decision 33). A serial that was given but not found is echoed
/// back either way, so the caller isn't left guessing which case fired.
pub fn select_probe(
    probes: Vec<probe_rs::probe::DebugProbeInfo>,
    probe_serial: Option<&str>,
    action: &str,
) -> Result<probe_rs::probe::DebugProbeInfo> {
    if probes.is_empty() {
        return Err(match probe_serial {
            Some(wanted) => anyhow::anyhow!(
                "no debug probe found (looking for serial '{wanted}') — check the USB \
                 connection (and usbipd attach, if Core is on a Pi and the probe is elsewhere)"
            ),
            None => anyhow::anyhow!(
                "no debug probe found — check the USB connection (and usbipd attach, if Core \
                 is on a Pi and the probe is elsewhere)"
            ),
        });
    }

    if let Some(wanted) = probe_serial {
        return probes.into_iter().find(|p| p.serial_number.as_deref() == Some(wanted)).ok_or_else(|| {
            anyhow::anyhow!("no attached probe with serial '{wanted}' — is it still plugged in?")
        });
    }

    if probes.len() > 1 {
        let known: Vec<String> = probes
            .iter()
            .map(|p| format!("{} (serial={:?})", p.identifier, p.serial_number))
            .collect();
        anyhow::bail!(
            "{action} requires exactly one debug probe attached ({} seen) — plug in only the \
             board you mean to {action}, or specify which probe by serial. Attached probes: \
             {known:?}",
            probes.len()
        );
    }

    Ok(probes.into_iter().next().expect("checked len == 1 above"))
}

/// `enroll_probe`'s implementation (`embarch-api`'s MCP tool of the same
/// name, via `POST /probes/enroll`): attaches as `chip`, reads its live
/// hardware ID, and records the association — overwriting any prior entry
/// for the same probe serial.
///
/// `probe_serial`, when given, selects which of possibly-several currently-
/// attached probes to enroll — the same disambiguation shape `embarch-
/// core`'s `flash`/`reset` already use (that crate's decision 9), extended
/// here so a human enrolling two visibly-different boards at once (e.g. a
/// J-Link DUT alongside dev-bench's own ESP JTAG) doesn't have to physically
/// isolate them one at a time just to satisfy this function — motivated by
/// `embarch-core`'s own `GET /enroll` page's drag-and-drop UI, since retired
/// in favor of `embarch-ui`'s Enroll surface (`embarch-core` decision 25)
/// (decision 15). Omitted, the original
/// behavior is unchanged: refuses anything but exactly one attached probe,
/// the only sane default when there's no other way to tell which one a
/// caller means.
///
/// **This used to be a hand-copy of `embarch-core::resolve_probe`
/// (`embarch-core/src/hardware.rs`, `pub(crate)`), not a call to it.**
/// The two were one implementation before `embarch-core`
/// decision 22 moved the board-identity gate into this crate; `pub(crate)`
/// cannot cross the crate boundary that move created, so the move silently
/// turned one shared implementation into two independently maintained
/// copies (decision 32). The selection rule became [`select_probe`]
/// above, a `pub` function this crate exposes specifically so
/// `embarch-core` can call it instead of keeping its own copy (decision
/// 33) — and as of `embarch-core` decision 61, it does: `resolve_probe`
/// now enumerates probes itself and delegates to this function, threading
/// its own caller `action` (`"flash"`/`"reset"`) through the same way
/// `enroll` does. **Decision 32 is closed; no selection-rule copy remains
/// in either crate.**
///
/// **This still doesn't — and structurally can't — verify that the probe a
/// human *picked* really is the board they think it is.** Serial number and
/// probe identifier are exactly what a same-probe-type ambiguity (decision
/// 15's own flagged risk: two boards sharing an identical probe type, e.g.
/// two J-Links) leaves nothing to tell apart by. `enroll`'s own live hardware-ID
/// readback below still catches a *wrong chip name* for the picked probe;
/// it can't catch "right chip, wrong physical board" when both boards
/// genuinely are that chip. That case still needs physical isolation — no
/// UI can enroll around it.
pub fn enroll(
    role: &str,
    chip: &str,
    probe_serial: Option<&str>,
    name: &str,
) -> Result<EnrolledBoard> {
    Ok(enroll_reporting(role, chip, probe_serial, name)?.0)
}

/// [`enroll`], also returning what the write displaced or vacated
/// (decision 42), so a caller can report it rather than only the log.
pub fn enroll_reporting(
    role: &str,
    chip: &str,
    probe_serial: Option<&str>,
    name: &str,
) -> Result<(EnrolledBoard, enrollment::Upserted)> {
    let lister = Lister::new();
    let probes = lister.list_all();
    let info = select_probe(probes, probe_serial, "enroll")?;
    let serial = info.serial_number.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "the attached probe ({}) reports no USB serial number — it can't be enrolled \
             without one to key on",
            info.identifier
        )
    })?;

    let mut probe = info.open().context("failed to open the attached debug probe")?;
    check_target_powered(&mut probe).context("can't enroll")?;
    let mut session = super::attach::attach(probe, chip, Permissions::default())
        .with_context(|| format!("failed to attach to '{chip}'"))?;
    let mut core = session.core(0).context("failed to select core 0")?;
    let hardware_id = hardware_id::read(&mut core, chip)?;
    drop(core);
    drop(session);

    // Re-enrolling under the same probe_serial replaces the whole row
    // (`enrollment::upsert`'s own doc comment) — carry over any
    // already-declared link-port facts rather than silently dropping them,
    // since they're independent facts this call has nothing to say about.
    // Keyed on the *probe serial*, deliberately: a role moving to different
    // silicon must NOT inherit them, because they describe the old board's
    // physical USB link and nothing about the new one.
    let prior = enrollment::find(&serial).ok().flatten();
    // And only under the *same role* (decision 42): they describe a role's
    // link, so a probe moving to another role leaves them with the role it
    // left.
    let prior = prior.filter(|b| b.role == role);
    let link_port_serial = prior.as_ref().and_then(|b| b.link_port_serial.clone());
    let link_port_interface = prior.and_then(|b| b.link_port_interface);

    let board = EnrolledBoard {
        probe_serial: Some(serial),
        role: role.to_string(),
        // Recorded verbatim, including empty: a caller that has no name for
        // this board says so by sending none, and an empty name renders as
        // "unnamed", never as a name this crate made up out of the chip.
        name: name.to_string(),
        chip: chip.to_string(),
        hardware_id: Some(hardware_id),
        confirmed_at_utc_ms: Some(enrollment::now_utc_ms()),
        link_port_serial,
        link_port_interface,
    };
    // A role is unique (`enrollment::upsert`'s own doc comment). Moving one
    // onto different silicon is a legitimate thing to do — this bench's
    // dev-bench role has now been an nRF54L15DK, an ESP32-C5, and an
    // nRF54L15DK again — but it is never a thing to do *quietly*: the board
    // that just lost the role is no longer reachable by the only name
    // anything in this suite addresses it by.
    let outcome = enrollment::upsert_reporting(board.clone())?;
    if let Some(v) = &outcome.vacated {
        tracing::warn!(
            "probe {} moved from role '{}' to {}; the role is {}",
            board.probe_serial.as_deref().unwrap_or("(none)"),
            v.role,
            if board.role.is_empty() { "a bench board".to_string() } else { format!("role '{}'", board.role) },
            if outcome.vacated_kept {
                "kept with its board type and link facts, no probe bound"
            } else {
                "gone from the store"
            },
        );
    }
    if let Some(displaced) = &outcome.displaced {
        tracing::warn!(
            "role '{}' moved from probe {} (chip {}, hardware_id {}) to probe {} (chip {}, \
             hardware_id {}); the old board is no longer enrolled under any role",
            board.role,
            displaced.probe_serial.as_deref().unwrap_or("(none)"),
            displaced.chip,
            displaced.hardware_id.as_deref().unwrap_or("(none)"),
            board.probe_serial.as_deref().unwrap_or("(none)"),
            board.chip,
            board.hardware_id.as_deref().unwrap_or("(none)"),
        );
    }
    Ok((board, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_enrolled_names_a_fix_that_works_while_core_runs() {
        let msg = NotEnrolled { role: "dut".into() }.to_string();
        assert!(msg.contains("enroll_probe") && msg.contains("Topology tab"), "{msg}");
        assert!(!msg.contains("embarch-topology"), "{msg}");
    }

    fn board() -> EnrolledBoard {
        EnrolledBoard {
            probe_serial: Some("serial".into()),
            role: "dev-bench".into(),
            name: "bench-nrf54l15dk".into(),
            chip: "nRF54L15".into(),
            hardware_id: Some("6fcddc36cb781b71".into()),
            confirmed_at_utc_ms: Some(1_788_195_194_573),
            link_port_serial: None,
            link_port_interface: None,
        }
    }

    /// The whole point of [`Validation`] is that a caller can tell the two
    /// timestamps apart: the enrolled record's own `confirmed_at_utc_ms`
    /// (enrolment time) stays nested under `board`, distinct from the new
    /// top-level `validated_at_utc_ms` (this live check's time) — not
    /// flattened into one namespace where the field name is the only thing
    /// separating them.
    #[test]
    fn validation_keeps_the_two_timestamps_distinct_in_json() {
        let v = Validation { board: board(), validated_at_utc_ms: 1_788_723_019_911, halts: 1 };
        let json = serde_json::to_value(&v).expect("Validation must serialize");
        let board_confirmed_at = json["board"]["confirmed_at_utc_ms"]
            .as_u64()
            .expect("board.confirmed_at_utc_ms must be present");
        let validated_at =
            json["validated_at_utc_ms"].as_u64().expect("top-level validated_at_utc_ms must be present");
        assert_eq!(board_confirmed_at, 1_788_195_194_573);
        assert_eq!(validated_at, 1_788_723_019_911);
        assert_ne!(board_confirmed_at, validated_at, "a real regression this guards against");
        assert_eq!(json["halts"].as_u64(), Some(1));
    }

    // `select_probe` needs a `&'static dyn ProbeFactory` to build a fake
    // `DebugProbeInfo` (its one private field) — any concrete factory works,
    // since these tests never call `.open()`. `JLinkFactory` is a public
    // zero-sized type, so a `static` of it coerces to the trait object with
    // no unsafe code.
    static TEST_FACTORY: probe_rs::probe::jlink::JLinkFactory = probe_rs::probe::jlink::JLinkFactory;

    fn probe(identifier: &str, serial: Option<&str>) -> probe_rs::probe::DebugProbeInfo {
        probe_rs::probe::DebugProbeInfo::new(
            identifier,
            0x1366,
            0x0101,
            serial.map(String::from),
            &TEST_FACTORY,
            None,
            false,
        )
    }

    #[test]
    fn select_probe_zero_probes_names_the_usb_connection() {
        let err = select_probe(vec![], None, "enroll").expect_err("no probes must refuse");
        assert!(err.to_string().contains("no debug probe found"));
        assert!(err.to_string().contains("usbipd"), "the one diagnostic hint both callers should keep");
    }

    #[test]
    fn select_probe_zero_probes_with_a_serial_still_names_the_usb_connection() {
        let err = select_probe(vec![], Some("S1"), "flash").expect_err("no probes must refuse even with a serial");
        let msg = err.to_string();
        assert!(msg.contains("no debug probe found"), "zero probes is diagnosed before the serial lookup runs");
        assert!(msg.contains("S1"), "the requested serial is still echoed back");
    }

    #[test]
    fn select_probe_exactly_one_is_accepted_without_a_serial() {
        let picked = select_probe(vec![probe("only", Some("S1"))], None, "enroll")
            .expect("exactly one attached probe must be accepted");
        assert_eq!(picked.serial_number.as_deref(), Some("S1"));
    }

    #[test]
    fn select_probe_two_probes_without_a_serial_refuses_and_names_the_action() {
        let probes = vec![probe("a", Some("S1")), probe("b", Some("S2"))];
        let err = select_probe(probes, None, "enroll").expect_err("more than one attached probe must refuse");
        let msg = err.to_string();
        assert!(msg.contains("enroll requires exactly one debug probe attached (2 seen)"));
        assert!(msg.contains("S1") && msg.contains("S2"), "both attached probes are named, not just counted");
    }

    #[test]
    fn select_probe_serial_hit_picks_the_matching_probe_among_several() {
        let probes = vec![probe("a", Some("S1")), probe("b", Some("S2"))];
        let picked =
            select_probe(probes, Some("S2"), "flash").expect("a serial matching an attached probe must resolve");
        assert_eq!(picked.identifier, "b");
    }

    #[test]
    fn select_probe_serial_miss_names_the_serial_it_could_not_find() {
        let err = select_probe(vec![probe("a", Some("S1"))], Some("does-not-exist"), "flash")
            .expect_err("a serial matching nothing attached must refuse");
        assert!(err.to_string().contains("no attached probe with serial 'does-not-exist'"));
    }

    #[test]
    fn requested_chip_differing_is_refused_naming_everything() {
        let err = check_requested_chip(&board(), "STM32G0B1VE").expect_err("different family must refuse");
        let msg = err.to_string();
        for want in ["serial", "dev-bench", "bench-nrf54l15dk", "nRF54L15", "STM32G0B1VE", "enroll_probe", "Nothing was attached"] {
            assert!(msg.contains(want), "missing {want}: {msg}");
        }
    }

    #[test]
    fn requested_chip_equal_or_undeclared_passes() {
        assert!(check_requested_chip(&board(), "nRF54L15").is_ok());
        assert!(check_requested_chip(&board(), " nrf54l15 ").is_ok());
        assert!(check_requested_chip(&board(), "").is_ok());
        let mut b = board();
        b.chip = String::new();
        assert!(check_requested_chip(&b, "STM32G0B1VE").is_ok());
    }

    #[test]
    fn requested_chip_bench_board_is_named_by_board() {
        let mut b = board();
        b.role = enrollment::NO_ROLE.into();
        let msg = check_requested_chip(&b, "STM32G0B1VE").unwrap_err().to_string();
        assert!(msg.contains("bench board 'bench-nrf54l15dk'"), "{msg}");
    }
}
