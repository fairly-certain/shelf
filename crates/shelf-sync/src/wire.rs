//! Bounded length-prefixed `postcard` wire framing for Shelf P2P sync.
//!
//! The ALPN names the protocol family and stays the same across versions. `Hello` and `Error` keep
//! their position and shape too, so a peer on another version is told so instead of hanging.

use iroh::endpoint::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use shelf_protocol::{ContentHash, DeviceId, ItemId};
use shelf_store::{ContentPart, Unavailable};

use crate::SyncError;
use crate::inbox_rpc::{InboxRpcRequest, InboxRpcResponse};

/// Sync wire protocol version.
pub const WIRE_PROTOCOL_VERSION: u16 = 3;
/// Hard ceiling on a single postcard frame (16 MiB) checked before allocation.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Content up to this size (1 MiB) crosses by itself. Larger content is announced as metadata and a
/// thumbnail, and fetched when someone wants it. Text crosses by itself at any size.
pub const EAGER_MAX_BYTES: u64 = 1024 * 1024;
/// Largest text pulled without being asked for: the most a capture can hold.
pub const EAGER_TEXT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Largest file fetched when its size was not known at the time of copying. Otherwise the size shown
/// with the clip is the only one accepted.
pub const UNANNOUNCED_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Outbound batch budget (4 MiB), so a burst never nears [`MAX_FRAME_BYTES`]. Content that does not
/// fit is left for the receiver to fetch in chunks.
pub const MAX_BATCH_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Most content bytes sent between two frame headers of a fetch.
pub const FETCH_CHUNK_BYTES: usize = 256 * 1024;
/// Ceiling for every frame of a fetch. The content itself travels outside the frames.
pub const FETCH_FRAME_MAX_BYTES: usize = 4 * 1024;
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

/// Asks for the rest of one piece of a clip. By clip and position, never by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest {
    pub item_id: ItemId,
    pub part: ContentPart,
    /// Bytes the asker already holds.
    pub offset: u64,
}

/// The holder's answer to a [`FetchRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchAnswer {
    /// It is here. `Chunk` frames follow, starting at `offset`, then `End`.
    Have { byte_size: u64, offset: u64 },
    /// It is not coming. Also sent in place of a chunk when that becomes true part-way.
    No(Unavailable),
}

/// Wire messages exchanged over authenticated QUIC bidirectional streams. New variants go at the
/// end: `postcard` identifies them by position.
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
        /// Every operation up to here has been considered, including ones that were withheld.
        next_seq: i64,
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
    Fetch(FetchRequest),
    FetchAnswer(FetchAnswer),
    Error {
        message: String,
    },
    /// `len` raw content bytes follow this frame on the stream.
    Chunk {
        len: u32,
    },
    /// All content was sent. `hash` covers the whole piece, including bytes before `offset`.
    End {
        hash: ContentHash,
    },
    /// Authenticated peer request querying or managing the host's `shelf inbox` tokens.
    InboxRequest(InboxRpcRequest),
    /// Host reply to [`SyncFrame::InboxRequest`].
    InboxResponse(InboxRpcResponse),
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

/// Reads a single length-prefixed `postcard` frame of at most `max_bytes` from `recv`. Returns
/// `Ok(None)` on clean EOF.
pub async fn read_frame(
    recv: &mut RecvStream,
    max_bytes: usize,
) -> Result<Option<SyncFrame>, SyncError> {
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
    if len == 0 || len > max_bytes {
        return Err(SyncError::Wire(format!(
            "invalid incoming frame size {len} (limit {max_bytes})"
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
    fn an_older_peer_can_still_read_hello_and_error() {
        // Version 1 encodings, written out by hand: variant index, then fields.
        let hello = SyncFrame::Hello {
            protocol_version: 1,
            device_id: DeviceId::new("a"),
        };
        assert_eq!(postcard::to_allocvec(&hello).unwrap(), [0, 1, 1, b'a']);
        let error = SyncFrame::Error {
            message: "no".into(),
        };
        assert_eq!(postcard::to_allocvec(&error).unwrap(), [8, 2, b'n', b'o']);
    }
}
