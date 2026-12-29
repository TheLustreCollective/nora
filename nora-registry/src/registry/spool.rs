// Copyright (c) 2026 The NORA Authors
// SPDX-License-Identifier: MIT

//! A temp file an upstream body is written into and hashed as it comes; Docker responses read it
//! as it grows.

use crate::registry::{ProxyError, TempFileGuard};
use axum::body::Bytes;
use sha2::Digest;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Progress of an in-flight spool, published to the response followers reading it.
#[derive(Clone, Debug, Default)]
pub(crate) struct SpoolStatus {
    /// Bytes flushed to the spool file so far.
    pub written: u64,
    /// `Some` once the spool has finished: the upstream body is complete and verified
    /// (`Ok`) or the fetch failed and the file is being discarded (`Err`).
    pub done: Option<Result<(), SpoolFailure>>,
}

/// Why a spool ended without the blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SpoolFailure {
    /// The guard refused where the fill was led (a late refusal): the answer of every
    /// request on the fill, which asks no upstream after it.
    Refused,
    /// Any other failure: a request that finds it starts a fill of its own.
    Failed(String),
}

impl std::fmt::Display for SpoolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpoolFailure::Refused => f.write_str("upstream refused"),
            SpoolFailure::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Temp file a spool writes into. Created by the caller so a follower can open its own
/// handle before the first byte lands and keep reading it after storage moves or the
/// guard deletes the path.
pub(crate) struct SpoolFile {
    pub(crate) path: std::path::PathBuf,
    pub(crate) file: tokio::fs::File,
    pub(crate) guard: TempFileGuard,
}

impl SpoolFile {
    pub(crate) async fn create(temp_dir: &std::path::Path) -> Result<Self, ProxyError> {
        let path = temp_dir.join(format!("proxy-{}", uuid::Uuid::new_v4()));
        let guard = TempFileGuard::new(path.clone());
        let file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| ProxyError::Network(format!("temp file create: {}", e)))?;
        Ok(Self { path, file, guard })
    }

    /// A second, read-only handle on the spool file for a response to follow.
    pub(crate) async fn follower(&self) -> std::io::Result<tokio::fs::File> {
        tokio::fs::File::open(&self.path).await
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BodyLimits {
    pub(crate) size: u64,
    /// The longest wait for the next bytes of the body; `None` waits as long as the request may
    /// take.
    pub(crate) idle: Option<Duration>,
}

pub(crate) enum Unspooled {
    TooLarge,
    Upstream(String),
    Disk(std::io::Error),
}

pub(crate) struct SpoolWriter {
    file: tokio::fs::File,
    hasher: sha2::Sha256,
    written: u64,
}

async fn next_chunk(
    response: &mut reqwest::Response,
    idle: Option<Duration>,
) -> Result<Option<Bytes>, Unspooled> {
    let chunk = response.chunk();
    let chunk = match idle {
        // CANCEL-SAFETY: a timeout ends the read of this response; the caller drops it.
        Some(idle) => tokio::time::timeout(idle, chunk)
            .await
            .map_err(|_| Unspooled::Upstream(format!("no byte for {idle:?}")))?,
        None => chunk.await,
    };
    chunk.map_err(|e| Unspooled::Upstream(e.to_string()))
}

impl SpoolWriter {
    pub(crate) fn new(file: tokio::fs::File) -> Self {
        Self {
            file,
            hasher: sha2::Sha256::new(),
            written: 0,
        }
    }

    pub(crate) fn written(&self) -> u64 {
        self.written
    }

    pub(crate) async fn write(
        &mut self,
        mut response: reqwest::Response,
        limits: BodyLimits,
        mut on_written: impl FnMut(u64),
    ) -> Result<(), Unspooled> {
        while let Some(chunk) = next_chunk(&mut response, limits.idle).await? {
            let written = self.written.saturating_add(chunk.len() as u64);
            if written > limits.size {
                return Err(Unspooled::TooLarge);
            }
            self.hasher.update(&chunk);
            self.file.write_all(&chunk).await.map_err(Unspooled::Disk)?;
            self.file.flush().await.map_err(Unspooled::Disk)?;
            self.written = written;
            on_written(written);
        }
        Ok(())
    }

    pub(crate) async fn finish(self) -> Result<String, Unspooled> {
        // put_from_path commits by rename on the local backend: the bytes reach the disk first.
        self.file.sync_all().await.map_err(Unspooled::Disk)?;
        Ok(hex::encode(self.hasher.finalize()))
    }
}

pub(crate) async fn write_spool(
    response: reqwest::Response,
    file: tokio::fs::File,
    limits: BodyLimits,
) -> Result<String, Unspooled> {
    let mut spool = SpoolWriter::new(file);
    spool.write(response, limits, |_| {}).await?;
    spool.finish().await
}

/// Read a spool file as it is being written, ending when the spool reports completion.
///
/// Bytes are released only up to what the spool has flushed, less a one-byte holdback
/// until it reports `done`: with a `Content-Length` body hyper stops reading once the
/// declared bytes are out, so the digest verdict has to gate the final byte, not EOF. A
/// failed spool surfaces as a read error, so the response aborts short instead of ending
/// cleanly. Progress is re-read after every short read, so bytes flushed between a read
/// and the next status check are never waited on.
///
/// `file` is positioned at byte `start` of the body: a ranged response follows the
/// spool from there. A spool that reports nothing for `stall` fails the read.
pub(crate) fn spool_follower(
    file: tokio::fs::File,
    status: tokio::sync::watch::Receiver<SpoolStatus>,
    start: u64,
    stall: Duration,
) -> impl futures::Stream<Item = std::io::Result<Bytes>> + Send {
    const READ_BUF: usize = 256 * 1024;
    const HOLDBACK_BYTES: u64 = 1;
    // Flushed bytes are visible to a second handle at once; a run of empty reads below
    // the published count means the file is gone or truncated, not still in flight.
    const MAX_EMPTY_READS: u32 = 1_000;
    futures::stream::unfold(
        (file, status, start, 0u32),
        move |(mut file, mut status, mut offset, mut empty_reads)| async move {
            use tokio::io::AsyncReadExt;
            loop {
                let current = status.borrow_and_update().clone();
                let released = match &current.done {
                    Some(Ok(())) => current.written,
                    Some(Err(reason)) => {
                        let err = std::io::Error::other(format!("upstream fetch failed: {reason}"));
                        return Some((Err(err), (file, status, offset, empty_reads)));
                    }
                    None => current.written.saturating_sub(HOLDBACK_BYTES),
                };
                if offset < released {
                    let want = usize::try_from(released - offset)
                        .unwrap_or(READ_BUF)
                        .min(READ_BUF);
                    let mut buf = vec![0u8; want];
                    match file.read(&mut buf).await {
                        Ok(0) => {
                            empty_reads += 1;
                            if empty_reads > MAX_EMPTY_READS {
                                let err = std::io::Error::other(format!(
                                    "spool published {} bytes but only {} were readable",
                                    current.written, offset
                                ));
                                return Some((Err(err), (file, status, offset, empty_reads)));
                            }
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        Ok(n) => {
                            empty_reads = 0;
                            offset += n as u64;
                            buf.truncate(n);
                            return Some((
                                Ok(Bytes::from(buf)),
                                (file, status, offset, empty_reads),
                            ));
                        }
                        Err(e) => return Some((Err(e), (file, status, offset, empty_reads))),
                    }
                    continue;
                }
                if current.done.is_some() {
                    return None;
                }
                // CANCEL-SAFETY: `changed()` only borrows the receiver; a timeout drops the
                // wait and the stream ends with an error, the file handle goes with it.
                match tokio::time::timeout(stall, status.changed()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        let err = std::io::Error::other("upstream fetch abandoned");
                        return Some((Err(err), (file, status, offset, empty_reads)));
                    }
                    Err(_) => {
                        let err = std::io::Error::other(format!(
                            "upstream fill reported nothing for {stall:?}"
                        ));
                        return Some((Err(err), (file, status, offset, empty_reads)));
                    }
                }
            }
        },
    )
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{spool_follower, SpoolStatus};
    use axum::body::Bytes;
    use futures::StreamExt;
    use std::time::Duration;

    async fn follower_over(
        bytes: &[u8],
        status: SpoolStatus,
    ) -> (
        std::pin::Pin<Box<dyn futures::Stream<Item = std::io::Result<Bytes>> + Send>>,
        tokio::sync::watch::Sender<SpoolStatus>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("spool");
        tokio::fs::write(&path, bytes).await.unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let (tx, rx) = tokio::sync::watch::channel(status);
        (
            Box::pin(spool_follower(file, rx, 0, Duration::from_secs(60))),
            tx,
            dir,
        )
    }

    /// A spool that reports nothing past the stall ceiling fails the read instead of
    /// holding the response forever.
    #[tokio::test]
    async fn spool_follower_fails_past_the_stall_ceiling() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("spool");
        tokio::fs::write(&path, b"abc").await.unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(SpoolStatus {
            written: 3,
            done: None,
        });
        let mut follower = Box::pin(spool_follower(file, rx, 0, Duration::from_millis(100)));
        // Two bytes are released (one held back), then nothing more ever comes.
        let first = tokio::time::timeout(Duration::from_secs(1), follower.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), b"ab");
        let stalled = tokio::time::timeout(Duration::from_secs(2), follower.next())
            .await
            .expect("the ceiling ends the wait")
            .expect("an item, not a clean end");
        assert!(stalled.is_err(), "a silent spool must fail the read");
    }

    /// The follower withholds the last flushed byte until the spool reports a verified
    /// end, so a `Content-Length` body can never complete on unverified bytes.
    #[tokio::test]
    async fn spool_follower_withholds_last_byte_until_done() {
        let data = b"0123456789";
        let pending = SpoolStatus {
            written: data.len() as u64,
            done: None,
        };
        let (mut follower, tx, _dir) = follower_over(data, pending).await;

        let first = follower.next().await.unwrap().unwrap();
        assert_eq!(first.as_ref(), &data[..data.len() - 1]);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), follower.next())
                .await
                .is_err(),
            "the last byte must not be released while the spool is unverified"
        );

        tx.send_modify(|s| s.done = Some(Ok(())));
        let last = follower.next().await.unwrap().unwrap();
        assert_eq!(last.as_ref(), &data[data.len() - 1..]);
        assert!(
            follower.next().await.is_none(),
            "EOF after the verified last byte"
        );
    }

    /// A spool that ends in failure turns into a read error before the last byte.
    #[tokio::test]
    async fn spool_follower_errors_on_failed_spool() {
        let data = b"0123456789";
        let pending = SpoolStatus {
            written: data.len() as u64,
            done: None,
        };
        let (mut follower, tx, _dir) = follower_over(data, pending).await;
        let first = follower.next().await.unwrap().unwrap();
        assert_eq!(first.len(), data.len() - 1);

        tx.send_modify(|s| {
            s.done = Some(Err(super::SpoolFailure::Failed(
                "SHA-256 mismatch".to_string(),
            )))
        });
        let err = follower.next().await.unwrap().unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    }

    /// Bytes flushed between a short read and the status check are picked up without
    /// waiting for a further update.
    #[tokio::test]
    async fn spool_follower_reads_bytes_published_before_it_waited() {
        let data = b"abcdef";
        let empty = SpoolStatus {
            written: 0,
            done: None,
        };
        let (mut follower, tx, _dir) = follower_over(data, empty).await;
        let pending = tokio::time::timeout(Duration::from_millis(100), follower.next());
        assert!(
            pending.await.is_err(),
            "nothing is released before any flush"
        );
        tx.send_modify(|s| s.written = data.len() as u64);
        let chunk = tokio::time::timeout(Duration::from_secs(1), follower.next())
            .await
            .expect("published bytes must be delivered")
            .unwrap()
            .unwrap();
        assert_eq!(chunk.as_ref(), &data[..data.len() - 1]);
    }
}
