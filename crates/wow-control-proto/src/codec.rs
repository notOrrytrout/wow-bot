use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Write};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame too large")]
    TooLarge,
}

pub const MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct FrameBuffer {
    bytes: Vec<u8>,
    exceeded_limit: bool,
}

impl Write for FrameBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.exceeded_limit || data.len() > MAX_FRAME - self.bytes.len() {
            self.exceeded_limit = true;
            return Err(io::Error::other("frame too large"));
        }
        let required = self.bytes.len() + data.len();
        if required > self.bytes.capacity() {
            let capacity = required
                .max(self.bytes.capacity().saturating_mul(2))
                .min(MAX_FRAME);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>, CodecError> {
    let mut buffer = FrameBuffer::default();
    let result = serde_json::to_writer(&mut buffer, v);
    if buffer.exceeded_limit {
        return Err(CodecError::TooLarge);
    }
    result?;
    Ok(buffer.bytes)
}

pub fn decode<T: DeserializeOwned>(b: &[u8]) -> Result<T, CodecError> {
    if b.len() > MAX_FRAME {
        return Err(CodecError::TooLarge);
    }
    Ok(serde_json::from_slice(b)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_frame_limit_round_trips_and_excess_is_rejected_during_serialization() {
        let fits = "a".repeat(MAX_FRAME - 2); // two JSON quote bytes
        let body = encode(&fits).unwrap();
        assert_eq!(body.len(), MAX_FRAME);
        assert_eq!(decode::<String>(&body).unwrap(), fits);
        assert!(matches!(
            encode(&"a".repeat(MAX_FRAME - 1)),
            Err(CodecError::TooLarge)
        ));
        assert!(matches!(
            decode::<String>(&vec![b' '; MAX_FRAME + 1]),
            Err(CodecError::TooLarge)
        ));
        assert!(matches!(decode::<String>(b"{"), Err(CodecError::Json(_))));
    }

    #[test]
    fn frame_buffer_never_gains_bytes_after_limit_error() {
        let mut buffer = FrameBuffer::default();
        buffer.write_all(b"prefix").unwrap();
        let size = buffer.bytes.len();
        assert!(buffer.write_all(&vec![b'x'; MAX_FRAME]).is_err());
        assert!(buffer.write_all(b"more").is_err());
        assert_eq!(buffer.bytes.len(), size);
        assert!(buffer.exceeded_limit);
    }
}
