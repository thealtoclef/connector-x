use thiserror::Error;

/// Errors raised by the Spanner source.
#[derive(Error, Debug)]
pub enum SpannerSourceError {
    /// Error from ConnectorX itself.
    #[error(transparent)]
    ConnectorXError(#[from] crate::errors::ConnectorXError),

    /// Error from the Google Cloud Spanner client.
    #[error(transparent)]
    SpannerError(#[from] google_cloud_spanner::Error),

    /// `PartitionQuery` rejected a query, usually because it is not root-partitionable.
    #[error(
        "Spanner cannot partition query {query:?}: {source}. Queries with aggregates, ORDER BY, \
         LIMIT or other non-root-partitionable operators need partition_query=false"
    )]
    PartitionQuery {
        /// The query that could not be partitioned.
        query: String,
        /// The error returned by Spanner.
        source: google_cloud_spanner::Error,
    },

    /// The connection string is malformed or has an invalid option.
    #[error("Invalid Spanner connection string: {0}")]
    InvalidConnection(String),

    /// A value could not be converted to the destination type.
    #[error("Spanner value conversion failed: {0}")]
    Conversion(String),

    /// The connection string is not a valid URL.
    #[error(transparent)]
    SpannerUrlError(#[from] url::ParseError),

    /// Any other errors that are too trivial to be put here explicitly.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}
