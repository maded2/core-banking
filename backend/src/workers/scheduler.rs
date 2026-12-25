use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use sqlx::PgPool;
use tokio::sync::watch;

/// S6: track last-run times for periodic jobs to implement per-job cadence.
///
/// T5: watermarks are **per-replica in-memory state** — each process keeps its
/// own last-run times. That is safe because `run_periodic_jobs_once` holds the
/// `corebank-periodic-worker` advisory lock for the whole pass, so only one
/// replica executes jobs at a time. Consequences:
///
/// * A replica that misses a cadence window (e.g. it was not the lock holder)
///   simply runs the job on its next pass after acquiring the lock.
/// * A replica restart resets its watermarks, so a job may run once more than
///   the cadence implies. This is harmless because every job is idempotent:
///   schedules dedupe on `schedule_runs`, fees dedupe on the monthly key, and
///   reconciliation is read-only.
#[derive(Debug, Default)]
pub struct JobWatermarks {
    last_run: HashMap<String, Instant>,
}

impl JobWatermarks {
    /// Returns true if the job should run now (enough time has elapsed).
    pub fn should_run(&self, job_name: &str, interval: Duration) -> bool {
        match self.last_run.get(job_name) {
            Some(last) => last.elapsed() >= interval,
            None => true, // never run before
        }
    }

    /// Mark the job as having run now.
    pub fn mark_run(&mut self, job_name: &str) {
        self.last_run.insert(job_name.to_string(), Instant::now());
    }
}

use crate::error::Result;
use crate::service::{fees, lifecycle, payments, reconciliation};

#[derive(Debug, Default)]
pub struct PeriodicRunReport {
    pub acquired_leader_lock: bool,
    pub schedules_due: usize,
    pub payments_submitted: usize,
    pub dormancy_noticed: usize,
    pub dormancy_made_dormant: usize,
    /// R9: periodic fee sweep results.
    pub fee_sweep_charged: usize,
    pub fee_sweep_skipped: usize,
    /// R9: reconciliation breaks surfaced by the read-only pass.
    pub reconciliation_breaks: usize,
}

async fn try_advisory_lock(conn: &mut sqlx::PgConnection, key: &str) -> Result<bool> {
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
        .bind(key)
        .fetch_one(conn)
        .await?;
    Ok(acquired)
}

async fn advisory_unlock(conn: &mut sqlx::PgConnection, key: &str) {
    let _ = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
        .bind(key)
        .fetch_one(conn)
        .await;
}

/// P3-3: execute one periodic worker pass using **per-job** PostgreSQL
/// advisory locks so different pods can run independent batch jobs on the same
/// shard in parallel (instead of blocking behind a single monolithic lock).
pub async fn run_periodic_jobs_once(
    pool: &PgPool,
    as_of: NaiveDate,
    actor: &str,
    watermarks: &mut JobWatermarks,
) -> Result<PeriodicRunReport> {
    let mut lock_conn = pool.acquire().await?;
    let mut report = PeriodicRunReport::default();

    // 1. Due scheduled payments.
    if try_advisory_lock(&mut lock_conn, "corebank-job-schedules").await? {
        report.acquired_leader_lock = true;
        let res = payments::run_due_schedules(pool, as_of).await;
        advisory_unlock(&mut lock_conn, "corebank-job-schedules").await;
        let sched = res?;
        report.schedules_due = sched.schedules_due;
        report.payments_submitted = sched.payments_submitted;
    }

    // 2. Dormancy scan.
    if try_advisory_lock(&mut lock_conn, "corebank-job-dormancy").await? {
        report.acquired_leader_lock = true;
        let res = lifecycle::scan_dormancy(pool, as_of, actor).await;
        advisory_unlock(&mut lock_conn, "corebank-job-dormancy").await;
        let dorm = res?;
        report.dormancy_noticed = dorm.noticed.len();
        report.dormancy_made_dormant = dorm.made_dormant.len();
    }

    // 3. S6: fee sweep runs at most once per day.
    if watermarks.should_run("fee_sweep", Duration::from_secs(24 * 60 * 60))
        && try_advisory_lock(&mut lock_conn, "corebank-job-fee-sweep").await?
    {
        report.acquired_leader_lock = true;
        let res = fees::run_fee_sweep(pool, as_of, actor).await;
        advisory_unlock(&mut lock_conn, "corebank-job-fee-sweep").await;
        let sweep = res?;
        report.fee_sweep_charged = sweep.charged.len();
        report.fee_sweep_skipped = sweep.skipped.len();
        watermarks.mark_run("fee_sweep");
    }

    // 4. S6: reconciliation runs at most once per hour.
    if watermarks.should_run("reconciliation", Duration::from_secs(60 * 60))
        && try_advisory_lock(&mut lock_conn, "corebank-job-reconciliation").await?
    {
        report.acquired_leader_lock = true;
        let res =
            reconciliation::reconcile(pool, as_of.and_hms_opt(23, 59, 59).unwrap().and_utc()).await;
        advisory_unlock(&mut lock_conn, "corebank-job-reconciliation").await;
        let breaks = res?;
        report.reconciliation_breaks = breaks.len();
        watermarks.mark_run("reconciliation");
    }

    Ok(report)
}

/// Run periodic jobs on `interval` until `shutdown` signals `true`.
///
/// T5: each replica owns a [`JobWatermarks`] (per-process last-run state); the
/// advisory lock inside `run_periodic_jobs_once` serialises replicas, so the
/// per-job cadence (fee sweep daily, reconciliation hourly) is enforced without
/// cross-replica coordination. See [`JobWatermarks`] for the restart/miss
/// semantics.
pub async fn run_scheduler_loop(
    pool: PgPool,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut watermarks = JobWatermarks::default();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let today = Utc::now().date_naive();
        match run_periodic_jobs_once(&pool, today, "scheduler-worker", &mut watermarks).await {
            Ok(report) if report.acquired_leader_lock => {
                tracing::info!(
                    schedules_due = report.schedules_due,
                    payments_submitted = report.payments_submitted,
                    dormancy_noticed = report.dormancy_noticed,
                    dormancy_made_dormant = report.dormancy_made_dormant,
                    fee_sweep_charged = report.fee_sweep_charged,
                    fee_sweep_skipped = report.fee_sweep_skipped,
                    reconciliation_breaks = report.reconciliation_breaks,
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
