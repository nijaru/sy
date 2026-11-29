//! Owned endpoint placement for one engine run. These owners retain the actual
//! native descriptors or connected session; borrowed roles perform the I/O.
use super::connected::{ConnectedDestination, ConnectedSource};
use super::destination::Destination;
use super::local::LocalEndpoint;
use super::source::Source;
use super::source_root::SourceRoot;
use crate::engine::domain::{Entry, RelativePath};
use crate::remote::runtime::ClientRemoteHandle;
use crate::rooted_fs::operand::BoundDestination;
use std::sync::Arc;

pub struct NativeDestination {
    endpoint: LocalEndpoint,
    selected_name: Option<RelativePath>,
}

impl From<LocalEndpoint> for NativeDestination {
    fn from(endpoint: LocalEndpoint) -> Self {
        Self::new(endpoint, None)
    }
}

impl From<std::path::PathBuf> for NativeDestination {
    fn from(path: std::path::PathBuf) -> Self {
        LocalEndpoint::new(path).into()
    }
}

impl From<BoundDestination> for NativeDestination {
    fn from(binding: BoundDestination) -> Self {
        Self {
            endpoint: LocalEndpoint::new(binding.root.path().to_path_buf())
                .with_destination_authority(binding.root),
            selected_name: binding.name,
        }
    }
}

impl NativeDestination {
    pub fn new(endpoint: LocalEndpoint, selected_name: Option<RelativePath>) -> Self {
        Self {
            endpoint,
            selected_name,
        }
    }

    pub(crate) fn endpoint(&self) -> &LocalEndpoint {
        &self.endpoint
    }

    pub(crate) async fn rooted(&self) -> crate::rooted_fs::Result<crate::rooted_fs::RootedFs> {
        let rooted = self.endpoint.rooted_fs(false).await?;
        self.endpoint.validate_completion().await?;
        Ok(rooted.as_ref().clone())
    }

    pub(crate) fn accepts_create(&self, path: &RelativePath) -> bool {
        self.selected_name.as_ref().is_none_or(|name| name == path)
    }

    pub(crate) async fn acquire(&self) -> crate::rooted_fs::Result<()> {
        self.endpoint.rooted_fs(true).await?;
        self.endpoint.validate_completion().await
    }

    pub(crate) async fn copied_root_presence(&self) -> crate::rooted_fs::Result<Option<bool>> {
        use crate::rooted_fs::operand::DestinationRoot;
        let binding = self.endpoint.destination_authority().await?;
        Ok(binding
            .is_copied_root()
            .then_some(matches!(binding, DestinationRoot::Present(_))))
    }

    pub(crate) async fn prepare_copied_root(
        &self,
        access: Option<crate::rooted_fs::DirectoryAccess>,
    ) -> crate::rooted_fs::Result<()> {
        self.endpoint.prepare_copied_root(access).await
    }

    pub(crate) async fn entries(
        &mut self,
        request: crate::engine::scan::ScanRequest,
    ) -> Result<
        (
            Arc<dyn crate::engine::namespace::NamespaceQualification>,
            crate::engine::reconcile::EntryStream,
        ),
        crate::error::SyncError,
    > {
        let (endpoint, namespace) = self.endpoint.clone().with_namespace_qualification().await?;
        self.endpoint = endpoint;
        if matches!(
            self.endpoint
                .destination_authority()
                .await
                .map_err(super::local::map_rooted_fs_error)?,
            crate::rooted_fs::operand::DestinationRoot::Pending(_)
        ) {
            return Ok((
                namespace,
                crate::engine::reconcile::EntryStream::new(futures::stream::empty()),
            ));
        }
        let rooted = self
            .rooted()
            .await
            .map_err(super::local::map_rooted_fs_error)?;
        let entries = match &self.selected_name {
            Some(name) => rooted.selected_entry_stream(name.clone(), request),
            None => rooted.entry_stream(request),
        };
        Ok((namespace, entries))
    }

    pub(crate) async fn content_hash(
        &self,
        entry: Entry,
    ) -> Result<[u8; 32], super::existing::ExistingDestinationError> {
        let fingerprint =
            super::existing::fingerprint(self.rooted().await?, entry, Default::default()).await?;
        self.rooted().await?;
        Ok(fingerprint.content)
    }
}

/// Only the three supported placements can be constructed. There is no
/// connected-to-connected mode and no implicit SOURCE removal capability.
pub enum EndpointPair {
    Local {
        source: SourceRoot,
        destination: NativeDestination,
    },
    Push {
        source: SourceRoot,
        destination: ClientRemoteHandle,
    },
    Pull {
        source: ClientRemoteHandle,
        destination: NativeDestination,
    },
}

impl EndpointPair {
    pub(crate) fn bind_run(self, run: &Arc<super::publication::PublicationAdmission>) -> Self {
        match self {
            Self::Local {
                source,
                mut destination,
            } => {
                destination.endpoint = destination.endpoint.with_run_admission(Arc::clone(run));
                Self::Local {
                    source: source.with_run_admission(Arc::clone(run)),
                    destination,
                }
            }
            Self::Push {
                source,
                destination,
            } => Self::Push {
                source: source.with_run_admission(Arc::clone(run)),
                destination,
            },
            Self::Pull {
                source,
                mut destination,
            } => {
                destination.endpoint = destination
                    .endpoint
                    .with_publication_admission(source.sender().publication_admission())
                    .with_run_admission(Arc::clone(run));
                Self::Pull {
                    source,
                    destination,
                }
            }
        }
    }

    pub(crate) fn source(&self) -> Source<'_> {
        match self {
            Self::Local { source, .. } | Self::Push { source, .. } => Source::Native(source),
            Self::Pull { source, .. } => Source::Connected(ConnectedSource { remote: source }),
        }
    }

    pub(crate) fn destination(&self) -> Destination<'_> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                Destination::Native(destination.endpoint())
            }
            Self::Push { destination, .. } => Destination::Connected(ConnectedDestination {
                remote: destination,
            }),
        }
    }

    pub(crate) fn native_source(&self) -> Option<&SourceRoot> {
        match self {
            Self::Local { source, .. } | Self::Push { source, .. } => Some(source),
            Self::Pull { .. } => None,
        }
    }

    pub(crate) fn native_destination(&self) -> Option<&NativeDestination> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => Some(destination),
            Self::Push { .. } => None,
        }
    }

    pub(crate) fn native_destination_mut(&mut self) -> Option<&mut NativeDestination> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => Some(destination),
            Self::Push { .. } => None,
        }
    }

    pub(crate) fn remote(&self) -> Option<&ClientRemoteHandle> {
        match self {
            Self::Push { destination, .. } => Some(destination),
            Self::Pull { source, .. } => Some(source),
            Self::Local { .. } => None,
        }
    }

    pub(crate) fn network_writes(&self) -> u32 {
        u32::from(self.remote().is_some())
    }

    pub(crate) fn destination_admission(&self) -> Arc<super::publication::PublicationAdmission> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                destination.endpoint.publication_admission()
            }
            Self::Push { destination, .. } => destination.sender().publication_admission(),
        }
    }

    pub(crate) async fn validate_destination(&self) -> crate::rooted_fs::Result<()> {
        if let Some(native) = self.native_destination() {
            native.rooted().await?;
        }
        Ok(())
    }

    pub(crate) async fn validate_completion(&self) -> crate::rooted_fs::Result<()> {
        if let Some(native) = self.native_destination() {
            native.endpoint.validate_completion().await?;
        }
        Ok(())
    }

    pub(crate) async fn fingerprint_destination(
        &self,
        entry: &Entry,
        options: super::existing::FingerprintOptions,
    ) -> Result<super::existing::ExistingFingerprint, super::destination::DestinationError> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                super::existing::fingerprint(destination.rooted().await?, entry.clone(), options)
                    .await
                    .map_err(Into::into)
            }
            Self::Push { destination, .. } => destination
                .existing_fingerprint(entry, options)
                .await
                .map_err(crate::remote::runtime::RemoteSessionError::from)
                .map_err(Into::into),
        }
    }

    pub(crate) async fn revalidate_existing(
        &self,
        entry: &Entry,
        identity: crate::engine::domain::EntryIdentity,
    ) -> Result<[u8; 32], super::destination::DestinationError> {
        Ok(match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                let rooted = destination.rooted().await?;
                let entry = entry.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_retired_destination_blocking(
                        &entry.path,
                        entry.kind,
                        identity,
                    )?;
                    rooted.entry_binding_blocking(&entry.path)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))??
            }
            Self::Push { destination, .. } => {
                destination
                    .revalidate_existing_destination(&entry.path, identity)
                    .await?
            }
        })
    }

    pub(crate) async fn revalidate_publication(
        &self,
        receipt: &super::receipt::PublishedDestinationReceipt,
    ) -> Result<(), super::destination::DestinationError> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                let rooted = destination.rooted().await?;
                let receipt = receipt.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    receipt.revalidate_destination_blocking(&rooted)?;
                    rooted.verify_root_path_blocking()?;
                    Ok::<_, super::destination::DestinationError>(())
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))??;
            }
            Self::Push { destination, .. } => {
                let proof = receipt.publication()?;
                destination.revalidate_publication(proof).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn revalidate_removal(
        &self,
        source: &SourceRoot,
        proof: crate::engine::source_removals::SourceDestinationProof,
    ) -> std::io::Result<()> {
        match self {
            Self::Local { destination, .. } | Self::Pull { destination, .. } => {
                let destination = destination.rooted().await.map_err(std::io::Error::other)?;
                let source = source.rooted();
                tokio::task::spawn_blocking(move || {
                    proof.revalidate_local_blocking(&source, &destination)
                })
                .await
                .map_err(std::io::Error::other)?
            }
            Self::Push { destination, .. } => match proof {
                crate::engine::source_removals::SourceDestinationProof::Published(proof) => {
                    destination
                        .revalidate_publication(&proof)
                        .await
                        .map_err(std::io::Error::other)
                }
                crate::engine::source_removals::SourceDestinationProof::Existing {
                    path,
                    identity,
                    ..
                } => destination
                    .revalidate_existing_destination(&path, identity)
                    .await
                    .map(|_| ())
                    .map_err(std::io::Error::other),
            },
        }
    }
}
