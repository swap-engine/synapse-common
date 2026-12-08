# Synapse Common

Shared foundation crate for the Synapse Bridge services. It contains the data
models, database access layer, configuration, error types, validation
contracts, auth and cache primitives, Stellar client, and telemetry used by both
the Phase 1 service and the Phase 2 swap engine.

This crate is a library, not a service. It has no binary, no migrations, and no
HTTP router of its own.

## Consumers

```
+-------------------+        +-------------------------+
|   synapse-core    |        |  synapse-swap-engine    |
|   Phase 1 API     |        |  Phase 2 swap hand-off  |
+---------+---------+        +------------+------------+
          |                               |
          +---------------+---------------+
                          |
                          v
                 +------------------+
                 |  synapse-common  |
                 |  models, config, |
                 |  db, validation, |
                 |  auth, telemetry |
                 +--------+---------+
                          |
        +-----------------+-----------------+
        |                 |                 |
        v                 v                 v
   PostgreSQL          Redis          Stellar Horizon
```

Both consumers use a local path dependency:

```toml
[dependencies]
synapse-common = { path = "../synapse-common" }
```

## Module map

| Module | Responsibility |
|---|---|
| `auth` | API key validation, auth health, input validation, auth metrics, rate limiting |
| `cache` | Token buckets, cache validation, webhook cache, cache error handling |
| `config` | Environment profile loading, typed configuration, asset registry cache |
| `db` | Pool creation, pool manager with replica routing, queries, models, partitioning, audit log, sessions, slow query logging, cron helpers |
| `error` | `AppError`, stable error codes, HTTP response mapping with redaction |
| `metrics` | Prometheus counters, gauges, histograms, pool metrics task |
| `middleware` | Redis idempotency middleware and circuit breaker |
| `secrets` | Vault-backed secret loading and rotation |
| `services` | Feature flags and query cache |
| `stellar` | Horizon client with circuit breaker, payments, and account lookups |
| `telemetry` | OpenTelemetry tracer initialization, health checks, reconnection, data export |
| `tenant` | Tenant identifier, tenant config, tenant context extractor support |
| `utils` | Cursor pagination, retry with backoff and jitter, string sanitization |
| `validation` | Field validation, payload schemas, transaction and settlement state machines |

## Database models

`db::models` owns the row types shared across services. The core transaction
model is the contract the swap engine reads.

```rust
pub struct Transaction {
    pub id: Uuid,
    pub stellar_account: String,
    pub amount: BigDecimal,
    pub asset_code: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub anchor_transaction_id: Option<String>,
    pub callback_type: Option<String>,
    pub callback_status: Option<String>,
    pub settlement_id: Option<Uuid>,
    pub memo: Option<String>,
    pub memo_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub trace_id: Option<String>,
}
```

Other row types: `Settlement`, `TransactionDlq`, `ComplianceReport`, and
`Asset`. The models carry `sqlx::FromRow` and, where useful, `async-graphql`
object derives.

## Configuration

`Config::load()` reads the base `.env`, then `.env.<APP_ENV>`, then applies
profile defaults for any variable still unset.

```rust
use synapse_common::config::Config;
use synapse_common::db;

let config = Config::load().await?;
let pool = db::create_pool(&config).await?;
```

Main variable groups:

| Group | Variables |
|---|---|
| Environment | `APP_ENV`, `SERVER_PORT`, `RUST_LOG`, `LOG_FORMAT` |
| Database | `DATABASE_URL`, `DATABASE_REPLICA_URL`, `DB_MIN_CONNECTIONS`, `DB_MAX_CONNECTIONS`, `DB_STATEMENT_TIMEOUT_MS`, `DB_IDLE_TIMEOUT_SECS` |
| Query timeouts | `DB_TIMEOUT_READ_SECS`, `DB_TIMEOUT_WRITE_SECS`, `DB_TIMEOUT_ADMIN_SECS`, `SLOW_QUERY_THRESHOLD_MS` |
| Redis | `REDIS_URL` |
| Stellar and anchor | `STELLAR_HORIZON_URL`, `ANCHOR_WEBHOOK_SECRET`, `WEBHOOK_REPLAY_WINDOW_SECS` |
| Rate limits | `DEFAULT_RATE_LIMIT`, `WHITELIST_RATE_LIMIT`, `WHITELISTED_IPS` |
| Network policy | `ALLOWED_IPS`, `TRUSTED_PROXY_DEPTH`, `CORS_ALLOWED_ORIGINS` |
| Processor | `PROCESSOR_WORKERS`, `PROCESSOR_BATCH_SIZE`, `PROCESSOR_POLL_INTERVAL_MS`, `PROCESSOR_MIN_BATCH`, `PROCESSOR_MAX_BATCH`, `PROCESSOR_SCALING_FACTOR`, `MAX_PENDING_QUEUE` |
| Settlement | `SETTLEMENT_MAX_BATCH_SIZE`, `SETTLEMENT_MIN_TX_COUNT` |
| Backups | `BACKUP_DIR`, `BACKUP_ENCRYPTION_KEY`, `BACKUP_DATABASE_URL` |
| Observability | `OTLP_ENDPOINT` |
| Vault | `VAULT_ROLE_ID`, `VAULT_SECRET_ID` |

See `src/config.rs` for defaults and parsing rules.

## Tenant isolation

Every pooled connection starts with `app.is_admin = true` so existing internal
queries keep working after the application role stopped bypassing Row-Level
Security. Customer-facing code narrows the context per transaction with
`SET LOCAL` through `queries::with_tenant`.

```rust
use synapse_common::db::models::Transaction;
use synapse_common::db::queries;

let transaction: Transaction = queries::with_tenant(
    &pool,
    Some(tenant_id),
    false,
    |tx| {
        Box::pin(async move {
            sqlx::query_as::<_, Transaction>(
                "SELECT * FROM transactions WHERE id = $1 AND tenant_id = $2",
            )
            .bind(transaction_id)
            .bind(tenant_id)
            .fetch_one(&mut **tx)
            .await
        })
    },
)
.await?;
```

If no tenant and no admin flag are supplied, the context is set to unreachable
values so the query fails closed rather than returning another tenant's rows.

## State machines

`validation::state_transitions` is the single source of truth for legal status
changes.

```rust
pub const TRANSACTION_TRANSITIONS: &[Transition] = &[
    Transition { from: "created", to: "pending" },
    Transition { from: "created", to: "failed" },
    Transition { from: "pending", to: "processing" },
    Transition { from: "pending", to: "completed" },
    Transition { from: "pending", to: "failed" },
    Transition { from: "processing", to: "completed" },
    Transition { from: "processing", to: "failed" },
    Transition { from: "failed", to: "pending" },
    Transition { from: "dlq", to: "pending" },
];
```

`validation::state_machine::validate_status_transition` wraps this table and
returns a typed `AppError` when a transition is not allowed.

## Feature flags

`FeatureFlagService` keeps an in-memory snapshot of the `feature_flags` table and
refreshes it every 30 seconds. Rollout percentages are stable per key because
the key is hashed together with the flag name.

```rust
use synapse_common::services::FeatureFlagService;

let flags = FeatureFlagService::new(pool.clone());
let enabled = flags.is_enabled_for_tenant("swap_engine", &tenant_id).await?;
```

## Query cache

`QueryCache` combines an in-memory LRU with Redis. Reads check the LRU first,
then Redis, then the caller's database query. Invalidation clears both layers.

```rust
use synapse_common::services::QueryCache;

let cache = QueryCache::new(&config.redis_url).await?;
let cached: Option<Transaction> = cache.get(&key).await?;
cache.invalidate(&key).await?;
```

The cache is tenant-aware through `get_for_tenant` and
`invalidate_for_tenant`, and it coordinates with the slow query timer so cache
hits never appear in the slow query log.

## Idempotency

`middleware::idempotency` provides `IdempotencyService`, a Redis-backed store
with a circuit breaker for Redis outages, scoped lock keys, cached response
bodies, and stale lock recovery.

```rust
use synapse_common::middleware::idempotency::scoped_idempotency_key;

let key = scoped_idempotency_key(&tenant_id.to_string(), client_key);
```

`validate_idempotency_key` rejects empty, oversized, or control-character keys
before they reach Redis.

## Stellar client

`HorizonClient` wraps the Horizon REST API with a `failsafe` circuit breaker.
By default it opens after three consecutive failures and uses jittered backoff
between 60 and 120 seconds.

```rust
use synapse_common::stellar::HorizonClient;

let horizon = HorizonClient::new(config.stellar_horizon_url.clone());
let account = horizon.get_account(&stellar_account).await?;
let state = horizon.circuit_state();
```

The client propagates the current trace context through W3C `traceparent`
headers.

## Telemetry

```rust
use synapse_common::telemetry;

let tracer = telemetry::init_tracer("synapse-core", config.otlp_endpoint.as_deref())?;
// Keep the manager alive for the process lifetime.
tracer.shutdown();
```

When no OTLP endpoint is configured the crate installs a no-op provider, so the
same code path works in local development.

## Errors

`AppError` is the shared application error type. It maps to HTTP responses with
stable error codes, logs raw causes, and redacts internal details from response
bodies. Variants cover database and pool failures, validation, not found,
unauthorized, tenant and API key failures, amount and address validation,
invalid state transitions, webhook signature and payload failures, settlement
conflicts, rate limits, Redis, circuit breakers, and wrapped `anyhow` errors.

## Database management helpers

- `db::create_pool` and `db::create_long_running_pool` build pools with
  statement timeouts and connection warm-up.
- `db::PoolManager` routes reads to a replica when one is configured and exposes
  primary and replica pool statistics.
- `db::partition::PartitionManager` creates monthly partitions, detaches
  partitions past the retention window, and warms the query cache after creating
  a partition.
- `db::audit` writes audit log entries and runs the retention job.
- `db::slow_query` records slow queries with a query timer.
- `db::session` and `db::cron` provide session and scheduled job helpers.

## Testing

```bash
cargo test
```

Unit tests live beside the modules. Validation includes property tests for
string sanitization and Stellar address, asset code, and amount validation.
Database-backed tests need PostgreSQL and a `DATABASE_URL`.

## Known gaps in this snapshot

- `db/mod.rs` declares `bridge_handoff` and `cold_storage` modules without
  corresponding files, so this crate does not build as checked out.
- `synapse-swap-engine::swap::backfill` expects `SwapOrder` and `SwapQuote` in
  `db::models`, and `db::swap_queries` for inserts. Those types and queries are
  not present in this snapshot.
- Building requires OpenSSL development headers because `sqlx` and `reqwest`
  use `native-tls`.
- This crate does not own migrations. The schema lives in `synapse-core`.
