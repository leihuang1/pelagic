//! Bounded serialization shared by the focused JSON results.
use std::io::{self, Write};

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use serde::{Serialize, Serializer};
use tokio::sync::OwnedSemaphorePermit;

use super::{ApiError, ApiResult, JSON_MEDIA_TYPE};

/// Iterator-backed nested arrays, without collecting a second copy of a field.
pub(super) struct Array<I>(pub I);
impl<I: Iterator + Clone> Serialize for Array<I>
where
    I::Item: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

struct LimitedJsonBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for LimitedJsonBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Write for LimitedJsonBuffer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(io::Error::other("JSON response byte limit exceeded"));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// No result array permits null. serde_json sends NaN and infinity here, including
// values that overflow only when converted to the wire's single precision.
struct ResultFormatter;
impl serde_json::ser::Formatter for ResultFormatter {
    fn write_null<W: ?Sized + Write>(&mut self, _: &mut W) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "non-finite simulation output",
        ))
    }
}

pub(super) fn response(
    result: &impl Serialize,
    limit: usize,
    permit: OwnedSemaphorePermit,
) -> ApiResult {
    let mut output = LimitedJsonBuffer {
        bytes: Vec::with_capacity(limit.min(64 * 1024)),
        limit,
        exceeded: false,
        _permit: permit,
    };
    result
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut output,
            ResultFormatter,
        ))
        .map_err(|error| {
            if output.exceeded {
                ApiError::limit("JSON response exceeded the configured byte limit")
            } else {
                ApiError::output(error)
            }
        })?;
    // The network may retain the last data frame after dropping the response body.
    Ok(([(CONTENT_TYPE, JSON_MEDIA_TYPE)], Bytes::from_owner(output)).into_response())
}
