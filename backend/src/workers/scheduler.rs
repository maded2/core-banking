use std::time::Duration;

use chrono::{NaiveDate, Utc};
use sqlx::PgPool;
use tokio::sync::watch;

use crate::error::Result;
use crate::service::{lifecycle, payments};

#[derive(Debug, Default)]
pub struct PeriodicRunReport {
    pub acquired_leader_lock: bool,
    pub schedules_due: usize,
    pub payments_submitted: usize,
    pub dormancy_noticed: usize,
    pub dormancy_made_dormant: usize,
}

/// Execute one periodic worker pass under a PostgreSQL advisory lock so
/// multiple replicas never double-execute due schedules or dormancy scans.
pub async fn run_periodic_jobs_once(
    pool: &PgPool,
    as_of: NaiveDate,
    actor: &str,
) -> Result<PeriodicRunReport> {
    let mut lock_conn = pool.acquire().await?;
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('corebank-periodic-worker', 0))",
    )
    .fetch_one(&mut *lock_conn)
    .await?;

    if !acquired {
        return Ok(PeriodicRunReport {
            acquired_leader_lock: false,
            ..Default::default()
        });
    }

    let run_res = async {
        let sched = payments::run_due_schedules(pool, as_of).await?;
        let dorm = lifecycle::scan_dormancy(pool, as_of, actor).await?;
        Ok::<_, crate::error::Error>(PeriodicRunReport {
            acquired_leader_lock: true,
            schedules_due: sched.schedules_due,
            payments_submitted: sched.payments_submitted,
            dormancy_noticed: dorm.noticed.len(),
            dormancy_made_dormant: dorm.made_dormant.len(),
        })
    }
    .await;

    let _ = sqlx::query_scalar::<_, bool>(
        "SELECT pg_advisory_unlock(hashtextextended('corebank-periodic-worker', 0))",
    )
    .fetch_one(&mut *lock_conn)
    .await;

    run_res
}

/// Run periodic jobs on `interval` until `shutdown` signals `true`.
pub async fn run_scheduler_loop(
    pool: PgPool,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let today = Utc::now().date_naive();
        match run_periodic_jobs_once(&pool, today, "scheduler-worker").await {
            Ok(report) if report.acquired_leader_lock => {
                tracing::info!(
                    schedules_due = report.schedules_due,
                    payments_submitted = report.payments_submitted,
                    dormancy_noticed = report.dormancy_noticed,
                    dormancy_made_dormant = report.dormancy_made_dormant,
                    "periodic worker pass complete"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "periodic worker pass failed");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}
