//! Private owner for the disposable root diagnostic. Its supervisor is
//! explicit, default-off, and separate from Campaign execution.

use super::{
    InitGeneration, archive,
    cut::{checked_cut, require_cut},
    invalid,
    observer::{DiagnosticClose, SupervisorCut},
    selection,
};
use serde::Serialize;
use serde_json::json;
use std::{fs::File, io, time::Instant};

pub(super) mod custody;
mod export;
mod live;
pub(super) mod reference;

pub(super) fn entry(id: &str, selection_sha256: &str) -> io::Result<()> {
    use std::io::Write;
    let live::TransactionReport { outcome, evidence } = live::transaction(id, selection_sha256)?;
    let evidence_error = evidence.as_ref().err().map(ToString::to_string);
    let readback = evidence.as_ref().ok().map(export::Evidence::manifest);
    let result = json!({
        "schema":"work-engine.root-diagnostic.readback.v1",
        "id":id, "selectionSha256":selection_sha256,
        "outcomeError":outcome.as_ref().err().map(ToString::to_string),
        "evidence":readback, "evidenceError":evidence_error,
    });
    let delivery = writeln!(io::stdout().lock(), "{result}");
    let errors: Vec<String> = [
        outcome.err().map(|e| format!("transaction: {e}")),
        evidence_error.map(|e| format!("evidence readback: {e}")),
        delivery.err().map(|e| format!("metadata delivery: {e}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(invalid(errors.join("; ")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Held,
    Running,
}

impl Phase {
    fn members(self) -> (&'static str, &'static str) {
        match self {
            Self::Held => ("held", "applied-created.json"),
            Self::Running => ("running", "applied-ready.json"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Disposal {
    Retire,
    Contain,
}

#[derive(Default, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum Retirement {
    #[default]
    NotAttempted,
    Passed,
    Refused {
        reason: String,
    },
}

#[derive(Default)]
enum Cleanup {
    #[default]
    NotEntered,
    Confirmed,
    Unresolved(String),
}

impl From<io::Result<()>> for Cleanup {
    fn from(result: io::Result<()>) -> Self {
        match result {
            Ok(()) => Self::Confirmed,
            Err(e) => Self::Unresolved(e.to_string()),
        }
    }
}

impl Cleanup {
    fn label(&self) -> &'static str {
        match self {
            Self::NotEntered => "not-entered",
            Self::Confirmed => "confirmed",
            Self::Unresolved(_) => "unresolved",
        }
    }

    fn error(&self) -> Option<&str> {
        match self {
            Self::Unresolved(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct FailedWrite {
    member: &'static str,
    error: String,
}

#[derive(Default)]
struct Disposition {
    retirement: Retirement,
    cleanup: Cleanup,
    contained: bool,
    observer_close: Option<DiagnosticClose>,
    create_accounting: Option<live::CreateAccounting>,
    init_reap_confirmed: bool,
    writes: Vec<FailedWrite>,
}

trait Fixture {
    // Check an already-owned fresh scope. A refusal acquires nothing and
    // authorizes no disposal. Success supplies the independently bound observer.
    fn preflight(&mut self) -> io::Result<InitGeneration>;
    // Success includes exact adoption and the Held stdio/leaf preflight.
    // On error after possible dispatch, the adapter still owns its scratch scope.
    fn create(&mut self) -> io::Result<InitGeneration>;
    // Return only an authenticated acknowledgement for this exact cut. The
    // same deadline governs issuance, reply and readback, not just collection.
    fn observe(
        &mut self,
        phase: Phase,
        init: &InitGeneration,
        limit: SupervisorCut,
    ) -> io::Result<String>;
    // Only the inert owner tests can substitute bytes for protected reads.
    #[cfg(test)]
    fn read_member(&self, name: &str) -> io::Result<Vec<u8>>;
    // Recheck exact waitable init, scope and sealed stdio at the dispatch edge.
    fn start(&mut self, init: &InitGeneration) -> io::Result<()>;
    // No target selection from an error, PID, or archive. Only dispose within
    // the exact scope owned before Create. Verification and cleanup are
    // observed independently, and publication must not overwrite either.
    fn dispose(&mut self, mode: Disposal) -> Disposition;
}

#[derive(Clone, Copy)]
enum Readback {
    Protected,
    #[cfg(test)]
    Scripted,
}

impl Readback {
    fn label(self) -> &'static str {
        match self {
            Self::Protected => "protected-archive-readback",
            #[cfg(test)]
            Self::Scripted => "offline-scripted",
        }
    }
}

fn consume(
    fixture: &mut impl Fixture,
    scope: &Scope<'_>,
    phase: Phase,
    init: &InitGeneration,
) -> io::Result<String> {
    let (phase_name, applied) = phase.members();
    require_cut(scope.sink, phase_name, init, scope.observer, || {
        let limit = SupervisorCut::new(scope.until, scope.wall_until_ms);
        limit.check()?;
        let digest = fixture.observe(phase, init, limit)?;
        limit.verify(|| match scope.readback {
            Readback::Protected => checked_cut(
                scope.sink,
                applied,
                phase_name,
                &digest,
                init,
                scope.observer,
            ),
            #[cfg(test)]
            Readback::Scripted => super::cut::validate_cut(
                applied,
                phase_name,
                &digest,
                init,
                scope.observer,
                |name| fixture.read_member(name),
            ),
        })?;
        Ok(digest)
    })
}

struct Scope<'a> {
    sink: &'a File,
    readback: Readback,
    observer: &'a InitGeneration,
    until: Instant,
    wall_until_ms: u64,
}

#[derive(Default)]
struct Cuts {
    held: Option<String>,
    running: Option<String>,
}

fn attempt(fixture: &mut impl Fixture, scope: &Scope<'_>, cuts: &mut Cuts) -> io::Result<()> {
    archive::save_json(
        scope.sink,
        "diagnostic-create-intent.json",
        &json!({
            "observer":scope.observer, "mode":scope.readback.label()
        }),
    )?;
    selection::launch_clock(scope.wall_until_ms, scope.until)?;
    let init = fixture.create()?;
    if init.runtime_id != scope.observer.runtime_id
        || init.boot_id != scope.observer.boot_id
        || init.pid == scope.observer.pid
    {
        return Err(invalid("diagnostic init crossed the bound scratch scope"));
    }
    let held = consume(fixture, scope, Phase::Held, &init)?;
    cuts.held = Some(held.clone());
    archive::save_json(
        scope.sink,
        "diagnostic-start-intent.json",
        &json!({
            "init":init, "observer":scope.observer, "heldAppliedSha256":held, "mode":scope.readback.label()
        }),
    )?;
    selection::launch_clock(scope.wall_until_ms, scope.until)?;
    fixture.start(&init)?;
    cuts.running = Some(consume(fixture, scope, Phase::Running, &init)?);
    Ok(())
}

fn run(
    mut fixture: impl Fixture,
    sink: &File,
    until: Instant,
    wall_until_ms: u64,
    readback: Readback,
) -> io::Result<()> {
    let observer = fixture.preflight();
    let mut cuts = Cuts::default();
    let (attempt_refusal, disposal) = match observer.as_ref() {
        Err(e) => (
            Some(format!("diagnostic preflight: {e}")),
            Disposition::default(),
        ),
        Ok(observer) => {
            let attempted = attempt(
                &mut fixture,
                &Scope {
                    sink,
                    readback,
                    observer,
                    until,
                    wall_until_ms,
                },
                &mut cuts,
            );
            let mode = if attempted.is_ok() {
                Disposal::Retire
            } else {
                Disposal::Contain
            };
            (
                attempted.err().map(|e| e.to_string()),
                fixture.dispose(mode),
            )
        }
    };
    let result = publish(
        sink,
        readback,
        observer.as_ref().ok(),
        &cuts,
        attempt_refusal,
        disposal,
    );
    // An unresolved original Create transfer is kept through both projections.
    // At terminal return there is no authorized continuing wait custody.
    drop(fixture);
    result
}

fn publish(
    sink: &File,
    readback: Readback,
    observer: Option<&InitGeneration>,
    cuts: &Cuts,
    attempt_refusal: Option<String>,
    mut d: Disposition,
) -> io::Result<()> {
    let refusal = attempt_refusal.or_else(|| match &d.retirement {
        Retirement::Refused { reason } => Some(format!("natural retirement refused: {reason}")),
        _ => None,
    });
    let projection = |d: &Disposition| {
        json!({
            "mode":readback.label(), "observer":observer,
            "cutDigests":cuts.held.as_ref().zip(cuts.running.as_ref()),
            "heldAppliedSha256":cuts.held, "runningAppliedSha256":cuts.running,
            "refusal":refusal, "retirementVerification":d.retirement,
            "scopedDisposal":d.cleanup.label(), "cleanupConfirmed":matches!(d.cleanup, Cleanup::Confirmed),
            "disposalError":d.cleanup.error(), "observerClosure":d.observer_close, "detachInferred":false,
            "createAccounting":d.create_accounting, "initReapConfirmed":d.init_reap_confirmed,
            "failedWrites":d.writes,
        })
    };
    for member in ["diagnostic-abort.json", "diagnostic-outcome.json"] {
        if member == "diagnostic-abort.json" && !d.contained {
            continue;
        }
        if let Err(e) = archive::save_json(sink, member, &projection(&d)) {
            d.writes.push(FailedWrite {
                member,
                error: e.to_string(),
            });
        }
    }
    if refusal.is_none() && matches!(d.cleanup, Cleanup::Confirmed) && d.writes.is_empty() {
        return Ok(());
    }
    let mut errors = Vec::new();
    if let Some(reason) = refusal {
        errors.push(reason);
    }
    if let Some(e) = d.cleanup.error() {
        errors.push(format!("scoped disposal {}: {e}", d.cleanup.label()));
    } else {
        errors.push(format!("scoped disposal {}", d.cleanup.label()));
    }
    if let Some(close) = &d.observer_close {
        errors.push(format!("observer closure: {}", json!(close)));
    }
    if let Some(accounting) = &d.create_accounting {
        errors.push(format!("Create accounting: {}", json!(accounting)));
    }
    for FailedWrite { member, error } in d.writes {
        errors.push(format!("{member} archive failed: {error}"));
    }
    Err(invalid(errors.join("; ")))
}

#[cfg(test)]
mod tests;
