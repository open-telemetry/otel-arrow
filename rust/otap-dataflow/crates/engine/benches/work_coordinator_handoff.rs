// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Cooperative handoff with a static catalog and no external I/O.
//! Run with cargo bench -p otel-arrow-dfe-engine --bench work_coordinator_handoff.

use async_trait::async_trait;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_engine::work_coordinator::*;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Builder, sync::oneshot, task::LocalSet};

struct Targets {
    count: usize,
    initialized: oneshot::Sender<()>,
}

impl WorkProtocol for Targets {
    type Work = ();
    type ParticipantRequest = ();
    type CoordinatorNotice = ();
}

#[async_trait(?Send)]
impl WorkCoordinator<Self> for Targets {
    async fn run(
        self: Box<Self>,
        mut runtime: CoordinatorRuntime<Self>,
    ) -> Result<(), CoordinatorError> {
        runtime
            .replace_catalog(
                (0..self.count)
                    .map(|i| WorkSpec {
                        id: WorkId(format!("target-{i}")),
                        work: (),
                    })
                    .collect(),
            )
            .await?;
        runtime.ready()?;
        let _ = self.initialized.send(());
        runtime.shutdown_requested().await;
        Ok(())
    }
}

async fn install(
    reader: &mut WorkParticipant<Targets>,
    count: usize,
) -> Result<(), CoordinatorError> {
    let offers = reader.resynchronize()?;
    assert_eq!(offers.assignments.len(), count);
    for assignment in &offers.assignments {
        let AssignmentPhase::Offered(id) = &assignment.phase else {
            panic!("expected offer")
        };
        reader.accept(id).await?;
    }
    let active = reader.resynchronize()?;
    for assignment in &active.assignments {
        let AssignmentPhase::Active(grant) = &assignment.phase else {
            panic!("expected active grant")
        };
        reader.activated(grant).await?;
    }
    Ok(())
}

async fn handoff(count: usize) -> Result<Duration, CoordinatorError> {
    let (initialized, startup) = oneshot::channel();
    let mut declaration = CoordinatorDeclaration::new::<Targets, _>("targets", move || {
        Box::new(Targets { count, initialized })
    })
    .with_reconciliation(serde_json::Value::Null, |old, new| old == new);
    declaration.limits.catalog_items = count;
    let (binding, task) = declaration.prepare(
        CoordinatorKey {
            group_id: "bench".into(),
            pipeline_id: "handoff".into(),
            node_id: "source".into(),
            role: "targets".into(),
        },
        vec![ParticipantSession {
            core_id: 0,
            generation: 0,
            nonce: 1,
        }],
        Arc::new(|error| panic!("{error}")),
    )?;
    let (ready, run) = task.into_parts();
    let host = tokio::task::spawn_local(run());
    // The host and both readers use one LocalSet. Await catalog publication
    // without blocking the host on the controller's synchronous readiness API.
    startup.await.expect("provider initialized");
    ready
        .try_recv()
        .expect("provider ready")
        .map_err(CoordinatorError::Failed)?;
    let mut old = binding.take::<Targets>(0, 0)?;
    old.ready_for_assignments().await?;
    install(&mut old, count).await?;
    let prepared = binding.prepare_reconciliation(Arc::new(serde_json::Value::Null))?;
    let _ = prepared.wait().await?;
    let spec = ParticipantSpec {
        core_id: 0,
        generation: 1,
    };
    let _ = binding.register_instance(spec, 0)?.wait().await?;
    let mut new = binding.take::<Targets>(0, 1)?;
    new.ready_for_assignments().await?;
    let _ = old.resynchronize()?;

    let start = Instant::now();
    let activation = binding.activate_instance(spec)?;
    let ParticipantEvent::Assignments(revoked) = old.recv().await? else {
        panic!("expected revocation")
    };
    for assignment in &revoked.assignments {
        let AssignmentPhase::Revoking(grant) = &assignment.phase else {
            panic!("expected revoking grant")
        };
        old.released(grant).await?;
    }
    install(&mut new, count).await?;
    let _ = activation.wait().await?;
    let elapsed = start.elapsed();

    let _ = binding.commit(prepared.operation())?.wait().await?;
    binding.stop();
    host.await.expect("host joined").expect("host stopped");
    Ok(elapsed)
}

fn benchmark(c: &mut Criterion) {
    let runtime = Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let mut group = c.benchmark_group("cooperative_handoff");
    for count in [512, 1024, 2048, 4096] {
        let _ = group.throughput(Throughput::Elements(count as u64));
        let _ = group.bench_function(count.to_string(), |b| {
            b.iter_custom(|iterations| {
                runtime.block_on(LocalSet::new().run_until(async {
                    let mut total = Duration::ZERO;
                    for _ in 0..iterations {
                        total += handoff(count).await.expect("handoff");
                    }
                    total
                }))
            });
        });
    }
    group.finish();
}

criterion_group!(benches, benchmark);
criterion_main!(benches);
