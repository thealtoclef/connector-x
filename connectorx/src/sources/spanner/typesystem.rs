//! Spanner type system.

use chrono::{DateTime, NaiveDate, Utc};
use google_cloud_spanner::model;
use google_cloud_spanner::value::{Type, TypeCode};
use rust_decimal::Decimal;

/// Column types produced by the Spanner source. The `bool` is `true` when the column is nullable.
///
/// Spanner result metadata does not carry nullability, so every column is reported as nullable.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SpannerTypeSystem {
    /// `BOOL`
    Bool(bool),
    /// `INT64` (and PostgreSQL-dialect `bigint` / `oid`)
    Int64(bool),
    /// `FLOAT64`
    Float64(bool),
    /// `FLOAT32`
    Float32(bool),
    /// GoogleSQL `NUMERIC` (precision 38, scale 9), read as a [`Decimal`]. PostgreSQL-dialect
    /// `numeric` has arbitrary precision and allows `NaN`, so it is read as [`SpannerTypeSystem::String`].
    Numeric(bool),
    /// `STRING`
    String(bool),
    /// `BYTES`
    Bytes(bool),
    /// `DATE`
    Date(bool),
    /// `TIMESTAMP`
    Timestamp(bool),
    /// `JSON`, read as its JSON text.
    Json(bool),
    /// `UUID`, read as its canonical text form.
    Uuid(bool),
    /// `INTERVAL`, read as its ISO 8601 text form.
    Interval(bool),
    /// `ARRAY<BOOL>`
    BoolArray(bool),
    /// `ARRAY<INT64>`
    Int64Array(bool),
    /// `ARRAY<FLOAT64>`
    Float64Array(bool),
    /// `ARRAY<FLOAT32>`
    Float32Array(bool),
    /// `ARRAY<NUMERIC>`
    NumericArray(bool),
    /// `ARRAY<STRING>`
    StringArray(bool),
    /// Any other value (`STRUCT`, `PROTO`, `ENUM`, arrays of other element types),
    /// read as JSON text.
    JsonText(bool),
}

impl_typesystem! {
    system = SpannerTypeSystem,
    mappings = {
        { Bool => bool }
        { Int64 => i64 }
        { Float64 => f64 }
        { Float32 => f32 }
        { Numeric => Decimal }
        { String | Json | Uuid | Interval | JsonText => String }
        { Bytes => Vec<u8> }
        { Date => NaiveDate }
        { Timestamp => DateTime<Utc> }
        { BoolArray => Vec<Option<bool>> }
        { Int64Array => Vec<Option<i64>> }
        { Float64Array => Vec<Option<f64>> }
        { Float32Array => Vec<Option<f32>> }
        { NumericArray => Vec<Option<Decimal>> }
        { StringArray => Vec<Option<String>> }
    }
}

impl SpannerTypeSystem {
    /// Map a Spanner column type to the type system. Every column is reported as nullable.
    pub fn from_spanner_type(ty: &Type) -> Self {
        use SpannerTypeSystem::*;
        let nullable = true;
        match ty.code() {
            TypeCode::Bool => Bool(nullable),
            TypeCode::Int64 => Int64(nullable),
            TypeCode::Float64 => Float64(nullable),
            TypeCode::Float32 => Float32(nullable),
            TypeCode::Numeric if is_pg_numeric(ty) => String(nullable),
            TypeCode::Numeric => Numeric(nullable),
            TypeCode::String => String(nullable),
            TypeCode::Bytes => Bytes(nullable),
            TypeCode::Date => Date(nullable),
            TypeCode::Timestamp => Timestamp(nullable),
            TypeCode::Json => Json(nullable),
            TypeCode::Uuid => Uuid(nullable),
            TypeCode::Interval => Interval(nullable),
            TypeCode::Array => match ty.array_element_type().map(Type::code) {
                Some(TypeCode::Bool) => BoolArray(nullable),
                Some(TypeCode::Int64) => Int64Array(nullable),
                Some(TypeCode::Float64) => Float64Array(nullable),
                Some(TypeCode::Float32) => Float32Array(nullable),
                Some(TypeCode::Numeric) if !ty.array_element_type().is_some_and(is_pg_numeric) => {
                    NumericArray(nullable)
                }
                Some(TypeCode::String) => StringArray(nullable),
                _ => JsonText(nullable),
            },
            _ => JsonText(nullable),
        }
    }
}

fn is_pg_numeric(ty: &Type) -> bool {
    let ty: model::Type = ty.clone().into();
    ty.type_annotation == model::TypeAnnotationCode::PgNumeric
}
