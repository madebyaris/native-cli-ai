//! Shared plumbing for streamed provider responses: line splitting and delta batching.

use futures_util::{Stream, StreamExt as _};
use tokio::sync::mpsc::Sender;

use super::StreamChunk;

/// How long to wait for the end of a response after its last event.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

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
}
