//! Selects owner operations for the single acquisition prefix. The captured
//! runtime evidence is shared; the grants, marks and Held authority are not.
use super::*;
use slice_campaign::offline_qualification::{
    ConfirmedRunning, FreshStart, JoinedStartRequest, MarkedCreate, MarkedStart,
};

#[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
use slice_campaign::controlled_builder_admission::ScopedExecution;

pub(super) enum Admission<'a> {
    Fixture(&'a QualificationPort, &'a AttemptBinding),
    #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
    Foreground(&'a ForegroundSelection),
    #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
    Builder {
        writer: &'a mut ScopedExecution,
        selection: &'a natural::ProtectedBuilderSelection,
    },
}

pub(super) enum Receipt<T> {
    Qualification(T),
    #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
    Builder,
}

pub(super) enum HeldOwner<'a> {
    Qualification(&'a QualificationPort, &'a AttemptBinding),
    #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
    Builder(&'a mut ScopedExecution),
}

impl<'a> HeldOwner<'a> {
    pub(super) fn qualification(self) -> Result<(&'a QualificationPort, &'a AttemptBinding)> {
        match self {
            Self::Qualification(port, binding) => Ok((port, binding)),
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder(_) => refuse("Builder cannot use a qualification continuation"),
        }
    }
}

impl Admission<'_> {
    pub(super) fn qualification(&self) -> Option<(&QualificationPort, &AttemptBinding)> {
        match self {
            Self::Fixture(port, binding) => Some((port, binding)),
            #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
            Self::Foreground(selection) => Some((selection.port(), selection.binding())),
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder { .. } => None,
        }
    }

    pub(super) fn lend_held(&mut self) -> HeldOwner<'_> {
        match self {
            Self::Fixture(port, binding) => HeldOwner::Qualification(port, binding),
            #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
            Self::Foreground(selection) => {
                HeldOwner::Qualification(selection.port(), selection.binding())
            }
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder { writer, .. } => HeldOwner::Builder(writer),
        }
    }

    pub(super) fn selection_sha256(&self) -> &str {
        match self {
            Self::Fixture(_, binding) => binding.binding_digest(),
            #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
            Self::Foreground(selection) => selection.binding().binding_digest(),
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder { writer, .. } => writer.key_sha256(),
        }
    }

    pub(super) fn prepare(
        &self,
        root: &Path,
        endpoint: &Endpoint,
        source: &str,
        recipe: &Recipe,
        #[cfg(target_arch = "x86_64")] natural: Option<&natural::Attempt<'_>>,
    ) -> Result<Option<RecoverySelection>> {
        #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
        if let Self::Builder { writer, selection } = self {
            selection.verify_attempt(writer.key())?;
            if natural.is_none() || recipe.digest().map_err(invalid)? != selection.recipe_sha256() {
                return refuse("Builder requires the exact protected stock acquisition selection");
            }
            selection.check_capture_root(root)?;
            return Ok(None);
        }
        let (_, binding) = self
            .qualification()
            .ok_or_else(|| invalid("missing acquisition owner"))?;
        let mut history = RecoverySelection::new(binding, endpoint, source);
        let expected_intent = match binding.purpose() {
            QualificationPurpose::OneStop => {
                #[cfg(target_arch = "x86_64")]
                if natural.is_some() {
                    return refuse("one-Stop binding cannot select natural exit");
                }
                intent(root, endpoint, source)?
            }
            QualificationPurpose::NaturalExit => {
                #[cfg(target_arch = "x86_64")]
                {
                    let selected =
                        natural.ok_or_else(|| invalid("natural-exit selection required"))?;
                    let identity = selected.identity();
                    let digest = identity.intent(root, &history.endpoint, source)?;
                    history.natural = Some(identity);
                    digest
                }
                #[cfg(not(target_arch = "x86_64"))]
                return refuse("natural exit is unavailable on this architecture");
            }
        };
        if binding.intent_sha256() != expected_intent
            || binding.recipe_sha256() != recipe.digest().map_err(invalid)?
        {
            return refuse("private wire/source selection differs from Campaign");
        }
        Ok(Some(history))
    }

    pub(super) fn serving_sha256(&self) -> &str {
        match self {
            Self::Fixture(_, binding) => binding.serving_sha256(),
            #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
            Self::Foreground(selection) => selection.binding().serving_sha256(),
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder { selection, .. } => selection.serving_sha256(),
        }
    }

    pub(super) fn begin_capture(
        &self,
        root: &Path,
        history: Option<RecoverySelection>,
        recipe: &Recipe,
        serving: &Serving,
    ) -> Result<Custody> {
        #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
        if let Self::Builder { writer, selection } = self {
            selection.check_capture_root(root)?;
            let mut journal = Custody::begin(root, &writer.key().attempt_id)?;
            journal.record(
                Kind::Selection,
                json!({
                    "schema":"work-engine.a11.controlled-builder-capture.v1",
                    "key":writer.key(), "key_sha256":writer.key_sha256(),
                    "recipe":recipe, "serving":serving,
                }),
            )?;
            return Ok(journal);
        }
        let (_, binding) = self
            .qualification()
            .ok_or_else(|| invalid("missing acquisition owner"))?;
        let history = history.ok_or_else(|| invalid("missing qualification history selection"))?;
        let mut journal = Custody::begin(root, binding.attempt_id())?;
        #[allow(unused_mut)]
        let mut record = json!({
            "schema":"b-private-init-only-v4", "history_key":history.key,
            "recovery_selection":history, "operation":binding.operation_id(), "head":binding.head(),
            "recipe":recipe, "serving":serving,
        });
        #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
        if let Self::Foreground(selection) = self {
            record["foreground_approval_utf8"] = json!(selection.approval_raw());
        }
        journal.record(Kind::Selection, record)?;
        Ok(journal)
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn bind_scope(
        &self,
        attempt: &mut natural::Attempt<'_>,
        root: &Path,
        serving: &Serving,
        journal: &mut Custody,
        deadline: Instant,
    ) -> Result<()> {
        #[cfg(feature = "controlled-builder-admission")]
        if let Self::Builder { selection, writer } = self {
            return attempt.bind_builder_scope(selection, writer.key_sha256(), journal, deadline);
        }
        let (_, binding) = self
            .qualification()
            .ok_or_else(|| invalid("missing qualification scope"))?;
        attempt.bind_scope(root, binding, serving, journal, deadline)
    }

    pub(super) fn create_request_sha256(&self, _request: &[u8]) -> Result<String> {
        #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
        if let Self::Builder { .. } = self {
            return Ok(crate::digest(_request));
        }
        let (_, binding) = self
            .qualification()
            .ok_or_else(|| invalid("missing acquisition owner"))?;
        binding.create_request_digest().map_err(invalid)
    }

    pub(super) fn spend(&mut self, journal: &mut Custody) -> Result<Receipt<SpentQualification>> {
        let mut accept = |spent, grant: &str| {
            journal.record(Kind::Spent, json!(grant))?;
            Ok(Receipt::Qualification(spent))
        };
        match self {
            Self::Fixture(port, binding) => accept(
                port.enter(binding)
                    .and_then(|entry| entry.consume())
                    .map_err(invalid)?,
                binding.grant_id(),
            ),
            #[cfg(all(target_arch = "x86_64", feature = "private-natural-exit-foreground"))]
            Self::Foreground(selection) => selection
                .handoff(|spent| accept(spent, selection.binding().grant_id()))
                .map_err(invalid)?,
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Self::Builder { writer, .. } => {
                let step = writer.spend().map_err(invalid)?;
                journal.record(Kind::Spent, json!({"campaign_step":step}))?;
                Ok(Receipt::Builder)
            }
        }
    }

    pub(super) fn mark_create(
        &mut self,
        spent: Receipt<SpentQualification>,
        request_sha256: &str,
    ) -> Result<(String, Receipt<MarkedCreate>)> {
        match (self, spent) {
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (Self::Builder { writer, .. }, Receipt::Builder) => Ok((
                writer.mark_create(request_sha256).map_err(invalid)?,
                Receipt::Builder,
            )),
            (_, Receipt::Qualification(spent)) => {
                let marked = spent
                    .mark_joined_create(request_sha256, JoinedMarkReadback::Check)
                    .map_err(invalid)?;
                Ok((
                    marked.mark_digest().map_err(invalid)?,
                    Receipt::Qualification(marked),
                ))
            }
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (_, Receipt::Builder) => refuse("Create spend is not from this owner"),
        }
    }

    pub(super) fn confirm_created(
        &mut self,
        marked: Receipt<MarkedCreate>,
        trace: &CreateTrace,
        id: &str,
        _create_mark: &str,
    ) -> Result<(JoinedStartRequest, Receipt<FreshStart>)> {
        let readback = FixtureCreateReadback {
            request_digest: trace.campaign_request.clone(),
            object: FixtureObject {
                full_id: id.into(),
                serving_generation: trace.serving.digest().map_err(invalid)?,
            },
        };
        match (self, marked) {
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (Self::Builder { writer, .. }, Receipt::Builder) => {
                let read = crate::digest(&serde_json::to_vec(trace)?);
                writer.confirm_created(&read).map_err(invalid)?;
                let target = format!("POST /{}/containers/{id}/start", trace.serving.api);
                Ok((
                    JoinedStartRequest {
                        create_request_digest: readback.request_digest,
                        create_mark_digest: _create_mark.into(),
                        target: readback.object,
                        request_digest: crate::digest(&docker::request(&target, &[])),
                    },
                    Receipt::Builder,
                ))
            }
            (_, Receipt::Qualification(marked)) => {
                let next = marked
                    .confirm_created(&trace.campaign_request, id, readback)
                    .map_err(invalid)?;
                Ok((next.request().clone(), Receipt::Qualification(next)))
            }
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (_, Receipt::Builder) => refuse("Create mark is not from this owner"),
        }
    }

    pub(super) fn mark_start(
        &mut self,
        next: Receipt<FreshStart>,
        _start: &JoinedStartRequest,
        _request: &[u8],
    ) -> Result<(String, Receipt<MarkedStart>)> {
        match (self, next) {
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (Self::Builder { writer, .. }, Receipt::Builder) => {
                if crate::digest(_request) != _start.request_digest {
                    return refuse("wire Start request differs from committed original target");
                }
                Ok((
                    writer.mark_start(&_start.request_digest).map_err(invalid)?,
                    Receipt::Builder,
                ))
            }
            (_, Receipt::Qualification(next)) => {
                let marked = next.mark(JoinedMarkReadback::Check).map_err(invalid)?;
                Ok((
                    marked.mark_digest().map_err(invalid)?,
                    Receipt::Qualification(marked),
                ))
            }
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (_, Receipt::Builder) => refuse("Start target is not from this owner"),
        }
    }

    pub(super) fn confirm_running(
        &mut self,
        marked: Receipt<MarkedStart>,
        _selected: &TaskKey,
        running: &FixtureRunning,
    ) -> Result<Receipt<ConfirmedRunning>> {
        match (self, marked) {
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (Self::Builder { writer, .. }, Receipt::Builder) => {
                let checked = crate::digest(&serde_json::to_vec(&(_selected, running))?);
                writer.confirm_running(&checked).map_err(invalid)?;
                Ok(Receipt::Builder)
            }
            (_, Receipt::Qualification(marked)) => Ok(Receipt::Qualification(
                marked.confirm_running(running.clone()).map_err(invalid)?,
            )),
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            (_, Receipt::Builder) => refuse("Start mark is not from this owner"),
        }
    }

    pub(super) fn confirm_held(
        &mut self,
        confirmed: Receipt<ConfirmedRunning>,
        running: &FixtureRunning,
        _links: &OperationLinks,
        input: FixtureInput<'_>,
        _journal: &Custody,
    ) -> Result<HeldHistory> {
        match confirmed {
            Receipt::Qualification(confirmed) => {
                let (port, binding) = self
                    .qualification()
                    .ok_or_else(|| invalid("qualification Held owner not selected"))?;
                verify_fixture(port, binding, running, confirmed, input).map_err(invalid)
            }
            #[cfg(all(target_arch = "x86_64", feature = "controlled-builder-admission"))]
            Receipt::Builder => {
                let Self::Builder { writer, selection } = self else {
                    return refuse("running confirmation is not from this owner");
                };
                if writer.key_sha256() != _links.selection {
                    return refuse("Held differs from the owner's committed attempt");
                }
                let held = super::super::check_capture(
                    input,
                    selection.recipe_sha256(),
                    _links.clone(),
                    running,
                    true,
                )
                .map_err(invalid)?;
                let checked = crate::digest(&serde_json::to_vec(&(
                    "work-engine.a11.checked-held.v1",
                    writer.key_sha256(),
                    held.capture_sha256().map_err(invalid)?,
                    _journal.tail_sha256()?,
                ))?);
                writer.confirm_held(&checked).map_err(invalid)?;
                Ok(held)
            }
        }
    }
}
