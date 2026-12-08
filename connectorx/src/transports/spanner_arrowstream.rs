//! Transport from the Spanner source to the streaming Arrow destination.

use crate::{
    destinations::arrowstream::{
        typesystem::{ArrowTypeSystem, DateTimeWrapperMicro},
        ArrowDestination, ArrowDestinationError,
    },
    sources::spanner::{SpannerSource, SpannerSourceError, SpannerTypeSystem},
    typesystem::TypeConversion,
};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use thiserror::Error;

/// Errors raised while moving data from the Spanner source to the streaming Arrow destination.
#[derive(Error, Debug)]
pub enum SpannerArrowStreamTransportError {
    /// Error from the Spanner source.
    #[error(transparent)]
    Source(#[from] SpannerSourceError),

    /// Error from the streaming Arrow destination.
    #[error(transparent)]
    Destination(#[from] ArrowDestinationError),

    /// Generic ConnectorX error.
    #[error(transparent)]
    ConnectorX(#[from] crate::errors::ConnectorXError),
}

/// Convert Spanner data types to Arrow data types.
pub struct SpannerArrowStreamTransport;

impl_transport!(
    name = SpannerArrowStreamTransport,
    error = SpannerArrowStreamTransportError,
    systems = SpannerTypeSystem => ArrowTypeSystem,
    route = SpannerSource => ArrowDestination,
    mappings = {
        { Bool[bool]                            => Boolean[bool]                          | conversion auto   }
        { Int64[i64]                            => Int64[i64]                             | conversion auto   }
        { Float64[f64]                          => Float64[f64]                           | conversion auto   }
        { Float32[f32]                          => Float32[f32]                           | conversion auto   }
        { Numeric[Decimal]                      => Decimal[Decimal]                       | conversion auto   }
        { String[String]                        => LargeUtf8[String]                      | conversion auto   }
        { Json[String]                          => LargeUtf8[String]                      | conversion none   }
        { Uuid[String]                          => LargeUtf8[String]                      | conversion none   }
        { Interval[String]                      => LargeUtf8[String]                      | conversion none   }
        { JsonText[String]                      => LargeUtf8[String]                      | conversion none   }
        { Bytes[Vec<u8>]                        => LargeBinary[Vec<u8>]                   | conversion auto   }
        { Date[NaiveDate]                       => Date32[NaiveDate]                      | conversion auto   }
        { Timestamp[DateTime<Utc>]              => DateTimeTzMicro[DateTimeWrapperMicro]  | conversion option }
        { BoolArray[Vec<Option<bool>>]          => BoolArray[Vec<Option<bool>>]           | conversion auto   }
        { Int64Array[Vec<Option<i64>>]          => Int64Array[Vec<Option<i64>>]           | conversion auto   }
        { Float64Array[Vec<Option<f64>>]        => Float64Array[Vec<Option<f64>>]         | conversion auto   }
        { Float32Array[Vec<Option<f32>>]        => Float32Array[Vec<Option<f32>>]         | conversion auto   }
        { NumericArray[Vec<Option<Decimal>>]    => DecimalArray[Vec<Option<Decimal>>]     | conversion auto   }
        { StringArray[Vec<Option<String>>]      => Utf8Array[Vec<Option<String>>]         | conversion auto   }
    }
);

impl TypeConversion<DateTime<Utc>, DateTimeWrapperMicro> for SpannerArrowStreamTransport {
    fn convert(val: DateTime<Utc>) -> DateTimeWrapperMicro {
        DateTimeWrapperMicro(val)
    }
}
