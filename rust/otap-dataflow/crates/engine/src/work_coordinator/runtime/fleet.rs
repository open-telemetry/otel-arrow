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
    placement: Placement,
    load: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Serving,
    Candidate(OperationId),
    Recovery,
    Retired,
}
struct Entry<P: WorkProtocol> {
    versions: BTreeMap<u64, Arc<WorkSpec<P>>>,
    phase: Option<AssignmentPhase>,
    target: Option<ParticipantSession>,
    release_deadline: Option<Instant>,
    // Index in the owner's dense snapshot while phase is Some.
    slot: usize,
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
    // Rebuild on structural changes. Individual acknowledgements only touch
    // their own work ID, even while a full fleet handoff is pending.
    waiting: BTreeSet<WorkId>,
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
                            load: 0,
                            placement: Placement::Serving,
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
            waiting: BTreeSet::new(),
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
            session.placement == Placement::Serving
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
        self.refresh_waiting();
        for entry in self.catalog.values_mut() {
            if let Some(phase) = &entry.phase {
                let grant = identity(phase);
                let work = entry
                    .versions
                    .get(&grant.revision)
                    .ok_or(CoordinatorError::Stale)?;
                let snapshot = snapshots
                    .get_mut(&grant.session)
                    .ok_or(CoordinatorError::Stale)?;
                entry.slot = snapshot.len();
                snapshot.push(WorkAssignment {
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
                Some(AssignmentPhase::Active(grant)) => {
                    grant.lease.lock().state = LeaseState::Closed;
                    let deadline = Instant::now() + self.domain.limits.release_timeout;
                    entry.release_deadline = Some(deadline);
                    let _ = self
                        .release_deadlines
                        .insert((deadline, grant.identity().term));
                    Some(AssignmentPhase::Revoking(grant))
                }
                // A second revocation must not extend the original deadline.
                revoking @ Some(AssignmentPhase::Revoking(_)) => revoking,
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
        for session in self.sessions.values_mut() {
            session.load = 0;
        }
        let mut unassigned = Vec::new();
        for (id, entry) in &self.catalog {
            if let Some(phase) = &entry.phase {
                self.sessions
                    .get_mut(&identity(phase).session)
                    .ok_or(CoordinatorError::Stale)?
                    .load += 1;
            } else {
                unassigned.push(id.clone());
            }
        }
        for id in unassigned {
            let _ = self.offer(&id)?;
        }
        self.publish()
    }

    fn offer(&mut self, id: &WorkId) -> Result<Option<ParticipantSession>, CoordinatorError> {
        let target = self.catalog[id]
            .target
            .filter(|target| self.eligible(*target, id))
            .or_else(|| {
                self.sessions
                    .iter()
                    .filter(|(session, _)| self.eligible(**session, id))
                    .min_by_key(|(session, state)| (state.load, **session))
                    .map(|(session, _)| *session)
            });
        if let Some(target) = target {
            self.term = self
                .term
                .checked_add(1)
                .ok_or_else(|| CoordinatorError::Failed("assignment term overflow".into()))?;
            let session = self.sessions.get_mut(&target).expect("eligible session");
            let entry = self.catalog.get_mut(id).expect("catalog entry");
            entry.phase = Some(AssignmentPhase::Offered(GrantIdentity {
                incarnation: self.incarnation,
                work_id: id.clone(),
                session: target,
                revision: session.port.member.revision,
                term: self.term,
            }));
            entry.target = None;
            session.load += 1;
        }
        Ok(target)
    }

    // A release changes one entry and at most two session snapshots. Keep
    // retained views immutable and repair the index of the swapped-in item.
    fn released(&mut self, grant: &GrantIdentity) -> Result<(), CoordinatorError> {
        let id = &grant.work_id;
        let entry = self.catalog.get_mut(id).expect("retiring entry");
        // A cancelled activation was never published as an executable grant.
        let revoking = matches!(entry.phase, Some(AssignmentPhase::Revoking(_)));
        entry.pending = false;
        entry.cancelled_offer = false;
        if let Some(deadline) = entry.release_deadline.take() {
            let _ = self.release_deadlines.remove(&(deadline, grant.term));
        }
        entry.phase = None;
        entry.versions.retain(|revision, _| {
            self.desired
                .get(revision)
                .is_some_and(|desired| desired.contains(id))
        });
        let slot = entry.slot;
        if entry.versions.is_empty() {
            let _ = self.catalog.remove(id);
        }
        let old = self
            .sessions
            .get_mut(&grant.session)
            .expect("releasing session");
        if revoking {
            let _ = old.port.member.owned.fetch_sub(1, Ordering::AcqRel);
        }
        old.load -= 1;
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| CoordinatorError::Failed("assignment revision overflow".into()))?;
        old.port.assignments.send_modify(|view| {
            let view = Arc::make_mut(view);
            let _ = view.assignments.swap_remove(slot);
            if let Some(moved) = view.assignments.get(slot) {
                self.catalog
                    .get_mut(&moved.work.id)
                    .expect("moved assignment")
                    .slot = slot;
            }
            view.revision = self.revision;
        });

        let mut offered = false;
        if self.catalog.contains_key(id)
            && !self.domain.admission.is_stopping()
            && let Some(target) = self.offer(id)?
        {
            // Rollback can reoffer to the same reader. Its removal and new
            // offer are separate observable snapshots, even if coalesced.
            if target == grant.session {
                self.revision = self.revision.checked_add(1).ok_or_else(|| {
                    CoordinatorError::Failed("assignment revision overflow".into())
                })?;
            }
            let entry = self.catalog.get_mut(id).expect("offered entry");
            let next = &self.sessions[&target];
            let work = Arc::clone(&entry.versions[&next.port.member.revision]);
            let phase = entry.phase.clone().expect("new offer");
            next.port.assignments.send_modify(|view| {
                let view = Arc::make_mut(view);
                entry.slot = view.assignments.len();
                view.assignments.push(WorkAssignment { work, phase });
                view.revision = self.revision;
            });
            offered = true;
        }
        if !offered
            || self
                .activation
                .as_ref()
                .is_some_and(|a| !a.required.contains(id))
        {
            let _ = self.waiting.remove(id);
        }
        let mut status = self.domain.status.lock();
        if revoking {
            status.revoking_assignments -= 1;
        }
        status.catalog_items = self.catalog.len();
        Ok(())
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
                    slot: 0,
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
        for id in revoke {
            self.revoke(&id);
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
                self.domain
                    .admission
                    .check_admission()
                    .map_err(|_| CoordinatorError::Unavailable)?;
                if !self.eligible(control.session, &grant.work_id) {
                    return Err(CoordinatorError::Unavailable);
                }
                self.catalog.get_mut(&grant.work_id).expect("entry").pending = true;
                Ok(Some(BackendKind::Activate))
            }
            (AckKind::Activated, AssignmentPhase::Active(active)) if active.identity() == grant => {
                self.domain
                    .admission
                    .check_admission()
                    .map_err(|_| CoordinatorError::Unavailable)?;
                let mut lease = active.lease.lock();
                if lease.state == LeaseState::Closed {
                    return Err(CoordinatorError::Stale);
                }
                lease.state = LeaseState::Accepting;
                let _ = self.waiting.remove(&grant.work_id);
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
                            snapshot.assignments[entry.slot].phase = phase;
                            snapshot.revision = self.revision;
                        });
                    self.domain.status.lock().active_assignments += 1;
                }
            }
            BackendKind::Retire => {
                self.released(&grant)?;
                if !self.live(grant.session) {
                    self.sweep_exits()?;
                }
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
                            load: 0,
                            placement: match self.stage.as_ref() {
                                Some(stage)
                                    if !matches!(
                                        stage.phase,
                                        ReconciliationPhase::Committed
                                            | ReconciliationPhase::Aborted
                                            | ReconciliationPhase::CommitDecided
                                    ) =>
                                {
                                    Placement::Candidate(stage.operation)
                                }
                                _ => Placement::Recovery,
                            },
                        },
                    );
                    self.publish()?;
                    receipt.finish(Ok(ReconciliationOutcome::Registered(session)));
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
            HostControl::Activate(session, departing, receipt) => {
                self.activate(session, departing, receipt)?;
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
                session.placement == Placement::Serving
                    && session.port.member.alive.load(Ordering::Acquire)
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
            let revision = stage.new_revision;
            let receipt = stage.prepare.take();
            if succeeded {
                self.phase(ReconciliationPhase::Prepared);
            }
            if let Some(receipt) = receipt {
                receipt.finish(result.map(|()| ReconciliationOutcome::Prepared(revision)));
            }
        }
    }
    fn rebalance(&mut self) {
        let mut loads: BTreeMap<_, usize> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.placement == Placement::Serving
                    && session.state == ParticipantState::ReadyForAssignments
                    && session.port.member.alive.load(Ordering::Acquire)
            })
            .map(|(id, _)| (*id, 0))
            .collect();
        // Account for work already moving off retiring sessions first. A
        // one-for-one replacement should not also revoke a balanced peer.
        let mut retained = Vec::new();
        let mut unplaced = Vec::new();
        for (id, entry) in &self.catalog {
            if let Some(phase) = &entry.phase
                && let Some(load) = loads.get_mut(&identity(phase).session)
            {
                *load += 1;
                retained.push((id.clone(), identity(phase).session));
            } else {
                unplaced.push(id.clone());
            }
        }
        for id in unplaced {
            let target = loads
                .iter()
                .filter(|(session, _)| self.eligible(**session, &id))
                .min_by_key(|(session, load)| (**load, **session))
                .map(|(session, _)| *session);
            if let Some(target) = target {
                *loads.get_mut(&target).expect("target load") += 1;
            }
            self.catalog.get_mut(&id).expect("entry").target = target;
        }
        for (id, owner) in retained {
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
    // Only a registration from the current operation may displace a reader.
    // Rollback can relaunch an exited predecessor with a fresh nonce.
    fn may_activate(&self, id: ParticipantSession) -> bool {
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        if !self.live(id) || session.state != ParticipantState::ReadyForAssignments {
            return false;
        }
        let revision = session.port.member.revision;
        match (session.placement, &self.stage) {
            (Placement::Candidate(operation), Some(stage)) if operation == stage.operation => {
                match stage.phase {
                    ReconciliationPhase::Prepared | ReconciliationPhase::Activated => {
                        revision == stage.new_revision
                    }
                    ReconciliationPhase::Aborting => {
                        stage.prior.get(&id.core_id) == Some(&(id.generation, revision))
                    }
                    _ => false,
                }
            }
            (Placement::Recovery, stage) => {
                revision == self.domain.current_revision.load(Ordering::Acquire)
                    && !self.sessions.iter().any(|(other, session)| {
                        other.core_id == id.core_id
                            && session.placement == Placement::Serving
                            && self.live(*other)
                    })
                    && stage.as_ref().is_none_or(|s| {
                        matches!(
                            s.phase,
                            ReconciliationPhase::Committed
                                | ReconciliationPhase::Aborted
                                | ReconciliationPhase::CommitDecided
                        )
                    })
            }
            _ => false,
        }
    }

    fn activate(
        &mut self,
        target: ParticipantSession,
        departing: bool,
        receipt: ReceiptCompleter,
    ) -> Result<(), CoordinatorError> {
        if self.domain.admission.is_stopping() {
            receipt.finish(Err(CoordinatorError::Unavailable));
            return Ok(());
        }
        if !departing && !self.may_activate(target) {
            receipt.finish(Err(CoordinatorError::Stale));
            return Ok(());
        }
        if let Some(active) = &self.activation {
            if departing
                && self.sessions.get(&target).is_some_and(|session| {
                    matches!(
                        session.placement,
                        Placement::Candidate(_) | Placement::Recovery
                    )
                })
            {
                // An unrelated core may still be recovering. An unpromoted
                // standby owns no work and can drain without displacing it.
                self.sessions.get_mut(&target).expect("standby").placement = Placement::Retired;
                receipt.finish(Ok(ReconciliationOutcome::Activated));
                return Ok(());
            }
            if departing && active.target == Some(target) {
                // A recovery deadline can expire after Accept but before
                // Activated. Revoke the exact candidate and await its release.
                self.activation
                    .take()
                    .expect("pending activation")
                    .receipt
                    .finish(Err(CoordinatorError::Stale));
            } else {
                receipt.finish(Err(CoordinatorError::Invalid(
                    "ownership transition already pending",
                )));
                return Ok(());
            }
        }
        let mut retiring = BTreeSet::new();
        for (id, session) in &mut self.sessions {
            if id.core_id != target.core_id {
                continue;
            }
            if !departing && *id == target {
                session.placement = Placement::Serving;
            } else if !departing || *id == target {
                session.placement = Placement::Retired;
                let _ = retiring.insert(*id);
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
            target: (!departing).then_some(target),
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
                let restore = stage
                    .prior
                    .get(&id.core_id)
                    .is_some_and(|(generation, revision)| {
                        *generation == id.generation && *revision == session.port.member.revision
                    })
                    && session.port.member.alive.load(Ordering::Acquire);
                session.placement = if restore {
                    Placement::Serving
                } else {
                    Placement::Retired
                };
            }
            let revoke: Vec<_> = self
                .catalog
                .iter()
                .filter_map(|(id, entry)| {
                    entry
                        .phase
                        .as_ref()
                        .filter(|phase| {
                            self.sessions[&identity(phase).session].placement != Placement::Serving
                        })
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
    fn refresh_waiting(&mut self) {
        self.waiting.clear();
        let aborting = self
            .stage
            .as_ref()
            .is_some_and(|stage| stage.phase == ReconciliationPhase::Aborting);
        if self.activation.is_none() && !aborting {
            return;
        }
        for (id, entry) in &self.catalog {
            let required = match &self.activation {
                Some(activation) => {
                    activation.required.contains(id) && self.wanted(id)
                        || entry.phase.as_ref().is_some_and(|phase| {
                            activation.retiring.contains(&identity(phase).session)
                        })
                }
                None => self.wanted(id),
            };
            if required
                && !matches!(&entry.phase, Some(AssignmentPhase::Active(grant))
                if grant.lease.lock().state == LeaseState::Accepting)
            {
                let _ = self.waiting.insert(id.clone());
            }
        }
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
                session.placement != Placement::Serving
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
            } else if self.waiting.is_empty() {
                let activation = self.activation.take().expect("activation");
                self.domain.serving.store(
                    self.sessions
                        .values()
                        .filter(|session| session.placement == Placement::Serving)
                        .count(),
                    Ordering::Release,
                );
                self.phase(ReconciliationPhase::Activated);
                activation
                    .receipt
                    .finish(Ok(ReconciliationOutcome::Activated));
                self.refresh_waiting();
            }
        }
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        if !stage.provider_done
            || self.backend_pending.is_some()
            || !matches!(
                stage.phase,
                ReconciliationPhase::CommitDecided | ReconciliationPhase::Aborting
            )
        {
            return Ok(());
        }
        let commit = stage.phase == ReconciliationPhase::CommitDecided;
        if !self.release_deadlines.is_empty() || self.activation.is_some() {
            return Ok(());
        }
        if !commit {
            if !self.waiting.is_empty() {
                return Ok(());
            }
            // An empty set of currently placeable targets is not evidence of
            // restoration. A switched-out core may still need to relaunch.
            if !stage.prior.iter().all(|(core, (generation, revision))| {
                self.sessions.iter().any(|(id, session)| {
                    id.core_id == *core
                        && id.generation == *generation
                        && session.port.member.revision == *revision
                        && session.placement == Placement::Serving
                        && session.state == ParticipantState::ReadyForAssignments
                        && session.port.member.alive.load(Ordering::Acquire)
                })
            }) {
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
        self.publish()?;
        self.phase(if commit {
            ReconciliationPhase::Committed
        } else {
            ReconciliationPhase::Aborted
        });
        if let Some(receipt) = self.stage.as_mut().expect("stage").finish.take() {
            receipt.finish(Ok(outcome));
        }
        Ok(())
    }
}
