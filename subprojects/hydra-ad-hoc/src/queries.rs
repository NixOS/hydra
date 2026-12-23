//! The daemon's own reads of Hydra's `Builds` and `BuildSteps` tables.
//!
//! These queries are compile-time checked against the shared schema
//! but belong to this daemon alone, so they live here, on the raw
//! connections the `db` crate hands out for that purpose.

use std::collections::BTreeMap;

use harmonia_store_derivation::derived_path::OutputName;
use harmonia_store_path::{StoreDir, StorePath};

use db::models::{BuildID, BuildStatus};

/// A build the queue runner has finished, as the daemon reports it
/// back to the client.
#[derive(Debug)]
pub(crate) struct FinishedBuild {
    pub(crate) status: BuildStatus,
    pub(crate) start_time: Option<db::Timestamp>,
    pub(crate) stop_time: Option<db::Timestamp>,
    /// From `BuildOutputs`, which the queue runner fills in for every
    /// successful build, cached or not. Empty for a failed one.
    pub(crate) outputs: BTreeMap<OutputName, StorePath>,
}

/// The finished build with `build_id`, or `None` while it is still
/// unfinished.
pub(crate) async fn get_finished_build(
    conn: &mut sqlx::PgConnection,
    store_dir: &StoreDir,
    build_id: BuildID,
) -> Result<Option<FinishedBuild>, db::Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT buildStatus AS "buildstatus: BuildStatus", startTime, stopTime
         FROM builds
         WHERE id = $1 AND finished = 1"#,
        build_id,
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let Some(status) = row.buildstatus else {
        return Ok(None);
    };

    let outputs = sqlx::query!(
        "SELECT name, path FROM buildoutputs WHERE build = $1 AND path IS NOT NULL",
        build_id,
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .filter_map(|r| r.path.map(|p| (r.name, p)))
    .map(|(name, path)| -> Result<_, db::Error> {
        let name: OutputName = name.parse()?;
        let path: StorePath = store_dir.parse(&path)?;
        Ok((name, path))
    })
    .collect::<Result<_, _>>()?;

    Ok(Some(FinishedBuild {
        status,
        start_time: row.starttime,
        stop_time: row.stoptime,
        outputs,
    }))
}

/// Which of `ids` are finished. For the waiter's sweep after a lost
/// notification listener: `PostgreSQL` does not replay missed
/// notifications, so registered builds are re-checked directly.
pub(crate) async fn finished_build_ids(
    conn: &mut sqlx::PgConnection,
    ids: &[BuildID],
) -> Result<Vec<BuildID>, db::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar!(
        "SELECT id FROM builds WHERE id = ANY($1) AND finished = 1",
        ids,
    )
    .fetch_all(conn)
    .await?)
}

/// A build as `GetBuildStatuses` reports it.
#[derive(Debug)]
pub(crate) struct BuildState {
    pub(crate) id: BuildID,
    pub(crate) finished: bool,
    pub(crate) status: Option<BuildStatus>,
    /// One of its steps is busy.
    pub(crate) running: bool,
    /// Machine of its most recent step, empty if none.
    pub(crate) machine: String,
}

/// The builds among `ids` that belong to one of `jobsets`.
pub(crate) async fn build_states(
    conn: &mut sqlx::PgConnection,
    ids: &[BuildID],
    jobsets: &[i32],
) -> Result<Vec<BuildState>, db::Error> {
    Ok(sqlx::query!(
        r#"SELECT b.id, b.finished, b.buildStatus AS "buildstatus: BuildStatus",
           EXISTS (SELECT 1 FROM buildsteps s WHERE s.build = b.id AND s.busy != 0)
             AS "running!",
           COALESCE(
             (SELECT s.machine FROM buildsteps s WHERE s.build = b.id
              ORDER BY s.stepnr DESC LIMIT 1),
             '') AS "machine!"
         FROM builds b
         WHERE b.id = ANY($1) AND b.jobset_id = ANY($2)"#,
        ids,
        jobsets,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|r| BuildState {
        id: r.id,
        finished: r.finished == 1,
        status: r.buildstatus,
        running: r.running,
        machine: r.machine,
    })
    .collect())
}
