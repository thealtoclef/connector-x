use crate::errors::ConnectorXPythonError;
use crate::pandas::destination::PandasDestination;
use crate::pandas::typesystem::{DateTimeWrapperMicro, PandasTypeSystem};
use chrono::{DateTime, NaiveDate, Utc};
use connectorx::{
    impl_transport,
    sources::spanner::{SpannerSource, SpannerTypeSystem},
    typesystem::TypeConversion,
};
use rust_decimal::prelude::*;

#[allow(dead_code)]
pub struct SpannerPandasTransport<'py>(&'py ());

// Pandas lists cannot hold NULL elements: float and NUMERIC arrays map NULL to NaN, the other
// arrays are written as JSON text. Use the Arrow or Polars return types to get typed lists.
impl_transport!(
    name = SpannerPandasTransport<'tp>,
    error = ConnectorXPythonError,
    systems = SpannerTypeSystem => PandasTypeSystem,
    route = SpannerSource => PandasDestination<'tp>,
    mappings = {
        { Bool[bool]                            => Bool[bool]                           | conversion auto   }
        { Int64[i64]                            => I64[i64]                             | conversion auto   }
        { Float64[f64]                          => F64[f64]                             | conversion auto   }
        { Float32[f32]                          => F64[f64]                             | conversion option }
        { Numeric[Decimal]                      => F64[f64]                             | conversion option }
        { String[String]                        => String[String]                       | conversion auto   }
        { Json[String]                          => String[String]                       | conversion none   }
        { Uuid[String]                          => String[String]                       | conversion none   }
        { Interval[String]                      => String[String]                       | conversion none   }
        { JsonText[String]                      => String[String]                       | conversion none   }
        { Bytes[Vec<u8>]                        => Bytes[Vec<u8>]                       | conversion auto   }
        { Date[NaiveDate]                       => DateTimeMicro[DateTimeWrapperMicro]  | conversion option }
        { Timestamp[DateTime<Utc>]              => DateTimeMicro[DateTimeWrapperMicro]  | conversion option }
        { Float64Array[Vec<Option<f64>>]        => F64Array[Vec<f64>]                   | conversion option }
        { Float32Array[Vec<Option<f32>>]        => F64Array[Vec<f64>]                   | conversion option }
        { NumericArray[Vec<Option<Decimal>>]    => F64Array[Vec<f64>]                   | conversion option }
        { BoolArray[Vec<Option<bool>>]          => String[String]                       | conversion option }
        { Int64Array[Vec<Option<i64>>]          => String[String]                       | conversion option }
        { StringArray[Vec<Option<String>>]      => String[String]                       | conversion option }
    }
);

impl<'py> TypeConversion<f32, f64> for SpannerPandasTransport<'py> {
    fn convert(val: f32) -> f64 {
        val as f64
    }
}

impl<'py> TypeConversion<Decimal, f64> for SpannerPandasTransport<'py> {
    fn convert(val: Decimal) -> f64 {
        val.to_f64()
            .unwrap_or_else(|| panic!("cannot convert decimal {:?} to float64", val))
    }
}

impl<'py> TypeConversion<NaiveDate, DateTimeWrapperMicro> for SpannerPandasTransport<'py> {
    fn convert(val: NaiveDate) -> DateTimeWrapperMicro {
        DateTimeWrapperMicro(DateTime::from_naive_utc_and_offset(
            val.and_hms_opt(0, 0, 0)
                .unwrap_or_else(|| panic!("and_hms_opt got None from {:?}", val)),
            Utc,
        ))
    }
}

impl<'py> TypeConversion<DateTime<Utc>, DateTimeWrapperMicro> for SpannerPandasTransport<'py> {
    fn convert(val: DateTime<Utc>) -> DateTimeWrapperMicro {
        DateTimeWrapperMicro(val)
    }
}

impl<'py> TypeConversion<Vec<Option<f64>>, Vec<f64>> for SpannerPandasTransport<'py> {
    fn convert(val: Vec<Option<f64>>) -> Vec<f64> {
        val.into_iter().map(|v| v.unwrap_or(f64::NAN)).collect()
    }
}

impl<'py> TypeConversion<Vec<Option<f32>>, Vec<f64>> for SpannerPandasTransport<'py> {
    fn convert(val: Vec<Option<f32>>) -> Vec<f64> {
        val.into_iter()
            .map(|v| v.map_or(f64::NAN, |v| v as f64))
            .collect()
    }
}

impl<'py> TypeConversion<Vec<Option<Decimal>>, Vec<f64>> for SpannerPandasTransport<'py> {
    fn convert(val: Vec<Option<Decimal>>) -> Vec<f64> {
        val.into_iter()
            .map(|v| v.and_then(|v| v.to_f64()).unwrap_or(f64::NAN))
            .collect()
    }
}

macro_rules! impl_array_to_json {
    ($($t: ty,)+) => {
        $(
            impl<'py> TypeConversion<Vec<Option<$t>>, String> for SpannerPandasTransport<'py> {
                fn convert(val: Vec<Option<$t>>) -> String {
                    serde_json::to_string(&val).expect("serialize array to JSON")
                }
            }
        )+
    };
}

impl_array_to_json!(bool, i64, String,);
