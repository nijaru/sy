//! Completed-plan checks, not effect leases or another source catalogue.
//! Each declaration is checked through its original destination authority.
//! Native admission repeats the local proof against the actual held objects.
use super::*;
use std::sync::Mutex;

#[derive(Clone, Copy)]
pub(crate) enum EffectRoot {
    Main,
    Backup,
}

/// A pending root can only be completed by the batch that declared it.
#[derive(Clone)]
pub(in crate::rooted_fs) struct DeclarationScope(Arc<()>);

impl DeclarationScope {
    pub(in crate::rooted_fs) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(crate) struct EffectPreflight {
    effects: LocalSourceEffects,
    scope: DeclarationScope,
    state: Arc<Mutex<State>>,
}

struct State {
    main: operand::DestinationRoot,
    backup: Option<std::result::Result<operand::DestinationRoot, Arc<RootedFsError>>>,
    collecting: bool,
}

impl State {
    fn root(&self, root: EffectRoot) -> Result<operand::DestinationRoot> {
        if matches!(root, EffectRoot::Main) {
            return Ok(self.main.clone());
        }
        match self.backup.as_ref().ok_or_else(invalid)? {
            Ok(root) => Ok(root.clone()),
            Err(error) => Err(RootedFsError::BackupRootCapture(Arc::clone(error))),
        }
    }
}

fn invalid() -> RootedFsError {
    std::io::Error::other("LOCAL effect preflight is not collecting").into()
}

impl EffectPreflight {
    pub(crate) async fn new(
        effects: &LocalSourceEffects,
        main: &operand::DestinationRoot,
        backup: Option<&backup::BackupRoot>,
    ) -> Result<Self> {
        Ok(Self {
            effects: effects.clone(),
            scope: DeclarationScope(Arc::new(())),
            state: Arc::new(Mutex::new(State {
                main: main.clone(),
                // An unused backup root is not an effect. Preserve acquisition
                // failure without retrying its spelling or rejecting a no-op.
                backup: backup.map(|root| root.original().map_err(Arc::new)),
                collecting: true,
            })),
        })
    }

    pub(crate) async fn declare(
        &self,
        root: EffectRoot,
        path: RelativePath,
        kind: SourceEffectKind,
    ) -> Result<()> {
        let state = Arc::clone(&self.state);
        let effects = self.effects.clone();
        let scope = self.scope.clone();
        tokio::task::spawn_blocking(move || {
            let mut state = state.lock().map_err(|_| invalid())?;
            if !state.collecting {
                return Err(invalid());
            }
            // Any failure makes this preflight terminal; no prefix of a failed
            // declaration set may materialize a pending root.
            state.collecting = false;
            effects.validate_lifetime_blocking()?;
            let destination = state.root(root)?;
            let validate = |effect: SourceEffect<'_>| effects.admit_native_effect_blocking(effect);
            match destination {
                operand::DestinationRoot::Present(rooted) => {
                    rooted.verify_root_path_blocking()?;
                    rooted.with_declared_source_effect_blocking(path.as_path(), kind, validate)?;
                }
                operand::DestinationRoot::Pending(pending) => {
                    pending.with_declared_source_effect_blocking(
                        &effects,
                        &scope,
                        path.as_path(),
                        kind,
                        validate,
                    )?;
                }
            }
            state.collecting = true;
            Ok(())
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    pub(crate) async fn finish(self) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let mut state = self.state.lock().map_err(|_| invalid())?;
            if !state.collecting {
                return Err(invalid());
            }
            state.collecting = false;
            self.effects.validate_lifetime_blocking()?;
            for root in std::iter::once(&state.main)
                .chain(state.backup.as_ref().and_then(|root| root.as_ref().ok()))
            {
                if let operand::DestinationRoot::Pending(pending) = root {
                    pending.complete_source_effects(&self.effects, &self.scope)?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
