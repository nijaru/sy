use crate::remote::fetch::{decode_incoming_file_fetch, serve_decoded_file_fetch};
use crate::remote::router::{RefusedStream, RouterConfig};
use crate::remote::runtime::{
    IncomingRequest, RemoteSessionError, ServerAclHandler, ServerBsdFlagsHandler,
    ServerFileHandler, ServerHashHandler, ServerMetadataHandler, ServerMutationHandler,
    ServerRemoteSession, ServerScanHandler, ServerSignatureHandler, ServerXattrHandler,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinSet;

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Session(#[from] RemoteSessionError),

    #[error("remote request handler failed: {0}")]
    Request(String),

    #[error("remote request task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error("{primary}{}", AdditionalFailures(.additional))]
    Drain {
        #[source]
        primary: Box<ServeError>,
        additional: Vec<ServeError>,
    },
}

struct AdditionalFailures<'a>(&'a [ServeError]);

impl std::fmt::Display for AdditionalFailures<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for error in self.0 {
            write!(formatter, "; while draining: {error}")?;
        }
        Ok(())
    }
}

pub type Result<T> = std::result::Result<T, ServeError>;

type RequestResult = std::result::Result<(), String>;

#[derive(Clone)]
struct RequestHandlers {
    scan: ServerScanHandler,
    namespace: Option<crate::remote::namespace::NamespaceHandler>,
    native: Option<NativeRequestHandlers>,
}

#[derive(Clone)]
struct NativeRequestHandlers {
    hash: ServerHashHandler,
    signatures: ServerSignatureHandler,
    file: ServerFileHandler,
    metadata: ServerMetadataHandler,
    mutation: ServerMutationHandler,
    xattr: ServerXattrHandler,
    acl: ServerAclHandler,
    bsd_flags: ServerBsdFlagsHandler,
    source_ignore: crate::remote::source_ignore::SourceIgnoreHandler,
    fetch: ServerFetchHandler,
    resolved: crate::protocol::ResolvedOperand,
    group_slot: std::sync::Arc<tokio::sync::Semaphore>,
    push_slots: std::sync::Arc<tokio::sync::Semaphore>,
    #[cfg(unix)]
    publish_pages: super::publish_page::Limits,
}

/// Pull-session whole/delta source producer. The compression policy mirrors
/// the push direction: the client sets `-z`/`--compress`, and per-chunk
/// zstd applies only when both sides negotiated the ZSTD capability.
#[derive(Clone)]
pub struct ServerFetchHandler {
    rooted: crate::rooted_fs::RootedFs,
    sender: crate::remote::router::RouterSender,
    peer: crate::protocol::PlatformOs,
    // Shared across all fetch handlers, independently of the peer's stream
    // count. Each resident signature index and native matcher consumes budget.
    scheduler: crate::engine::scheduler::Scheduler,
    page_readers: std::sync::Arc<tokio::sync::Semaphore>,
}

/// Serve one negotiated transport with bounded request-task ownership.
///
/// The frame router independently bounds active streams, queued frames, and
/// queued bytes. This loop additionally caps spawned handler tasks at the same
/// active-stream budget so a peer cannot turn accepted streams into an
/// unbounded task backlog above the router's memory limits.
pub async fn serve_transport<R, W>(reader: R, writer: W, config: RouterConfig) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let max_tasks = config.max_active_streams as usize;
    let mut session = ServerRemoteSession::accept(reader, writer, config).await?;
    let mut tasks = JoinSet::<RequestResult>::new();
    serve_requests(&mut session, &mut tasks, max_tasks).await
}

async fn serve_requests(
    session: &mut ServerRemoteSession,
    tasks: &mut JoinSet<RequestResult>,
    max_tasks: usize,
) -> Result<()> {
    let mut handlers = RequestHandlers::new(session)?;
    let mut accepting = true;
    let mut failure = None;
    // Admission stops at the first failure. Only the already bounded task set
    // and the final transport join can contribute further failures.
    let mut additional = Vec::new();

    while accepting || !tasks.is_empty() {
        let result = if !accepting || tasks.len() >= max_tasks {
            check_joined(tasks.join_next().await)
        } else {
            tokio::select! {
                biased;
                joined = tasks.join_next(), if !tasks.is_empty() => check_joined(joined),
                request = session.next_request() => match request {
                    Ok(Some(IncomingRequest::AcquireRoot(mut incoming))) => {
                        incoming.first.release_capacity();
                        // Producers own their blocking work until drained. Never
                        // change root authority beneath active scans/handlers.
                        let drained = async {
                            drain_barrier(tasks, session.sender(), incoming.stream_id()).await?;
                            session.acquire_root(incoming).await?;
                            handlers = RequestHandlers::new(session)?;
                            Ok(())
                        }.await;
                        drained
                    }
                    Ok(Some(IncomingRequest::CopiedRoot(incoming))) => {
                        let drained = async {
                            drain_barrier(tasks, session.sender(), incoming.inbox.stream_id()).await?;
                            if session.copied_root(incoming).await? {
                                handlers = RequestHandlers::new(session)?;
                            }
                            Ok(())
                        }.await;
                        drained
                    }
                    Ok(Some(IncomingRequest::NamespaceBegin(incoming))) => {
                        let begun = async {
                            let (request, inbox) = crate::remote::namespace::decode_request(incoming)
                                .map_err(|error| ServeError::Request(error.to_string()))?;
                            if request != crate::protocol::WireNamespaceRequest::Begin {
                                return Err(ServeError::Request("invalid namespace begin phase".into()));
                            }
                            drain_barrier(tasks, session.sender(), inbox.stream_id()).await?;
                            session.begin_namespace(inbox).await?;
                            handlers = RequestHandlers::new(session)?;
                            Ok(())
                        }.await;
                        begun
                    }
                    Ok(Some(IncomingRequest::Scan(mut incoming)))
                        if crate::protocol::WireScanRequest::decode(incoming.first.frame().payload())
                            .is_ok_and(|request| request.scope == crate::protocol::WireScanScope::ProfiledTree) => {
                        // The trailer reads the catalogue populated by this scan.
                        // Keep Begin, Seal, and effect requests out of that interval.
                        incoming.first.release_capacity();
                        async {
                            drain_barrier(tasks, session.sender(), incoming.stream_id()).await?;
                            handlers.scan.serve(incoming).await
                                .map_err(|error| ServeError::Request(error.to_string()))
                        }.await
                    }
                    Ok(Some(request)) => spawn_request(tasks, &handlers, request),
                    Ok(None) => {
                        accepting = false;
                        Ok(())
                    }
                    Err(RemoteSessionError::ReplyRequired { stream, kind, cause }) => {
                        let sender = session.sender();
                        let detail = cause.to_string();
                        let detail = if kind == crate::protocol::FrameKind::FileBegin {
                            crate::remote::transfer::file_refusal(&detail)
                        } else {
                            detail
                        };
                        // Dequeue has completed. Handler joins cannot cancel the
                        // reply while it waits for room in the writer queue.
                        let _ = sender.send_stream_error(stream, crate::protocol::FrameFlags::FINAL, &detail).await;
                        Err(ServeError::Session(*cause))
                    }
                    Err(error) => Err(ServeError::Session(error)),
                }
            }
        };
        if let Err(error) = result {
            // Stop admission and wake all transport/stream waiters before
            // draining. Never drop JoinSet on an error: handlers may own
            // non-abortable blocking filesystem work and private staging.
            accepting = false;
            if failure.is_none() {
                session.sender().fail(std::sync::Arc::new(
                    crate::remote::router::RouterError::SessionFailed(error.to_string()),
                ));
                failure = Some(error);
            } else {
                additional.push(error);
            }
        }
    }

    // Orderly EOF drains admitted output and checks both actor results. Error
    // cleanup instead interrupts I/O; neither path detaches transport actors.
    let transport = if failure.is_some() {
        session.shutdown().await
    } else {
        session.finish().await
    };
    if let Err(error) = transport {
        // next_request and an actor join can report the exact same failure.
        // Filter by owned Arc identity, including inside a two-actor failure;
        // equal messages alone cannot identify repeated observations.
        let distinct = match (&failure, error) {
            (
                Some(ServeError::Session(RemoteSessionError::Router(first))),
                RemoteSessionError::Router(joined),
            ) => match joined.as_ref() {
                crate::remote::router::RouterError::TransportFailures { reader, writer } => {
                    match (
                        std::sync::Arc::ptr_eq(first, reader),
                        std::sync::Arc::ptr_eq(first, writer),
                    ) {
                        (true, true) => None,
                        (true, false) => {
                            Some(RemoteSessionError::Router(std::sync::Arc::clone(writer)))
                        }
                        (false, true) => {
                            Some(RemoteSessionError::Router(std::sync::Arc::clone(reader)))
                        }
                        (false, false) => Some(RemoteSessionError::Router(joined)),
                    }
                }
                _ if std::sync::Arc::ptr_eq(first, &joined) => None,
                _ => Some(RemoteSessionError::Router(joined)),
            },
            (_, error) => Some(error),
        };
        if let Some(error) = distinct {
            if failure.is_none() {
                failure = Some(ServeError::Session(error));
            } else {
                additional.push(ServeError::Session(error));
            }
        }
    }
    match failure {
        Some(error) if additional.is_empty() => Err(error),
        Some(primary) => Err(ServeError::Drain {
            primary: Box::new(primary),
            additional,
        }),
        None => Ok(()),
    }
}

/// Run the private agent over stdin/stdout. No logging or user-facing output
/// is initialized here; stdout is reserved exclusively for protocol frames.
pub async fn run_stdio() -> Result<()> {
    serve_transport(
        tokio::io::stdin(),
        tokio::io::stdout(),
        RouterConfig::for_process(),
    )
    .await
}

/// The per-request compression bit (from the fetch request) selects zstd; the
/// ZSTD capability was negotiated at handshake, so a client requesting
/// compression with a peer lacking it is rejected loudly on the client side
/// before any request is sent.
fn fetch_handler(session: &ServerRemoteSession) -> Result<ServerFetchHandler> {
    Ok(ServerFetchHandler {
        rooted: session.scan_handler_rooted()?,
        page_readers: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
        sender: session.sender(),
        peer: session.client().platform.os,
        scheduler: crate::engine::scheduler::Scheduler::new(
            crate::engine::scheduler::ResourceBudget {
                // Delta SOURCE indexes require 24 MiB; retain the existing server
                // byte ceiling while widening only its file/operation permits.
                buffered_bytes: crate::engine::scheduler::ResourceBudget::default().buffered_bytes,
                ..crate::engine::scheduler::ResourceBudget::remote(session.fetch_file_window())
            },
        )
        .map_err(|error| ServeError::Request(error.to_string()))?,
    })
}

impl RequestHandlers {
    fn new(session: &ServerRemoteSession) -> Result<Self> {
        Ok(Self {
            scan: session.scan_handler(),
            namespace: session.namespace_handler(),
            native: if session.has_root() {
                Some(NativeRequestHandlers {
                    hash: session.hash_handler()?,
                    signatures: session.signature_handler()?,
                    file: session.file_handler()?,
                    metadata: session.metadata_handler()?,
                    mutation: session.mutation_handler()?,
                    xattr: session.xattr_handler()?,
                    acl: session.acl_handler()?,
                    bsd_flags: session.bsd_flags_handler()?,
                    source_ignore: session.source_ignore_handler()?,
                    fetch: fetch_handler(session)?,
                    resolved: session.ready().resolved.clone(),
                    group_slot: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
                    #[cfg(unix)]
                    publish_pages: Default::default(),
                    push_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(
                        session.push_file_window(),
                    )),
                })
            } else {
                None
            },
        })
    }

    fn native(&self) -> Result<&NativeRequestHandlers> {
        self.native
            .as_ref()
            .ok_or_else(|| RemoteSessionError::PendingRoot.into())
    }
}

fn spawn_request(
    tasks: &mut JoinSet<RequestResult>,
    handlers: &RequestHandlers,
    request: IncomingRequest,
) -> Result<()> {
    match request {
        IncomingRequest::AcquireRoot(_) | IncomingRequest::CopiedRoot(_) => {
            return Err(ServeError::Request(
                "root operation bypassed barrier".into(),
            ))
        }
        IncomingRequest::NamespaceBegin(_) => {
            return Err(ServeError::Request(
                "namespace begin bypassed barrier".into(),
            ))
        }
        IncomingRequest::Namespace(incoming) => {
            let handler = handlers.namespace.clone().ok_or_else(|| {
                ServeError::Request("namespace qualification was not begun".into())
            })?;
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Scan(incoming) => {
            let handler = handlers.scan.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::SourceIgnore(incoming) => {
            let handler = handlers.native()?.source_ignore.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Hash(incoming) => {
            let handler = handlers.native()?.hash.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Signatures(incoming) => {
            let handler = handlers.native()?.signatures.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::File(mut incoming) => {
            let native = handlers.native()?;
            let handler = native.file.clone();
            let sender = native.fetch.sender.clone();
            let Ok(permit) = native.push_slots.clone().try_acquire_owned() else {
                let stream = incoming.stream_id();
                incoming.inbox.discard_refused(RefusedStream::Push);
                tasks.spawn(async move {
                    sender
                        .send_stream_error(
                            stream,
                            crate::protocol::FrameFlags::FINAL,
                            &crate::remote::transfer::file_refusal(
                                "too many concurrent PUSH files",
                            ),
                        )
                        .await
                        .map_err(|error| error.to_string())
                });
                return Ok(());
            };
            incoming.inbox.set_admission(permit);
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Metadata(incoming) => {
            let handler = handlers.native()?.metadata.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        #[cfg(unix)]
        IncomingRequest::PublishPage(incoming) => {
            let native = handlers.native()?;
            let handler = native.file.clone();
            let limits = native.publish_pages.clone();
            tasks.spawn(async move {
                handler
                    .publish_page(incoming, limits)
                    .await
                    .map_err(|e| e.to_string())
            });
        }
        IncomingRequest::FetchPage(incoming) => {
            let handler = handlers.native()?.fetch.clone();
            tasks.spawn(async move {
                let stream = incoming.stream_id();
                let kind = incoming.first.frame().kind();
                let request = incoming.first.frame().payload().clone();
                drop(incoming.first);
                let resources = crate::engine::scheduler::ResourceRequest {
                    active_files: 1,
                    buffered_bytes: 1 << 20,
                    metadata_ops: 1,
                    cpu_tasks: 1,
                    network_writes: 1,
                };
                let _permit = tokio::select! {
                    biased;
                    error = handler.sender.closed() => return Err(error.to_string()),
                    permit = handler.scheduler.acquire(resources) => permit.map_err(|e| e.to_string())?,
                };
                let result = super::fetch_page::serve(handler.rooted, handler.peer, kind, request, incoming.inbox, &handler.sender, handler.page_readers).await;
                if let Err(error) = &result {
                    handler.sender.flush_stream_error(stream, &error.to_string()).await;
                }
                result.map_err(|error| error.to_string())
            });
        }
        IncomingRequest::FileFetch(incoming) => {
            let handler = handlers.native()?.fetch.clone();
            tasks.spawn(async move {
                let (decoded, inbox) = decode_incoming_file_fetch(incoming, handler.peer);
                let request = match decoded {
                    Ok(request) => request,
                    Err(error) => {
                        // Keep invalid-request root release on the same joined
                        // blocking path as the unscheduled fetch entry point.
                        return serve_decoded_file_fetch(
                            handler.rooted.clone(),
                            Err(error),
                            inbox,
                            &handler.sender,
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    }
                };
                let resources = crate::engine::scheduler::ResourceRequest {
                    active_files: 1,
                    buffered_bytes: request.working_set(),
                    metadata_ops: 1,
                    cpu_tasks: 1,
                    network_writes: 1,
                };
                let _permit = tokio::select! {
                    biased;
                    error = handler.sender.closed() => return Err(error.to_string()),
                    permit = handler.scheduler.acquire(resources) => match permit {
                        Ok(permit) => permit,
                        Err(error) => {
                            let error = error.to_string();
                            handler.sender.flush_stream_error(inbox.stream_id(), &error).await;
                            return Err(error);
                        }
                    },
                };
                serve_decoded_file_fetch(
                    handler.rooted.clone(),
                    Ok(request),
                    inbox,
                    &handler.sender,
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Group(mut incoming) => {
            let role = crate::protocol::WireGroupOpen::decode(incoming.first.frame().payload())
                .map_err(|error| ServeError::Request(error.to_string()))?
                .role;
            let native = handlers.native()?;
            let handler = native.fetch.clone();
            let resolved = native.resolved.clone();
            let Ok(permit) = native.group_slot.clone().try_acquire_owned() else {
                let stream = incoming.stream_id();
                incoming.inbox.discard_refused(RefusedStream::Group);
                tasks.spawn(async move {
                    handler
                        .sender
                        .send_stream_error(
                            stream,
                            crate::protocol::FrameFlags::FINAL,
                            "too many concurrent hardlink groups",
                        )
                        .await
                        .map_err(|error| error.to_string())
                });
                return Ok(());
            };
            incoming.inbox.set_admission(permit);
            tasks.spawn(async move {
                let result = match role {
                    crate::protocol::WireGroupRole::SourceCandidates => {
                        crate::remote::group::serve_source(
                            handler.rooted.clone(),
                            incoming,
                            &handler.sender,
                            handler.peer,
                            resolved,
                        )
                        .await
                    }
                    crate::protocol::WireGroupRole::Destination => {
                        crate::remote::group::serve_destination(
                            handler.rooted.clone(),
                            incoming,
                            &handler.sender,
                            handler.peer,
                            resolved,
                        )
                        .await
                    }
                };
                result.map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Mutation(incoming) => {
            let handler = handlers.native()?.mutation.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Xattr(incoming) => {
            let handler = handlers.native()?.xattr.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::Acl(incoming) => {
            let handler = handlers.native()?.acl.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
        IncomingRequest::BsdFlags(incoming) => {
            let handler = handlers.native()?.bsd_flags.clone();
            tasks.spawn(async move {
                handler
                    .serve(incoming)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
    }
    Ok(())
}

async fn drain_barrier(
    tasks: &mut JoinSet<RequestResult>,
    sender: crate::remote::router::RouterSender,
    stream: crate::protocol::StreamId,
) -> Result<()> {
    let drain = async {
        while !tasks.is_empty() {
            check_joined(tasks.join_next().await)?;
        }
        Ok(())
    };
    // A completed reply can cross the pipe before its handler is reaped.
    // Allow that scheduling gap, but refuse a barrier waiting on a live RPC.
    tokio::select! {
        biased;
        result = tokio::time::timeout(std::time::Duration::from_millis(250), drain) => match result {
            Ok(result) => result,
            Err(_) => {
                let detail = "namespace or root barrier arrived with active requests";
                sender.flush_stream_error(stream, detail).await;
                Err(ServeError::Request(detail.into()))
            }
        },
        error = sender.closed() => Err(ServeError::Session(RemoteSessionError::Router(error))),
    }
}

fn check_joined(
    joined: Option<std::result::Result<RequestResult, tokio::task::JoinError>>,
) -> Result<()> {
    let Some(joined) = joined else {
        return Ok(());
    };
    match joined? {
        Ok(()) => Ok(()),
        Err(error) => Err(ServeError::Request(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Frame, FrameFlags, FrameKind, Operation};
    use crate::remote::runtime::ClientRemoteSession;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn agent_handshake_has_a_deadline_with_an_open_peer() {
        let (server, _silent_peer) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(server);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            serve_transport(
                reader,
                writer,
                RouterConfig {
                    idle_timeout: Some(Duration::from_millis(20)),
                    ..RouterConfig::default()
                },
            ),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(ServeError::Session(RemoteSessionError::HandshakeTimeout))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn namespace_begin_sends_native_refusal_before_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("blocked");
        let destination = blocked.join("destination");
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(serve_transport(sr, sw, RouterConfig::default()));
        let client = ClientRemoteSession::connect(
            cr,
            cw,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &destination,
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: true,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();

        // The session admitted a pending tree. A file arriving at a required
        // directory before Begin makes the native namespace binding fail.
        std::fs::write(&blocked, b"keep").unwrap();
        let refused = tokio::time::timeout(
            Duration::from_secs(5),
            client.request_handle().begin_namespace_qualification(),
        )
        .await
        .unwrap()
        .err()
        .expect("namespace must refuse the blocked directory");
        let server_error = server.await.unwrap().unwrap_err().to_string();
        let RemoteSessionError::Namespace(crate::remote::namespace::NamespaceRpcError::Peer(
            detail,
        )) = refused
        else {
            panic!("expected the server's refusal, got {refused}");
        };
        assert!(
            !detail.is_empty() && server_error.contains(&detail),
            "{server_error}"
        );
        assert_eq!(std::fs::read(&blocked).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn namespace_barrier_refuses_an_unacknowledged_scan() {
        use crate::protocol::{WireScanRequest, WireScanScope};

        let root = tempfile::tempdir().unwrap();
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(serve_transport(sr, sw, RouterConfig::default()));
        let client = ClientRemoteSession::connect(
            cr,
            cw,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let sender = client.sender();
        let mut scan = sender.open_stream().unwrap();
        let request = WireScanRequest {
            scope: WireScanScope::Tree,
            respect_gitignore: false,
            include_git_dir: true,
            follow_symlinks: false,
            max_depth: None,
            unix_mode: false,
            symlink_target: false,
            identity: false,
            hardlink_group: false,
        };
        sender
            .send(
                Frame::new(
                    FrameKind::ScanRequest,
                    FrameFlags::empty(),
                    scan.stream_id(),
                    request.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            scan.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::EntryEnd
        );
        let handle = client.request_handle();
        let refused = tokio::time::timeout(
            Duration::from_secs(2),
            handle.begin_namespace_qualification(),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert!(
            refused
                .to_string()
                .contains("barrier arrived with active requests"),
            "{refused}"
        );
        assert!(server.await.unwrap().is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refused_group_declarations_leave_active_group_capacity_and_session_intact() {
        use crate::protocol::{
            WireEntryKind, WireFileBasis, WireFileBegin, WireGroupMember, WireGroupOpen,
            WireGroupResult, WireGroupRole, WireGroupSeal,
        };
        use futures::TryStreamExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"source").unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(root.path().into())
            .await
            .unwrap()
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let config = RouterConfig {
            max_inbound_frames: 1,
            max_inbound_bytes: crate::protocol::MAX_FRAME_PAYLOAD as u64,
            ..RouterConfig::default()
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let (client, server) = tokio::join!(
            ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Source {
                    path: root.path(),
                    contents: true,
                    intent: Default::default()
                },
                RouterConfig::default()
            ),
            ServerRemoteSession::accept(sr, sw, config),
        );
        let client = client.unwrap();
        let mut server = server.unwrap();
        crate::rooted_fs::test_source::scan(&server.scan_handler_rooted().unwrap()).await;
        let handlers = RequestHandlers::new(&server).unwrap();
        let sender = client.sender();
        let mut inbox = sender.open_stream().unwrap();
        let stream = inbox.stream_id();
        let opener = WireGroupOpen {
            role: WireGroupRole::SourceCandidates,
            xattrs: false,
            acls: false,
            source_flags: false,
            file: WireFileBegin::delta(
                crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
                source.size,
                WireFileBasis::new(source.size, *source.identity.unwrap().as_bytes()),
            ),
        }
        .encode()
        .unwrap();
        sender
            .send(
                Frame::new(
                    FrameKind::GroupOpen,
                    FrameFlags::empty(),
                    stream,
                    opener.clone(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let member = WireGroupMember {
            ordinal: 0,
            path: crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
            observation: Some((WireEntryKind::File, *source.identity.unwrap().as_bytes())),
        };
        let payload = member.encode().unwrap();
        let mut digest = blake3::Hasher::new();
        digest.update(&(payload.len() as u32).to_be_bytes());
        digest.update(&payload);
        let seal = WireGroupSeal {
            count: 1,
            digest: *digest.finalize().as_bytes(),
        };
        let mut tasks = JoinSet::new();
        let request = server.next_request().await.unwrap().unwrap();
        spawn_request(&mut tasks, &handlers, request).unwrap();

        let mut excess = Vec::new();
        for _ in 0..2 {
            let inbox = sender.open_stream().unwrap();
            sender
                .send(
                    Frame::new(
                        FrameKind::GroupOpen,
                        FrameFlags::empty(),
                        inbox.stream_id(),
                        opener.clone(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let request = server.next_request().await.unwrap().unwrap();
            spawn_request(&mut tasks, &handlers, request).unwrap();
            excess.push(inbox);
        }

        tokio::time::timeout(Duration::from_secs(3), async {
            for rejected in &mut excess {
                let refusal = rejected.recv().await.unwrap().unwrap();
                assert_eq!(
                    crate::remote::router::stream_error(refusal.frame()).as_deref(),
                    Some("too many concurrent hardlink groups"),
                );
            }

            // More than the shared permit plus the router's one parked frame.
            // All these declarations are legal to send without a GroupOpen ACK.
            for _ in 0..3 {
                for rejected in &excess {
                    sender
                        .send(
                            Frame::new(
                                FrameKind::GroupMember,
                                FrameFlags::empty(),
                                rejected.stream_id(),
                                payload.clone(),
                            )
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                }
            }
            sender
                .send(
                    Frame::new(FrameKind::GroupMember, FrameFlags::empty(), stream, payload)
                        .unwrap(),
                )
                .await
                .unwrap();
            for id in excess
                .iter()
                .map(|rejected| rejected.stream_id())
                .chain([stream])
            {
                sender
                    .send(
                        Frame::new(
                            FrameKind::GroupMembersEnd,
                            FrameFlags::empty(),
                            id,
                            seal.encode().unwrap(),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            let declaration = inbox.recv().await.unwrap().unwrap();
            assert_eq!(
                WireGroupResult::decode(declaration.frame().payload()).unwrap(),
                WireGroupResult::Declarations(seal)
            );
            while let Some(task) = tasks.join_next().await {
                task.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        drop(client);
        server.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn excess_push_payload_cannot_starve_an_active_transfer() {
        let root = tempfile::tempdir().unwrap();
        let config = RouterConfig {
            max_inbound_frames: 1,
            max_inbound_bytes: crate::protocol::MAX_FRAME_PAYLOAD as u64,
            ..RouterConfig::default()
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let (client, server) = tokio::join!(
            ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: root.path(),
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: false,
                    intent: Default::default(),
                },
                RouterConfig::default(),
            ),
            ServerRemoteSession::accept(sr, sw, config),
        );
        let client = client.unwrap();
        let mut server = server.unwrap();
        tokio::join!(
            async {
                let namespace = client
                    .request_handle()
                    .begin_namespace_qualification()
                    .await
                    .unwrap();
                namespace
                    .qualify(crate::engine::namespace::NamespaceParent::Root)
                    .await
                    .unwrap();
                namespace.seal().await.unwrap();
            },
            async {
                let Some(IncomingRequest::NamespaceBegin(incoming)) =
                    server.next_request().await.unwrap()
                else {
                    panic!("missing namespace begin");
                };
                let (_, inbox) = crate::remote::namespace::decode_request(incoming).unwrap();
                server.begin_namespace(inbox).await.unwrap();
                let handler = server.namespace_handler().unwrap();
                for _ in 0..2 {
                    let Some(IncomingRequest::Namespace(incoming)) =
                        server.next_request().await.unwrap()
                    else {
                        panic!("missing namespace request");
                    };
                    handler.serve(incoming).await.unwrap();
                }
            },
        );
        let mut handlers = RequestHandlers::new(&server).unwrap();
        handlers.native.as_mut().unwrap().push_slots = Arc::new(tokio::sync::Semaphore::new(1));
        let mut tasks = JoinSet::new();
        let sender = client.sender();
        let mut active = sender.open_stream().unwrap();
        let mut refused = sender.open_stream().unwrap();
        let active_id = active.stream_id();
        let refused_id = refused.stream_id();
        let send =
            |id, kind, flags, payload| sender.send(Frame::new(kind, flags, id, payload).unwrap());
        let data = bytes::Bytes::from_static(b"NEW");
        let digest = *blake3::hash(&data).as_bytes();

        tokio::time::timeout(Duration::from_secs(3), async {
            for (id, path, size) in [(active_id, "active", 3), (refused_id, "refused", 9)] {
                let begin = crate::protocol::WireFileBegin::whole(
                    crate::remote::path::encode_relative_path(std::path::Path::new(path)).unwrap(),
                    size,
                );
                send(
                    id,
                    FrameKind::FileBegin,
                    FrameFlags::empty(),
                    begin.encode().unwrap(),
                )
                .await
                .unwrap();
                let request = server.next_request().await.unwrap().unwrap();
                spawn_request(&mut tasks, &handlers, request).unwrap();
            }
            for _ in 0..3 {
                send(
                    refused_id,
                    FrameKind::Data,
                    FrameFlags::empty(),
                    data.clone(),
                )
                .await
                .unwrap();
            }
            send(
                active_id,
                FrameKind::Data,
                FrameFlags::empty(),
                data.clone(),
            )
            .await
            .unwrap();
            for (id, size, digest) in [
                (refused_id, 9, *blake3::hash(b"NEWNEWNEW").as_bytes()),
                (active_id, 3, digest),
            ] {
                send(
                    id,
                    FrameKind::FileEnd,
                    FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                    crate::protocol::WireFileEnd::new(size, digest)
                        .encode()
                        .unwrap(),
                )
                .await
                .unwrap();
                // The v5.0 sender may pipeline Publish behind FileEnd.
                send(
                    id,
                    FrameKind::FilePublish,
                    FrameFlags::empty(),
                    bytes::Bytes::new(),
                )
                .await
                .unwrap();
            }
            let ready = active.recv().await.unwrap().unwrap();
            assert_eq!(
                ready.frame().kind(),
                FrameKind::FileReady,
                "{:?}",
                ready.frame()
            );
            assert_eq!(
                active.recv().await.unwrap().unwrap().frame().kind(),
                FrameKind::Ack
            );
            let response = refused.recv().await.unwrap().unwrap();
            assert_eq!(
                crate::remote::router::stream_error(response.frame()).unwrap(),
                crate::remote::transfer::file_refusal("too many concurrent PUSH files")
            );
            while let Some(task) = tasks.join_next().await {
                task.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(root.path().join("active")).unwrap(), data);
        assert!(!root.path().join("refused").exists());
        drop(client);
        server.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dequeued_scope_refusal_survives_a_handler_join_with_a_full_writer_queue() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("chosen");
        std::fs::write(&selected, b"OLD").unwrap();
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let config = RouterConfig {
            idle_timeout: None,
            ..RouterConfig::default()
        };
        let (client, server) = tokio::join!(
            ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &selected,
                    source: crate::rooted_fs::operand::SourceShape::Leaf {
                        name: crate::engine::domain::RelativePath::new("chosen").unwrap(),
                    },
                    preview: false,
                    intent: Default::default(),
                },
                config,
            ),
            ServerRemoteSession::accept(sr, sw, config),
        );
        let client = client.unwrap();
        let mut server = server.unwrap();
        let permits = server.sender().hold_outbound_completion();
        let sender = client.sender();
        let mut inbox = sender.open_stream().unwrap();
        let begin = crate::protocol::WireFileBegin::whole(
            crate::remote::path::encode_relative_path(std::path::Path::new("sibling")).unwrap(),
            0,
        );
        sender
            .send(
                Frame::new(
                    FrameKind::FileBegin,
                    FrameFlags::empty(),
                    inbox.stream_id(),
                    begin.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(3), async {
            while !server.has_queued_request() {
                tokio::task::yield_now().await;
            }
            let mut tasks = JoinSet::new();
            let (finish, wait) = tokio::sync::oneshot::channel();
            let (finished, done) = tokio::sync::oneshot::channel();
            tasks.spawn(async move {
                wait.await.unwrap();
                finished.send(()).unwrap();
                Ok(())
            });
            let mut serving = std::pin::pin!(serve_requests(&mut server, &mut tasks, 2));
            // The opener is ready and the only other arm is pending. This poll
            // consumes the opener and then waits for outbound capacity.
            assert!(futures::poll!(&mut serving).is_pending());
            finish.send(()).unwrap();
            done.await.unwrap();
            assert!(futures::poll!(&mut serving).is_pending());
            drop(permits);
            let (result, response) = tokio::join!(serving, inbox.recv());
            assert!(matches!(
                result,
                Err(ServeError::Session(RemoteSessionError::Scope(_)))
            ));
            let response = response.unwrap().unwrap();
            let detail = crate::remote::router::stream_error(response.frame()).unwrap();
            assert!(
                detail.contains("selected operand scope mismatch for FileBegin"),
                "{detail}"
            );
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(selected).unwrap(), b"OLD");
        assert!(!root.path().join("sibling").exists());
    }

    /// Saturate the real router with valid, unadmitted openers after two
    /// streams have Ready. All 130 fit the 256-stream limit, but the 128 queued
    /// openers used to retain every inbound permit and block those uploads.
    #[cfg(unix)]
    #[tokio::test]
    async fn valid_queued_fetch_openers_release_inbound_admission_before_budget_wait() {
        use crate::protocol::{
            SignatureBatch, SignatureBlockSize, WireDeltaFetchRequest, WireFetchCompression,
            WireFileEnd, WireFileFetchRequest, WireSignatureEnd,
        };
        use futures::TryStreamExt;

        let root = tempfile::tempdir().unwrap();
        let data = b"original SOURCE";
        std::fs::write(root.path().join("file"), data).unwrap();
        let config = RouterConfig::default();
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let (client, server) = tokio::join!(
            ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Source {
                    path: root.path(),
                    contents: true,
                    intent: Default::default()
                },
                config
            ),
            ServerRemoteSession::accept(sr, sw, config),
        );
        let client = client.unwrap();
        let mut server = server.unwrap();
        // Establish originals with the serving session's scanner, not an
        // independently opened root or peer-supplied identity authority.
        let rooted = server.scan_handler_rooted().unwrap();
        let source = rooted
            .source_entry_stream(crate::engine::scan::ScanRequest {
                metadata: crate::engine::scan::EntryMetadataRequest {
                    identity: true,
                    ..Default::default()
                },
                respect_gitignore: false,
                ..Default::default()
            })
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let request = WireDeltaFetchRequest {
            source: WireFileFetchRequest::new(
                crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
                source.size,
                *source.identity.unwrap().as_bytes(),
                WireFetchCompression::None,
            ),
            block_size: SignatureBlockSize::new(4096).unwrap(),
            basis_size: 4096,
            basis_identity: [9; 32],
        };
        let handlers = RequestHandlers::new(&server).unwrap();
        let mut tasks = JoinSet::new();
        let mut streams = Vec::new();
        for _ in 0..config.signature_builder_window() {
            let inbox = client.sender().open_stream().unwrap();
            client
                .sender()
                .send(
                    Frame::new(
                        FrameKind::DeltaFetchRequest,
                        FrameFlags::empty(),
                        inbox.stream_id(),
                        request.encode().unwrap(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let incoming = server.next_request().await.unwrap().unwrap();
            spawn_request(&mut tasks, &handlers, incoming).unwrap();
            streams.push(inbox);
        }
        let mut clients = JoinSet::new();
        for mut inbox in streams {
            let sender = client.sender();
            clients.spawn(async move {
                let id = inbox.stream_id();
                sender
                    .send_signature_batch(
                        id,
                        SignatureBatch::decode(bytes::Bytes::from_static(&[0; 20])).unwrap(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                sender
                    .send(
                        Frame::new(
                            FrameKind::SignatureEnd,
                            FrameFlags::empty(),
                            id,
                            WireSignatureEnd::new(4096, 1, [9; 32])
                                .unwrap()
                                .encode()
                                .unwrap(),
                        )
                        .unwrap(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let (metadata, flags) =
                    crate::remote::fetch::receive_metadata(&mut inbox, data.len() as u64, false)
                        .await
                        .map_err(|error| error.to_string())?;
                assert_eq!(metadata.size, data.len() as u64);
                assert_eq!(flags, None);
                let mut received = Vec::new();
                loop {
                    let routed = inbox
                        .recv()
                        .await
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "fetch ended before FileEnd".to_string())?;
                    let frame = routed.frame();
                    match frame.kind() {
                        FrameKind::Data => {
                            assert!(frame.flags().is_empty());
                            received.extend_from_slice(frame.payload());
                        }
                        FrameKind::FileEnd => {
                            assert_eq!(frame.flags(), FrameFlags::FINAL | FrameFlags::ACK_REQUIRED);
                            let end = WireFileEnd::decode(frame.payload()).unwrap();
                            assert_eq!(end.file_size(), data.len() as u64);
                            assert_eq!(end.digest(), *blake3::hash(data).as_bytes());
                            assert_eq!(received, data);
                            drop(routed);
                            crate::remote::fetch::acknowledge_fetch(&sender, id)
                                .await
                                .map_err(|error| error.to_string())?;
                            return Ok::<_, String>(());
                        }
                        kind => panic!("unexpected fetch response: {kind:?}"),
                    }
                }
            });
        }
        let progress = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(result) = clients.join_next().await {
                result.unwrap().unwrap();
            }
            while let Some(result) = tasks.join_next().await {
                check_joined(Some(result)).unwrap();
            }
        })
        .await;
        if progress.is_err() {
            // Wake and join admitted handlers even when demonstrating the old
            // deadlock; never abandon SOURCE owners or transport actors.
            client
                .sender()
                .fail(Arc::new(crate::remote::router::RouterError::SessionFailed(
                    "fetch opener progress deadline".into(),
                )));
            server
                .sender()
                .fail(Arc::new(crate::remote::router::RouterError::SessionFailed(
                    "fetch opener progress deadline".into(),
                )));
            while let Some(result) = clients.join_next().await {
                assert!(result.unwrap().is_err());
            }
            while let Some(result) = tasks.join_next().await {
                assert!(result.unwrap().is_err());
            }
        }
        drop(client);
        server.shutdown().await.unwrap();
        assert!(
            progress.is_ok(),
            "valid queued openers blocked admitted uploads/ACKs"
        );
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), data);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    /// A frame-boundary EOF is orderly only if admitted fetch work has its
    /// commit Ack. Missing or truncated acknowledgements must fail the agent.
    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_completion_requires_ack_before_eof() {
        use crate::protocol::{
            read_frame, write_frame, StreamId, WireFetchCompression, WireFileFetchRequest,
        };
        use futures::TryStreamExt;
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"validated source").unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
            .await
            .unwrap()
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        for ending in ["ack", "missing", "truncated"] {
            let (mut client_io, server_io) = tokio::io::duplex(4096);
            let (server_reader, server_writer) = tokio::io::split(server_io);
            let serving = tokio::spawn(serve_transport(
                server_reader,
                server_writer,
                RouterConfig::default(),
            ));
            let (mut reader, mut writer) = tokio::io::split(&mut client_io);
            crate::remote::client_handshake(
                &mut reader,
                &mut writer,
                &crate::remote::operand::SessionQuery::Source {
                    path: root.path(),
                    contents: true,
                    intent: Default::default(),
                },
            )
            .await
            .unwrap();
            // The actual session, not a separate local observer, owns originals.
            let scan_id = StreamId::new(3);
            write_frame(
                &mut writer,
                &Frame::new(
                    FrameKind::ScanRequest,
                    FrameFlags::empty(),
                    scan_id,
                    crate::protocol::WireScanRequest {
                        scope: crate::protocol::WireScanScope::Tree,
                        respect_gitignore: false,
                        include_git_dir: false,
                        follow_symlinks: false,
                        max_depth: None,
                        unix_mode: false,
                        symlink_target: true,
                        identity: true,
                        hardlink_group: false,
                    }
                    .encode()
                    .unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            loop {
                let frame = read_frame(&mut reader).await.unwrap();
                if frame.kind() == FrameKind::EntryEnd {
                    break;
                }
                assert_eq!(frame.kind(), FrameKind::Entry);
            }
            write_frame(
                &mut writer,
                &Frame::new(
                    FrameKind::Ack,
                    FrameFlags::empty(),
                    scan_id,
                    bytes::Bytes::new(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            let id = StreamId::new(1);
            let request = WireFileFetchRequest::new(
                crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
                source.size,
                *source.identity.unwrap().as_bytes(),
                WireFetchCompression::None,
            );
            write_frame(
                &mut writer,
                &Frame::new(
                    FrameKind::FileFetchRequest,
                    FrameFlags::empty(),
                    id,
                    request.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            let metadata = read_frame(&mut reader).await.unwrap();
            assert_eq!(metadata.kind(), FrameKind::FileMetadata);
            assert_eq!(
                crate::protocol::WireFileMetadata::decode(metadata.payload())
                    .unwrap()
                    .size(),
                source.size
            );
            loop {
                let frame = read_frame(&mut reader).await.unwrap();
                if frame.kind() == FrameKind::FileEnd {
                    break;
                }
                assert_eq!(frame.kind(), FrameKind::Data);
            }
            match ending {
                "ack" => write_frame(
                    &mut writer,
                    &Frame::new(FrameKind::Ack, FrameFlags::empty(), id, bytes::Bytes::new())
                        .unwrap(),
                )
                .await
                .unwrap(),
                "truncated" => writer.write_all(&[0]).await.unwrap(),
                "missing" => {}
                _ => unreachable!(),
            }
            writer.shutdown().await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), serving)
                .await
                .unwrap()
                .unwrap();
            match ending {
                "ack" => result.unwrap(),
                "missing" => assert!(
                    matches!(result, Err(ServeError::Request(_))),
                    "missing commit Ack must fail admitted handler work: {result:?}"
                ),
                "truncated" => assert!(result.is_err(), "truncated Ack cannot become graceful EOF"),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            std::fs::read(root.path().join("file")).unwrap(),
            b"validated source"
        );
        assert_eq!(
            crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
                .await
                .unwrap()
                .entries(Default::default())
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .remove(0)
                .identity,
            source.identity
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_paths_drain_admitted_handlers_and_blocking_work() {
        for cause in ["request", "task", "router", "eof"] {
            let root = tempfile::TempDir::new().unwrap();
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (client_reader, client_writer) = tokio::io::split(client_io);
            let (server_reader, server_writer) = tokio::io::split(server_io);
            let (client, server) = tokio::join!(
                ClientRemoteSession::connect(
                    client_reader,
                    client_writer,
                    crate::remote::operand::SessionQuery::Destination {
                        assume_exclusive_destination: false,
                        path: root.path(),
                        source: crate::rooted_fs::operand::SourceShape::Directory {
                            basename: None
                        },
                        preview: false,
                        intent: Default::default()
                    },
                    RouterConfig::default()
                ),
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default()),
            );
            let client = client.unwrap();
            let mut server = server.unwrap();
            let (qualified, served) = tokio::join!(
                async {
                    let namespace = client
                        .request_handle()
                        .begin_namespace_qualification()
                        .await
                        .unwrap();
                    namespace
                        .qualify(crate::engine::namespace::NamespaceParent::Root)
                        .await
                        .unwrap();
                    namespace
                        .qualify(crate::engine::namespace::NamespaceParent::Directory(
                            crate::engine::domain::RelativePath::new("admitted").unwrap(),
                        ))
                        .await
                        .unwrap();
                    namespace.seal().await.unwrap();
                },
                async {
                    for _ in 0..4 {
                        match server.next_request().await.unwrap().unwrap() {
                            IncomingRequest::NamespaceBegin(incoming) => {
                                let (request, inbox) =
                                    crate::remote::namespace::decode_request(incoming).unwrap();
                                assert_eq!(request, crate::protocol::WireNamespaceRequest::Begin);
                                server.begin_namespace(inbox).await.unwrap();
                            }
                            IncomingRequest::Namespace(incoming) => server
                                .namespace_handler()
                                .unwrap()
                                .serve(incoming)
                                .await
                                .unwrap(),
                            _ => panic!("expected namespace preflight"),
                        }
                    }
                },
            );
            let ((), ()) = (qualified, served);
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
            let rooted = server.scan_handler_rooted().unwrap();
            rooted.pause_mutation_at(
                0,
                crate::rooted_fs::PublicationPause {
                    point: crate::rooted_fs::PublicationPausePoint::AfterAdmission,
                    reached: reached_tx,
                    resume: release_rx,
                },
            );
            let finished = Arc::new(AtomicBool::new(false));
            let worker_finished = Arc::clone(&finished);
            let worker = tokio::task::spawn_blocking(move || {
                let result = rooted.create_directory_blocking(
                    &crate::engine::domain::RelativePath::new("admitted").unwrap(),
                );
                worker_finished.store(true, Ordering::SeqCst);
                result.map(|_| ()).map_err(|error| error.to_string())
            });
            let paused = tokio::time::timeout(Duration::from_secs(5), reached_rx).await;
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { worker.await.map_err(|error| error.to_string())? });
            let mut invalid_stream = None;
            match cause {
                "request" => {
                    tasks.spawn(async { Err("handler failed".to_string()) });
                }
                "task" => {
                    tasks.spawn(async {
                        panic!("handler panicked");
                    });
                }
                "router" => {
                    let inbox = client.sender().open_stream().unwrap();
                    invalid_stream = Some(inbox.stream_id().get());
                    client
                        .sender()
                        .send(
                            Frame::new(
                                FrameKind::Entry,
                                FrameFlags::empty(),
                                inbox.stream_id(),
                                bytes::Bytes::new(),
                            )
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                }
                "eof" => {}
                _ => unreachable!(),
            }
            if cause == "eof" {
                drop(client);
            }
            let mut serving =
                tokio::spawn(async move { serve_requests(&mut server, &mut tasks, 8).await });
            // Returning here would detach the blocking worker and abort its
            // handler, exactly the old error-path JoinSet-drop defect.
            let early = tokio::time::timeout(Duration::from_millis(30), &mut serving).await;
            let draining = early.is_err();
            // Release before assertions; the native gate also bounds failed-test
            // cleanup. Ordinary failure must drain this actual admitted mkdir.
            let _ = release_tx.send(());
            let result = match early {
                Ok(result) => result.unwrap(),
                Err(_) => tokio::time::timeout(Duration::from_secs(1), serving)
                    .await
                    .unwrap()
                    .unwrap(),
            };
            assert!(
                matches!(paused, Ok(Ok(()))),
                "{cause} missed admission gate"
            );
            assert!(draining, "{cause} returned before drainage");
            assert!(finished.load(Ordering::SeqCst));
            assert!(root.path().join("admitted").is_dir());
            match cause {
                "request" => assert!(
                    matches!(result, Err(ServeError::Request(error)) if error == "handler failed")
                ),
                "task" => assert!(matches!(result, Err(ServeError::Task(_)))),
                "router" => assert!(
                    matches!(result, Err(ServeError::Session(RemoteSessionError::Router(error))) if matches!(*error, crate::remote::router::RouterError::InvalidStreamOpen { stream_id, kind: FrameKind::Entry } if Some(stream_id) == invalid_stream))
                ),
                "eof" => assert!(result.is_ok()),
                _ => unreachable!(),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_drain_reports_native_cleanup_and_other_handler_failures() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::AsyncWrite;

        struct CleanupPanicWriter<W> {
            inner: W,
            armed: Arc<AtomicBool>,
        }

        impl<W: AsyncWrite + Unpin> AsyncWrite for CleanupPanicWriter<W> {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.inner).poll_write(cx, bytes)
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        impl<W> Drop for CleanupPanicWriter<W> {
            fn drop(&mut self) {
                assert!(
                    !self.armed.swap(false, Ordering::SeqCst),
                    "transport cleanup panic"
                );
            }
        }

        for cause in ["request", "task", "router"] {
            let root = tempfile::tempdir().unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let rooted = crate::rooted_fs::RootedFs::open(scratch.path().into())
                .await
                .unwrap();
            let mut staged = rooted
                .begin_staged_file_blocking(
                    &crate::engine::domain::RelativePath::new("file").unwrap(),
                )
                .unwrap();
            staged.file_mut().write_all(b"private bytes").unwrap();
            let staging = std::fs::read_dir(scratch.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let contents = staging.join("contents");
            let alias = outside.path().join("foreign-alias");
            std::fs::hard_link(&contents, &alias).unwrap();
            let before = std::fs::metadata(&alias).unwrap();
            assert_eq!(before.nlink(), 2);

            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let cleanup_panic = Arc::new(AtomicBool::new(false));
            let (client, server) = tokio::join!(
                ClientRemoteSession::connect(
                    cr,
                    cw,
                    crate::remote::operand::SessionQuery::Source {
                        path: root.path(),
                        contents: true,
                        intent: Default::default(),
                    },
                    RouterConfig::default(),
                ),
                ServerRemoteSession::accept(
                    sr,
                    CleanupPanicWriter {
                        inner: sw,
                        armed: Arc::clone(&cleanup_panic),
                    },
                    RouterConfig::default()
                ),
            );
            let mut client = client.unwrap();
            let mut server = server.unwrap();
            cleanup_panic.store(true, Ordering::SeqCst);
            let sender = server.sender();
            let panic_sender = sender.clone();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
            let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = reached_tx.send(());
                // A failed assertion must not strand this native owner.
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                let error = staged.abort().unwrap_err();
                let message = error.to_string();
                let _ = cleanup_tx.send(error);
                Err(message)
            });
            let reached = tokio::time::timeout(Duration::from_secs(1), reached_rx).await;
            let mut tasks = JoinSet::<RequestResult>::new();
            tasks.spawn(async move { worker.await.map_err(|error| error.to_string())? });
            tasks.spawn(async move {
                panic_sender.closed().await;
                panic!("draining handler panic");
            });
            match cause {
                "request" => {
                    tasks.spawn(async { Err("first handler failure".into()) });
                }
                "task" => {
                    tasks.spawn(async {
                        panic!("first handler panic");
                    });
                }
                "router" => {
                    let inbox = client.sender().open_stream().unwrap();
                    client
                        .sender()
                        .send(
                            Frame::new(
                                FrameKind::Entry,
                                FrameFlags::empty(),
                                inbox.stream_id(),
                                bytes::Bytes::new(),
                            )
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let mut serving =
                tokio::spawn(async move { serve_requests(&mut server, &mut tasks, 8).await });
            let terminal = tokio::time::timeout(Duration::from_secs(1), sender.closed()).await;
            let early = tokio::time::timeout(Duration::from_millis(30), &mut serving).await;
            let draining = early.is_err();
            let _ = release_tx.send(());
            let result = match early {
                Ok(result) => result.unwrap(),
                Err(_) => tokio::time::timeout(Duration::from_secs(2), serving)
                    .await
                    .unwrap()
                    .unwrap(),
            };
            let cleanup = tokio::time::timeout(Duration::from_secs(1), cleanup_rx)
                .await
                .unwrap()
                .unwrap();
            let _closed = client.shutdown().await;

            assert!(
                matches!(reached, Ok(Ok(()))),
                "{cause}: worker never owned stage"
            );
            assert!(
                terminal.is_ok(),
                "{cause}: first failure did not close admission"
            );
            assert!(draining, "{cause}: returned before native cleanup");
            assert!(matches!(
                cleanup,
                crate::rooted_fs::RootedFsError::StagingAbortFailed { .. }
            ));
            let rendered = result.unwrap_err().to_string();
            let first = match cause {
                "request" => "first handler failure",
                "task" => "first handler panic",
                "router" => "non-opening frame Entry",
                _ => unreachable!(),
            };
            assert_eq!(
                rendered.matches(first).count(),
                1,
                "{cause}: first cause must be reported exactly once: {rendered}"
            );
            assert!(
                rendered.contains(&cleanup.to_string()),
                "{cause}: lost native cleanup: {rendered}"
            );
            assert!(
                rendered.contains("draining handler panic"),
                "{cause}: lost other task failure: {rendered}"
            );
            assert!(
                rendered.contains("transport cleanup panic"),
                "{cause}: lost transport failure: {rendered}"
            );
            assert!(!cleanup_panic.load(Ordering::SeqCst));
            let after = std::fs::metadata(&alias).unwrap();
            assert_eq!(
                (
                    after.dev(),
                    after.ino(),
                    after.nlink(),
                    after.ctime(),
                    after.ctime_nsec()
                ),
                (
                    before.dev(),
                    before.ino(),
                    before.nlink(),
                    before.ctime(),
                    before.ctime_nsec()
                )
            );
            assert_eq!(std::fs::read(&contents).unwrap(), b"private bytes");
            assert!(!scratch.path().join("file").exists());
            assert!(root.path().read_dir().unwrap().next().is_none());
        }
    }

    #[tokio::test]
    async fn dispatch_error_stops_admission_without_mutation() {
        let root = tempfile::TempDir::new().unwrap();
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let serving = tokio::spawn(serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));
        let client = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Source {
                path: root.path(),
                contents: true,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut inbox = client.sender().open_stream().unwrap();
        client
            .sender()
            .send(
                Frame::new(
                    FrameKind::FileBegin,
                    FrameFlags::empty(),
                    inbox.stream_id(),
                    bytes::Bytes::new(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), serving)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(ServeError::Session(RemoteSessionError::OperationMismatch {
                operation: Operation::Pull,
                kind: FrameKind::FileBegin
            }))
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        assert!(tokio::time::timeout(Duration::from_secs(1), inbox.recv())
            .await
            .unwrap()
            .unwrap()
            .is_none());
        assert!(client.sender().open_stream().is_err());
    }
}
