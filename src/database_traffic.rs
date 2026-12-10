//! Encoded database payload estimates, owned by one worker assignment, never a pool.
//! Scientific payloads and the worker's own performance telemetry are counted;
//! SQL/protocol framing, transaction control, leases, TLS/SSH and socket
//! retransmissions are excluded. Outgoing bytes are counted at binding/issue,
//! including failures.
use chrono::{DateTime, Utc};
use futures_util::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgArgumentBuffer, PgQueryResult, PgRow, PgStatement, PgTypeInfo, PgValueRef};
use sqlx::{Decode, Either, Encode, Error, Execute, Executor, Postgres, Type};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

pub const INPUTS: usize = 0;
pub const RESULTS: usize = 1;
pub const DEFINITIONS: usize = 2;
pub const PUBLICATIONS: usize = 3;
/// Performance reports and the durable reductions their publication rewrites.
pub const TELEMETRY: usize = 4;
pub const CATEGORIES: [&str; 5] = [
    "Inputs",
    "Results / feedback",
    "Definitions / configuration",
    "Publications / checkpoints",
    "Telemetry / monitoring",
];

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Counts {
    pub sent: u64,
    pub received: u64,
    pub reads: u64,
    pub writes: u64,
}
impl Counts {
    fn add(&mut self, b: Self) {
        self.sent = self.sent.saturating_add(b.sent);
        self.received = self.received.saturating_add(b.received);
        self.reads = self.reads.saturating_add(b.reads);
        self.writes = self.writes.saturating_add(b.writes);
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub epoch: String,
    pub started_at: DateTime<Utc>,
    pub categories: [Counts; CATEGORIES.len()],
}
#[derive(Debug, Clone)]
pub struct Meter(Arc<Mutex<Inner>>);
#[derive(Debug)]
struct Inner {
    epoch: String,
    current: i64,
    entries: BTreeMap<i64, Report>,
}
impl Default for Meter {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            epoch: uuid::Uuid::new_v4().to_string(),
            current: 0,
            entries: Default::default(),
        })))
    }
}
impl Meter {
    pub async fn scope<F: std::future::Future>(
        &self,
        task: Option<i64>,
        category: usize,
        future: F,
    ) -> F::Output {
        CONTEXT
            .scope(
                Context {
                    meter: self.clone(),
                    task,
                    category,
                },
                future,
            )
            .await
    }
    fn add(&self, task: Option<i64>, category: usize, counts: Counts) {
        let mut inner = self.0.lock().unwrap();
        let task = task.unwrap_or(inner.current);
        let epoch = inner.epoch.clone();
        inner
            .entries
            .entry(task)
            .or_insert_with(|| Report {
                epoch,
                started_at: Utc::now(),
                categories: Default::default(),
            })
            .categories[category]
            .add(counts);
    }
    /// Startup configuration reads precede task discovery; assign them once to
    /// the first reporting task. Explicit task IDs isolate concurrent prefetch.
    pub fn snapshot(&self, task: i64) -> Report {
        let mut inner = self.0.lock().unwrap();
        let pending = inner.entries.remove(&0);
        inner.current = task;
        let epoch = inner.epoch.clone();
        let entry = inner.entries.entry(task).or_insert_with(|| Report {
            epoch,
            started_at: Utc::now(),
            categories: Default::default(),
        });
        if let Some(pending) = pending {
            entry.started_at = entry.started_at.min(pending.started_at);
            for (a, b) in entry.categories.iter_mut().zip(pending.categories) {
                a.add(b);
            }
        }
        entry.clone()
    }
}
#[derive(Clone)]
struct Context {
    meter: Meter,
    task: Option<i64>,
    category: usize,
}
tokio::task_local! { static CONTEXT: Context; }
pub(crate) fn bytes(sent: bool, category: usize, bytes: usize) {
    let _ = CONTEXT.try_with(|c| {
        c.meter.add(
            c.task,
            category,
            if sent {
                Counts {
                    sent: bytes as u64,
                    ..Default::default()
                }
            } else {
                Counts {
                    received: bytes as u64,
                    ..Default::default()
                }
            },
        )
    });
}
pub(crate) fn bytes_for(task: i64, sent: bool, category: usize, n: usize) {
    let _ = CONTEXT.try_with(|c| {
        c.meter.add(
            Some(task),
            category,
            if sent {
                Counts {
                    sent: n as u64,
                    ..Default::default()
                }
            } else {
                Counts {
                    received: n as u64,
                    ..Default::default()
                }
            },
        )
    });
}
pub(crate) fn operation(write: bool) {
    operation_category(write, None);
}
fn operation_category(write: bool, category: Option<usize>) {
    let _ = CONTEXT.try_with(|c| {
        c.meter.add(
            c.task,
            category.unwrap_or(c.category),
            if write {
                Counts {
                    writes: 1,
                    ..Default::default()
                }
            } else {
                Counts {
                    reads: 1,
                    ..Default::default()
                }
            },
        )
    });
}
/// A claim can prefetch the next task. Resolve its owner from the returned row;
/// cancellation still records the attempted query against its initial task.
pub(crate) struct ClaimOperation {
    context: Option<Context>,
    task: Option<i64>,
}
impl ClaimOperation {
    pub fn new() -> Self {
        let context = CONTEXT.try_with(Clone::clone).ok();
        let task = context
            .as_ref()
            .map(|c| c.task.unwrap_or(c.meter.0.lock().unwrap().current));
        Self { context, task }
    }
    pub fn resolved(&mut self, task: Option<i64>) {
        if task.is_some() {
            self.task = task;
        }
    }
}
impl Drop for ClaimOperation {
    fn drop(&mut self) {
        if let Some(c) = &self.context {
            c.meter.add(
                self.task,
                INPUTS,
                Counts {
                    reads: 1,
                    ..Default::default()
                },
            );
        }
    }
}
/// SQLx serializes once into its existing argument buffer; count only that JSON
/// payload, excluding the JSONB wire-version byte. Decode counts before parsing.
#[derive(Debug)]
pub(crate) struct JsonPayload<T, const C: usize = DEFINITIONS>(pub T);
impl<T, const C: usize> std::ops::Deref for JsonPayload<T, C> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T, const C: usize> Type<Postgres> for JsonPayload<T, C> {
    fn type_info() -> PgTypeInfo {
        <sqlx::types::Json<T> as Type<Postgres>>::type_info()
    }
    fn compatible(t: &PgTypeInfo) -> bool {
        <sqlx::types::Json<T> as Type<Postgres>>::compatible(t)
    }
}
impl<'q, T: Serialize, const C: usize> Encode<'q, Postgres> for JsonPayload<T, C> {
    fn encode_by_ref(
        &self,
        buf: &mut PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        let start = buf.len();
        let result = sqlx::types::Json(&self.0).encode_by_ref(buf)?;
        bytes(true, C, buf.len().saturating_sub(start + 1));
        Ok(result)
    }
}
impl<'r, T: Deserialize<'r> + 'r, const C: usize> Decode<'r, Postgres> for JsonPayload<T, C> {
    fn decode(v: PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        use sqlx::{TypeInfo, ValueRef};
        let version = usize::from(v.type_info().name() == "JSONB");
        bytes(false, C, v.as_bytes()?.len().saturating_sub(version));
        Ok(Self(sqlx::types::Json::<T>::decode(v)?.0))
    }
}
impl<const C: usize> From<JsonPayload<serde_json::Value, C>> for serde_json::Value {
    fn from(v: JsonPayload<serde_json::Value, C>) -> Self {
        v.0
    }
}
pub(crate) fn config<T>(v: T) -> JsonPayload<T, DEFINITIONS> {
    JsonPayload(v)
}
pub(crate) fn publication<T>(v: T) -> JsonPayload<T, PUBLICATIONS> {
    JsonPayload(v)
}
pub(crate) fn telemetry<T>(v: T) -> JsonPayload<T, TELEMETRY> {
    JsonPayload(v)
}

/// Count application statements at execution, not rows or query construction.
/// A SELECT that returns no payload still costs an operation. Cache hits do not.
#[derive(Debug)]
pub(crate) struct Db<E> {
    inner: E,
    write: bool,
    category: Option<usize>,
}
pub(crate) fn read<E>(inner: E) -> Db<E> {
    Db {
        inner,
        write: false,
        category: None,
    }
}
pub(crate) fn write<E>(inner: E) -> Db<E> {
    Db {
        inner,
        write: true,
        category: None,
    }
}
pub(crate) fn write_definitions<E>(inner: E) -> Db<E> {
    Db {
        inner,
        write: true,
        category: Some(DEFINITIONS),
    }
}
impl<'c, E: Executor<'c, Database = Postgres>> Executor<'c> for Db<E> {
    type Database = Postgres;
    fn fetch_many<'e, 'q: 'e, Q>(
        self,
        q: Q,
    ) -> BoxStream<'e, Result<Either<PgQueryResult, PgRow>, Error>>
    where
        'c: 'e,
        Q: 'q + Execute<'q, Postgres>,
    {
        operation_category(
            self.write
                || ["INSERT", "UPDATE", "DELETE"]
                    .iter()
                    .any(|verb| q.sql().trim_start().starts_with(verb)),
            self.category,
        );
        self.inner.fetch_many(q)
    }
    fn fetch_optional<'e, 'q: 'e, Q>(self, q: Q) -> BoxFuture<'e, Result<Option<PgRow>, Error>>
    where
        'c: 'e,
        Q: 'q + Execute<'q, Postgres>,
    {
        operation_category(
            self.write
                || ["INSERT", "UPDATE", "DELETE"]
                    .iter()
                    .any(|verb| q.sql().trim_start().starts_with(verb)),
            self.category,
        );
        self.inner.fetch_optional(q)
    }
    fn prepare_with<'e, 'q: 'e>(
        self,
        q: &'q str,
        p: &'e [PgTypeInfo],
    ) -> BoxFuture<'e, Result<PgStatement<'q>, Error>>
    where
        'c: 'e,
    {
        self.inner.prepare_with(q, p)
    }
    fn describe<'e, 'q: 'e>(
        self,
        q: &'q str,
    ) -> BoxFuture<'e, Result<sqlx::Describe<Postgres>, Error>>
    where
        'c: 'e,
    {
        self.inner.describe(q)
    }
}

#[derive(Debug)]
pub(crate) struct ConfigText(String);
impl Type<Postgres> for ConfigText {
    fn type_info() -> PgTypeInfo {
        <String as Type<Postgres>>::type_info()
    }
    fn compatible(t: &PgTypeInfo) -> bool {
        <String as Type<Postgres>>::compatible(t)
    }
}
impl<'r> Decode<'r, Postgres> for ConfigText {
    fn decode(v: PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        bytes(false, DEFINITIONS, v.as_bytes()?.len());
        Ok(Self(<String as Decode<'r, Postgres>>::decode(v)?))
    }
}
impl From<ConfigText> for String {
    fn from(v: ConfigText) -> Self {
        v.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelled_claim_attempt_is_not_lost() {
        let meter = Meter::default();
        let scoped = meter.clone();
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let job = tokio::spawn(async move {
            scoped
                .scope(Some(7), INPUTS, async move {
                    let _attempt = ClaimOperation::new();
                    ready.send(()).unwrap();
                    std::future::pending::<()>().await;
                })
                .await;
        });
        waiting.await.unwrap();
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        assert_eq!(meter.snapshot(7).categories[INPUTS].reads, 1);
        assert_eq!(meter.snapshot(7).categories[INPUTS].received, 0);
    }
    #[tokio::test]
    async fn scopes_clones_and_json_buffers_are_isolated() {
        let a = Meter::default();
        let b = Meter::default();
        let value = serde_json::json!({"payload":"α".repeat(500)});
        let mut buffer = PgArgumentBuffer::default();
        a.scope(Some(1), PUBLICATIONS, async {
            let _ = publication(&value).encode_by_ref(&mut buffer).unwrap();
            operation(true);
        })
        .await;
        assert_eq!(
            a.snapshot(1).categories[PUBLICATIONS].sent,
            serde_json::to_vec(&value).unwrap().len() as u64
        );
        assert_eq!(b.snapshot(1).categories[PUBLICATIONS].sent, 0);
        let cloned = a.clone();
        cloned
            .scope(Some(2), INPUTS, async {
                bytes(true, INPUTS, 17);
                operation(true);
            })
            .await;
        assert_eq!(a.snapshot(2).categories[INPUTS].sent, 17);
        assert_eq!(a.snapshot(1).categories[INPUTS].sent, 0);
        a.scope(None, DEFINITIONS, async {
            b.scope(Some(1), INPUTS, async {
                bytes(false, INPUTS, 23);
            })
            .await;
        })
        .await;
        assert_eq!(b.snapshot(1).categories[INPUTS].received, 23);
        assert_eq!(a.snapshot(1).categories[INPUTS].received, 0);
    }
}
