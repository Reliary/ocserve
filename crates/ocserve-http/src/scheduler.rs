//! Automation runner — the firing half of v2 `experimental.automation.*`.
//!
//! 2.6.3 deleted `/api/experimental/schedule` and replaced it with
//! automations (triggers at/every/cron/event, actions prompt/shell/code).
//! Like the schedule runner it replaces, this loop never holds a session lock:
//! a prompt action admits into the target session's inbox through
//! `v2::admit_typed` (the shared coordinator wake path), so an automation
//! cannot run concurrently with a user turn and obeys the same abort
//! machinery.
//!
//! Time parsing and per-row transitions live with the route handlers
//! (`crate::v2_263::automation`); this module only wakes up on schedule.

use crate::AppState;
use std::sync::Arc;
use std::time::Duration;

/// Re-read the table at least this often (clock jumps, lost wakes).
const MAX_SLEEP_MS: i64 = 30_000;
/// Minimum interval between passes.
const MIN_SLEEP_MS: i64 = 1_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Start the runner. Spawned once from `serve`; the table is re-read every
/// pass, so enabling/creating an automation needs no restart.
pub fn spawn(st: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        loop {
            let sleep_ms = match pass(&st).await {
                Ok(next) => next,
                Err(e) => {
                    tracing::warn!("automation tick failed: {e:#}");
                    MAX_SLEEP_MS
                }
            };
            tokio::time::sleep(Duration::from_millis(
                sleep_ms.clamp(MIN_SLEEP_MS, MAX_SLEEP_MS) as u64,
            ))
            .await;
        }
    });
}

/// Test seam: one pass with the SAME code the loop uses.
#[doc(hidden)]
pub async fn pass_for_test(st: &Arc<AppState>) -> i64 {
    match pass(st).await {
        Ok(ms) => ms,
        Err(e) => {
            tracing::warn!("automation test pass failed: {e:#}");
            MAX_SLEEP_MS
        }
    }
}

async fn pass(st: &Arc<AppState>) -> anyhow::Result<i64> {
    let now = now_ms();
    let fired = crate::v2_263::tick_automations(st, now).await?;
    if fired > 0 {
        ocserve_metrics::labeled_counter(
            "ocserve_automation_fired_total",
            "result=\"fired\"",
            fired as u64,
        );
    }
    let next = crate::v2_263::next_automation_wake(st, now).await?;
    Ok(match next {
        Some(at) => (at - now).max(MIN_SLEEP_MS),
        None => MAX_SLEEP_MS,
    })
}
