//! One check for updates: fetching the metadata from the update server in
//! TUF's order and handing each file to [`crate::metadata`]'s rules.
//!
//! The server's layout, the same one `governor_fleet serve` gives:
//!
//! ```text
//! /metadata/N.root.json      every root, by version, for rotation
//! /metadata/timestamp.json   the one file fetched by a fixed name
//! /metadata/N.snapshot.json  the rest by version (TUF's consistent
//! /metadata/N.targets.json   snapshots), so a file can't change under
//! /metadata/N.rollout.json   a device between two requests
//! /targets/NAME              the bundles, by the name targets lists
//! /v1/sites/SITE/report      where outcomes are posted
//! ```

use crate::http::Client;
use crate::metadata::{Fresh, Trust};

/// The most root versions one check follows: far more than a fleet rotates
/// between two checks, and a bound on a server that serves roots forever.
const ROTATIONS: u64 = 64;

const ROOT_LIMIT: u64 = 64 * 1024;
const TIMESTAMP_LIMIT: u64 = 16 * 1024;
const TARGETS_LIMIT: u64 = 1024 * 1024;
const ROLLOUT_LIMIT: u64 = 256 * 1024;

/// Fetches and checks the metadata. New roots are taken into `trust` as
/// they pass, even if a later file fails, as TUF has it; the other versions
/// are only taken in when the caller accepts what comes back.
pub async fn check(client: &Client, trust: &mut Trust, now: i64) -> Result<Fresh, String> {
    for _ in 0..ROTATIONS {
        let next = trust.root.version + 1;
        let response = client
            .get(&format!("/metadata/{next}.root.json"), ROOT_LIMIT)
            .await?;
        match response.status {
            200 => trust.rotate(&response.body).map_err(|e| e.to_string())?,
            404 => break,
            other => return Err(format!("{next}.root.json: status {other}")),
        }
    }
    let timestamp = fetch(client, "/metadata/timestamp.json", TIMESTAMP_LIMIT).await?;
    let timestamp = trust
        .timestamp(now, &timestamp)
        .map_err(|e| e.to_string())?;
    let named = &timestamp.meta["snapshot.json"];
    let snapshot = fetch(
        client,
        &format!("/metadata/{}.snapshot.json", named.version),
        named.length.unwrap_or(0),
    )
    .await?;
    let snapshot = trust
        .snapshot(now, &timestamp, &snapshot)
        .map_err(|e| e.to_string())?;
    let version = snapshot.meta["targets.json"].version;
    let targets = fetch(
        client,
        &format!("/metadata/{version}.targets.json"),
        TARGETS_LIMIT,
    )
    .await?;
    let targets = trust
        .targets(now, &snapshot, &targets)
        .map_err(|e| e.to_string())?;
    let version = snapshot.meta["rollout.json"].version;
    let rollout = fetch(
        client,
        &format!("/metadata/{version}.rollout.json"),
        ROLLOUT_LIMIT,
    )
    .await?;
    let rollout = trust
        .rollout(now, &snapshot, &targets, &rollout)
        .map_err(|e| e.to_string())?;
    Ok(Fresh {
        timestamp,
        snapshot,
        targets,
        rollout,
    })
}

async fn fetch(client: &Client, path: &str, limit: u64) -> Result<Vec<u8>, String> {
    let response = client.get(path, limit).await?;
    if response.status != 200 {
        return Err(format!("{path}: status {}", response.status));
    }
    Ok(response.body)
}

/// Where a bundle is fetched from.
pub fn target_path(name: &str) -> String {
    format!("/targets/{name}")
}

/// Where a site posts its outcomes.
pub fn report_path(site: &str) -> String {
    format!("/v1/sites/{site}/report")
}
