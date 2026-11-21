//! Bounded async reads retain the input's original version across blocking jobs.
use super::native_source::NativeSource;
use std::io::{self, Read};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::task::JoinHandle;

const CHUNK_BYTES: usize = 64 * 1024;

#[cfg(all(test, unix))]
mod tests;

struct Chunk {
    input: Option<NativeSource>,
    bytes: Vec<u8>,
    closed: Option<super::source_input::ClosedInput>,
}

impl Chunk {
    fn read(self, limit: usize) -> io::Result<Self> {
        let mut bytes = self.bytes;
        let input = self.input.expect("only a live reader dispatches IO");
        bytes.resize(limit, 0);
        let (input, read) = input
            .read(|mut file| loop {
                match file.read(&mut bytes) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => break result,
                }
            })
            .map_err(io::Error::other)?;
        bytes.truncate(read);
        let (input, closed) = if read == 0 {
            // Close the actual input on this worker before successful EOF.
            (None, Some(input.finish().map_err(io::Error::other)?))
        } else {
            (Some(input), None)
        };
        Ok(Self {
            input,
            bytes,
            closed,
        })
    }
}

pub(crate) struct SourceReader {
    ready: Option<Chunk>,
    reading: Option<JoinHandle<io::Result<Chunk>>>,
    offset: usize,
    failed: bool,
}

impl SourceReader {
    pub(crate) fn new(input: NativeSource) -> Self {
        Self {
            ready: Some(Chunk {
                input: Some(input),
                bytes: Vec::new(),
                closed: None,
            }),
            reading: None,
            offset: 0,
            failed: false,
        }
    }
}

impl SourceReader {
    /// Successful EOF has already joined the closing worker and released its FD.
    pub(crate) fn into_closed(mut self) -> io::Result<super::source_input::ClosedInput> {
        if !self.failed && self.reading.is_none() {
            if let Some(chunk) = &mut self.ready {
                if chunk.input.is_none() && self.offset == chunk.bytes.len() {
                    if let Some(closed) = chunk.closed.take() {
                        return Ok(closed);
                    }
                }
            }
        }
        Err(io::Error::other(
            "SOURCE input has not completed verified EOF",
        ))
    }
}

impl AsyncRead for SourceReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.failed {
                return Poll::Ready(Err(io::Error::other("SOURCE reader is terminal")));
            }
            if let Some(chunk) = &this.ready {
                if this.offset < chunk.bytes.len() {
                    let count = (chunk.bytes.len() - this.offset).min(output.remaining());
                    output.put_slice(&chunk.bytes[this.offset..this.offset + count]);
                    this.offset += count;
                    return Poll::Ready(Ok(()));
                }
                if chunk.input.is_none() {
                    return Poll::Ready(Ok(()));
                }
            }
            if let Some(worker) = &mut this.reading {
                use std::future::Future;
                let result = match Pin::new(worker).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => result,
                };
                this.reading = None;
                match result {
                    Ok(Ok(chunk)) => {
                        this.ready = Some(chunk);
                        this.offset = 0;
                    }
                    result => {
                        this.failed = true;
                        let error = match result {
                            Ok(Err(error)) => error,
                            Err(error) => io::Error::other(error),
                            Ok(Ok(_)) => unreachable!(),
                        };
                        return Poll::Ready(Err(error));
                    }
                }
            } else {
                let chunk = this
                    .ready
                    .take()
                    .expect("a live reader owns its next chunk");
                let limit = CHUNK_BYTES.min(output.remaining());
                this.reading = Some(tokio::task::spawn_blocking(move || chunk.read(limit)));
            }
        }
    }
}

impl Drop for SourceReader {
    fn drop(&mut self) {
        if let Some(worker) = &self.reading {
            // This can cancel queued work, not join a running syscall.
            // Ordinary operations retain and drain their reader's whole task;
            // dropping a reader alone never supplies completion evidence.
            worker.abort();
        }
    }
}
