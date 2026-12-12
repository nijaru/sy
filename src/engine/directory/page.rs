//! Siblings share a read turn, not mutation authority. Preparation returns
//! only destination identities. Finalization reads SOURCE again.
use super::*;
use crate::endpoint::execution::EndpointPair;
use crate::endpoint::source_metadata::CapturedMetadata;
use crate::engine::action::Action;
use crate::engine::work::WorkItem;
use crate::rooted_fs::{RootedFs, RootedFsError};
use crate::sync::output::{ItemizeKind, SyncReporter};

async fn observe(
    endpoints: &EndpointPair,
    entries: &[(&RelativePath, EntryIdentity)],
    admission: &PublicationAdmission,
) -> Result<(RootedFs, Vec<CapturedMetadata>)> {
    let EndpointPair::Pull {
        source,
        destination,
    } = endpoints
    else {
        return Err(DirectoryError::InvalidShape);
    };
    let _work = admission
        .admit()
        .map_err(|_| RootedFsError::CommitCancelled)?;
    let root = destination.rooted().await?;
    let observations =
        crate::remote::fetch_page::observe(&source.sender(), source.peer_platform(), entries)
            .await
            .map_err(SourceError::from)?;
    Ok((root, observations))
}

fn publish<T>(
    admission: &PublicationAdmission,
    path: &RelativePath,
    completed: usize,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _work = admission
        .admit()
        .map_err(|_| RootedFsError::CommitCancelled)?;
    operation().map_err(|source| {
        admission.close();
        DirectoryError::PageStopped {
            path: path.clone(),
            completed,
            source: Box::new(source),
        }
    })
}

pub(crate) async fn create_page(
    endpoints: &EndpointPair,
    items: Vec<WorkItem<Action>>,
    admission: Arc<PublicationAdmission>,
    reporter: Option<Arc<SyncReporter>>,
) -> Result<Vec<EntryIdentity>> {
    let mut entries = Vec::with_capacity(items.len());
    let mut creates = Vec::with_capacity(items.len());
    for item in &items {
        let Action::CreateDirectory {
            source,
            destination_path,
            private,
        } = item.action()
        else {
            return Err(DirectoryError::InvalidShape);
        };
        let expected = source
            .identity
            .filter(|_| source.is_directory())
            .ok_or(DirectoryError::InvalidShape)?;
        entries.push((&source.path, expected));
        creates.push((destination_path.clone(), *private));
    }
    let (root, _) = observe(endpoints, &entries, &admission).await?;
    local_workers::run(move |pins| {
        let mut identities = Vec::with_capacity(creates.len());
        for (path, private) in creates {
            let identity = publish(&admission, &path, identities.len(), || {
                create_native(&root, &path, private, pins)
            })?;
            identities.push(identity);
            if let Some(reporter) = &reporter {
                reporter.created(ItemizeKind::Directory, path.as_path(), 0, 0);
            }
        }
        Ok(identities)
    })
    .await
}

pub(crate) async fn finalize_page(
    endpoints: &EndpointPair,
    items: Vec<FinalizeMetadata>,
    admission: Arc<PublicationAdmission>,
) -> Result<()> {
    let mut entries = Vec::with_capacity(items.len());
    for item in &items {
        if !item.preserve_source {
            return Err(DirectoryError::InvalidShape);
        }
        entries.push((&item.source_path, item.source_identity));
    }
    let (root, captures) = observe(endpoints, &entries, &admission).await?;
    local_workers::run(move |pins| {
        for (completed, (metadata, capture)) in items.into_iter().zip(captures).enumerate() {
            publish(&admission, &metadata.path, completed, || {
                finalize_native(
                    &root,
                    &metadata,
                    finalize_target(&metadata)?,
                    Some(capture),
                    pins,
                )
            })?;
        }
        Ok(())
    })
    .await
}
