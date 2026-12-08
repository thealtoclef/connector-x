//! Source implementation for Google Cloud Spanner.
//!
//! # Connection string
//!
//! ```text
//! spanner://projects/{project}/instances/{instance}/databases/{database}[?options]
//! ```
//!
//! Credentials are resolved by the Google Cloud client library (Application Default
//! Credentials). When the `SPANNER_EMULATOR_HOST` environment variable is set, the client
//! connects to the [Spanner emulator](https://cloud.google.com/spanner/docs/emulator) instead.
//!
//! Options:
//!
//! | option                  | default | description |
//! |-------------------------|---------|-------------|
//! | `partition_query`       | `true`  | Split each query with `PartitionQuery` and read the partitions in parallel. Queries that are not root-partitionable (aggregates, `ORDER BY`, `LIMIT`, ...) need `false`. |
//! | `data_boost`            | `false` | Execute partitions on [Data Boost](https://cloud.google.com/spanner/docs/databoost/databoost-overview). Requires `partition_query=true`. |
//! | `max_partitions`        | -       | Hint for the desired maximum number of partitions per query. |
//! | `partition_size_bytes`  | -       | Hint for the desired data size of each partition. |
//! | `max_concurrency`       | `8`     | Number of partitions of one query read concurrently. |
//! | `exact_staleness_secs`  | -       | Read at a timestamp this many seconds in the past. |
//! | `read_timestamp`        | -       | Read at this RFC 3339 timestamp. |
//! | `database_role`         | -       | Database role for fine-grained access control. |
//! | `priority`              | -       | Request priority: `low`, `medium` or `high`. |
//!
//! All queries of one load read from the same snapshot, so partitioned queries (`partition_on`)
//! and the row count used to pre-allocate the destination are consistent with each other.

mod errors;
mod typesystem;

pub use self::errors::SpannerSourceError;
pub use self::typesystem::SpannerTypeSystem;
use crate::{
    data_order::DataOrder,
    errors::ConnectorXError,
    sources::{PartitionParser, Produce, Source, SourcePartition},
    sql::CXQuery,
};
use chrono::{DateTime, NaiveDate, Utc};
use fehler::{throw, throws};
use futures::StreamExt;
use google_cloud_spanner::{
    batch::{BatchReadOnlyTransaction, Partition},
    client::{DatabaseClient, Spanner},
    model::{execute_sql_request::QueryMode, request_options::Priority, PartitionOptions},
    result::ResultSet,
    statement::{Statement, StatementBuilder},
    transaction::{SingleUseReadOnlyTransaction, TimestampBound},
    value::{Date, FromValue, Timestamp, Type, TypeCode},
};
use log::debug;
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
use tokio::{runtime::Runtime, sync::mpsc, task::JoinHandle};
use url::Url;

/// SQL dialect of Spanner. GoogleSQL is the dialect shared by BigQuery and Spanner.
pub use sqlparser::dialect::BigQueryDialect as SpannerDialect;

/// Rows sent from a partition reader to the parser in one message.
const ROWS_PER_BATCH: usize = 1024;
/// Batches buffered between the partition readers and the parser of one query.
const CHANNEL_CAPACITY: usize = 16;
/// Default number of partitions of one query read concurrently.
const DEFAULT_MAX_CONCURRENCY: usize = 8;

/// How the snapshot of a load is chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum SpannerReadBound {
    /// Strong read at the time the load starts.
    Strong,
    /// Read at a timestamp this far in the past.
    ExactStaleness(Duration),
    /// Read at this timestamp.
    ReadTimestamp(Timestamp),
}

/// Options parsed from a `spanner://` connection string.
#[derive(Clone, Debug, PartialEq)]
pub struct SpannerConfig {
    /// Database resource name, `projects/{p}/instances/{i}/databases/{d}`.
    pub database: String,
    /// Split each query with `PartitionQuery`.
    pub partition_query: bool,
    /// Execute partitions on Data Boost.
    pub data_boost: bool,
    /// Hint for the desired maximum number of partitions per query.
    pub max_partitions: Option<i64>,
    /// Hint for the desired data size of each partition.
    pub partition_size_bytes: Option<i64>,
    /// Number of partitions of one query read concurrently.
    pub max_concurrency: usize,
    /// How the snapshot of a load is chosen.
    pub read_bound: SpannerReadBound,
    /// Database role for fine-grained access control.
    pub database_role: Option<String>,
    /// Request priority.
    pub priority: Option<Priority>,
}

impl SpannerConfig {
    /// Parse a `spanner://projects/{p}/instances/{i}/databases/{d}?...` connection string.
    #[throws(SpannerSourceError)]
    pub fn from_conn(conn: &str) -> Self {
        let url = Url::parse(conn)?;
        if url.scheme() != "spanner" {
            throw!(SpannerSourceError::InvalidConnection(format!(
                "expected scheme spanner://, got {}://",
                url.scheme()
            )));
        }

        // `Url` parses `projects` as the host, so glue it back to the path.
        let database = format!("{}{}", url.host_str().unwrap_or(""), url.path());
        let database = database.trim_end_matches('/').to_string();
        let segments: Vec<&str> = database.split('/').collect();
        let valid = segments.len() == 6
            && segments[0] == "projects"
            && segments[2] == "instances"
            && segments[4] == "databases"
            && segments.iter().all(|s| !s.is_empty());
        if !valid {
            throw!(SpannerSourceError::InvalidConnection(format!(
                "expected spanner://projects/{{project}}/instances/{{instance}}/databases/{{database}}, got {conn}"
            )));
        }

        let mut config = SpannerConfig {
            database,
            partition_query: true,
            data_boost: false,
            max_partitions: None,
            partition_size_bytes: None,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            read_bound: SpannerReadBound::Strong,
            database_role: None,
            priority: None,
        };

        for (key, value) in url.query_pairs() {
            let invalid = |expected: &str| {
                SpannerSourceError::InvalidConnection(format!(
                    "invalid value {value:?} for option {key}, expected {expected}"
                ))
            };
            match key.as_ref() {
                "partition_query" => {
                    config.partition_query = parse_bool(&value).ok_or_else(|| invalid("a bool"))?
                }
                "data_boost" => {
                    config.data_boost = parse_bool(&value).ok_or_else(|| invalid("a bool"))?
                }
                "max_partitions" => {
                    config.max_partitions = Some(
                        value
                            .parse::<i64>()
                            .ok()
                            .filter(|v| *v > 0)
                            .ok_or_else(|| invalid("a positive integer"))?,
                    )
                }
                "partition_size_bytes" => {
                    config.partition_size_bytes = Some(
                        value
                            .parse::<i64>()
                            .ok()
                            .filter(|v| *v > 0)
                            .ok_or_else(|| invalid("a positive integer"))?,
                    )
                }
                "max_concurrency" => {
                    config.max_concurrency = value
                        .parse::<usize>()
                        .ok()
                        .filter(|v| *v > 0)
                        .ok_or_else(|| invalid("a positive integer"))?
                }
                "exact_staleness_secs" => {
                    if config.read_bound != SpannerReadBound::Strong {
                        throw!(SpannerSourceError::InvalidConnection(
                            "exact_staleness_secs and read_timestamp are mutually exclusive".into()
                        ));
                    }
                    let secs = value
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .ok_or_else(|| invalid("a non-negative number of seconds"))?;
                    config.read_bound =
                        SpannerReadBound::ExactStaleness(Duration::from_secs_f64(secs));
                }
                "read_timestamp" => {
                    if config.read_bound != SpannerReadBound::Strong {
                        throw!(SpannerSourceError::InvalidConnection(
                            "exact_staleness_secs and read_timestamp are mutually exclusive".into()
                        ));
                    }
                    let ts = Timestamp::try_from(value.as_ref())
                        .map_err(|_| invalid("an RFC 3339 timestamp"))?;
                    config.read_bound = SpannerReadBound::ReadTimestamp(ts);
                }
                "database_role" => config.database_role = Some(value.to_string()),
                "priority" => {
                    config.priority = Some(match value.to_ascii_lowercase().as_str() {
                        "low" => Priority::Low,
                        "medium" => Priority::Medium,
                        "high" => Priority::High,
                        _ => throw!(invalid("low, medium or high")),
                    })
                }
                other => throw!(SpannerSourceError::InvalidConnection(format!(
                    "unknown option {other}"
                ))),
            }
        }

        if config.data_boost && !config.partition_query {
            throw!(SpannerSourceError::InvalidConnection(
                "data_boost=true requires partition_query=true: Data Boost only runs partitioned queries"
                    .into()
            ));
        }

        config
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Connect to the database named in `config`.
#[throws(SpannerSourceError)]
pub fn connect(rt: &Runtime, config: &SpannerConfig) -> DatabaseClient {
    rt.block_on(async {
        let spanner = Spanner::builder()
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("failed to create Spanner client: {e}"))?;
        let mut builder = spanner.database_client(config.database.clone());
        if let Some(role) = &config.database_role {
            builder = builder.with_database_role(role.clone());
        }
        Ok::<_, SpannerSourceError>(builder.build().await?)
    })?
}

/// Request settings shared by the source and its partitions.
#[derive(Clone, Debug)]
struct Requests {
    db_client: DatabaseClient,
    priority: Option<Priority>,
    /// Snapshot of the load. `None` until the batch transaction is started.
    read_timestamp: Option<Timestamp>,
}

impl Requests {
    fn statement(&self, sql: &str) -> StatementBuilder {
        let builder = Statement::builder(sql);
        match &self.priority {
            Some(p) => builder.set_priority(p.clone()),
            None => builder,
        }
    }

    fn single_use(&self) -> SingleUseReadOnlyTransaction {
        let builder = self.db_client.single_use();
        match &self.read_timestamp {
            Some(ts) => builder
                .set_timestamp_bound(TimestampBound::read_timestamp(*ts))
                .build(),
            None => builder.build(),
        }
    }

    /// Count the rows of `query` at the load snapshot.
    #[throws(SpannerSourceError)]
    async fn count(&self, query: &str) -> usize {
        let sql = format!(
            "SELECT COUNT(*) FROM ({}) AS cx_count",
            strip_semicolon(query)
        );
        let mut rs = self
            .single_use()
            .execute_query(self.statement(&sql).build())
            .await?;
        match rs.next().await.transpose()? {
            Some(row) => row.get::<i64>(0)? as usize,
            None => 0,
        }
    }
}

fn strip_semicolon(query: &str) -> &str {
    query.trim().trim_end_matches(';').trim_end()
}

/// Source that reads query results from Google Cloud Spanner.
pub struct SpannerSource {
    rt: Arc<Runtime>,
    config: SpannerConfig,
    requests: Requests,
    batch_tx: Option<BatchReadOnlyTransaction>,
    origin_query: Option<String>,
    queries: Vec<CXQuery<String>>,
    names: Vec<String>,
    types: Vec<Type>,
    schema: Vec<SpannerTypeSystem>,
}

impl SpannerSource {
    /// Connect to the database named in the `spanner://` connection string `conn`.
    #[throws(SpannerSourceError)]
    pub fn new(rt: Arc<Runtime>, conn: &str) -> Self {
        let config = SpannerConfig::from_conn(conn)?;
        let db_client = connect(&rt, &config)?;
        debug!("Spanner client created for database: {}", config.database);
        Self {
            rt,
            requests: Requests {
                db_client,
                priority: config.priority.clone(),
                read_timestamp: None,
            },
            config,
            batch_tx: None,
            origin_query: None,
            queries: vec![],
            names: vec![],
            types: vec![],
            schema: vec![],
        }
    }

    /// The parsed connection options.
    pub fn config(&self) -> &SpannerConfig {
        &self.config
    }

    /// Start the batch read-only transaction that pins the snapshot of the load.
    #[throws(SpannerSourceError)]
    fn begin_snapshot(&mut self) {
        if self.batch_tx.is_some() {
            return;
        }
        let mut builder = self.requests.db_client.batch_read_only_transaction();
        builder = match &self.config.read_bound {
            SpannerReadBound::Strong => builder,
            SpannerReadBound::ExactStaleness(d) => {
                builder.set_timestamp_bound(TimestampBound::exact_staleness(*d))
            }
            SpannerReadBound::ReadTimestamp(ts) => {
                builder.set_timestamp_bound(TimestampBound::read_timestamp(*ts))
            }
        };
        let tx = self.rt.block_on(builder.build())?;
        self.requests.read_timestamp = tx.read_timestamp();
        debug!("Spanner snapshot at {:?}", self.requests.read_timestamp);
        self.batch_tx = Some(tx);
    }
}

impl Source for SpannerSource
where
    SpannerSourcePartition:
        SourcePartition<TypeSystem = SpannerTypeSystem, Error = SpannerSourceError>,
{
    const DATA_ORDERS: &'static [DataOrder] = &[DataOrder::RowMajor];
    type Partition = SpannerSourcePartition;
    type TypeSystem = SpannerTypeSystem;
    type Error = SpannerSourceError;

    #[throws(SpannerSourceError)]
    fn set_data_order(&mut self, data_order: DataOrder) {
        if !matches!(data_order, DataOrder::RowMajor) {
            throw!(ConnectorXError::UnsupportedDataOrder(data_order));
        }
    }

    fn set_queries<Q: ToString>(&mut self, queries: &[CXQuery<Q>]) {
        self.queries = queries.iter().map(|q| q.map(Q::to_string)).collect();
    }

    fn set_origin_query(&mut self, query: Option<String>) {
        self.origin_query = query;
    }

    #[throws(SpannerSourceError)]
    fn fetch_metadata(&mut self) {
        assert!(!self.queries.is_empty());
        self.begin_snapshot()?;

        // PLAN mode returns the result metadata without executing the query.
        let stmt = self
            .requests
            .statement(strip_semicolon(self.queries[0].as_str()))
            .set_query_mode(QueryMode::Plan)
            .build();
        let rs = self
            .rt
            .block_on(self.requests.single_use().execute_query(stmt))?;
        let metadata = rs.metadata();
        self.names = metadata.column_names().to_vec();
        self.types = metadata.column_types().to_vec();
        self.schema = self
            .types
            .iter()
            .map(SpannerTypeSystem::from_spanner_type)
            .collect();
    }

    #[throws(SpannerSourceError)]
    fn result_rows(&mut self) -> Option<usize> {
        match self.origin_query.clone() {
            Some(q) => {
                self.begin_snapshot()?;
                Some(self.rt.block_on(self.requests.count(&q))?)
            }
            None => None,
        }
    }

    fn names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn schema(&self) -> Vec<Self::TypeSystem> {
        self.schema.clone()
    }

    #[throws(SpannerSourceError)]
    fn partition(mut self) -> Vec<Self::Partition> {
        self.begin_snapshot()?;
        let types: Arc<[Type]> = self.types.clone().into();
        let mut partitions = Vec::with_capacity(self.queries.len());

        for query in &self.queries {
            let sql = strip_semicolon(query.as_str()).to_string();
            let work = if self.config.partition_query {
                let mut options = PartitionOptions::default();
                if let Some(n) = self.config.max_partitions {
                    options = options.set_max_partitions(n);
                }
                if let Some(n) = self.config.partition_size_bytes {
                    options = options.set_partition_size_bytes(n);
                }
                let tx = self.batch_tx.as_ref().expect("snapshot started");
                let stmt = self.requests.statement(&sql).build();
                let parts = self
                    .rt
                    .block_on(tx.partition_query(stmt, options))
                    .map_err(|e| SpannerSourceError::PartitionQuery {
                        query: sql.clone(),
                        source: e,
                    })?;
                debug!("Spanner returned {} partitions for {}", parts.len(), sql);
                let data_boost = self.config.data_boost;
                Work::Partitions(
                    parts
                        .into_iter()
                        .map(|p| p.set_data_boost(data_boost))
                        .collect(),
                )
            } else {
                Work::Query
            };

            partitions.push(SpannerSourcePartition {
                rt: self.rt.clone(),
                requests: self.requests.clone(),
                query: sql,
                work: Some(work),
                types: types.clone(),
                max_concurrency: self.config.max_concurrency,
                nrows: 0,
            });
        }
        partitions
    }
}

/// How the rows of one query are read.
enum Work {
    /// Execute these partitions of the query concurrently.
    Partitions(Vec<Partition>),
    /// Execute the query as one single-use read.
    Query,
}

/// The rows of one query.
pub struct SpannerSourcePartition {
    rt: Arc<Runtime>,
    requests: Requests,
    query: String,
    work: Option<Work>,
    types: Arc<[Type]>,
    max_concurrency: usize,
    nrows: usize,
}

impl SourcePartition for SpannerSourcePartition {
    type TypeSystem = SpannerTypeSystem;
    type Parser<'a> = SpannerSourceParser;
    type Error = SpannerSourceError;

    #[throws(SpannerSourceError)]
    fn result_rows(&mut self) {
        self.nrows = self.rt.block_on(self.requests.count(&self.query))?;
    }

    #[throws(SpannerSourceError)]
    fn parser(&mut self) -> Self::Parser<'_> {
        let work = self.work.take().expect("parser() called twice");
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let requests = self.requests.clone();
        let query = self.query.clone();
        let max_concurrency = self.max_concurrency;

        let task = self.rt.spawn(async move {
            match work {
                Work::Partitions(parts) => {
                    debug!("Reading {} Spanner partitions", parts.len());
                    futures::stream::iter(parts)
                        .for_each_concurrent(max_concurrency, |p| {
                            let db_client = requests.db_client.clone();
                            let tx = tx.clone();
                            async move {
                                let rs = p.execute(&db_client).await;
                                forward_rows(rs, &tx).await;
                            }
                        })
                        .await;
                }
                Work::Query => {
                    debug!("Reading Spanner query as a single-use read");
                    let stmt = requests.statement(&query).build();
                    let rs = requests.single_use().execute_query(stmt).await;
                    forward_rows(rs, &tx).await;
                }
            }
        });

        SpannerSourceParser {
            rx,
            task,
            rows: vec![],
            types: self.types.clone(),
            ncols: self.types.len(),
            current_row: 0,
            current_col: 0,
        }
    }

    fn nrows(&self) -> usize {
        self.nrows
    }

    fn ncols(&self) -> usize {
        self.types.len()
    }
}

type RowBatch = Result<Vec<google_cloud_spanner::result::Row>, google_cloud_spanner::Error>;

/// Stream the rows of `rs` into `tx` in batches. Stops early when the parser is gone.
async fn forward_rows(rs: google_cloud_spanner::Result<ResultSet>, tx: &mpsc::Sender<RowBatch>) {
    let mut rs = match rs {
        Ok(rs) => rs,
        Err(e) => {
            let _ = tx.send(Err(e)).await;
            return;
        }
    };
    let mut batch = Vec::with_capacity(ROWS_PER_BATCH);
    while let Some(row) = rs.next().await {
        match row {
            Ok(row) => {
                batch.push(row);
                if batch.len() == ROWS_PER_BATCH {
                    let full = std::mem::replace(&mut batch, Vec::with_capacity(ROWS_PER_BATCH));
                    if tx.send(Ok(full)).await.is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e)).await;
                return;
            }
        }
    }
    if !batch.is_empty() {
        let _ = tx.send(Ok(batch)).await;
    }
}

/// Parser over the rows of one query, fed by the partition readers.
pub struct SpannerSourceParser {
    rx: mpsc::Receiver<RowBatch>,
    task: JoinHandle<()>,
    rows: Vec<google_cloud_spanner::result::Row>,
    types: Arc<[Type]>,
    ncols: usize,
    current_row: usize,
    current_col: usize,
}

impl Drop for SpannerSourceParser {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SpannerSourceParser {
    fn next_loc(&mut self) -> (usize, usize) {
        let ret = (self.current_row, self.current_col);
        self.current_row += (self.current_col + 1) / self.ncols;
        self.current_col = (self.current_col + 1) % self.ncols;
        ret
    }

    #[throws(SpannerSourceError)]
    fn get<T: FromValue>(&mut self) -> T {
        let (ridx, cidx) = self.next_loc();
        self.rows[ridx].take::<T>(cidx)?
    }
}

impl PartitionParser<'_> for SpannerSourceParser {
    type TypeSystem = SpannerTypeSystem;
    type Error = SpannerSourceError;

    #[throws(SpannerSourceError)]
    fn fetch_next(&mut self) -> (usize, bool) {
        assert!(self.current_col == 0);
        self.current_row = 0;
        self.rows.clear();
        if self.ncols == 0 {
            return (0, true);
        }
        match self.rx.blocking_recv() {
            Some(Ok(rows)) => {
                self.rows = rows;
                (self.rows.len(), false)
            }
            Some(Err(e)) => throw!(e),
            None => (0, true),
        }
    }
}

macro_rules! impl_produce {
    ($($t: ty,)+) => {
        $(
            impl<'r> Produce<'r, $t> for SpannerSourceParser {
                type Error = SpannerSourceError;

                #[throws(SpannerSourceError)]
                fn produce(&'r mut self) -> $t {
                    self.get::<$t>()?
                }
            }

            impl<'r> Produce<'r, Option<$t>> for SpannerSourceParser {
                type Error = SpannerSourceError;

                #[throws(SpannerSourceError)]
                fn produce(&'r mut self) -> Option<$t> {
                    self.get::<Option<$t>>()?
                }
            }
        )+
    };
}

impl_produce!(
    bool,
    i64,
    f64,
    f32,
    Vec<u8>,
    Vec<Option<bool>>,
    Vec<Option<i64>>,
    Vec<Option<f64>>,
    Vec<Option<f32>>,
    Vec<Option<String>>,
);

/// Parse a NUMERIC value. Spanner NUMERIC holds up to 38 significant digits, `Decimal` up to
/// 28: excess fractional digits are rounded instead of failing as an exact parse would.
fn parse_numeric(s: &str) -> Result<Decimal, SpannerSourceError> {
    use std::str::FromStr;
    Decimal::from_str(s)
        .or_else(|_| Decimal::from_scientific(s))
        .map_err(|e| SpannerSourceError::Conversion(format!("NUMERIC {s}: {e}")))
}

impl SpannerSourceParser {
    /// Read a column of a text-like type, rendering composite values as JSON.
    #[throws(SpannerSourceError)]
    fn get_text(&mut self) -> Option<String> {
        let (ridx, cidx) = self.next_loc();
        let row = &mut self.rows[ridx];
        match self.types[cidx].code() {
            TypeCode::String
            | TypeCode::Json
            | TypeCode::Uuid
            | TypeCode::Interval
            | TypeCode::Numeric => row.take::<Option<String>>(cidx)?,
            _ => row
                .take::<Option<serde_json::Value>>(cidx)?
                .map(|v| v.to_string()),
        }
    }

    #[throws(SpannerSourceError)]
    fn get_numeric(&mut self) -> Option<Decimal> {
        self.get::<Option<String>>()?
            .map(|s| parse_numeric(&s))
            .transpose()?
    }

    #[throws(SpannerSourceError)]
    fn get_numeric_array(&mut self) -> Option<Vec<Option<Decimal>>> {
        self.get::<Option<Vec<Option<String>>>>()?
            .map(|v| {
                v.into_iter()
                    .map(|s| s.map(|s| parse_numeric(&s)).transpose())
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
    }

    #[throws(SpannerSourceError)]
    fn get_date(&mut self) -> Option<NaiveDate> {
        self.get::<Option<Date>>()?
            .map(|d| {
                NaiveDate::from_ymd_opt(d.year, d.month as u32, d.day as u32).ok_or_else(|| {
                    SpannerSourceError::Conversion(format!(
                        "invalid date {}-{}-{}",
                        d.year, d.month, d.day
                    ))
                })
            })
            .transpose()?
    }

    #[throws(SpannerSourceError)]
    fn get_timestamp(&mut self) -> Option<DateTime<Utc>> {
        self.get::<Option<Timestamp>>()?
            .map(|ts| {
                DateTime::from_timestamp(ts.seconds(), ts.nanos() as u32).ok_or_else(|| {
                    SpannerSourceError::Conversion(format!("timestamp out of range: {ts:?}"))
                })
            })
            .transpose()?
    }
}

macro_rules! impl_produce_via {
    ($($t: ty => $getter: ident,)+) => {
        $(
            impl<'r> Produce<'r, $t> for SpannerSourceParser {
                type Error = SpannerSourceError;

                #[throws(SpannerSourceError)]
                fn produce(&'r mut self) -> $t {
                    self.$getter()?.ok_or_else(|| {
                        SpannerSourceError::Conversion("unexpected NULL value".into())
                    })?
                }
            }

            impl<'r> Produce<'r, Option<$t>> for SpannerSourceParser {
                type Error = SpannerSourceError;

                #[throws(SpannerSourceError)]
                fn produce(&'r mut self) -> Option<$t> {
                    self.$getter()?
                }
            }
        )+
    };
}

impl_produce_via!(
    Decimal => get_numeric,
    Vec<Option<Decimal>> => get_numeric_array,
    String => get_text,
    NaiveDate => get_date,
    DateTime<Utc> => get_timestamp,
);

/// Return the minimum and maximum of the integer column `col` in `query`, used by `partition_on`.
#[throws(SpannerSourceError)]
pub fn get_partition_range(conn: &str, query: &str, col: &str) -> (i64, i64) {
    let rt = Runtime::new().expect("Failed to create runtime");
    let config = SpannerConfig::from_conn(conn)?;
    let db_client = connect(&rt, &config)?;
    let requests = Requests {
        db_client,
        priority: config.priority,
        read_timestamp: None,
    };
    let sql = format!(
        "SELECT MIN(cx_range.{col}), MAX(cx_range.{col}) FROM ({}) AS cx_range",
        strip_semicolon(query)
    );
    rt.block_on(async {
        let mut rs = requests
            .single_use()
            .execute_query(requests.statement(&sql).build())
            .await?;
        let row = rs.next().await.transpose()?;
        Ok::<_, SpannerSourceError>(match row {
            Some(row) => (
                row.get::<Option<i64>>(0)?.unwrap_or(0),
                row.get::<Option<i64>>(1)?.unwrap_or(0),
            ),
            None => (0, 0),
        })
    })?
}
