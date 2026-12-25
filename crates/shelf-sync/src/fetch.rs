//! Fetching a clip's large content from the device that has it: chunked, resumable, verified, and
//! with an answer that says why when it cannot be had.

use std::sync::Arc;
use std::time::Duration;

use iroh::Endpoint;
use iroh::endpoint::SendStream;
use shelf_protocol::{FetchState, ItemId};
use shelf_store::transfer::FOLDERS_UNSUPPORTED;
use shelf_store::{
    ContentPart, ContentSource, MissingPart, Partial, PartialAccess, StoreError, SyncPeerRecord,
    Unavailable,
};
use tokio::time::{Instant, timeout};

use crate::SyncError;
use crate::engine::{FetchCallback, RPC_TIMEOUT, Session, SyncContext};
use crate::wire::{
    FETCH_CHUNK_BYTES, FETCH_FRAME_MAX_BYTES, FetchAnswer, FetchRequest, SyncFrame,
    UNANNOUNCED_MAX_BYTES, read_frame, write_frame,
};

/// Progress is reported at most this often.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// How often a sender checks that the clip may still be sent.
const RECHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Slowest rate assumed for the holder re-reading what we already have before it sends more.
const REREAD_BYTES_PER_SEC: u64 = 50 * 1024 * 1024;
/// Reconnects within one fetch, as long as each gained bytes.
const MAX_ATTEMPTS: u32 = 5;

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SyncError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| SyncError::Wire(format!("blocking task failed: {err}")))
}

// ---- Holder ----

/// Answers one [`FetchRequest`], streaming the content if this device has it and may send it.
pub(crate) async fn serve_fetch(
    remote_id: &str,
    send: &mut SendStream,
    ctx: &SyncContext,
    request: &FetchRequest,
) -> Result<(), SyncError> {
    match stream_content(remote_id, send, ctx, request).await? {
        Ok(()) => Ok(()),
        Err(reason) => {
            let answer = SyncFrame::FetchAnswer(FetchAnswer::No(reason));
            write_in_time(write_frame(send, &answer)).await
        }
    }
}

/// The outer error is a broken connection. The inner one is an answer the peer still has to hear.
async fn stream_content(
    remote_id: &str,
    send: &mut SendStream,
    ctx: &SyncContext,
    request: &FetchRequest,
) -> Result<Result<(), Unavailable>, SyncError> {
    let (id, part) = (request.item_id, request.part);
    let grant = match ctx.with_store(move |s| Ok(s.grant(id, part)?)).await? {
        Ok(grant) => grant,
        Err(reason) => return Ok(Err(reason)),
    };
    let mut source = match blocking(move || grant.open()).await? {
        Ok(source) => source,
        Err(reason) => return Ok(Err(reason)),
    };
    let byte_size = source.byte_size();
    // More than we have means those bytes belong to something else, so start from nothing.
    let offset = if request.offset <= byte_size {
        request.offset
    } else {
        0
    };
    let have = SyncFrame::FetchAnswer(FetchAnswer::Have { byte_size, offset });
    write_in_time(write_frame(send, &have)).await?;

    let mut position = 0;
    let mut checked = Instant::now();
    loop {
        // Bytes the peer already holds are read again, not sent, so that the final hash covers them.
        let skipping = position < offset;
        let want = if skipping {
            usize::try_from(offset - position)
                .unwrap_or(usize::MAX)
                .min(FETCH_CHUNK_BYTES)
        } else {
            FETCH_CHUNK_BYTES
        };
        let (returned, chunk) = blocking(move || {
            let chunk = source.read_chunk(want);
            (source, chunk)
        })
        .await?;
        source = returned;
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(reason) => return Ok(Err(reason)),
        };

        let finished = chunk.is_empty();
        if finished || checked.elapsed() >= RECHECK_INTERVAL {
            let (returned, verdict) = still_allowed(ctx, remote_id, request, source).await?;
            source = returned;
            if let Err(reason) = verdict {
                return Ok(Err(reason));
            }
            checked = Instant::now();
        }
        if finished {
            let end = SyncFrame::End {
                hash: source.hash(),
            };
            write_in_time(write_frame(send, &end)).await?;
            return Ok(Ok(()));
        }
        position += chunk.len() as u64;
        if !skipping {
            write_in_time(async {
                let len = u32::try_from(chunk.len())
                    .map_err(|_| SyncError::Wire("chunk length overflow".into()))?;
                write_frame(send, &SyncFrame::Chunk { len }).await?;
                send.write_all(&chunk)
                    .await
                    .map_err(|err| SyncError::Wire(format!("write content failed: {err}")))
            })
            .await?;
        }
    }
}

/// Stops a transfer whose clip was deleted, whose file was edited, or whose peer was revoked.
async fn still_allowed(
    ctx: &SyncContext,
    remote_id: &str,
    request: &FetchRequest,
    source: ContentSource,
) -> Result<(ContentSource, Result<(), Unavailable>), SyncError> {
    let peer_id = remote_id.to_owned();
    let (id, part) = (request.item_id, request.part);
    ctx.with_store(move |store| {
        if !store
            .get_sync_peer(&peer_id)?
            .is_some_and(|p| p.is_active())
        {
            return Err(SyncError::UnauthorizedPeer { peer_id });
        }
        let verdict = store
            .grant(id, part)?
            .and_then(|_| source.check_unchanged());
        Ok((source, verdict))
    })
    .await
}

/// A peer that stops reading without hanging up must not pin a file and a connection slot.
async fn write_in_time(
    write: impl Future<Output = Result<(), SyncError>>,
) -> Result<(), SyncError> {
    timeout(RPC_TIMEOUT, write)
        .await
        .map_err(|_| SyncError::Wire("peer stopped reading".into()))?
}

// ---- Asker ----

/// How the transfer of one piece ended.
#[derive(Debug)]
pub(crate) enum PartEnd {
    /// Verified and visible.
    Stored,
    /// The clip was deleted on this device while its content was arriving.
    DeletedHere,
    /// The peer answered that it will not come.
    No(Unavailable),
    /// Another transfer of the same piece is running.
    Busy,
    /// The connection broke. Bytes received so far are kept.
    Lost(SyncError),
    /// This device could not store it. Worth trying again once that is put right.
    NotSaved(StoreError),
    /// The peer broke the rules. Fit to show a person.
    Failed(String),
}

/// Asks `session`'s peer for one piece and stores it. `progress` receives the bytes held so far and
/// the total, for every chunk.
pub(crate) async fn receive_part(
    ctx: &SyncContext,
    session: &mut Session,
    id: ItemId,
    missing: &MissingPart,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> PartEnd {
    receive_part_inner(ctx, session, id, missing, progress)
        .await
        .unwrap_or_else(|err| match err {
            SyncError::Io(err) => PartEnd::NotSaved(err.into()),
            SyncError::Store(err) => PartEnd::NotSaved(err),
            other => PartEnd::Lost(session.explain(other)),
        })
}

fn storage_message(err: &StoreError) -> String {
    match err {
        StoreError::DiskFull => "There is not enough free space on this machine".to_owned(),
        _ => format!("Could not save it on this machine: {err}"),
    }
}

async fn receive_part_inner(
    ctx: &SyncContext,
    session: &mut Session,
    id: ItemId,
    missing: &MissingPart,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<PartEnd, SyncError> {
    let part = missing.part;
    let mut partial = match open_partial(ctx, id, part).await? {
        PartialAccess::Open(unread) => blocking(move || unread.read()).await??,
        PartialAccess::Busy => return Ok(PartEnd::Busy),
        PartialAccess::Gone => return Ok(PartEnd::DeletedHere),
    };
    let broke_rules = |partial: Partial| async move {
        blocking(move || partial.discard()).await??;
        Ok(PartEnd::Failed(
            "The other machine sent something that is not this clip".to_owned(),
        ))
    };

    // A second round happens only when resumed bytes turn out not to belong to this version.
    loop {
        if missing.byte_size.is_some_and(|size| partial.len() > size) {
            partial.restart()?;
        }
        let resumed_from = partial.len();
        let request = FetchRequest {
            item_id: id,
            part,
            offset: resumed_from,
        };
        write_in_time(write_frame(&mut session.send, &SyncFrame::Fetch(request))).await?;
        let total = match next_frame(session, RPC_TIMEOUT).await? {
            SyncFrame::FetchAnswer(FetchAnswer::Have { byte_size, .. })
                if missing.byte_size.is_none() && byte_size > UNANNOUNCED_MAX_BYTES =>
            {
                return Ok(PartEnd::Failed(format!(
                    "The file is larger than the {} GiB Shelf fetches when its size was not known",
                    UNANNOUNCED_MAX_BYTES / (1024 * 1024 * 1024)
                )));
            }
            SyncFrame::FetchAnswer(FetchAnswer::Have { byte_size, offset })
                if missing.byte_size.is_none_or(|size| size == byte_size)
                    && offset <= byte_size
                    && (offset == resumed_from || offset == 0) =>
            {
                if offset != resumed_from {
                    partial.restart()?;
                }
                byte_size
            }
            SyncFrame::FetchAnswer(FetchAnswer::No(reason)) => {
                return refused(partial, reason).await;
            }
            _ => return broke_rules(partial).await,
        };
        progress(partial.len(), total);

        let mut patience = RPC_TIMEOUT + Duration::from_secs(partial.len() / REREAD_BYTES_PER_SEC);
        let hash = loop {
            match next_frame(session, patience).await? {
                SyncFrame::Chunk { len }
                    if len > 0
                        && len as usize <= FETCH_CHUNK_BYTES
                        && u64::from(len) <= total - partial.len() =>
                {
                    let mut chunk = vec![0; len as usize];
                    timeout(RPC_TIMEOUT, session.recv.read_exact(&mut chunk))
                        .await
                        .map_err(|_| SyncError::Wire("timed out waiting for content".into()))?
                        .map_err(|err| SyncError::Wire(format!("read content failed: {err}")))?;
                    partial = blocking(move || partial.append(&chunk).map(|()| partial)).await??;
                    progress(partial.len(), total);
                }
                SyncFrame::End { hash } if partial.len() == total => break hash,
                SyncFrame::FetchAnswer(FetchAnswer::No(reason)) => {
                    return refused(partial, reason).await;
                }
                _ => return broke_rules(partial).await,
            }
            patience = RPC_TIMEOUT;
        };

        let expected = match part {
            ContentPart::Blob(wanted) => wanted,
            ContentPart::File(_) => hash,
        };
        if partial.hash() == expected {
            let received = blocking(move || partial.finish()).await??;
            let stored = ctx
                .with_store(move |store| Ok(store.publish(id, &received)?))
                .await?;
            return Ok(if stored {
                PartEnd::Stored
            } else {
                PartEnd::DeletedHere
            });
        }
        if resumed_from == 0 {
            return broke_rules(partial).await;
        }
        partial.restart()?;
    }
}

async fn next_frame(session: &mut Session, patience: Duration) -> Result<SyncFrame, SyncError> {
    timeout(
        patience,
        read_frame(&mut session.recv, FETCH_FRAME_MAX_BYTES),
    )
    .await
    .map_err(|_| SyncError::Wire("timed out waiting for content".into()))??
    .ok_or_else(|| SyncError::Wire("peer closed the stream mid-fetch".into()))
}

/// Bytes of something that is gone or changed can never be completed. Otherwise they are kept.
async fn refused(partial: Partial, reason: Unavailable) -> Result<PartEnd, SyncError> {
    if partial.len() == 0 || matches!(reason, Unavailable::Gone | Unavailable::Changed) {
        blocking(move || partial.discard()).await??;
    }
    Ok(PartEnd::No(reason))
}

/// Opens the partial, waiting briefly for a cancelled transfer to let go of it.
async fn open_partial(
    ctx: &SyncContext,
    id: ItemId,
    part: ContentPart,
) -> Result<PartialAccess, SyncError> {
    for _ in 0..20 {
        let access = ctx
            .with_store(move |store| Ok(store.open_partial(id, part)?))
            .await?;
        if !matches!(access, PartialAccess::Busy) {
            return Ok(access);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(PartialAccess::Busy)
}

/// Reports a fetch's overall progress at a rate a person can follow.
struct Progress {
    id: ItemId,
    on_update: FetchCallback,
    /// Bytes of pieces that are complete.
    done: u64,
    /// Sum of known sizes. Grows when a piece of unknown size announces itself.
    total: u64,
    reported: Option<Instant>,
    /// Some bytes have been reported.
    moving: bool,
}

impl Progress {
    fn report(&mut self, received: u64, piece_total: u64, announced: Option<u64>) {
        // The first bytes say it is working, so they never wait their turn.
        let first_bytes = !self.moving && self.done.saturating_add(received) > 0;
        self.moving |= first_bytes;
        if !first_bytes
            && self
                .reported
                .is_some_and(|at| at.elapsed() < PROGRESS_INTERVAL)
        {
            return;
        }
        self.reported = Some(Instant::now());
        let unannounced = piece_total.saturating_sub(announced.unwrap_or(0));
        (self.on_update)(
            self.id,
            FetchState::Fetching {
                received_bytes: self.done.saturating_add(received),
                total_bytes: self.total.saturating_add(unannounced),
            },
        );
    }
}

/// Fetches everything `id` is missing from whichever paired device has it.
pub(crate) async fn fetch_item(
    endpoint: &Endpoint,
    ctx: &SyncContext,
    id: ItemId,
    on_update: &FetchCallback,
) -> FetchState {
    let wanted = ctx
        .with_store(move |store| {
            let Some(item) = store.get_item(id)? else {
                return Ok(None);
            };
            let missing = store.missing_parts(&item);
            let is_ours = store.was_copied_here(&item);
            Ok(Some((
                item,
                is_ours,
                missing,
                store.list_sync_peers(false)?,
            )))
        })
        .await;
    let (item, is_ours, missing, mut peers) = match wanted {
        Ok(Some(found)) => found,
        Ok(None) => return FetchState::Gone,
        Err(err) => return failed(&err),
    };
    if item.deleted_at_ms.is_some() {
        return FetchState::Cancelled;
    }
    if missing.is_empty() {
        return FetchState::Done;
    }
    if let shelf_protocol::ItemDetails::File(meta) = &item.details
        && (0u32..).zip(&meta.entries).any(|(index, entry)| {
            entry.is_dir && missing.iter().any(|m| m.part == ContentPart::File(index))
        })
    {
        return FetchState::Failed {
            message: FOLDERS_UNSUPPORTED.to_owned(),
        };
    }
    on_update(
        id,
        FetchState::Fetching {
            received_bytes: 0,
            total_bytes: 0,
        },
    );
    // Device IDs end in the start of the endpoint key, so the origin can be asked first.
    peers.sort_by_key(|peer| {
        let is_origin = item
            .origin_device
            .as_str()
            .split_once(':')
            .is_some_and(|(_, key)| key.len() >= 16 && peer.endpoint_id.starts_with(key));
        (!is_origin, std::cmp::Reverse(peer.last_seen_ms))
    });

    let mut progress = Progress {
        id,
        on_update: Arc::clone(on_update),
        done: 0,
        total: missing
            .iter()
            .fold(0, |sum, m| sum.saturating_add(m.byte_size.unwrap_or(0))),
        reported: None,
        moving: false,
    };
    let mut lines: Vec<Line> = peers.into_iter().map(Line::new).collect();
    for part in &missing {
        let mut last = (0, 0);
        // This device was the last that could have content it captured itself.
        let mut tally = Tally {
            gone: is_ours,
            ..Tally::default()
        };
        for line in &mut lines {
            let end = line
                .fetch(endpoint, ctx, id, part, &mut |received, total| {
                    last = (received, total);
                    progress.report(received, total, part.byte_size);
                })
                .await;
            let from_origin = line
                .session
                .as_ref()
                .is_some_and(|session| session.device_id == item.origin_device);
            if let Some(settled) = tally.add(end, from_origin, part.part) {
                if settled != FetchState::Done {
                    return settled;
                }
                break;
            }
        }
        if !tally.stored {
            return tally.verdict();
        }
        progress.done = progress.done.saturating_add(last.1);
        progress.total = progress
            .total
            .saturating_add(last.1.saturating_sub(part.byte_size.unwrap_or(0)));
    }
    FetchState::Done
}

fn failed(err: &SyncError) -> FetchState {
    FetchState::Failed {
        message: err.to_string(),
    }
}

/// What the paired devices said about one piece, until one of them settles it.
#[derive(Default)]
struct Tally {
    stored: bool,
    offline: bool,
    gone: bool,
    failure: Option<String>,
}

impl Tally {
    /// Returns the outcome when no other device could change it.
    fn add(&mut self, end: PartEnd, from_origin: bool, part: ContentPart) -> Option<FetchState> {
        match end {
            PartEnd::Stored => {
                self.stored = true;
                return Some(FetchState::Done);
            }
            PartEnd::DeletedHere => return Some(FetchState::Cancelled),
            PartEnd::Busy => {
                return Some(FetchState::Failed {
                    message: "It is already being fetched".to_owned(),
                });
            }
            // Only the device a file was copied on can ever have it.
            PartEnd::No(Unavailable::Gone | Unavailable::Elsewhere)
                if from_origin && matches!(part, ContentPart::File(_)) =>
            {
                return Some(FetchState::Gone);
            }
            PartEnd::No(Unavailable::Changed) => return Some(FetchState::Changed),
            PartEnd::No(Unavailable::Gone) => self.gone = true,
            PartEnd::No(Unavailable::Elsewhere) => self.gone |= from_origin,
            PartEnd::No(Unavailable::Refused(message)) | PartEnd::Failed(message) => {
                self.failure.get_or_insert(message);
            }
            PartEnd::NotSaved(err) => {
                return Some(FetchState::Failed {
                    message: storage_message(&err),
                });
            }
            PartEnd::Lost(
                err @ (SyncError::VersionMismatch { .. } | SyncError::NotApproved { .. }),
            ) => {
                self.failure.get_or_insert_with(|| err.to_string());
            }
            PartEnd::Lost(_) => self.offline = true,
        }
        None
    }

    /// "Gone" needs every device to have answered: one that is away may still have it.
    fn verdict(self) -> FetchState {
        match self.failure {
            _ if self.offline => FetchState::Offline,
            Some(message) => FetchState::Failed { message },
            None if self.gone => FetchState::Gone,
            None => FetchState::Offline,
        }
    }
}

/// One peer during a fetch: its open session, kept from piece to piece.
struct Line {
    peer: SyncPeerRecord,
    session: Option<Session>,
    unreachable: bool,
}

impl Line {
    const fn new(peer: SyncPeerRecord) -> Self {
        Self {
            peer,
            session: None,
            unreachable: false,
        }
    }

    async fn fetch(
        &mut self,
        endpoint: &Endpoint,
        ctx: &SyncContext,
        id: ItemId,
        part: &MissingPart,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> PartEnd {
        let mut lost = SyncError::Connection(format!("{} is not reachable", self.peer.name));
        if self.unreachable {
            return PartEnd::Lost(lost);
        }
        let mut held = 0;
        for attempt in 0..MAX_ATTEMPTS {
            let session = match &mut self.session {
                Some(open) => open,
                none => match Session::open(endpoint, &self.peer, &ctx.device_id).await {
                    Ok(opened) => none.insert(opened),
                    Err(err) => {
                        lost = err;
                        break;
                    }
                },
            };
            let before = held;
            let end = receive_part(ctx, session, id, part, &mut |received, total| {
                held = received;
                progress(received, total);
            })
            .await;
            let PartEnd::Lost(err) = end else {
                return end;
            };
            // A session kept from an earlier piece may simply have gone stale, so try once more.
            self.session = None;
            lost = err;
            if attempt > 0 && held <= before {
                break;
            }
        }
        self.unreachable = true;
        PartEnd::Lost(lost)
    }
}
