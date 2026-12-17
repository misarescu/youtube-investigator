//! Offline workspace invariants for the Rust provider and the v1 schema.
use std::collections::BTreeMap;

use tempfile::tempdir;
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::error::{Error, Result};
use youtube_investigator::ingestion::{IngestArgs, Investigator};
use youtube_investigator::providers::SharedCoordinator;

fn investigator(dir: &tempfile::TempDir) -> Investigator {
    Investigator::new(Settings {
        evidence_db: dir.path().join("workspace.db"),
        youtube_provider: ProviderKind::Fixture,
        discovery_daily_budget: 1,
        ..Settings::default()
    })
    .unwrap()
}

const NO_RESERVATION: Option<fn() -> Result<()>> = None;

#[test]
fn shared_search_budget_charges_dispatches_but_not_cache_hits() {
    let dir = tempdir().unwrap();
    let first = SharedCoordinator::new(investigator(&dir).store, "fixture");
    let other = SharedCoordinator::new(investigator(&dir).store, "fixture");
    let params = BTreeMap::new();
    let cached = first
        .request(
            "search",
            &params,
            || Ok(b"public".to_vec()),
            false,
            false,
            NO_RESERVATION,
        )
        .unwrap();
    let hit = other
        .request(
            "search",
            &params,
            || panic!("unexpected dispatch"),
            false,
            false,
            NO_RESERVATION,
        )
        .unwrap();
    assert_eq!(hit, cached);
    let error = other
        .request(
            "search",
            &params,
            || panic!("over budget"),
            false,
            true,
            NO_RESERVATION,
        )
        .unwrap_err();
    assert_eq!(error.http_status(), 429);
    assert!(error.retry_after().is_some());
}

#[test]
fn authorized_responses_bypass_cache_and_cooldown_is_shared() {
    let dir = tempdir().unwrap();
    let app = investigator(&dir);
    let first = SharedCoordinator::new(app.store.clone(), "fixture");
    let other = SharedCoordinator::new(investigator(&dir).store, "fixture");
    let params = BTreeMap::new();
    for body in ["first", "second"] {
        let reply = first
            .request(
                "captions",
                &params,
                || Ok(body.as_bytes().to_vec()),
                true,
                false,
                NO_RESERVATION,
            )
            .unwrap();
        assert_eq!(reply, body.as_bytes());
    }
    let count: i64 = app
        .store
        .connect()
        .unwrap()
        .query_row("SELECT count(*) FROM provider_cache", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    first
        .request(
            "videos",
            &params,
            || Err(Error::provider("Slow down", 429, Some(60))),
            false,
            false,
            NO_RESERVATION,
        )
        .unwrap_err();
    let error = other
        .request(
            "videos",
            &params,
            || panic!("dispatched during cooldown"),
            false,
            false,
            NO_RESERVATION,
        )
        .unwrap_err();
    assert_eq!(error.http_status(), 429);
}

#[test]
fn expiry_hides_evidence_before_cleanup_and_invalidates_the_index() {
    let dir = tempdir().unwrap();
    let app = investigator(&dir);
    let id = app
        .ingest(
            "abcdefghijk",
            "Synthetic fixture",
            IngestArgs {
                track_id: Some("demo-en"),
                ..Default::default()
            },
        )
        .unwrap()
        .source_id;
    let citation = format!("{id}:1");
    assert!(app.store.lookup(&citation).unwrap().is_some());
    let db = app.store.connect().unwrap();
    db.execute(
        "UPDATE sources SET expires_at=? WHERE id=?",
        ["2000-01-01T00:00:00+00:00", &id],
    )
    .unwrap();
    assert!(app.store.lookup(&citation).unwrap().is_none());
    assert!(
        app.store
            .search("revenue", &Default::default(), 10, 0)
            .unwrap()
            .is_empty()
    );
    let indexed = || {
        db.query_row(
            "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH ?",
            ["revenue"],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(
        app.sources.expire(true, 1).unwrap().source_ids,
        [id.clone()]
    );
    assert_eq!(indexed(), 1);
    let epoch = app.store.cache_epoch().unwrap();
    assert_eq!(app.sources.expire(false, 1).unwrap().source_ids, [id]);
    assert_eq!(indexed(), 0);
    assert_eq!(app.store.cache_epoch().unwrap(), epoch + 1);
}
