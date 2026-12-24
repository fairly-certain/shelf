//! Bounded length-prefixed `postcard` wire framing for Shelf P2P sync (`shelf-sync/1`).

use iroh::endpoint::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use shelf_protocol::{BlobRequest, ContentHash, DeviceId};

use crate::SyncError;

/// Sync wire protocol version.
pub const WIRE_PROTOCOL_VERSION: u16 = 1;
/// Hard ceiling on a single postcard frame (16 MiB) checked before allocation.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum uncompressed blob size inlined eagerly in `OpsBatch` / `PushOps` (64 KiB).
/// Larger payloads (e.g. high-res screenshots) are announced via metadata + WebP thumbnail and
/// fetched lazily on demand via [`SyncFrame::FetchBlob`].
pub const INLINE_BLOB_MAX_BYTES: u64 = 64 * 1024;
/// Maximum thumbnail / app-icon WebP size inlined eagerly in `OpsBatch` / `PushOps` (128 KiB).
pub const INLINE_THUMB_MAX_BYTES: u64 = 128 * 1024;
/// Soft outbound batch payload budget (4 MiB) so `OpsBatch`/`PushOps` never hit `MAX_FRAME_BYTES`.
pub const MAX_BATCH_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Maximum payload size accepted in a single lazy `FetchBlob` transfer (12 MiB).
pub const MAX_FETCH_BLOB_BYTES: u64 = 12 * 1024 * 1024;
/// Maximum operations returned per `PullOps` / `PushOps` batch.
pub const MAX_OPS_PER_BATCH: u32 = 64;
/// Incremental chunk size used by `read_frame` so untrusted length headers never pre-allocate 16 MiB.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Content-addressed payload bundled alongside a batch of sync ops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineBlob {
    pub hash: ContentHash,
    pub bytes: Vec<u8>,
}

/// Wire messages exchanged over authenticated `shelf-sync/1` QUIC bidirectional streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncFrame {
    Hello {
        protocol_version: u16,
        device_id: DeviceId,
    },
    HelloAck {
        protocol_version: u16,
        device_id: DeviceId,
        latest_seq: i64,
    },
    PullOps {
        after_seq: i64,
        max_ops: u32,
        exclude_device: Option<DeviceId>,
    },
    OpsBatch {
        /// `(seq, json_encoded_sync_op)` pairs (`SyncOp` uses internally tagged JSON enums).
        ops_json: Vec<(i64, Vec<u8>)>,
        inline_blobs: Vec<InlineBlob>,
        inline_thumbs: Vec<InlineBlob>,
        has_more: bool,
    },
    PushOps {
        /// `(seq, json_encoded_sync_op)` pairs.
        ops_json: Vec<(i64, Vec<u8>)>,
        inline_blobs: Vec<InlineBlob>,
        inline_thumbs: Vec<InlineBlob>,
    },
    PushAck {
        applied: u32,
        ignored: u32,
        max_seq: i64,
    },
    FetchBlob(BlobRequest),
    BlobData {
        hash: ContentHash,
        bytes: Option<Vec<u8>>,
    },
    Error {
        message: String,
    },
}

/// Serialises and writes a single length-prefixed `postcard` frame onto `send`.
pub async fn write_frame(send: &mut SendStream, frame: &SyncFrame) -> Result<(), SyncError> {
    let payload =
        postcard::to_allocvec(frame).map_err(|e| SyncError::Wire(format!("encode failed: {e}")))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(SyncError::Wire(format!(
            "outbound frame size {} exceeds {MAX_FRAME_BYTES} byte cap",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| SyncError::Wire("frame length overflow".into()))?;
    send.write_all(&len_u32.to_be_bytes())
        .await
        .map_err(|e| SyncError::Wire(format!("write length failed: {e}")))?;
    send.write_all(&payload)
        .await
        .map_err(|e| SyncError::Wire(format!("write payload failed: {e}")))?;
    Ok(())
}

/// Reads a single length-prefixed `postcard` frame from `recv`. Returns `Ok(None)` on clean EOF.
pub async fn read_frame(recv: &mut RecvStream) -> Result<Option<SyncFrame>, SyncError> {
    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        match recv
            .read(&mut len_buf[read_so_far..])
            .await
            .map_err(|e| SyncError::Wire(format!("read length failed: {e}")))?
        {
            Some(0) | None if read_so_far == 0 => return Ok(None),
            Some(0) | None => {
                return Err(SyncError::Wire(
                    "unexpected EOF in frame length header".into(),
                ));
            }
            Some(n) => read_so_far += n,
        }
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(SyncError::Wire(format!(
            "invalid incoming frame size {len} (limit {MAX_FRAME_BYTES})"
        )));
    }

    let mut buf = Vec::with_capacity(len.min(READ_CHUNK_BYTES));
    let mut chunk = [0u8; 16 * 1024];
    while buf.len() < len {
        let remaining = len - buf.len();
        let want = remaining.min(chunk.len());
        match recv
            .read(&mut chunk[..want])
            .await
            .map_err(|e| SyncError::Wire(format!("read payload failed: {e}")))?
        {
            Some(0) | None => {
                return Err(SyncError::Wire(
                    "unexpected EOF while reading frame payload".into(),
                ));
            }
            Some(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let frame: SyncFrame =
        postcard::from_bytes(&buf).map_err(|e| SyncError::Wire(format!("decode failed: {e}")))?;
    Ok(Some(frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postcard_round_trips_hello_and_blob_request() {
        let f = SyncFrame::FetchBlob(BlobRequest {
            blob_hash: ContentHash([0xab; 32]),
            max_bytes: 1_048_576,
        });
        let encoded = postcard::to_allocvec(&f).unwrap();
        let decoded: SyncFrame = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, f);
    }
}
