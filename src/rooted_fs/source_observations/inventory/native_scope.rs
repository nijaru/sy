//! Local admission separates namespace protection from inode-write ownership.
//! Original bindings are validated by their consumers, not by unrelated effects.
use super::*;
use crate::rooted_fs::local_source_effects::{ancestry, namespace_binding::NamespaceEffect};
use crate::rooted_fs::storage_identity::QualifiedLocalView;
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "native_scope_tests.rs"]
mod tests;

/// Unequal mounted views alone cannot exclude nested subvolumes or aliases.
/// Separate storage needs fresh native UUIDs bound to these exact held views;
/// neither separate storage nor a foreign backend closes SOURCE's frontier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EffectDomain {
    Shared,
    ForeignBackend,
    ForeignStorage,
}

impl EffectDomain {
    fn between(source: NativeObjectKey, destination: NativeObjectKey) -> Option<Self> {
        if source.0[..24] == destination.0[..24] {
            Some(Self::Shared)
        } else if source.0[..4] != destination.0[..4] {
            Some(Self::ForeignBackend)
        } else {
            None
        }
    }
}

impl Catalogue {
    pub(super) fn excludes_additional(
        &mut self,
        rooted: &RootedFs,
        exclusion: SourcePolicyCheck,
        source_root: NativeObjectKey,
        domain: EffectDomain,
        #[cfg(target_os = "linux")] target: (RawFd, &OsStr),
    ) -> Result<bool> {
        match exclusion {
            SourcePolicyCheck::None => Ok(true),
            SourcePolicyCheck::OperatorLinks(candidate) => {
                self.excludes_operator_links(rooted, candidate)
            }
            SourcePolicyCheck::DirectoryAncestors(candidate) => {
                if self.scope != Some(SourceRootProtection::Tree) {
                    return Ok(false);
                }
                #[cfg(target_os = "linux")]
                let directory = {
                    let fd = source_observations::operator::directory_at(target.0, target.1)?;
                    if crate::rooted_fs::local_source_effects::native_object::effect_key(
                        fd.as_raw_fd(),
                        None,
                    )? != Some(candidate)
                    {
                        return Ok(false);
                    }
                    fd
                };
                if !self.excludes_operator_ancestors(
                    rooted,
                    candidate,
                    #[cfg(target_os = "linux")]
                    stat_fd(directory.as_raw_fd())?.st_dev,
                )? {
                    return Ok(false);
                }
                // The footprint includes candidate and requires every object
                // in the actual parent's domain. This classification belongs
                // only to this batch; it is not an effect permit or SOURCE ID.
                match domain {
                    EffectDomain::Shared => {
                        #[cfg(target_os = "linux")]
                        {
                            if ancestry::outside_shared_tree(
                                rooted.root_fd.as_raw_fd(),
                                source_root,
                                directory.as_raw_fd(),
                                candidate,
                            )? {
                                return Ok(true);
                            }
                        }
                        ancestry::excludes(rooted.root_fd.as_raw_fd(), source_root, candidate)
                    }
                    // The original operator replay independently checks logical
                    // ancestors even when their storage differs from ROOT.
                    EffectDomain::ForeignBackend | EffectDomain::ForeignStorage => Ok(true),
                }
            }
        }
    }

    pub(super) fn qualify_native_domain(&mut self) -> Result<Option<[u8; 24]>> {
        let (_, root, _) = self.original_at(0)?;
        let Some(root) = root.object_key else {
            return Ok(None);
        };
        let domain: [u8; 24] = root.0[..24].try_into().map_err(|_| invalid())?;
        if self.scope == Some(SourceRootProtection::Tree) {
            // The fresh native mount frontier and physical parent proof cover
            // omitted descendants, not a catalogue membership approximation.
            return Ok(Some(domain));
        }
        for ordinal in 0..self.count {
            let (_, original, _) = self.original_at(ordinal)?;
            if !observation_in_domain(&original, &domain) {
                return Ok(None);
            }
        }
        Ok(Some(domain))
    }
}

fn observation_in_domain(original: &Observation, domain: &[u8; 24]) -> bool {
    let matches =
        |object: Option<NativeObjectKey>| object.is_some_and(|object| object.0[..24] == *domain);
    matches(original.object_key)
        && (!original.followed || matches(original.followed_object_key))
        && original
            .followed_object_key
            .is_none_or(|object| object.0[..24] == *domain)
        && original.resolution.iter().all(|step| {
            matches(match step {
                ResolutionStep::Root(root) => Some(root.object_key),
                ResolutionStep::Entry(entry) => entry.object_key,
            })
        })
}

impl SourceInventory {
    fn qualify_effect_domain(
        &self,
        source: NativeObjectKey,
        parent: RawFd,
        parent_object: NativeObjectKey,
        scope: SourceRootProtection,
    ) -> Result<Option<EffectDomain>> {
        if crate::rooted_fs::local_source_effects::native_object::effect_key(parent, None)?
            != Some(parent_object)
        {
            return Ok(None);
        }
        if let Some(domain) = EffectDomain::between(source, parent_object) {
            return Ok(Some(domain));
        }
        if scope == SourceRootProtection::Tree && source.0[..4] == *b"apfs" {
            // The mount frontier does not enumerate non-mount firmlinks. A
            // TREE such as /usr can contain Data-volume /usr/local without a
            // nested mount. Different APFS UUIDs alone cannot exclude it.
            return Ok(None);
        }
        if object_key(self.rooted.root_fd.as_raw_fd(), None)? != Some(source) {
            return Ok(None);
        }
        let Some(source_view) = QualifiedLocalView::from_fd(self.rooted.root_fd.as_fd())? else {
            return Ok(None);
        };
        // SAFETY: the synchronous admission caller holds the actual parent.
        let parent_fd = unsafe { BorrowedFd::borrow_raw(parent) };
        let Some(parent_view) = QualifiedLocalView::from_fd(parent_fd)? else {
            return Ok(None);
        };
        let (Some(source), Some(destination)) = (
            source_view.canonicalize(&source.0),
            parent_view.canonicalize(&parent_object.0),
        ) else {
            return Ok(None);
        };
        // Equal UUIDs include clones/collisions and nested Btrfs subvolumes:
        // only unequal live storage qualifies, never mount/root/inode numbers.
        Ok((source.storage() != destination.storage()).then_some(EffectDomain::ForeignStorage))
    }

    pub(super) fn excludes_tree_parent(
        &self,
        source_root: NativeObjectKey,
        parent: RawFd,
        parent_object: NativeObjectKey,
    ) -> Result<Option<EffectDomain>> {
        let Some(domain) = self.qualify_effect_domain(
            source_root,
            parent,
            parent_object,
            SourceRootProtection::Tree,
        )?
        else {
            return Ok(None);
        };
        let source = self.rooted.root_fd.as_raw_fd();
        #[cfg(target_os = "linux")]
        let independent = ancestry::excludes_tree_effect(
            source,
            source_root,
            (domain == EffectDomain::Shared).then_some((parent, parent_object)),
        )?;
        #[cfg(not(target_os = "linux"))]
        let independent = ancestry::single_view(source, source_root)?
            && (domain != EffectDomain::Shared
                || ancestry::excludes_matching(parent, parent_object, |ancestor| {
                    Ok(ancestor.may_alias(source_root))
                })?);
        if !independent {
            return Ok(None);
        }
        // On the qualified Linux backends, foreign storage/backends enter this
        // TREE through a mount. The fresh frontier refuses even pruned mounts.
        Ok(Some(domain))
    }

    pub(in crate::rooted_fs) fn excludes_native_effect_blocking(
        &self,
        parent: RawFd,
        name: &OsStr,
        objects: &[NativeObjectKey],
        additional: SourcePolicyCheck,
    ) -> Result<bool> {
        let Some(parent_object) = objects.first().copied() else {
            return self.with_original_batch(|_, _| Ok(false));
        };
        let namespace = NamespaceEffect {
            parent: parent_object,
            name,
        };
        self.with_original_batch_closing(
            |c, root| {
                let Some(domain) = self.native_domain else {
                    return Ok(false);
                };
                // A parent cannot lend its qualification to a named mount target
                // or to an object held through another native view.
                if objects
                    .iter()
                    .any(|object| object.0[..24] != parent_object.0[..24])
                {
                    return Ok(false);
                }
                let root = root.object_key.ok_or_else(invalid)?;
                if root.0[..24] != domain {
                    return Err(invalid().into());
                }
                let effect_domain = match c.scope.ok_or_else(invalid)? {
                    SourceRootProtection::Tree => {
                        // TREE following cannot escape ROOT; external selected FILEs
                        // use the separate branch below. Original membership is not
                        // a destination permission or a relocated-subtree catalogue.
                        if objects[1..].iter().any(|object| object.may_alias(root)) {
                            return Ok(false);
                        }
                        let Some(domain) =
                            self.excludes_tree_parent(root, parent, parent_object)?
                        else {
                            return Ok(false);
                        };
                        domain
                    }
                    SourceRootProtection::SelectedLeafAnchor => {
                        if self.count != 2 {
                            return Ok(false);
                        }
                        let Some(domain) = self.qualify_effect_domain(
                            root,
                            parent,
                            parent_object,
                            SourceRootProtection::SelectedLeafAnchor,
                        )?
                        else {
                            return Ok(false);
                        };
                        let (_, selected, _) = c.original_at(1)?;
                        if !namespace.excludes_name(
                            self.rooted.root_fd.as_raw_fd(),
                            root,
                            &selected.name,
                        )? || objects[1..].iter().any(|object| {
                            [selected.object_key, selected.followed_object_key]
                                .into_iter()
                                .flatten()
                                .any(|source| source.may_alias(*object))
                        }) {
                            return Ok(false);
                        }
                        domain
                    }
                };
                c.excludes_additional(
                    &self.rooted,
                    additional,
                    root,
                    effect_domain,
                    #[cfg(target_os = "linux")]
                    (parent, name),
                )
            },
            |owner, rooted, qualified| {
                if qualified {
                    // Namespace replay also validates every original operator step.
                    // Do both jobs here instead of replaying the same tape again.
                    owner
                        .active()?
                        .excludes_operator_namespace(rooted, namespace)
                } else {
                    if rooted.source_path_continuity {
                        owner.validate_original_bindings(rooted)?;
                    }
                    Ok(false)
                }
            },
        )
    }
}
