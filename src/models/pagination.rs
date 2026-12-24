use crate::models::TransactionStatus;
use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer};
use utoipa::ToSchema;

#[derive(Debug, Deserialize, Clone, ToSchema)]
pub struct PaginationQuery {
    #[serde(default = "default_page", deserialize_with = "deserialize_positive")]
    pub page: u32,
    #[serde(
        default = "default_per_page",
        deserialize_with = "deserialize_positive"
    )]
    pub per_page: u32,
}

impl PaginationQuery {
    /// Number of items before the requested page. Widened before multiplying:
    /// `page * per_page` does not fit in a `u32` for large but valid requests.
    pub fn offset(&self) -> usize {
        (self.page.saturating_sub(1) as usize).saturating_mul(self.per_page as usize)
    }
}

/// Pagination + optional status filter for listing transactions.
#[derive(Debug, Deserialize, Clone, ToSchema)]
pub struct TransactionListQuery {
    #[serde(default = "default_page", deserialize_with = "deserialize_positive")]
    pub page: u32,
    #[serde(
        default = "default_per_page",
        deserialize_with = "deserialize_positive"
    )]
    pub per_page: u32,
    /// Optional status filter. Accepted case-insensitively (e.g. `submitted`,
    /// `Submitted`, and `SUBMITTED` all match), though the canonical form is
    /// lowercase.
    #[serde(default, deserialize_with = "deserialize_optional_status_ci")]
    pub status: Option<TransactionStatus>,
}

/// Rejects `0` for `page` and `per_page`, so every list endpoint answers a bad
/// request with 400 instead of passing it on to the storage layer.
fn deserialize_positive<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u32::deserialize(deserializer)?;
    if value == 0 {
        return Err(serde::de::Error::custom("must be greater than 0"));
    }
    Ok(value)
}

/// Deserializes an optional [`TransactionStatus`] from a query string
/// case-insensitively. `TransactionStatus` serializes as lowercase, so we lower
/// the incoming value before matching — this means `?status=Submitted` works as
/// well as `?status=submitted` rather than returning a 400.
fn deserialize_optional_status_ci<'de, D>(
    deserializer: D,
) -> Result<Option<TransactionStatus>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    let lowered = raw.to_ascii_lowercase();
    TransactionStatus::deserialize(lowered.as_str().into_deserializer())
        .map(Some)
        .map_err(|_: serde::de::value::Error| {
            serde::de::Error::custom(format!("unknown transaction status: {raw}"))
        })
}

impl From<TransactionListQuery> for PaginationQuery {
    fn from(q: TransactionListQuery) -> Self {
        PaginationQuery {
            page: q.page,
            per_page: q.per_page,
        }
    }
}

fn default_page() -> u32 {
    1
}
fn default_per_page() -> u32 {
    10
}

#[cfg(test)]
mod tests {
    use super::*;

    // `web::Query` is exactly how the `?status=` param is decoded at the route layer,
    // so parsing through it mirrors real request handling.
    fn parse(qs: &str) -> Result<TransactionListQuery, actix_web::error::QueryPayloadError> {
        actix_web::web::Query::<TransactionListQuery>::from_query(qs).map(|q| q.into_inner())
    }

    #[test]
    fn status_is_parsed_case_insensitively() {
        for qs in ["status=submitted", "status=Submitted", "status=SUBMITTED"] {
            let q = parse(qs).unwrap_or_else(|e| panic!("{qs} should parse: {e}"));
            assert_eq!(q.status, Some(TransactionStatus::Submitted), "for {qs}");
        }
    }

    #[test]
    fn status_absent_is_none_with_defaults() {
        let q = parse("").unwrap();
        assert_eq!(q.status, None);
        assert_eq!(q.page, 1);
        assert_eq!(q.per_page, 10);
    }

    #[test]
    fn other_statuses_and_pagination_round_trip() {
        let q = parse("page=2&per_page=5&status=CANCELED").unwrap();
        assert_eq!(q.status, Some(TransactionStatus::Canceled));
        assert_eq!(q.page, 2);
        assert_eq!(q.per_page, 5);
    }

    #[test]
    fn zero_page_or_per_page_is_rejected() {
        for qs in ["page=0", "per_page=0"] {
            assert!(parse(qs).is_err(), "{qs} for a transaction list");
            assert!(
                actix_web::web::Query::<PaginationQuery>::from_query(qs).is_err(),
                "{qs} for a plain list"
            );
        }
    }

    #[test]
    fn offset_does_not_overflow() {
        let offset = |page, per_page| PaginationQuery { page, per_page }.offset();
        assert_eq!(offset(1, 10), 0);
        assert_eq!(offset(3, 10), 20);
        // 65536 * 65536 is 2^32, which wraps to 0 in a u32.
        assert_eq!(offset(65_537, 65_536), 1 << 32);
        assert!(offset(u32::MAX, u32::MAX) > u32::MAX as usize);
    }

    #[test]
    fn invalid_status_is_rejected() {
        assert!(parse("status=bogus").is_err());
    }
}
