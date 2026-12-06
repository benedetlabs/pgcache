//! Integration tests for opt-in `clock_predicates.mode = "relax"` (ADR-075):
//! KV TTL lookups (`col < now()`, `col > now()`), `pinned_tables` subsumption,
//! unbounded-scan guardrail, in-transaction fail-closed forwarding, and default
//! `off` behavior.

use std::io::Error;

use crate::util::{
    TestContext, assert_cache_hit, assert_cache_miss, metrics_delta, result_rows,
};

mod util;

const KV_SCHEMA: &[&str] = &[
    "CREATE TABLE kv (key TEXT PRIMARY KEY, val TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL)",
    "INSERT INTO kv VALUES \
        ('alive', 'v1', now() + interval '1 hour'), \
        ('expired', 'v2', now() - interval '1 hour')",
];

async fn rows(ctx: &mut TestContext, sql: &str) -> Result<Vec<Vec<Option<String>>>, Error> {
    Ok(result_rows(&ctx.simple_query(sql).await?))
}

#[tokio::test]
async fn test_default_off_forwards_now_in_where() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start(|origin| async move {
        for sql in KV_SCHEMA {
            origin.simple_query(sql).await.map_err(Error::other)?;
        }
        Ok(origin)
    })
    .await?;

    let sql = "SELECT val FROM kv WHERE key = 'alive' AND expires_at > now()";
    let before = ctx.metrics().await?;
    let served = rows(&mut ctx, sql).await?;
    assert_eq!(served, vec![vec![Some("v1".to_owned())]]);
    let delta = metrics_delta(&before, &ctx.metrics().await?);
    assert_eq!(delta.queries_uncacheable, 1);
    assert_eq!(delta.queries_cache_hit, 0);
    Ok(())
}

#[tokio::test]
async fn test_kv_pk_lookup_caches_and_recomputes_expiration() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start_with_args(
        |origin| async move {
            origin
                .simple_query(
                    "CREATE TABLE kv (key TEXT PRIMARY KEY, val TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL)",
                )
                .await
                .map_err(Error::other)?;
            // Expires very soon so we can observe expiration on the cache DB
            // without any origin CDC write in between.
            origin
                .simple_query(
                    "INSERT INTO kv VALUES ('short', 'v1', now() + interval '600 milliseconds')",
                )
                .await
                .map_err(Error::other)?;
            Ok(origin)
        },
        &["--clock_predicates_mode", "relax", "--clock_predicates_tables", "kv"],
    )
    .await?;

    let sql = "SELECT val FROM kv WHERE key = 'short' AND expires_at > now()";
    ctx.verdict_warm(sql).await?;

    // First read populates and returns the live row; second read is a cache hit.
    let m = ctx.metrics().await?;
    let first = rows(&mut ctx, sql).await?;
    assert_eq!(first, vec![vec![Some("v1".to_owned())]]);
    let _m = assert_cache_miss(&mut ctx, m).await?;
    ctx.cache_settle().await?;

    let m = ctx.metrics().await?;
    let hit = rows(&mut ctx, sql).await?;
    assert_eq!(hit, vec![vec![Some("v1".to_owned())]]);
    let _m = assert_cache_hit(&mut ctx, m).await?;

    // Wait past the TTL with NO origin write: cache PG re-evaluates now() per hit.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let m = ctx.metrics().await?;
    let after_ttl = rows(&mut ctx, sql).await?;
    assert!(
        after_ttl.is_empty(),
        "expired row must not be returned after TTL: {after_ttl:?}"
    );
    let _m = assert_cache_hit(&mut ctx, m).await?;

    // Renewing the key on origin propagates via CDC and brings it back on hit.
    ctx.origin_query(
        "INSERT INTO kv VALUES ('short', 'v2', now() + interval '1 hour') \
         ON CONFLICT (key) DO UPDATE SET val = EXCLUDED.val, expires_at = EXCLUDED.expires_at",
        &[],
    )
    .await?;
    ctx.cdc_apply_settle().await?;

    let m = ctx.metrics().await?;
    let renewed = rows(&mut ctx, sql).await?;
    assert_eq!(renewed, vec![vec![Some("v2".to_owned())]]);
    let _m = assert_cache_hit(&mut ctx, m).await?;
    Ok(())
}

#[tokio::test]
async fn test_kv_lt_now_pattern_serves_once_clock_crosses() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start_with_args(
        |origin| async move {
            origin
                .simple_query(
                    "CREATE TABLE kv (key TEXT PRIMARY KEY, val TEXT NOT NULL, available_at TIMESTAMPTZ NOT NULL)",
                )
                .await
                .map_err(Error::other)?;
            origin
                .simple_query(
                    "INSERT INTO kv VALUES ('future', 'ready', now() + interval '600 milliseconds')",
                )
                .await
                .map_err(Error::other)?;
            Ok(origin)
        },
        &["--clock_predicates_mode", "relax", "--clock_predicates_tables", "kv"],
    )
    .await?;

    let sql = "SELECT val FROM kv WHERE key = 'future' AND available_at < now()";
    ctx.verdict_warm(sql).await?;

    // Initially empty because available_at is in the future, yet relaxed
    // population still loaded the row into the cache table.
    let m = ctx.metrics().await?;
    assert!(rows(&mut ctx, sql).await?.is_empty());
    let _m = assert_cache_miss(&mut ctx, m).await?;
    ctx.cache_settle().await?;

    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let m = ctx.metrics().await?;
    let arrived = rows(&mut ctx, sql).await?;
    assert_eq!(arrived, vec![vec![Some("ready".to_owned())]]);
    let _m = assert_cache_hit(&mut ctx, m).await?;
    Ok(())
}

#[tokio::test]
async fn test_pinned_table_subsumes_unbounded_and_kv_lookups() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start_with_args(
        |origin| async move {
            for sql in KV_SCHEMA {
                origin.simple_query(sql).await.map_err(Error::other)?;
            }
            Ok(origin)
        },
        &[
            "--clock_predicates_mode",
            "relax",
            "--clock_predicates_tables",
            "kv",
            "--pinned_tables",
            "kv",
        ],
    )
    .await?;
    ctx.cache_settle().await?;

    // Both an unbounded clock scan and a point lookup are subsumed by the
    // pinned full-table scan and hit immediately.
    for (sql, expected) in [
        (
            "SELECT val FROM kv WHERE expires_at < now()",
            vec![vec![Some("v2".to_owned())]],
        ),
        (
            "SELECT val FROM kv WHERE key = 'alive' AND expires_at > now()",
            vec![vec![Some("v1".to_owned())]],
        ),
    ] {
        ctx.verdict_warm(sql).await?;
        let m = ctx.metrics().await?;
        let res = rows(&mut ctx, sql).await?;
        assert_eq!(res, expected, "{sql}");
        let _m = assert_cache_hit(&mut ctx, m).await?;
    }
    Ok(())
}

#[tokio::test]
async fn test_unbounded_clock_query_without_parent_forwards_safely() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start_with_args(
        |origin| async move {
            for sql in KV_SCHEMA {
                origin.simple_query(sql).await.map_err(Error::other)?;
            }
            Ok(origin)
        },
        &["--clock_predicates_mode", "relax", "--clock_predicates_tables", "kv"],
    )
    .await?;

    let sql = "SELECT val FROM kv WHERE expires_at < now()";
    for _ in 0..2 {
        let before = ctx.metrics().await?;
        let served = rows(&mut ctx, sql).await?;
        assert_eq!(served, vec![vec![Some("v2".to_owned())]]);
        let delta = metrics_delta(&before, &ctx.metrics().await?);
        assert_eq!(delta.queries_cache_hit, 0, "unbounded must forward: {sql}");
        assert_eq!(delta.queries_cache_error, 0);
    }
    Ok(())
}

#[tokio::test]
async fn test_in_transaction_clock_query_forwards_to_origin() -> Result<(), Error> {
    let mut ctx = TestContext::setup_before_start_with_args(
        |origin| async move {
            for sql in KV_SCHEMA {
                origin.simple_query(sql).await.map_err(Error::other)?;
            }
            Ok(origin)
        },
        &["--clock_predicates_mode", "relax", "--clock_predicates_tables", "kv"],
    )
    .await?;

    let sql = "SELECT val FROM kv WHERE key = 'alive' AND expires_at > now()";
    ctx.verdict_warm(sql).await?;
    let _ = rows(&mut ctx, sql).await?;
    ctx.cache_settle().await?;

    // Outside a transaction it hits the cache.
    let m = ctx.metrics().await?;
    let _ = rows(&mut ctx, sql).await?;
    let _m = assert_cache_hit(&mut ctx, m).await?;

    // Inside BEGIN it must forward to origin rather than serve from cache.
    let client = ctx.proxy_client_connect().await?;
    client.simple_query("BEGIN").await.map_err(Error::other)?;
    let before = ctx.metrics().await?;
    let in_txn = result_rows(&client.simple_query(sql).await.map_err(Error::other)?);
    assert_eq!(in_txn, vec![vec![Some("v1".to_owned())]]);
    let delta = metrics_delta(&before, &ctx.metrics().await?);
    assert_eq!(delta.queries_cache_hit, 0, "in-txn clock query must forward");
    client.simple_query("COMMIT").await.map_err(Error::other)?;
    Ok(())
}
