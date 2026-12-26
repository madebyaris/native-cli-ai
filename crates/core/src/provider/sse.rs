//! Shared plumbing for streamed provider responses: line splitting and delta batching.

use futures_util::{Stream, StreamExt as _};
use tokio::sync::mpsc::Sender;

use super::StreamChunk;

/// How long to wait for the end of a response after its last event.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Cadence of one provider read per screen update (P1.1). The ACP event pump
/// already flushes text to the editor at most once per 16 ms, so reading the
/// socket more often than that only buys wake-ups: each paced chunk re-polls
/// the agent loop and the connection for a few bytes.
pub(super) const READ_PACE: std::time::Duration = std::time::Duration::from_millis(16);

/// A socket read at least this large means the peer is blasting bulk that
/// is already in flight, not dripping: pacing the next reads would stretch
/// a burst reply by one pace step per read. Pacing resumes after the first
/// small read, which is where trickle coalescing matters.
pub(super) const FULL_READ: usize = 4096;

/// One paced read from a provider byte stream.
pub(super) enum PacedRead<I> {
    /// A chunk and how long the read waited for it. A wait under
    /// [`READ_PACE`] is a quick arrival (the caller paces the next read);
    /// a longer wait means the model is slower than the cadence and the
    /// chunk was already flushed without extra delay.
    Item(I, std::time::Duration),
    /// The stream ended.
    End,
    /// The downstream receiver is gone (cancelled).
    Closed,
}

/// Paces reads from a provider stream to one per [`READ_PACE`] after quick
/// arrivals, letting the socket buffer coalesce a burst of small chunks into
/// fewer, larger reads.
///
/// The pacing wait ends at once on downstream close, end of stream, or a
/// stream error. A data chunk that arrives early inside the window is held
/// only until the window ends, so no trailing chunk is lost; any further
/// bytes stay in the socket buffer until the next read.
///
/// Two exceptions mark a burst already in flight, where holding reads
/// would stretch the reply by a pace step per socket read: a full socket
/// buffer (see [`FULL_READ`]), and a second chunk already buffered behind
/// the one that arrived inside the window (that chunk is stashed and
/// returned next, unpaced). A lone buffered chunk — the drip case pacing
/// exists for — is still held to the end of its window, so drips keep
/// coalescing; the first small, solitary read re-arms pacing.
pub(super) struct ReadPacer<S, T, E> {
    stream: S,
    pace_until: Option<tokio::time::Instant>,
    stashed: Option<Result<T, E>>,
    ended: bool,
}

impl<S, T, E> ReadPacer<S, T, E>
where
    S: Stream<Item = Result<T, E>> + Unpin,
{
    pub(super) fn new(stream: S) -> Self {
        Self {
            stream,
            pace_until: None,
            stashed: None,
            ended: false,
        }
    }

    /// Hold the next read until one pace window after the last flush, when
    /// the previous chunk arrived quickly and was small. Slow arrivals and
    /// full-buffer (burst) reads pace nothing: the next read simply waits
    /// for the model.
    pub(super) fn pace_if_quick(&mut self, waited: std::time::Duration, chunk_len: usize) {
        if waited < READ_PACE && chunk_len < FULL_READ {
            self.pace_until = Some(tokio::time::Instant::now() + READ_PACE);
        }
    }

    pub(super) async fn next_paced(&mut self, tx: &ChunkSender) -> PacedRead<Result<T, E>> {
        // A chunk stashed by the bulk probe below is returned at once and
        // reported as a full pace step waited, so bulk keeps draining
        // without re-pacing each read.
        if let Some(item) = self.stashed.take() {
            return PacedRead::Item(item, READ_PACE);
        }
        if self.ended {
            return PacedRead::End;
        }
        match self.pace_until.take() {
            None => self.read_now(tx).await,
            Some(until) => {
                tokio::select! {
                    _ = tokio::time::sleep_until(until) => self.read_now(tx).await,
                    item = self.stream.next() => match item {
                        None => PacedRead::End,
                        Some(Err(error)) => PacedRead::Item(Err(error), std::time::Duration::ZERO),
                        Some(Ok(chunk)) => {
                            // Arrived inside the window. If another chunk is
                            // already buffered behind it, this is a burst in
                            // flight: release both at once (the second is
                            // stashed for the next call). A lone chunk is a
                            // drip: hold it to the window end so the socket
                            // keeps coalescing. The yields give the
                            // connection driver a runtime slice to refill
                            // the body buffer — without them the probe
                            // races it and always sees an empty buffer.
                            let mut probed = std::task::Poll::Pending;
                            for _ in 0..8 {
                                probed = self.poll_stream_now();
                                if probed.is_ready() {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                            match probed {
                                std::task::Poll::Ready(Some(next)) => {
                                    self.stashed = Some(next);
                                    PacedRead::Item(Ok(chunk), READ_PACE)
                                }
                                std::task::Poll::Ready(None) => {
                                    self.ended = true;
                                    PacedRead::Item(Ok(chunk), READ_PACE)
                                }
                                std::task::Poll::Pending => tokio::select! {
                                    _ = tokio::time::sleep_until(until) => {
                                        PacedRead::Item(Ok(chunk), std::time::Duration::ZERO)
                                    }
                                    () = tx.closed() => PacedRead::Closed,
                                },
                            }
                        }
                    },
                    () = tx.closed() => PacedRead::Closed,
                }
            }
        }
    }

    /// Poll the stream once without waiting. `Ready(None)` is end of stream;
    /// `Pending` means nothing more is buffered (any waker registered here
    /// is a no-op and is replaced by the real poll that follows).
    fn poll_stream_now(&mut self) -> std::task::Poll<Option<Result<T, E>>> {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        std::pin::Pin::new(&mut self.stream).poll_next(&mut cx)
    }

    async fn read_now(&mut self, tx: &ChunkSender) -> PacedRead<Result<T, E>> {
        let started = tokio::time::Instant::now();
        tokio::select! {
            item = self.stream.next() => match item {
                None => PacedRead::End,
                Some(item) => PacedRead::Item(item, started.elapsed()),
            },
            () = tx.closed() => PacedRead::Closed,
        }
    }

    /// Read a finished stream to its end; see [`drain`].
    pub(super) async fn finish(self) {
        drain(self.stream).await;
    }
}

/// Read a finished response to its end, so its connection can serve the next request. A response
/// dropped earlier closes the connection, and the next request pays for a new TLS handshake.
pub(super) async fn drain(mut body: impl Stream + Unpin) {
    let rest = async { while body.next().await.is_some() {} };
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, rest).await;
}

/// Splits a byte stream into lines.
///
/// Lines split on the newline byte before decoding, so a multi-byte character that straddles two
/// network reads is decoded whole.
#[derive(Default)]
pub(super) struct LineBuffer {
    bytes: Vec<u8>,
    start: usize,
}

impl LineBuffer {
    /// Add the bytes of one network read.
    pub(super) fn push(&mut self, chunk: &[u8]) {
        if self.start > 0 {
            self.bytes.drain(..self.start);
            self.start = 0;
        }
        self.bytes.extend_from_slice(chunk);
    }

    /// Take the next complete line, trimmed. `None` until more bytes arrive.
    pub(super) fn next_line(&mut self) -> Option<std::borrow::Cow<'_, str>> {
        let rest = self.bytes.get(self.start..)?;
        let end = rest.iter().position(|&byte| byte == b'\n')?;
        let line = rest.get(..end)?.trim_ascii();
        self.start += end + 1;
        Some(String::from_utf8_lossy(line))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DeltaKind {
    Text,
    Reasoning,
}

/// Sends chunks to the agent, joining text that arrived in the same network read.
///
/// One provider token per channel message wakes the agent, the event pump, and the client for a
/// few bytes. Call [`ChunkSender::flush`] after each read so text is never held back.
pub(super) struct ChunkSender {
    tx: Sender<StreamChunk>,
    kind: DeltaKind,
    pending: String,
}

impl ChunkSender {
    pub(super) fn new(tx: Sender<StreamChunk>) -> Self {
        Self {
            tx,
            kind: DeltaKind::Text,
            pending: String::new(),
        }
    }

    pub(super) async fn text(&mut self, delta: &str) {
        self.append(DeltaKind::Text, delta).await;
    }

    pub(super) async fn reasoning(&mut self, delta: &str) {
        self.append(DeltaKind::Reasoning, delta).await;
    }

    async fn append(&mut self, kind: DeltaKind, delta: &str) {
        if kind != self.kind {
            self.flush().await;
            self.kind = kind;
        }
        self.pending.push_str(delta);
    }

    /// Send the text collected so far.
    pub(super) async fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let delta = std::mem::take(&mut self.pending);
        let chunk = match self.kind {
            DeltaKind::Text => StreamChunk::TextDelta(delta),
            DeltaKind::Reasoning => StreamChunk::ReasoningDelta(delta),
        };
        let _ = self.tx.send(chunk).await;
    }

    /// Send any other chunk, after the text that came before it.
    pub(super) async fn send(&mut self, chunk: StreamChunk) {
        self.flush().await;
        let _ = self.tx.send(chunk).await;
    }

    /// Resolves when the agent stops listening, as after a cancel. Dropping the response then
    /// closes the connection, so the provider can stop generating.
    pub(super) async fn closed(&self) {
        self.tx.closed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn line_buffer_joins_lines_and_characters_split_across_reads() {
        let mut lines = LineBuffer::default();
        let bytes = "data: h\u{e9}llo\r\n\ndata: next".as_bytes();
        let mut seen = Vec::new();
        for byte in bytes {
            lines.push(&[*byte]);
            while let Some(line) = lines.next_line() {
                seen.push(line.into_owned());
            }
        }
        assert_eq!(seen, ["data: h\u{e9}llo", ""]);
        lines.push(b"\n");
        assert_eq!(lines.next_line().as_deref(), Some("data: next"));
        assert_eq!(lines.next_line(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_reads_to_the_end_but_does_not_wait_for_a_stalled_body() {
        let mut body = futures_util::stream::iter([1, 2, 3]);
        drain(&mut body).await;
        assert_eq!(body.next().await, None);
        drain(futures_util::stream::pending::<u8>()).await;
    }

    #[tokio::test]
    async fn chunk_sender_joins_deltas_and_keeps_their_order() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut sender = ChunkSender::new(tx);
        sender.reasoning("think ").await;
        sender.reasoning("hard").await;
        sender.text("a").await;
        sender.text("b").await;
        sender
            .send(StreamChunk::Finish {
                reason: "stop".into(),
            })
            .await;
        sender.text("tail").await;
        sender.flush().await;
        drop(sender);

        let mut seen = Vec::new();
        while let Some(chunk) = rx.recv().await {
            seen.push(match chunk {
                StreamChunk::ReasoningDelta(text) => format!("r:{text}"),
                StreamChunk::TextDelta(text) => format!("t:{text}"),
                StreamChunk::Finish { reason } => format!("f:{reason}"),
                other => format!("{other:?}"),
            });
        }
        assert_eq!(seen, ["r:think hard", "t:ab", "f:stop", "t:tail"]);
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_holds_a_quick_read_until_the_next_pace_step() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);
        // Chunk 1 at once, chunk 2 after 5 ms (inside the pace window),
        // chunk 3 after another 5 ms: a solitary drip faster than the
        // cadence, never two chunks buffered at once.
        let trickle = futures_util::stream::iter([Ok::<u8, String>(1)])
            .chain(futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok::<u8, String>(2)
            }))
            .chain(futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok::<u8, String>(3)
            }));
        let mut pacer = ReadPacer::new(Box::pin(trickle));
        let start = tokio::time::Instant::now();

        let PacedRead::Item(Ok(first), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        assert_eq!(first, 1);
        pacer.pace_if_quick(waited, 0);

        // Chunk 2 arrives inside the window, but pacing holds it to the
        // next 16 ms step so the socket buffer coalesces the trickle.
        let PacedRead::Item(Ok(second), _) = pacer.next_paced(&sender).await else {
            panic!("second read");
        };
        assert_eq!(second, 2);
        assert!(
            start.elapsed() >= READ_PACE,
            "quick read was not paced: {:?}",
            start.elapsed()
        );

        let PacedRead::Item(Ok(third), _) = pacer.next_paced(&sender).await else {
            panic!("third read");
        };
        assert_eq!(third, 3);
        assert!(matches!(pacer.next_paced(&sender).await, PacedRead::End));
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_releases_at_once_when_a_second_chunk_is_already_buffered() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);
        // A small burst: every chunk is buffered before the first read.
        let mut pacer = ReadPacer::new(futures_util::stream::iter([
            Ok::<u8, String>(1),
            Ok(2),
            Ok(3),
        ]));

        let PacedRead::Item(Ok(first), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        assert_eq!(first, 1);
        pacer.pace_if_quick(waited, 0);

        // Chunk 2 arrives inside the window, but chunk 3 is already behind
        // it: a burst in flight, released without waiting out the window,
        // and reported as a full pace step so chunk 3 is not paced either.
        let before = tokio::time::Instant::now();
        let PacedRead::Item(Ok(second), waited) = pacer.next_paced(&sender).await else {
            panic!("second read");
        };
        assert_eq!(second, 2);
        assert!(
            before.elapsed() < READ_PACE,
            "buffered burst was held by pacing: {:?}",
            before.elapsed()
        );
        assert!(
            waited >= READ_PACE,
            "bulk release must not re-pace: {waited:?}"
        );

        let before = tokio::time::Instant::now();
        let PacedRead::Item(Ok(third), _) = pacer.next_paced(&sender).await else {
            panic!("third read");
        };
        assert_eq!(third, 3);
        assert!(before.elapsed() < READ_PACE, "stashed chunk was held");
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_does_not_pace_after_a_full_buffer_read() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);
        // A burst: every chunk is buffered before the first read finishes.
        let mut pacer = ReadPacer::new(futures_util::stream::iter([
            Ok::<u8, String>(1),
            Ok(2),
            Ok(3),
        ]));

        let PacedRead::Item(Ok(first), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        assert_eq!(first, 1);
        // A full socket buffer marks bulk in flight: the next read is not
        // paced, or a burst would stretch by a pace step per socket read.
        pacer.pace_if_quick(waited, FULL_READ);
        let before = tokio::time::Instant::now();
        let PacedRead::Item(Ok(second), waited) = pacer.next_paced(&sender).await else {
            panic!("second read");
        };
        assert_eq!(second, 2);
        assert!(
            before.elapsed() < READ_PACE,
            "burst after a full read was held by pacing: {:?}",
            before.elapsed()
        );

        // The first small read re-arms pacing for the trickle that follows,
        // but the final chunk is followed by end-of-stream, which the probe
        // sees at once — the wait ends immediately rather than holding the
        // trailing chunk to the window end.
        pacer.pace_if_quick(waited, 1);
        let before = tokio::time::Instant::now();
        let PacedRead::Item(Ok(third), _) = pacer.next_paced(&sender).await else {
            panic!("third read");
        };
        assert_eq!(third, 3);
        assert!(
            before.elapsed() < READ_PACE,
            "trailing chunk before end-of-stream was held: {:?}",
            before.elapsed()
        );
        assert!(matches!(pacer.next_paced(&sender).await, PacedRead::End));
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_does_not_delay_a_slow_read() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);
        let slow = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok::<u8, String>(7)
        })
        .chain(futures_util::stream::iter([Ok(8)]));
        let mut pacer = ReadPacer::new(Box::pin(slow));

        let PacedRead::Item(Ok(first), waited) = pacer.next_paced(&sender).await else {
            panic!("slow read");
        };
        assert_eq!(first, 7);
        assert!(waited >= READ_PACE, "waited {waited:?}");
        // A chunk slower than the cadence needs no pacing: it is delivered at
        // once and the next read is not held back either.
        pacer.pace_if_quick(waited, 0);
        let before = tokio::time::Instant::now();
        let PacedRead::Item(Ok(second), _) = pacer.next_paced(&sender).await else {
            panic!("follow-up read");
        };
        assert_eq!(second, 8);
        assert!(
            before.elapsed() < READ_PACE,
            "slow stream gained a pacing delay: {:?}",
            before.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_ends_the_wait_at_once_on_end_error_and_close() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);

        // End of stream inside the pacing window.
        let mut pacer = ReadPacer::new(futures_util::stream::iter([Ok::<u8, String>(1)]));
        let PacedRead::Item(Ok(_), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        pacer.pace_if_quick(waited, 0);
        let before = tokio::time::Instant::now();
        assert!(matches!(pacer.next_paced(&sender).await, PacedRead::End));
        assert!(
            before.elapsed() < READ_PACE,
            "end of stream waited out the pace window: {:?}",
            before.elapsed()
        );

        // A stream error inside the window is returned at once, not held.
        let mut pacer = ReadPacer::new(futures_util::stream::iter([
            Ok::<u8, String>(1),
            Err("boom".to_string()),
        ]));
        let PacedRead::Item(Ok(_), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        pacer.pace_if_quick(waited, 0);
        let before = tokio::time::Instant::now();
        let PacedRead::Item(Err(error), _) = pacer.next_paced(&sender).await else {
            panic!("error read");
        };
        assert_eq!(error, "boom");
        assert!(
            before.elapsed() < READ_PACE,
            "stream error waited out the pace window: {:?}",
            before.elapsed()
        );

        // Downstream close (cancel) inside the window, with nothing buffered.
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let sender = ChunkSender::new(tx);
        let idle_after_first = futures_util::stream::iter([Ok::<u8, String>(1)])
            .chain(futures_util::stream::pending::<Result<u8, String>>());
        let mut pacer = ReadPacer::new(Box::pin(idle_after_first));
        let PacedRead::Item(Ok(_), waited) = pacer.next_paced(&sender).await else {
            panic!("first read");
        };
        pacer.pace_if_quick(waited, 0);
        drop(rx);
        let before = tokio::time::Instant::now();
        assert!(matches!(pacer.next_paced(&sender).await, PacedRead::Closed));
        assert!(
            before.elapsed() < READ_PACE,
            "close waited out the pace window: {:?}",
            before.elapsed()
        );
    }
}
