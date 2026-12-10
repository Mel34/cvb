//! Shared bounded clipboard-transfer wire contract for the client and service.
//!
//! Ordinary IPC frames remain capped at 64 KiB. Clipboard bodies are divided
//! into canonical, ordered chunks and are never embedded in a single frame.

pub(crate) const MAX_FRAME_SIZE: usize = 64 * 1024;
pub(crate) const MAX_TRANSFER_SIZE: usize = 16 * 1024 * 1024;
pub(crate) const MAX_CHUNK_SIZE: usize = 60 * 1024;
pub(crate) const MAX_ACTIVE_TRANSFERS: usize = 2;
pub(crate) const TRANSFER_QUEUE_CAPACITY: usize = 4;

pub(crate) const TRANSFER_TIMEOUT_SECS: u64 = 15;
pub(crate) const CHUNK_TIMEOUT_SECS: u64 = 5;

pub(crate) const CLIPBOARD_READ: u16 = 4;
pub(crate) const CLIPBOARD_WRITE_BEGIN: u16 = 5;
pub(crate) const CLIPBOARD_WRITE_CHUNK: u16 = 6;
pub(crate) const CLIPBOARD_CANCEL: u16 = 7;
pub(crate) const CLIPBOARD_RESTORE: u16 = 8;

/// Publication intent declared with `CLIPBOARD_WRITE_BEGIN`.
///
/// `Automatic` covers captures the proxy takes by itself (command output,
/// command blocks, ordered reports, pager parts, shutdown finalization).
/// The service admits them only against a focus-generation grant, and the
/// proxy never publishes such deferred output merely because focus later
/// returns.
///
/// `Explicit` covers deliberate user actions: repaste, the manual request,
/// the screen-capture hotkey and standalone CLI copies. The service admits
/// them under the explicit-intent policy of the authenticated session
/// without requiring focus evidence; declaring intent is the session's
/// statement that the user asked for this publication, so it must never
/// be attached to automatic output for convenience.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicationIntent {
    Automatic,
    Explicit,
}

impl PublicationIntent {
    /// The trailing byte of a `CLIPBOARD_WRITE_BEGIN` payload.
    pub(crate) fn wire(self) -> u8 {
        match self {
            Self::Automatic => 0,
            Self::Explicit => 1,
        }
    }

    pub(crate) fn from_wire(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Automatic),
            1 => Some(Self::Explicit),
            _ => None,
        }
    }
}

pub(crate) const STATUS_OK: u16 = 0;
pub(crate) const STATUS_BAD_REQUEST: u16 = 1;
pub(crate) const STATUS_NOT_REGISTERED: u16 = 2;
pub(crate) const STATUS_INVALID_TOKEN: u16 = 3;
pub(crate) const STATUS_UNSUPPORTED: u16 = 4;
pub(crate) const STATUS_BUSY: u16 = 5;
pub(crate) const STATUS_UNAVAILABLE: u16 = 6;
pub(crate) const STATUS_TOO_LARGE: u16 = 7;
pub(crate) const STATUS_CANCELLED: u16 = 8;
pub(crate) const STATUS_TIMED_OUT: u16 = 9;
/// Publication was denied because the session holds no valid publication
/// authorization: missing, stale, conflicting or revoked focus evidence.
/// A definite rejection — the payload was never published and must not be
/// replayed automatically.
pub(crate) const STATUS_UNAUTHORIZED: u16 = 10;

/// Correlate a suppressed report with the latest publication recorded by
/// the service. The session token, not this digest, authenticates the caller.
pub(crate) fn report_digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let normalized = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes);
    Sha256::digest(normalized).into()
}

const NO_CLIPBOARD_LENGTH: u32 = u32::MAX;
const READ_METADATA_SIZE: usize = 6;

/// Read response metadata. `None` means no text offer; `Some(0)` means
/// a present, empty text offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadMetadata {
    pub(crate) status: u16,
    pub(crate) length: Option<usize>,
}

impl ReadMetadata {
    pub(crate) fn encode(self) -> Result<[u8; READ_METADATA_SIZE], String> {
        let length = match (self.status, self.length) {
            (STATUS_OK, Some(length)) if length <= MAX_TRANSFER_SIZE => length as u32,
            (STATUS_OK, None) => NO_CLIPBOARD_LENGTH,
            (STATUS_OK, Some(_)) => return Err("clipboard read exceeds transfer limit".into()),
            (_, None) => 0,
            (_, Some(_)) => {
                return Err("failed clipboard read cannot include a payload length".into());
            }
        };

        let mut bytes = [0u8; READ_METADATA_SIZE];
        bytes[..2].copy_from_slice(&self.status.to_be_bytes());
        bytes[2..].copy_from_slice(&length.to_be_bytes());
        Ok(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != READ_METADATA_SIZE {
            return Err("clipboard read metadata has an invalid length".into());
        }

        let status = u16::from_be_bytes([bytes[0], bytes[1]]);
        let length = u32::from_be_bytes(bytes[2..6].try_into().unwrap());

        if status != STATUS_OK {
            if length != 0 {
                return Err("failed clipboard read metadata contains a payload length".into());
            }
            return Ok(Self {
                status,
                length: None,
            });
        }

        if length == NO_CLIPBOARD_LENGTH {
            return Ok(Self {
                status,
                length: None,
            });
        }

        let length = length as usize;
        if length > MAX_TRANSFER_SIZE {
            return Err("clipboard read metadata exceeds transfer limit".into());
        }

        Ok(Self {
            status,
            length: Some(length),
        })
    }
}

/// Produces canonical chunks without allocating a second copy of the body.
pub(crate) struct ChunkCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
    index: u32,
}

impl<'a> ChunkCursor<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Result<Self, String> {
        if bytes.len() > MAX_TRANSFER_SIZE {
            return Err("clipboard transfer exceeds maximum size".into());
        }

        Ok(Self {
            bytes,
            offset: 0,
            index: 0,
        })
    }

    pub(crate) fn next(&mut self) -> Option<(u32, &'a [u8])> {
        if self.offset == self.bytes.len() {
            return None;
        }

        let end = self
            .offset
            .saturating_add(MAX_CHUNK_SIZE)
            .min(self.bytes.len());
        let chunk = &self.bytes[self.offset..end];
        let index = self.index;
        self.offset = end;
        self.index = self.index.saturating_add(1);
        Some((index, chunk))
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.offset == self.bytes.len()
    }
}

/// Reassembles a declared transfer while enforcing canonical chunk ordering,
/// exact chunk sizes and the global 16 MiB cap.
pub(crate) struct ChunkAssembler {
    expected: usize,
    received: usize,
    next_index: u32,
    bytes: Vec<u8>,
}

impl ChunkAssembler {
    pub(crate) fn new(expected: usize) -> Result<Self, String> {
        if expected > MAX_TRANSFER_SIZE {
            return Err("clipboard transfer exceeds maximum size".into());
        }

        Ok(Self {
            expected,
            received: 0,
            next_index: 0,
            bytes: Vec::with_capacity(expected),
        })
    }

    pub(crate) fn push(&mut self, index: u32, chunk: &[u8]) -> Result<(), String> {
        if index != self.next_index {
            return Err("clipboard transfer chunk index is out of order".into());
        }
        if chunk.is_empty() || chunk.len() > MAX_CHUNK_SIZE {
            return Err("clipboard transfer chunk has an invalid size".into());
        }

        let remaining = self.expected.saturating_sub(self.received);
        let required = remaining.min(MAX_CHUNK_SIZE);
        if chunk.len() != required {
            return Err("clipboard transfer chunk does not match declared length".into());
        }

        self.bytes.extend_from_slice(chunk);
        self.received += chunk.len();
        self.next_index = self
            .next_index
            .checked_add(1)
            .ok_or_else(|| "clipboard transfer chunk index exhausted".to_string())?;
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Vec<u8>, String> {
        if self.received != self.expected {
            return Err("clipboard transfer ended before declared length".into());
        }
        Ok(self.bytes)
    }

    pub(crate) fn remaining(&self) -> usize {
        self.expected - self.received
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_intent_round_trips_through_the_wire() {
        for intent in [PublicationIntent::Automatic, PublicationIntent::Explicit] {
            assert_eq!(PublicationIntent::from_wire(intent.wire()), Some(intent));
        }
        assert_eq!(PublicationIntent::from_wire(2), None);
    }

    #[test]
    fn report_digest_normalizes_final_line_ending() {
        assert_eq!(report_digest(b"report\n"), report_digest(b"report\r\n"));
        assert_eq!(report_digest(b"report"), report_digest(b"report\n"));
        assert_ne!(report_digest(b"report\nmore"), report_digest(b"report"));
    }

    #[test]
    fn read_metadata_distinguishes_absent_empty_and_nonempty_clipboard() {
        for metadata in [
            ReadMetadata {
                status: STATUS_OK,
                length: None,
            },
            ReadMetadata {
                status: STATUS_OK,
                length: Some(0),
            },
            ReadMetadata {
                status: STATUS_OK,
                length: Some(1234),
            },
            ReadMetadata {
                status: STATUS_UNAVAILABLE,
                length: None,
            },
        ] {
            let encoded = metadata.encode().unwrap();
            assert_eq!(ReadMetadata::decode(&encoded).unwrap(), metadata);
        }
    }

    #[test]
    fn read_metadata_rejects_invalid_status_length_combinations() {
        assert!(
            ReadMetadata {
                status: STATUS_UNAVAILABLE,
                length: Some(1),
            }
            .encode()
            .is_err()
        );

        let mut invalid = [0u8; READ_METADATA_SIZE];
        invalid[..2].copy_from_slice(&STATUS_UNAVAILABLE.to_be_bytes());
        invalid[2..].copy_from_slice(&1u32.to_be_bytes());
        assert!(ReadMetadata::decode(&invalid).is_err());

        let mut oversized = [0u8; READ_METADATA_SIZE];
        oversized[..2].copy_from_slice(&STATUS_OK.to_be_bytes());
        oversized[2..].copy_from_slice(&((MAX_TRANSFER_SIZE as u32) + 1).to_be_bytes());
        assert!(ReadMetadata::decode(&oversized).is_err());
    }

    #[test]
    fn chunk_cursor_emits_ordered_bounded_borrowed_chunks() {
        let bytes = vec![0x5a; MAX_CHUNK_SIZE + 7];
        let mut cursor = ChunkCursor::new(&bytes).unwrap();

        let (first_index, first) = cursor.next().unwrap();
        let (second_index, second) = cursor.next().unwrap();

        assert_eq!(first_index, 0);
        assert_eq!(first.len(), MAX_CHUNK_SIZE);
        assert_eq!(second_index, 1);
        assert_eq!(second, &[0x5a; 7]);
        assert!(cursor.is_complete());
        assert!(cursor.next().is_none());
    }

    #[test]
    fn chunk_cursor_accepts_empty_and_exact_limit_payloads() {
        let empty = [];
        let mut cursor = ChunkCursor::new(&empty).unwrap();
        assert!(cursor.is_complete());
        assert!(cursor.next().is_none());

        let bytes = vec![0xa5; MAX_TRANSFER_SIZE];
        let mut cursor = ChunkCursor::new(&bytes).unwrap();
        let mut total = 0;
        let mut chunks = 0;
        while let Some((index, chunk)) = cursor.next() {
            assert_eq!(index as usize, chunks);
            assert_eq!(chunk.len(), MAX_CHUNK_SIZE.min(MAX_TRANSFER_SIZE - total));
            total += chunk.len();
            chunks += 1;
        }
        assert_eq!(total, MAX_TRANSFER_SIZE);
        assert!(chunks > 1);
    }

    #[test]
    fn chunk_cursor_rejects_payload_above_limit() {
        let bytes = vec![0; MAX_TRANSFER_SIZE + 1];
        assert!(ChunkCursor::new(&bytes).is_err());
    }

    #[test]
    fn assembler_reconstructs_payload_and_releases_only_after_exact_completion() {
        let bytes = vec![0x31; MAX_CHUNK_SIZE + 19];
        let mut assembler = ChunkAssembler::new(bytes.len()).unwrap();
        let mut cursor = ChunkCursor::new(&bytes).unwrap();

        while let Some((index, chunk)) = cursor.next() {
            assembler.push(index, chunk).unwrap();
        }

        assert_eq!(assembler.remaining(), 0);
        assert_eq!(assembler.finish().unwrap(), bytes);
    }

    #[test]
    fn assembler_rejects_out_of_order_duplicate_empty_and_oversized_chunks() {
        let mut assembler = ChunkAssembler::new(MAX_CHUNK_SIZE + 1).unwrap();
        assert!(assembler.push(1, &[1; MAX_CHUNK_SIZE]).is_err());

        let mut assembler = ChunkAssembler::new(MAX_CHUNK_SIZE + 1).unwrap();
        assert!(assembler.push(0, &[]).is_err());
        assert!(assembler.push(0, &[1; MAX_CHUNK_SIZE + 1]).is_err());

        let mut assembler = ChunkAssembler::new(MAX_CHUNK_SIZE + 1).unwrap();
        assembler.push(0, &[1; MAX_CHUNK_SIZE]).unwrap();
        assert!(assembler.push(0, &[2]).is_err());
        assembler.push(1, &[2]).unwrap();
        assert_eq!(assembler.finish().unwrap().len(), MAX_CHUNK_SIZE + 1);
    }

    #[test]
    fn assembler_rejects_short_chunks_and_incomplete_transfers() {
        let mut assembler = ChunkAssembler::new(MAX_CHUNK_SIZE + 1).unwrap();
        assert!(assembler.push(0, &[1; 10]).is_err());

        let mut assembler = ChunkAssembler::new(MAX_CHUNK_SIZE + 1).unwrap();
        assembler.push(0, &[1; MAX_CHUNK_SIZE]).unwrap();
        assert!(assembler.finish().is_err());
    }

    #[test]
    fn assembler_rejects_declared_size_above_limit() {
        assert!(ChunkAssembler::new(MAX_TRANSFER_SIZE + 1).is_err());
    }
}
