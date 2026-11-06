// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::{BTreeSet, VecDeque};

#[derive(Clone, Copy)]
enum BackendKind {
    Activate,
    Retire,
}
struct BackendRequest {
    kind: BackendKind,
    grant: GrantIdentity,
    receipt: Option<oneshot::Sender<Result<(), CoordinatorError>>>,
    automatic: bool,
}
pub(super) struct BackendCompletion {
    backend: Box<dyn AssignmentBackend>,
    request: BackendRequest,
    outcome: Result<BackendOutcome, CoordinatorError>,
}

struct Session<P: WorkProtocol> {
    port: Port<P>,
    state: ParticipantState,
    eligible: bool,
}
struct Entry<P: WorkProtocol> {
    versions: BTreeMap<u64, Arc<WorkSpec<P>>>,
    phase: Option<AssignmentPhase>,
    target: Option<ParticipantSession>,
    release_deadline: Option<Instant>,
    pending: bool,
    cancelled_offer: bool,
}
struct Stage {
    operation: OperationId,
    old_revision: u64,
    new_revision: u64,
    prior: BTreeMap<usize, (u64, u64)>,
    phase: ReconciliationPhase,
    prepare: Option<ReceiptCompleter>,
    finish: Option<ReceiptCompleter>,
    prepare_cleanup_confirmed: bool,
    provider_done: bool,
}
struct Activation {
    receipt: ReceiptCompleter,
    retiring: BTreeSet<ParticipantSession>,
    required: BTreeSet<WorkId>,
    target: Option<ParticipantSession>,
}

pub(super) struct Fleet<P: WorkProtocol> {
    incarnation: uuid::Uuid,
    domain: Arc<Domain>,
    catalog: BTreeMap<WorkId, Entry<P>>,
    pub(super) release_deadlines: BTreeSet<(Instant, u64)>,
    desired: BTreeMap<u64, BTreeSet<WorkId>>,
    sessions: BTreeMap<ParticipantSession, Session<P>>,
    registry: watch::Sender<Arc<ParticipantRegistry>>,
    lifecycle: mpsc::Sender<CoordinatorLifecycleEvent>,
    notices: Notices<P>,
    participants: Arc<Mutex<HashMap<(usize, u64), WorkParticipant<P>>>>,
    backend: Option<Box<dyn AssignmentBackend>>,
    backend_queue: VecDeque<BackendRequest>,
    pub(super) backend_pending: Option<LocalBoxFuture<'static, BackendCompletion>>,
    term: u64,
    operation: u64,
    revision: u64,
    initializing: bool,
    stage: Option<Stage>,
    activation: Option<Activation>,
    pub(super) provider_pending: Option<oneshot::Receiver<Result<(), CoordinatorError>>>,
}

fn identity(phase: &AssignmentPhase) -> &GrantIdentity {
    match phase {
        AssignmentPhase::Offered(id) => id,
        AssignmentPhase::Active(grant) | AssignmentPhase::Revoking(grant) => grant.identity(),
    }
}

impl<P: WorkProtocol> Fleet<P> {
    pub fn new(
        domain: Arc<Domain>,
        ports: Vec<Port<P>>,
        registry: watch::Sender<Arc<ParticipantRegistry>>,
        lifecycle: mpsc::Sender<CoordinatorLifecycleEvent>,
        notices: Notices<P>,
        participants: Arc<Mutex<HashMap<(usize, u64), WorkParticipant<P>>>>,
        backend: Box<dyn AssignmentBackend>,
    ) -> Self {
        Self {
            incarnation: uuid::Uuid::new_v4(),
            domain,
            catalog: BTreeMap::new(),
            release_deadlines: BTreeSet::new(),
            desired: BTreeMap::from([(0, BTreeSet::new())]),
            sessions: ports
                .into_iter()
                .map(|port| {
                    (
                        port.member.session,
                        Session {
                            port,
                            state: ParticipantState::Initializing,
                            eligible: true,
                        },
                    )
                })
                .collect(),
            registry,
            lifecycle,
            notices,
            participants,
            backend: Some(backend),
            backend_queue: VecDeque::new(),
            backend_pending: None,
            term: 0,
            operation: 0,
            revision: 0,
            initializing: true,
            stage: None,
            activation: None,
            provider_pending: None,
        }
    }
    fn next_operation(&mut self) -> Result<OperationId, CoordinatorError> {
        self.operation = self
            .operation
            .checked_add(1)
            .ok_or_else(|| CoordinatorError::Failed("backend operation overflow".into()))?;
        Ok(OperationId(self.operation))
    }
    fn phase(&mut self, phase: ReconciliationPhase) {
        if let Some(stage) = &mut self.stage {
            // Recovery and rollback relaunches can activate instances after a
            // reconciliation finishes or while its cleanup is pending. Those
            // ownership transitions must not reopen or regress that operation.
            if matches!(
                stage.phase,
                ReconciliationPhase::Committed | ReconciliationPhase::Aborted
            ) || (matches!(
                stage.phase,
                ReconciliationPhase::CommitDecided | ReconciliationPhase::Aborting
            ) && matches!(
                phase,
                ReconciliationPhase::Activating | ReconciliationPhase::Activated
            )) {
                return;
            }
            stage.phase = phase;
            self.domain.status.lock().reconciliation = Some((stage.operation, phase));
        }
    }
    fn live(&self, session: ParticipantSession) -> bool {
        self.sessions
            .get(&session)
            .is_some_and(|session| session.port.member.alive.load(Ordering::Acquire))
    }
    fn eligible(&self, session: ParticipantSession, work: &WorkId) -> bool {
        self.sessions.get(&session).is_some_and(|session| {
            session.eligible
                && session.state == ParticipantState::ReadyForAssignments
                && session.port.member.alive.load(Ordering::Acquire)
                && self
                    .desired
                    .get(&session.port.member.revision)
                    .is_some_and(|desired| desired.contains(work))
        })
    }
    fn wanted(&self, work: &WorkId) -> bool {
        self.sessions
            .keys()
            .any(|session| self.eligible(*session, work))
    }
    fn garbage_collect(&mut self) {
        for (id, entry) in &mut self.catalog {
            let owned_revision = entry.phase.as_ref().map(|phase| identity(phase).revision);
            entry.versions.retain(|revision, _| {
                owned_revision == Some(*revision)
                    || self
                        .desired
                        .get(revision)
                        .is_some_and(|desired| desired.contains(id))
            });
        }
        self.catalog
            .retain(|_, entry| !entry.versions.is_empty() || entry.phase.is_some());
    }
    fn publish(&mut self) -> Result<(), CoordinatorError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| CoordinatorError::Failed("registry revision overflow".into()))?;
        let mut snapshots: BTreeMap<_, Vec<_>> = self
            .sessions
            .keys()
            .map(|session| (*session, Vec::new()))
            .collect();
        for entry in self.catalog.values() {
            if let Some(phase) = &entry.phase {
                let grant = identity(phase);
                let work = entry
                    .versions
                    .get(&grant.revision)
                    .ok_or(CoordinatorError::Stale)?;
                snapshots
                    .get_mut(&grant.session)
                    .ok_or(CoordinatorError::Stale)?
                    .push(WorkAssignment {
                        work: Arc::clone(work),
                        phase: phase.clone(),
                    });
            }
        }
        for (id, session) in &self.sessions {
            let _ = session
                .port
                .assignments
                .send_replace(Arc::new(AssignmentSnapshot {
                    revision: self.revision,
                    assignments: snapshots.remove(id).expect("session snapshot"),
                }));
        }
        let participants = self
            .sessions
            .iter()
            .map(|(session, state)| (*session, state.state));
        let _ = self.registry.send_if_modified(|registry| {
            if participants
                .clone()
                .eq(registry.participants.iter().copied())
            {
                return false;
            }
            *registry = Arc::new(ParticipantRegistry {
                revision: self.revision,
                participants: participants.collect(),
            });
            true
        });
        let mut status = self.domain.status.lock();
        let reconciliation = status.reconciliation;
        *status = CoordinatorStatus {
            reconciliation,
            participants: self.sessions.len(),
            ready_participants: self
                .sessions
                .values()
                .filter(|session| session.state == ParticipantState::ReadyForAssignments)
                .count(),
            catalog_items: self.catalog.len(),
            active_assignments: self
                .catalog
                .values()
                .filter(|entry| matches!(entry.phase, Some(AssignmentPhase::Active(_))))
                .count(),
            revoking_assignments: self
                .catalog
                .values()
                .filter(|entry| matches!(entry.phase, Some(AssignmentPhase::Revoking(_))))
                .count(),
            ..CoordinatorStatus::default()
        };
        Ok(())
    }
    fn revoke(&mut self, work: &WorkId) {
        if let Some(entry) = self.catalog.get_mut(work) {
            entry.phase = match entry.phase.take() {
                Some(AssignmentPhase::Active(grant) | AssignmentPhase::Revoking(grant)) => {
                    grant.lease.lock().accepting = false;
                    Some(AssignmentPhase::Revoking(grant))
                }
                Some(AssignmentPhase::Offered(grant)) if entry.pending => {
                    entry.cancelled_offer = true;
                    Some(AssignmentPhase::Offered(grant))
                }
                _ => None,
            };
        }
    }
    fn allocate(&mut self) -> Result<(), CoordinatorError> {
        if self.domain.admission.is_stopping() {
            return self.publish();
        }
        if self.initializing {
            if self
                .sessions
                .values()
                .any(|session| session.state != ParticipantState::ReadyForAssignments)
            {
                return self.publish();
            }
            self.initializing = false;
        }
        let mut loads: BTreeMap<_, usize> =
            self.sessions.keys().map(|session| (*session, 0)).collect();
        for entry in self.catalog.values() {
            if let Some(phase) = &entry.phase {
                *loads
                    .get_mut(&identity(phase).session)
                    .ok_or(CoordinatorError::Stale)? += 1;
            }
        }
        let ids: Vec<_> = self
            .catalog
            .iter()
            .filter(|(_, entry)| entry.phase.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let entry = &self.catalog[&id];
            let target = entry
                .target
                .filter(|target| self.eligible(*target, &id))
                .or_else(|| {
                    loads
                        .iter()
                        .filter(|(session, _)| self.eligible(**session, &id))
                        .min_by_key(|(session, load)| (**load, **session))
                        .map(|(session, _)| *session)
                });
            if let Some(target) = target {
                self.term = self
                    .term
                    .checked_add(1)
                    .ok_or_else(|| CoordinatorError::Failed("assignment term overflow".into()))?;
                let revision = self.sessions[&target].port.member.revision;
                let entry = self.catalog.get_mut(&id).expect("catalog entry");
                entry.phase = Some(AssignmentPhase::Offered(GrantIdentity {
                    incarnation: self.incarnation,
                    work_id: id,
                    session: target,
                    revision,
                    term: self.term,
                }));
                entry.target = None;
                *loads.get_mut(&target).expect("target load") += 1;
            }
        }
        self.publish()
    }
    pub fn catalog(
        &mut self,
        revision: u64,
        works: Vec<WorkSpec<P>>,
    ) -> Result<(), CoordinatorError> {
        validate_catalog(&works, self.domain.limits)?;
        if !self.domain.revisions.lock().contains_key(&revision) {
            return Err(CoordinatorError::Stale);
        }
        if let Some(stage) = &self.stage
            && stage.old_revision != stage.new_revision
            && ((self.domain.commit_decision.load(Ordering::Acquire) == stage.operation.0
                && revision == stage.old_revision)
                || (stage.phase == ReconciliationPhase::Aborting && revision == stage.new_revision))
        {
            return Err(CoordinatorError::Stale);
        }
        // Count the post-update catalog. Keep other revisions and work whose
        // authority operation or worker release is still pending.
        let desired: BTreeSet<_> = works.iter().map(|work| work.id.clone()).collect();
        let mut items = desired.len();
        let mut bytes = 0usize;
        for (id, entry) in &self.catalog {
            let mut retained = false;
            let reserved = entry.phase.as_ref().is_some_and(|phase| {
                identity(phase).revision == revision
                    && (entry.pending || !matches!(phase, AssignmentPhase::Offered(_)))
            });
            for (version, work) in &entry.versions {
                if *version != revision || desired.contains(id) || reserved {
                    bytes = bytes.saturating_add(work_bytes(work));
                    retained = true;
                }
            }
            if retained && !desired.contains(id) {
                items += 1;
            }
        }
        for work in &works {
            if let Some(current) = self
                .catalog
                .get(&work.id)
                .and_then(|entry| entry.versions.get(&revision))
            {
                if !self
                    .desired
                    .get(&revision)
                    .is_some_and(|ids| ids.contains(&work.id))
                    || current.work != work.work
                {
                    return Err(CoordinatorError::Invalid(
                        "work changed or re-added before retirement",
                    ));
                }
            } else {
                bytes = bytes.saturating_add(work_bytes(work));
            }
        }
        if items > self.domain.limits.catalog_items || bytes > self.domain.limits.catalog_bytes {
            return Err(CoordinatorError::Capacity);
        }
        let _ = self.desired.insert(revision, desired);
        for work in works {
            let entry = self
                .catalog
                .entry(work.id.clone())
                .or_insert_with(|| Entry {
                    versions: BTreeMap::new(),
                    phase: None,
                    target: None,
                    release_deadline: None,
                    pending: false,
                    cancelled_offer: false,
                });
            let _ = entry
                .versions
                .entry(revision)
                .or_insert_with(|| Arc::new(work));
        }
        let revoke: Vec<_> = self
            .catalog
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .phase
                    .as_ref()
                    .filter(|phase| {
                        identity(phase).revision == revision
                            && !self.desired[&revision].contains(id)
                    })
                    .map(|_| id.clone())
            })
            .collect();
        let deadline = Instant::now() + self.domain.limits.release_timeout;
        for id in revoke {
            self.revoke(&id);
            let entry = self.catalog.get_mut(&id).expect("catalog entry");
            if let Some(AssignmentPhase::Revoking(grant)) = &entry.phase
                && entry.release_deadline.is_none()
            {
                entry.release_deadline = Some(deadline);
                let _ = self
                    .release_deadlines
                    .insert((deadline, grant.identity().term));
            }
        }
        self.garbage_collect();
        self.allocate()
    }
    fn participant(&mut self, control: &Control) -> Result<Option<BackendKind>, CoordinatorError> {
        self.domain.check()?;
        if !self.live(control.session) {
            return Err(CoordinatorError::Stale);
        }
        if matches!(control.kind, AckKind::Ready) {
            let session = self
                .sessions
                .get_mut(&control.session)
                .ok_or(CoordinatorError::Stale)?;
            if session.state == ParticipantState::ReadyForAssignments {
                return Ok(None);
            }
            session.state = ParticipantState::ReadyForAssignments;
            self.allocate()?;
            return Ok(None);
        }
        let grant = control.grant.as_ref().ok_or(CoordinatorError::Stale)?;
        if grant.session != control.session || grant.incarnation != self.incarnation {
            return Err(CoordinatorError::Stale);
        }
        let entry = self
            .catalog
            .get(&grant.work_id)
            .ok_or(CoordinatorError::Stale)?;
        if entry.pending {
            return Err(CoordinatorError::Capacity);
        }
        let phase = entry.phase.clone().ok_or(CoordinatorError::Stale)?;
        match (control.kind, phase) {
            (AckKind::Accept, AssignmentPhase::Offered(offer)) if offer == *grant => {
                if self.domain.admission.is_stopping()
                    || !self.eligible(control.session, &grant.work_id)
                {
                    return Err(CoordinatorError::Unavailable);
                }
                self.catalog.get_mut(&grant.work_id).expect("entry").pending = true;
                Ok(Some(BackendKind::Activate))
            }
            (AckKind::Activated, AssignmentPhase::Active(active)) if active.identity() == grant => {
                if self.domain.admission.is_stopping() {
                    return Err(CoordinatorError::Unavailable);
                }
                active.lease.lock().accepting = true;
                Ok(None)
            }
            (AckKind::Released, AssignmentPhase::Revoking(active))
                if active.identity() == grant =>
            {
                if active.lease.lock().tickets != 0 {
                    return Err(CoordinatorError::Invalid(
                        "release requires settled tickets and joined workers",
                    ));
                }
                self.catalog.get_mut(&grant.work_id).expect("entry").pending = true;
                Ok(Some(BackendKind::Retire))
            }
            _ => Err(CoordinatorError::Stale),
        }
    }

    fn start_backend(&mut self) -> Result<(), CoordinatorError> {
        if self.backend_pending.is_some() {
            return Ok(());
        }
        let Some(request) = self.backend_queue.pop_front() else {
            return Ok(());
        };
        let operation = self.next_operation()?;
        let mut backend = self
            .backend
            .take()
            .expect("one backend operation at a time");
        self.backend_pending = Some(Box::pin(async move {
            let mut outcome = match request.kind {
                BackendKind::Activate => backend.activate(operation, &request.grant).await,
                BackendKind::Retire => backend.retire(operation, &request.grant).await,
            };
            if matches!(outcome, Ok(BackendOutcome::Unknown)) {
                outcome = backend.resolve(operation).await;
            }
            BackendCompletion {
                backend,
                request,
                outcome,
            }
        }));
        Ok(())
    }

    pub fn backend_completed(
        &mut self,
        completion: BackendCompletion,
    ) -> Result<(), CoordinatorError> {
        self.backend_pending = None;
        self.backend = Some(completion.backend);
        if completion.outcome? != BackendOutcome::Confirmed {
            return Err(CoordinatorError::Failed(
                "assignment authority outcome was not confirmed".into(),
            ));
        }
        let BackendRequest {
            kind,
            grant,
            mut receipt,
            automatic,
        } = completion.request;
        match kind {
            BackendKind::Activate => {
                let entry = self
                    .catalog
                    .get(&grant.work_id)
                    .ok_or(CoordinatorError::Stale)?;
                if entry.cancelled_offer
                    || !self.eligible(grant.session, &grant.work_id)
                    || self.domain.admission.is_stopping()
                {
                    // No executable grant was published, so no worker could have
                    // admitted an operation. Retire a late durable activation
                    // before reallocating; never infer failure from cancellation.
                    self.catalog
                        .get_mut(&grant.work_id)
                        .expect("entry")
                        .cancelled_offer = true;
                    self.backend_queue.push_front(BackendRequest {
                        kind: BackendKind::Retire,
                        grant,
                        receipt: receipt.take(),
                        automatic: true,
                    });
                } else {
                    let _ = self.sessions[&grant.session]
                        .port
                        .member
                        .owned
                        .fetch_add(1, Ordering::AcqRel);
                    let phase = AssignmentPhase::Active(AssignmentGrant {
                        identity: Arc::new(grant.clone()),
                        admission: Arc::clone(&self.domain.admission),
                        lease: Arc::new(Mutex::new(Lease::default())),
                    });
                    let entry = self.catalog.get_mut(&grant.work_id).expect("catalog entry");
                    entry.pending = false;
                    entry.phase = Some(phase.clone());
                    self.revision = self.revision.checked_add(1).ok_or_else(|| {
                        CoordinatorError::Failed("assignment revision overflow".into())
                    })?;
                    self.sessions[&grant.session]
                        .port
                        .assignments
                        .send_modify(|snapshot| {
                            let snapshot = Arc::make_mut(snapshot);
                            let index = snapshot
                                .assignments
                                .binary_search_by(|a| a.work.id.cmp(&grant.work_id))
                                .expect("offered work in session snapshot");
                            snapshot.assignments[index].phase = phase;
                            snapshot.revision = self.revision;
                        });
                    self.domain.status.lock().active_assignments += 1;
                }
            }
            BackendKind::Retire => {
                if !automatic {
                    let _ = self.sessions[&grant.session]
                        .port
                        .member
                        .owned
                        .fetch_sub(1, Ordering::AcqRel);
                }
                let entry = self
                    .catalog
                    .get_mut(&grant.work_id)
                    .ok_or(CoordinatorError::Stale)?;
                entry.pending = false;
                entry.cancelled_offer = false;
                entry.phase = None;
                if let Some(deadline) = entry.release_deadline.take() {
                    let _ = self.release_deadlines.remove(&(deadline, grant.term));
                }
                self.sweep_exits()?;
            }
        }
        // Publish the new complete view before waking a node on another OS
        // thread. Otherwise it can accept an obsolete offer from the prior view.
        if let Some(receipt) = receipt {
            let _ = receipt.send(if automatic {
                Err(CoordinatorError::Stale)
            } else {
                Ok(())
            });
        }
        self.start_backend()
    }
    pub async fn command(&mut self, command: HostControl<P>) -> Result<(), CoordinatorError> {
        match command {
            HostControl::Participant(control) => match self.participant(&control) {
                Ok(Some(kind)) => {
                    self.backend_queue.push_back(BackendRequest {
                        kind,
                        grant: control.grant.expect("validated grant"),
                        receipt: Some(control.receipt),
                        automatic: false,
                    });
                    self.start_backend()?;
                }
                result => {
                    let _ = control.receipt.send(result.map(|_| ()));
                }
            },
            HostControl::Register(port, receipt) => {
                let session = port.member.session;
                let valid = self
                    .domain
                    .revisions
                    .lock()
                    .contains_key(&port.member.revision)
                    && self.sessions.len() < self.domain.limits.participants * 2;
                if valid {
                    let _ = self.sessions.insert(
                        session,
                        Session {
                            port,
                            state: ParticipantState::Initializing,
                            eligible: false,
                        },
                    );
                    receipt.finish(Ok(ReconciliationOutcome::Registered(session)));
                    self.publish()?;
                } else {
                    port.member.alive.store(false, Ordering::Release);
                    let _ = self
                        .participants
                        .lock()
                        .remove(&(session.core_id, session.generation));
                    let _ = self.domain.members.lock().remove(&session);
                    let _ = self.notices.lock().remove(&session);
                    receipt.finish(Err(CoordinatorError::Capacity));
                }
            }
            HostControl::Prepare(settings, receipt) => {
                self.prepare(settings, receipt)?;
            }
            HostControl::Activate(spec, departing, receipt) => {
                if self.activation.is_some() {
                    receipt.finish(Err(CoordinatorError::Invalid(
                        "ownership transition already pending",
                    )));
                } else {
                    self.activate(spec, departing, receipt)?;
                }
            }
            HostControl::Finish(operation, commit, receipt) => {
                self.finish(operation, commit, receipt)?;
            }
        }
        Ok(())
    }
    fn prepare(
        &mut self,
        settings: Arc<serde_json::Value>,
        receipt: ReceiptCompleter,
    ) -> Result<(), CoordinatorError> {
        let operation = receipt.operation();
        let old_revision = self.domain.current_revision.load(Ordering::Acquire);
        let old_settings = self
            .domain
            .revisions
            .lock()
            .get(&old_revision)
            .cloned()
            .ok_or(CoordinatorError::Stale)?;
        let changed = *old_settings != *settings;
        let new_revision = if changed {
            self.domain
                .revision_counter
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                    value.checked_add(1)
                })
                .map_err(|_| CoordinatorError::Failed("settings revision overflow".into()))?
                + 1
        } else {
            old_revision
        };
        let prior = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.eligible && session.port.member.alive.load(Ordering::Acquire)
            })
            .map(|(id, session)| (id.core_id, (id.generation, session.port.member.revision)))
            .collect();
        self.stage = Some(Stage {
            operation,
            old_revision,
            new_revision,
            prior,
            phase: ReconciliationPhase::Preparing,
            prepare: Some(receipt),
            finish: None,
            prepare_cleanup_confirmed: false,
            provider_done: !changed,
        });
        if changed {
            if self.domain.revisions.lock().len() >= 2 {
                return Err(CoordinatorError::Failed(
                    "retained coordinator revision limit exceeded".into(),
                ));
            }
            let _ = self
                .domain
                .revisions
                .lock()
                .insert(new_revision, Arc::clone(&settings));
            let _ = self.desired.insert(new_revision, BTreeSet::new());
            let (receipt, receiver) = ProviderReceipt::channel();
            self.provider_pending = Some(receiver);
            if self
                .lifecycle
                .try_send(CoordinatorLifecycleEvent::Prepare {
                    operation,
                    revision: new_revision,
                    settings,
                    receipt,
                })
                .is_err()
            {
                self.provider_completed(Ok(Err(CoordinatorError::Capacity)))?;
            }
        } else {
            self.prepared(Ok(()), true);
        }
        Ok(())
    }
    fn prepared(&mut self, result: Result<(), CoordinatorError>, definite: bool) {
        if let Some(stage) = &mut self.stage {
            // An explicit failed preparation promises cleanup. Losing its
            // receipt proves nothing about candidate workers; abort must join
            // them before another revision can be staged.
            stage.prepare_cleanup_confirmed = result.is_err() && definite;
            stage.provider_done = true;
            let succeeded = result.is_ok();
            if let Some(receipt) = stage.prepare.take() {
                receipt
                    .finish(result.map(|()| ReconciliationOutcome::Prepared(stage.new_revision)));
            }
            if succeeded {
                self.phase(ReconciliationPhase::Prepared);
            }
        }
    }
    fn rebalance(&mut self) {
        let mut loads: BTreeMap<_, usize> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.eligible
                    && session.state == ParticipantState::ReadyForAssignments
                    && session.port.member.alive.load(Ordering::Acquire)
            })
            .map(|(id, _)| (*id, 0))
            .collect();
        for entry in self.catalog.values() {
            if let Some(phase) = &entry.phase
                && let Some(load) = loads.get_mut(&identity(phase).session)
            {
                *load += 1;
            }
        }
        let ids: Vec<_> = self.catalog.keys().cloned().collect();
        for id in ids {
            let owner = self.catalog[&id]
                .phase
                .as_ref()
                .map(|phase| identity(phase).session);
            let Some(owner) = owner else {
                continue;
            };
            let target = loads
                .iter()
                .filter(|(session, _)| self.eligible(**session, &id))
                .min_by_key(|(session, load)| (**load, **session))
                .map(|(session, load)| (*session, *load));
            if let Some((target, load)) = target
                && loads
                    .get(&owner)
                    .is_some_and(|owner_load| *owner_load > load + 1)
            {
                *loads.get_mut(&owner).expect("owner load") -= 1;
                *loads.get_mut(&target).expect("target load") += 1;
                self.catalog.get_mut(&id).expect("entry").target = Some(target);
                self.revoke(&id);
            }
        }
    }
    fn activate(
        &mut self,
        spec: ParticipantSpec,
        departing: bool,
        receipt: ReceiptCompleter,
    ) -> Result<(), CoordinatorError> {
        if self.domain.admission.is_stopping() {
            receipt.finish(Err(CoordinatorError::Unavailable));
            return Ok(());
        }
        let target = self
            .sessions
            .iter()
            .find(|(id, session)| {
                id.core_id == spec.core_id
                    && id.generation == spec.generation
                    && session.port.member.alive.load(Ordering::Acquire)
            })
            .map(|(id, _)| *id);
        if !departing
            && target
                .is_none_or(|id| self.sessions[&id].state != ParticipantState::ReadyForAssignments)
        {
            receipt.finish(Err(CoordinatorError::Stale));
            return Ok(());
        }
        let retiring: BTreeSet<_> = self
            .sessions
            .keys()
            .copied()
            .filter(|id| {
                id.core_id == spec.core_id
                    && if departing {
                        id.generation == spec.generation
                    } else {
                        Some(*id) != target
                    }
            })
            .collect();
        for (id, session) in &mut self.sessions {
            if retiring.contains(id) {
                session.eligible = false;
            }
            if !departing && Some(*id) == target {
                session.eligible = true;
            }
        }
        let revoke: Vec<_> = self
            .catalog
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .phase
                    .as_ref()
                    .filter(|phase| retiring.contains(&identity(phase).session))
                    .map(|_| id.clone())
            })
            .collect();
        for id in revoke {
            self.revoke(&id);
        }
        self.rebalance();
        let required = self
            .catalog
            .keys()
            .filter(|id| self.wanted(id))
            .cloned()
            .collect();
        self.activation = Some(Activation {
            receipt,
            retiring,
            required,
            target: if departing { None } else { target },
        });
        self.phase(ReconciliationPhase::Activating);
        self.allocate()
    }
    fn finish(
        &mut self,
        operation: OperationId,
        commit: bool,
        receipt: ReceiptCompleter,
    ) -> Result<(), CoordinatorError> {
        let Some(stage) = &self.stage else {
            receipt.finish(Err(CoordinatorError::Stale));
            return Ok(());
        };
        if stage.operation != operation {
            receipt.finish(Err(CoordinatorError::Stale));
            return Ok(());
        }
        if commit && stage.phase == ReconciliationPhase::Committed {
            receipt.finish(Ok(ReconciliationOutcome::Committed));
            return Ok(());
        }
        if !commit && self.domain.commit_decision.load(Ordering::Acquire) == operation.0 {
            receipt.finish(Err(CoordinatorError::Invalid(
                "committed reconciliation cannot abort",
            )));
            return Ok(());
        }
        if let Some(activation) = self.activation.take() {
            activation.receipt.finish(Err(CoordinatorError::Stale));
        }
        self.provider_pending = None;
        if let Some(stage) = &mut self.stage {
            if let Some(prepare) = stage.prepare.take() {
                prepare.finish(Err(CoordinatorError::Stale));
            }
            stage.finish = Some(receipt);
            stage.provider_done =
                stage.old_revision == stage.new_revision || stage.prepare_cleanup_confirmed;
        }
        self.phase(if commit {
            ReconciliationPhase::CommitDecided
        } else {
            ReconciliationPhase::Aborting
        });
        let stage = self.stage.as_ref().expect("stage");
        let new_revision = stage.new_revision;
        let changed = stage.old_revision != stage.new_revision && !stage.prepare_cleanup_confirmed;
        if commit {
            self.domain
                .current_revision
                .store(new_revision, Ordering::Release);
        } else {
            for (id, session) in &mut self.sessions {
                session.eligible =
                    stage
                        .prior
                        .get(&id.core_id)
                        .is_some_and(|(generation, revision)| {
                            *generation == id.generation
                                && *revision == session.port.member.revision
                        })
                        && session.port.member.alive.load(Ordering::Acquire);
            }
            let revoke: Vec<_> = self
                .catalog
                .iter()
                .filter_map(|(id, entry)| {
                    entry
                        .phase
                        .as_ref()
                        .filter(|phase| !self.sessions[&identity(phase).session].eligible)
                        .map(|_| id.clone())
                })
                .collect();
            for id in revoke {
                self.revoke(&id);
            }
        }
        if changed {
            let (receipt, receiver) = ProviderReceipt::channel();
            self.provider_pending = Some(receiver);
            let event = if commit {
                CoordinatorLifecycleEvent::Commit {
                    operation,
                    revision: new_revision,
                    receipt,
                }
            } else {
                CoordinatorLifecycleEvent::Abort {
                    operation,
                    revision: new_revision,
                    receipt,
                }
            };
            if self.lifecycle.try_send(event).is_err() {
                self.provider_completed(Ok(Err(CoordinatorError::Capacity)))?;
            }
        }
        self.allocate()
    }
    pub fn provider_completed(
        &mut self,
        result: Result<Result<(), CoordinatorError>, oneshot::error::RecvError>,
    ) -> Result<(), CoordinatorError> {
        self.provider_pending = None;
        let definite = result.is_ok();
        let result = result.unwrap_or_else(|_| {
            Err(CoordinatorError::Failed(
                "provider receipt lost; cleanup outcome unknown".into(),
            ))
        });
        if self
            .stage
            .as_ref()
            .is_some_and(|stage| stage.phase == ReconciliationPhase::Preparing)
        {
            self.prepared(result, definite);
        } else if let Some(stage) = &mut self.stage {
            match result {
                Ok(()) => stage.provider_done = true,
                Err(error) => {
                    if let Some(receipt) = stage.finish.take() {
                        receipt.finish(Err(error));
                    }
                }
            }
        }
        Ok(())
    }
    pub fn sweep_exits(&mut self) -> Result<(), CoordinatorError> {
        let dead: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                !session.port.member.alive.load(Ordering::Acquire)
                    && session.port.member.owned.load(Ordering::Acquire) == 0
                    && !self.catalog.values().any(|entry| {
                        entry.pending
                            && entry.phase.as_ref().is_some_and(|phase| {
                                identity(phase).session == session.port.member.session
                            })
                    })
            })
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            let offered: Vec<_> = self
                .catalog
                .iter()
                .filter_map(|(work, entry)| {
                    entry
                        .phase
                        .as_ref()
                        .filter(|phase| identity(phase).session == id)
                        .map(|_| work.clone())
                })
                .collect();
            for work in offered {
                self.revoke(&work);
            }
            let _ = self.sessions.remove(&id);
            let _ = self.notices.lock().remove(&id);
        }
        self.garbage_collect();
        self.allocate()
    }
    fn settled(
        &self,
        required: &BTreeSet<WorkId>,
        retiring: &BTreeSet<ParticipantSession>,
    ) -> bool {
        if self.catalog.values().any(|entry| {
            entry
                .phase
                .as_ref()
                .is_some_and(|phase| retiring.contains(&identity(phase).session))
        }) {
            return false;
        }
        required.iter().all(|id| {
            !self.wanted(id)
                || self
                    .catalog
                    .get(id)
                    .and_then(|entry| entry.phase.as_ref())
                    .is_some_and(|phase| match phase {
                        AssignmentPhase::Active(grant) => grant.lease.lock().accepting,
                        _ => false,
                    })
        })
    }
    fn reclaim_unbound_candidates(&mut self) {
        // Match the registration lock order. Binding an endpoint and discarding
        // it must be atomic with respect to take(); a bound node owns cleanup.
        let mut members = self.domain.members.lock();
        let mut participants = self.participants.lock();
        let prior = &self.stage.as_ref().expect("aborting stage").prior;
        let abandoned: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                !session.eligible
                    && !prior.get(&session.port.member.session.core_id).is_some_and(
                        |(generation, revision)| {
                            *generation == session.port.member.session.generation
                                && *revision == session.port.member.revision
                        },
                    )
                    && !session.port.member.bound.load(Ordering::Acquire)
                    && session.port.member.owned.load(Ordering::Acquire) == 0
            })
            .map(|(id, _)| *id)
            .collect();
        for id in abandoned {
            if let Some(member) = members.remove(&id) {
                member.alive.store(false, Ordering::Release);
            }
            let _ = participants.remove(&(id.core_id, id.generation));
            let _ = self.notices.lock().remove(&id);
            let _ = self.sessions.remove(&id);
        }
    }
    pub fn progress(&mut self) -> Result<(), CoordinatorError> {
        if let Some(activation) = &self.activation {
            if activation.target.is_some_and(|target| !self.live(target)) {
                self.activation
                    .take()
                    .expect("activation")
                    .receipt
                    .finish(Err(CoordinatorError::Unavailable));
            } else if self.settled(&activation.required, &activation.retiring) {
                self.activation
                    .take()
                    .expect("activation")
                    .receipt
                    .finish(Ok(ReconciliationOutcome::Activated));
                self.phase(ReconciliationPhase::Activated);
            }
        }
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        if !stage.provider_done
            || self.catalog.values().any(|entry| entry.pending)
            || !matches!(
                stage.phase,
                ReconciliationPhase::CommitDecided | ReconciliationPhase::Aborting
            )
        {
            return Ok(());
        }
        let commit = stage.phase == ReconciliationPhase::CommitDecided;
        if self
            .catalog
            .values()
            .any(|entry| matches!(entry.phase, Some(AssignmentPhase::Revoking(_))))
        {
            return Ok(());
        }
        if !commit {
            let required: BTreeSet<_> = self
                .catalog
                .keys()
                .filter(|id| self.wanted(id))
                .cloned()
                .collect();
            if !self.settled(&required, &BTreeSet::new()) {
                return Ok(());
            }
        }
        let discard = if commit {
            stage.old_revision
        } else {
            stage.new_revision
        };
        let keep = if commit {
            stage.new_revision
        } else {
            stage.old_revision
        };
        if discard != keep {
            if self.catalog.values().any(|entry| {
                entry
                    .phase
                    .as_ref()
                    .is_some_and(|phase| identity(phase).revision == discard)
            }) {
                return Ok(());
            }
            let _ = self.domain.revisions.lock().remove(&discard);
            let _ = self.desired.remove(&discard);
        }
        self.garbage_collect();
        if !commit {
            self.reclaim_unbound_candidates();
        }
        let outcome = if commit {
            ReconciliationOutcome::Committed
        } else {
            ReconciliationOutcome::Aborted
        };
        if let Some(receipt) = self.stage.as_mut().expect("stage").finish.take() {
            receipt.finish(Ok(outcome));
        }
        self.phase(if commit {
            ReconciliationPhase::Committed
        } else {
            ReconciliationPhase::Aborted
        });
        self.publish()
    }
}
