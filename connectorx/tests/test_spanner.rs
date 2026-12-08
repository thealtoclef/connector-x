#![cfg(all(feature = "src_spanner", feature = "dst_arrow"))]
//! Spanner source tests.
//!
//! The integration tests run against a Spanner emulator testcontainer (Docker required), or
//! against the database in `SPANNER_URL` when it is set (see `test_db::spanner_url`).

use arrow::array::*;
use arrow::datatypes::{DataType, Int64Type};
use arrow::record_batch::RecordBatch;
use chrono::{NaiveDate, TimeZone, Utc};
use connectorx::{
    destinations::arrow::ArrowDestination,
    partition::{partition, PartitionQuery},
    prelude::*,
    sources::spanner::{SpannerConfig, SpannerReadBound, SpannerSource, SpannerTypeSystem},
    sql::CXQuery,
    transports::SpannerArrowTransport,
};
use std::{sync::Arc, time::Duration};
use tokio::runtime::Runtime;

mod test_db;

const DB: &str = "spanner://projects/p/instances/i/databases/d";

// ============================================================================
// Connection string parsing (no database needed)
// ============================================================================

#[test]
fn config_defaults() {
    let c = SpannerConfig::from_conn(DB).unwrap();
    assert_eq!(c.database, "projects/p/instances/i/databases/d");
    assert!(c.partition_query);
    assert!(!c.data_boost);
    assert_eq!(c.max_partitions, None);
    assert_eq!(c.partition_size_bytes, None);
    assert_eq!(c.max_concurrency, 8);
    assert_eq!(c.read_bound, SpannerReadBound::Strong);
    assert_eq!(c.database_role, None);
    assert_eq!(c.priority, None);
}

#[test]
fn config_all_options() {
    let c = SpannerConfig::from_conn(&format!(
        "{DB}?data_boost=true&max_partitions=10&partition_size_bytes=1048576\
         &max_concurrency=4&exact_staleness_secs=15&database_role=reader&priority=low"
    ))
    .unwrap();
    assert!(c.partition_query);
    assert!(c.data_boost);
    assert_eq!(c.max_partitions, Some(10));
    assert_eq!(c.partition_size_bytes, Some(1048576));
    assert_eq!(c.max_concurrency, 4);
    assert_eq!(
        c.read_bound,
        SpannerReadBound::ExactStaleness(Duration::from_secs(15))
    );
    assert_eq!(c.database_role.as_deref(), Some("reader"));
    assert!(c.priority.is_some());

    let c = SpannerConfig::from_conn(&format!(
        "{DB}?partition_query=false&read_timestamp=2024-01-02T03:04:05Z"
    ))
    .unwrap();
    assert!(!c.partition_query);
    assert!(matches!(c.read_bound, SpannerReadBound::ReadTimestamp(_)));
}

#[test]
fn config_rejects_invalid() {
    for conn in [
        "invalid-uri",
        "postgres://projects/p/instances/i/databases/d",
        "spanner://",
        "spanner://projects/p/instances/i",
        "spanner://projects/p/instances/i/databases/d/extra",
        "spanner://projects/p/databases/i/instances/d",
        // Data Boost only runs partitioned queries.
        "spanner://projects/p/instances/i/databases/d?data_boost=true&partition_query=false",
        "spanner://projects/p/instances/i/databases/d?data_boost=maybe",
        "spanner://projects/p/instances/i/databases/d?max_partitions=0",
        "spanner://projects/p/instances/i/databases/d?max_concurrency=-1",
        "spanner://projects/p/instances/i/databases/d?exact_staleness_secs=-1",
        "spanner://projects/p/instances/i/databases/d?read_timestamp=yesterday",
        "spanner://projects/p/instances/i/databases/d?exact_staleness_secs=1&read_timestamp=2024-01-02T03:04:05Z",
        "spanner://projects/p/instances/i/databases/d?priority=urgent",
        // Typos must not be ignored silently.
        "spanner://projects/p/instances/i/databases/d?databoost=true",
    ] {
        assert!(
            SpannerConfig::from_conn(conn).is_err(),
            "expected {conn} to be rejected"
        );
    }
}

#[test]
fn source_conn_routes_spanner() {
    let conn = SourceConn::try_from(DB).unwrap();
    assert!(matches!(conn.ty, SourceType::Spanner));
}

// ============================================================================
// Integration tests
// ============================================================================

fn load(conn: &str, queries: &[&str]) -> Vec<RecordBatch> {
    let source_conn = SourceConn::try_from(conn).unwrap();
    let queries: Vec<CXQuery<String>> = queries.iter().map(|q| CXQuery::naked(*q)).collect();
    get_arrow(&source_conn, None, &queries, None)
        .unwrap()
        .arrow()
        .unwrap()
}

fn concat(batches: &[RecordBatch]) -> RecordBatch {
    arrow::compute::concat_batches(&batches[0].schema(), batches).unwrap()
}

fn col<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> &'a T {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("column {name} missing"))
        .as_any()
        .downcast_ref::<T>()
        .unwrap_or_else(|| panic!("column {name} has unexpected type"))
}

fn total_rows(batches: &[RecordBatch]) -> usize {
    batches.iter().map(|b| b.num_rows()).sum()
}

#[test]
fn test_spanner_metadata() {
    let dburl = test_db::spanner_url();
    let rt = Arc::new(Runtime::new().unwrap());
    let mut source = SpannerSource::new(rt, &dburl).unwrap();
    source.set_queries(&[CXQuery::naked("SELECT * FROM test_types")]);
    source.fetch_metadata().unwrap();

    use SpannerTypeSystem::*;
    let expected = [
        ("test_int", Int64(true)),
        ("test_bool", Bool(true)),
        ("test_date", Date(true)),
        ("test_timestamp", Timestamp(true)),
        ("test_float", Float64(true)),
        ("test_float32", Float32(true)),
        ("test_numeric", Numeric(true)),
        ("test_str", String(true)),
        ("test_bytes", Bytes(true)),
        ("test_json", Json(true)),
        ("test_int_array", Int64Array(true)),
        ("test_str_array", StringArray(true)),
        ("test_float_array", Float64Array(true)),
        ("test_bool_array", BoolArray(true)),
        ("test_numeric_array", NumericArray(true)),
        ("test_date_array", JsonText(true)),
    ];
    let names = source.names();
    let schema = source.schema();
    assert_eq!(names.len(), expected.len());
    for (i, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(names[i], *name);
        assert_eq!(schema[i], *ty, "type of {name}");
    }
}

#[test]
fn test_spanner_load() {
    let dburl = test_db::spanner_url();
    let batch = concat(&load(
        &dburl,
        &["SELECT test_int, test_nullint, test_str, test_float, test_bool FROM test_table"],
    ));
    assert_eq!(batch.num_rows(), 6);
    let order = arrow::compute::sort_to_indices(batch.column(0), None, None).unwrap();
    let batch = arrow::compute::take_record_batch(&batch, &order).unwrap();

    let ints: Vec<_> = col::<Int64Array>(&batch, "test_int").iter().collect();
    assert_eq!(
        ints,
        vec![Some(0), Some(1), Some(2), Some(3), Some(4), Some(1314)]
    );
    let nullints: Vec<_> = col::<Int64Array>(&batch, "test_nullint").iter().collect();
    assert_eq!(
        nullints,
        vec![Some(5), Some(3), None, Some(7), Some(9), Some(2)]
    );
    let strs: Vec<_> = col::<StringArray>(&batch, "test_str").iter().collect();
    assert_eq!(
        strs,
        vec![
            Some("a"),
            Some("str1"),
            Some("str2"),
            Some("b"),
            Some("c"),
            None
        ]
    );
    let floats: Vec<_> = col::<Float64Array>(&batch, "test_float").iter().collect();
    assert_eq!(
        floats,
        vec![
            Some(3.1),
            None,
            Some(2.2),
            Some(3.0),
            Some(7.8),
            Some(-10.0)
        ]
    );
    let bools: Vec<_> = col::<BooleanArray>(&batch, "test_bool").iter().collect();
    assert_eq!(
        bools,
        vec![None, Some(true), Some(false), Some(false), None, Some(true)]
    );
}

#[test]
fn test_spanner_type_values() {
    let dburl = test_db::spanner_url();
    let batch = concat(&load(
        &format!("{dburl}?partition_query=false"),
        &["SELECT * FROM test_types ORDER BY test_int"],
    ));
    assert_eq!(batch.num_rows(), 3);

    let bools: Vec<_> = col::<BooleanArray>(&batch, "test_bool").iter().collect();
    assert_eq!(bools, vec![Some(true), None, Some(false)]);

    let dates: Vec<_> = col::<Date32Array>(&batch, "test_date")
        .iter()
        .map(|d| d.map(|d| NaiveDate::from_num_days_from_ce_opt(d + 719_163).unwrap()))
        .collect();
    assert_eq!(
        dates,
        vec![
            NaiveDate::from_ymd_opt(1937, 1, 28),
            NaiveDate::from_ymd_opt(2053, 7, 25),
            None
        ]
    );

    let ts = col::<TimestampMicrosecondArray>(&batch, "test_timestamp");
    assert_eq!(
        ts.value(0),
        Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 1)
            .unwrap()
            .timestamp_micros()
    );
    assert!(ts.is_null(1));
    assert_eq!(
        ts.value(2),
        Utc.with_ymd_and_hms(2004, 2, 29, 12, 0, 1)
            .unwrap()
            .timestamp_micros()
            + 300_000
    );

    let f32s: Vec<_> = col::<Float32Array>(&batch, "test_float32").iter().collect();
    assert_eq!(f32s, vec![Some(1.5), None, Some(-2.25)]);

    // NUMERIC is loaded as Decimal128(38, 10) without losing precision.
    let numeric = col::<Decimal128Array>(&batch, "test_numeric");
    assert_eq!(numeric.value_as_string(0), "1.2300000000");
    assert_eq!(numeric.value_as_string(1), "999999999999999999.1234567890");
    assert!(numeric.is_null(2));

    let strs: Vec<_> = col::<StringArray>(&batch, "test_str").iter().collect();
    assert_eq!(strs, vec![Some("😁😂😜"), Some("こんにちはЗдра́в"), None]);

    let bytes: Vec<_> = col::<LargeBinaryArray>(&batch, "test_bytes")
        .iter()
        .collect();
    assert_eq!(
        bytes,
        vec![Some(&[1u8, 2, 3][..]), Some(&[4u8, 5, 6][..]), None]
    );

    let json = col::<StringArray>(&batch, "test_json");
    let parsed: serde_json::Value = serde_json::from_str(json.value(0)).unwrap();
    assert_eq!(parsed, serde_json::json!({"key": "value"}));
    assert!(json.is_null(1));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(json.value(2)).unwrap(),
        serde_json::json!([1, 2, 3])
    );

    // Arrays of scalar types are loaded as Arrow lists.
    let ints = col::<LargeListArray>(&batch, "test_int_array");
    assert_eq!(ints.value_type(), DataType::Int64);
    let row0: Vec<_> = ints.value(0).as_primitive::<Int64Type>().iter().collect();
    assert_eq!(row0, vec![Some(1), None, Some(3)]);
    assert_eq!(ints.value(1).len(), 0);
    assert!(ints.is_null(2));

    let strs = col::<LargeListArray>(&batch, "test_str_array");
    let row0 = strs.value(0);
    let row0: Vec<_> = row0.as_string::<i32>().iter().collect();
    assert_eq!(row0, vec![Some("a"), None, Some("c")]);
    assert!(strs.is_null(1));
    assert_eq!(strs.value(2).len(), 0);

    let numerics = col::<LargeListArray>(&batch, "test_numeric_array");
    let row0 = numerics.value(0);
    let row0 = row0.as_primitive::<arrow::datatypes::Decimal128Type>();
    assert_eq!(row0.value_as_string(0), "1.5000000000");
    assert!(row0.is_null(1));

    // Arrays of other element types are loaded as JSON text.
    let dates = col::<StringArray>(&batch, "test_date_array");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(dates.value(0)).unwrap(),
        serde_json::json!(["2020-01-01"])
    );
    assert!(dates.is_null(1));
}

#[test]
fn test_spanner_struct_array_as_json() {
    let dburl = test_db::spanner_url();
    let batch = concat(&load(
        &format!("{dburl}?partition_query=false"),
        &["SELECT ARRAY(SELECT AS STRUCT 1 AS a, 'x' AS b) AS s"],
    ));
    let s = col::<StringArray>(&batch, "s");
    let parsed: serde_json::Value = serde_json::from_str(s.value(0)).unwrap();
    // Spanner encodes INT64 as a JSON string to keep its full precision.
    assert_eq!(parsed, serde_json::json!([{"a": "1", "b": "x"}]));
}

#[test]
fn test_spanner_string_types() {
    let dburl = test_db::spanner_url();
    let batches = load(
        &dburl,
        &["SELECT id, test_language, test_hello FROM test_str"],
    );
    assert_eq!(total_rows(&batches), 9);
}

#[test]
fn test_spanner_partitioned_large() {
    let _ = env_logger::try_init();
    let dburl = test_db::spanner_url();
    let batch = concat(&load(
        &format!("{dburl}?max_partitions=8&max_concurrency=4"),
        &["SELECT id, val FROM test_large"],
    ));
    assert_eq!(batch.num_rows(), 5000);
    let ids = col::<Int64Array>(&batch, "id");
    let sum: i64 = ids.iter().map(|v| v.unwrap()).sum();
    assert_eq!(sum, 5000 * 5001 / 2);
}

#[test]
fn test_spanner_data_boost() {
    let dburl = test_db::spanner_url();
    let batches = load(
        &format!("{dburl}?data_boost=true"),
        &["SELECT * FROM test_table"],
    );
    assert_eq!(total_rows(&batches), 6);
}

#[test]
fn test_spanner_stale_read() {
    let dburl = test_db::spanner_url();
    let batches = load(
        &format!("{dburl}?exact_staleness_secs=0&priority=low"),
        &["SELECT * FROM test_table"],
    );
    assert_eq!(total_rows(&batches), 6);
}

#[test]
fn test_spanner_multiple_queries() {
    // Every query becomes one ConnectorX partition, each split further by Spanner.
    let dburl = test_db::spanner_url();
    let batches = load(
        &dburl,
        &[
            "SELECT id FROM test_large WHERE id <= 1000",
            "SELECT id FROM test_large WHERE id > 1000 AND id <= 3000",
            "SELECT id FROM test_large WHERE id > 3000",
        ],
    );
    assert_eq!(total_rows(&batches), 5000);
}

#[test]
fn test_spanner_partition_on() {
    let dburl = test_db::spanner_url();
    let source_conn = SourceConn::try_from(dburl.as_str()).unwrap();
    let query = "SELECT id, val FROM test_large";
    let queries = partition(
        &PartitionQuery::new(query, "id", None, None, 4),
        &source_conn,
    )
    .unwrap();
    assert_eq!(queries.len(), 4);
    // The emulator cannot tell whether a query wrapped in a subquery is partitionable (Cloud
    // Spanner can): bypass its check with a hint that Cloud Spanner ignores.
    let queries: Vec<CXQuery<String>> = queries
        .into_iter()
        .map(|q| {
            CXQuery::Wrapped(format!(
                "@{{spanner_emulator.disable_query_partitionability_check=true}} {}",
                q.as_str()
            ))
        })
        .collect();
    let batches = get_arrow(&source_conn, Some(query.to_string()), &queries, None)
        .unwrap()
        .arrow()
        .unwrap();
    assert_eq!(total_rows(&batches), 5000);
}

#[test]
fn test_spanner_record_batch_iter() {
    let dburl = test_db::spanner_url();
    let source_conn = SourceConn::try_from(dburl.as_str()).unwrap();
    let queries = [CXQuery::naked("SELECT id, val FROM test_large")];
    let mut iter = new_record_batch_iter(&source_conn, None, &queries, 1000, None).unwrap();
    iter.prepare();
    let mut rows = 0;
    while let Some(batch) = iter.next_batch() {
        let batch = batch.unwrap();
        assert!(batch.num_rows() <= 1000);
        rows += batch.num_rows();
    }
    assert_eq!(rows, 5000);
}

#[test]
fn test_spanner_row_counts() {
    // Destinations that pre-allocate (pandas) count rows first: per query, or over the origin
    // query, at the same snapshot as the load.
    let dburl = test_db::spanner_url();
    let rt = Arc::new(Runtime::new().unwrap());

    let mut source = SpannerSource::new(rt.clone(), &dburl).unwrap();
    source.set_queries(&[
        CXQuery::naked("SELECT id FROM test_large WHERE id <= 10"),
        CXQuery::naked("SELECT id FROM test_large WHERE id > 10"),
    ]);
    source.set_origin_query(Some("SELECT id FROM test_large".into()));
    source.fetch_metadata().unwrap();
    assert_eq!(source.result_rows().unwrap(), Some(5000));
    let mut partitions = source.partition().unwrap();
    assert_eq!(partitions.len(), 2);
    for p in partitions.iter_mut() {
        p.result_rows().unwrap();
    }
    assert_eq!(partitions[0].nrows(), 10);
    assert_eq!(partitions[1].nrows(), 4990);
}

#[test]
fn test_spanner_aggregate_requires_single_query() {
    let dburl = test_db::spanner_url();
    let query = "SELECT MIN(test_int) AS lo, MAX(test_int) AS hi FROM test_table";

    let batch = concat(&load(&format!("{dburl}?partition_query=false"), &[query]));
    assert_eq!(batch.num_rows(), 1);
    assert_eq!(col::<Int64Array>(&batch, "lo").value(0), 0);
    assert_eq!(col::<Int64Array>(&batch, "hi").value(0), 1314);

    // Partitioning it fails with a hint to use partition_query=false.
    let source_conn = SourceConn::try_from(dburl.as_str()).unwrap();
    let err = get_arrow(
        &source_conn,
        None,
        &[CXQuery::naked(query)],
        None,
    )
    .err()
    .expect("aggregate query cannot be partitioned");
    assert!(
        err.to_string().contains("partition_query=false"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_spanner_dispatcher() {
    let dburl = test_db::spanner_url();
    let rt = Arc::new(Runtime::new().unwrap());
    let source = SpannerSource::new(rt, &dburl).unwrap();
    let queries = [CXQuery::naked("SELECT * FROM test_table")];
    let mut destination = ArrowDestination::new();
    let dispatcher =
        Dispatcher::<_, _, SpannerArrowTransport>::new(source, &mut destination, &queries, None);
    dispatcher.run().unwrap();
    let result = destination.arrow().unwrap();
    assert_eq!(total_rows(&result), 6);
    assert_eq!(result[0].num_columns(), 5);
}

#[test]
fn test_spanner_query_error() {
    let dburl = test_db::spanner_url();
    let source_conn = SourceConn::try_from(dburl.as_str()).unwrap();
    assert!(get_arrow(
        &source_conn,
        None,
        &[CXQuery::naked("SELECT * FROM no_such_table")],
        None
    )
    .is_err());
}
