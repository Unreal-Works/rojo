use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Context;
use memofs::Vfs;
use rbx_dom_weak::{types::Ref, WeakDom};

use crate::{
    project::Project,
    serve_session::ServeSession,
    snapshot::{InstigatingSource, InstanceWithMeta, RojoTree},
    snapshot_middleware::Middleware,
};

use super::{
    descendants, get_best_middleware, get_property_filter, is_valid_path, name_for_inst,
    FsSnapshot, SyncbackData, SyncbackSnapshot,
};

pub struct LiveSyncbackRequest {
    pub instance_id: Option<Ref>,
    pub parent_id: Option<Ref>,
    pub parent_path: Vec<String>,
    pub name: String,
    pub old_name: Option<String>,
    pub dom: WeakDom,
}

pub struct LiveRemoveRequest {
    pub instance_id: Option<Ref>,
    pub parent_id: Option<Ref>,
    pub parent_path: Vec<String>,
    pub name: String,
}

/// Sync a single changed or newly added instance from Studio back to disk
/// using Rojo's project mapping, middleware selection, and syncback rules.
///
/// Returns the target filesystem path when the instance maps to a Rojo source
/// file or directory, or `Ok(None)` when the instance is outside the project.
pub fn syncback_live_instance(
    session: &ServeSession,
    mut req: LiveSyncbackRequest,
) -> anyhow::Result<Option<PathBuf>> {
    let new_root_ref = match req.dom.root().children().first().copied() {
        Some(child_ref) => child_ref,
        None => anyhow::bail!("serialized payload for '{}' contained no instances", req.name),
    };

    let project = session.root_project();
    let vfs = session.vfs();
    let project_path = project.folder_location();
    let ignore_patterns = project
        .syncback_rules
        .as_ref()
        .map(|rules| rules.compile_globs())
        .transpose()?;

    for referent in descendants(&req.dom, new_root_ref) {
        let inst = req.dom.get_by_ref_mut(referent).unwrap();
        if let Some(filter) = get_property_filter(project, inst) {
            for prop in filter {
                inst.properties.remove(&prop);
            }
        }
    }

    let old_tree = session.tree();
    let lookup_name = req.old_name.as_deref().unwrap_or(&req.name);
    let parent_ref = resolve_parent_ref(&old_tree, req.parent_id, &req.parent_path);
    let old_ref = resolve_old_ref(&old_tree, req.instance_id, parent_ref, lookup_name);

    let (target_path, forced_middleware, rename_from) = if let Some(old_ref) = old_ref {
        let old_inst = old_tree.get_instance(old_ref).unwrap();
        let Some(existing_path) = resolve_source_path(old_inst) else {
            return Ok(None);
        };
        if is_project_file(&existing_path) {
            return Ok(None);
        }

        let is_project_node = matches!(
            old_inst.metadata().instigating_source,
            Some(InstigatingSource::ProjectNode { .. })
        );
        let is_renamed = req
            .old_name
            .as_deref()
            .is_some_and(|old| old != req.name.as_str())
            || old_inst.name() != req.name.as_str();

        if is_renamed && !is_project_node {
            let parent_dir = match existing_path.parent() {
                Some(parent) => parent,
                None => return Ok(None),
            };
            let new_inst = req.dom.get_by_ref(new_root_ref).unwrap();
            let temp_data = SyncbackData {
                vfs,
                old_tree: &old_tree,
                new_tree: &req.dom,
                project,
            };
            let temp_snap = SyncbackSnapshot {
                data: temp_data,
                old: Some(old_ref),
                new: new_root_ref,
                path: existing_path.clone(),
                middleware: resolve_existing_middleware(vfs, project, old_inst, &existing_path),
            };
            let middleware = get_best_middleware(&temp_snap);
            let new_file_name = name_for_inst(middleware, new_inst, None)?;
            let new_path = parent_dir.join(new_file_name.as_ref());
            let old_to_remove = (new_path != existing_path).then_some(existing_path);
            (new_path, Some(middleware), old_to_remove)
        } else {
            let mw = resolve_existing_middleware(vfs, project, old_inst, &existing_path);
            (existing_path, mw, None)
        }
    } else {
        let Some(parent_ref) = parent_ref else {
            return Ok(None);
        };
        let parent_inst = old_tree.get_instance(parent_ref).unwrap();
        let Some(parent_dir) = resolve_source_path(parent_inst).filter(|p| p.is_dir()) else {
            return Ok(None);
        };

        let new_inst = req.dom.get_by_ref(new_root_ref).unwrap();
        let temp_data = SyncbackData {
            vfs,
            old_tree: &old_tree,
            new_tree: &req.dom,
            project,
        };
        let temp_snap = SyncbackSnapshot {
            data: temp_data,
            old: None,
            new: new_root_ref,
            path: parent_dir.clone(),
            middleware: None,
        };
        let middleware = get_best_middleware(&temp_snap);
        let file_name = name_for_inst(middleware, new_inst, None)?;
        (parent_dir.join(file_name.as_ref()), Some(middleware), None)
    };

    if !is_valid_path(&ignore_patterns, project_path, &target_path) {
        return Ok(None);
    }

    let inst_path = {
        let mut parts = req.parent_path.clone();
        parts.push(req.name.clone());
        parts.join("/")
    };
    if is_ignored_tree(project, &inst_path) {
        return Ok(None);
    }

    let syncback_data = SyncbackData {
        vfs,
        old_tree: &old_tree,
        new_tree: &req.dom,
        project,
    };

    let mut queue = vec![SyncbackSnapshot {
        data: syncback_data,
        old: old_ref,
        new: new_root_ref,
        path: target_path.clone(),
        middleware: forced_middleware,
    }];

    let mut fs_snapshot = FsSnapshot::new();

    while let Some(snapshot) = queue.pop() {
        if let Some(old_ref) = snapshot.old {
            let old_inst = old_tree.get_instance(old_ref).unwrap();
            if resolve_source_path(old_inst).is_none() {
                continue;
            }
        }
        let current_inst_path = snapshot.get_new_inst_path(snapshot.new);
        if !is_valid_path(&ignore_patterns, project_path, &snapshot.path) {
            continue;
        }
        if is_ignored_tree(project, &current_inst_path) {
            continue;
        }

        let middleware = get_best_middleware(&snapshot);
        if matches!(middleware, Middleware::Json | Middleware::Toml | Middleware::Project) {
            continue;
        }

        let result = middleware
            .syncback(&snapshot)
            .with_context(|| format!("failed to syncback {current_inst_path}"))?;

        for removed in &result.removed_children {
            let Some(removed_path) = resolve_source_path(*removed) else {
                continue;
            };
            if is_project_file(&removed_path)
                || matches!(
                    removed.metadata().instigating_source,
                    Some(InstigatingSource::ProjectNode { .. })
                )
            {
                continue;
            }
            if !is_valid_path(&ignore_patterns, project_path, &removed_path) {
                continue;
            }
            let removed_inst_path = snapshot.get_old_inst_path(removed.id());
            if is_ignored_tree(project, &removed_inst_path) {
                continue;
            }
            if removed_path.is_dir() {
                fs_snapshot.remove_dir(removed_path);
            } else {
                fs_snapshot.remove_file(removed_path);
            }
        }

        fs_snapshot.merge_with_filter(result.fs_snapshot, |path| {
            !is_project_file(path) && is_valid_path(&ignore_patterns, project_path, path)
        });
        queue.extend(result.children);
    }

    if let Some(old_path) = rename_from {
        if !is_project_file(&old_path) && is_valid_path(&ignore_patterns, project_path, &old_path) {
            if old_path.is_dir() {
                fs_snapshot.remove_dir(old_path);
            } else {
                fs_snapshot.remove_file(old_path);
            }
        }
    }

    drop(old_tree);
    let _ = write_snapshot_if_changed(&fs_snapshot, project_path, vfs)?;
    Ok(Some(target_path))
}

/// Remove the filesystem entry backing a deleted Rojo-mapped instance.
///
/// Project-file roots (`$path` nodes in `default.project.json`), project files
/// themselves, and ignored paths are never deleted.
pub fn syncback_live_remove(
    session: &ServeSession,
    req: LiveRemoveRequest,
) -> anyhow::Result<Option<PathBuf>> {
    let project = session.root_project();
    let project_path = project.folder_location();
    let ignore_patterns = project
        .syncback_rules
        .as_ref()
        .map(|rules| rules.compile_globs())
        .transpose()?;

    let old_tree = session.tree();
    let parent_ref = resolve_parent_ref(&old_tree, req.parent_id, &req.parent_path);
    let Some(old_ref) = resolve_old_ref(&old_tree, req.instance_id, parent_ref, &req.name) else {
        return Ok(None);
    };
    let old_inst = old_tree.get_instance(old_ref).unwrap();

    if matches!(
        old_inst.metadata().instigating_source,
        Some(InstigatingSource::ProjectNode { .. })
    ) {
        return Ok(None);
    }

    let Some(path) = resolve_source_path(old_inst) else {
        return Ok(None);
    };
    if is_project_file(&path) || !is_valid_path(&ignore_patterns, project_path, &path) {
        return Ok(None);
    }

    let inst_path = {
        let mut parts = req.parent_path;
        parts.push(req.name);
        parts.join("/")
    };
    if is_ignored_tree(project, &inst_path) {
        return Ok(None);
    }

    drop(old_tree);

    if !path.exists() {
        return Ok(None);
    }

    let mut lock = session.vfs().lock();
    if path.is_dir() {
        lock.remove_dir_all(&path)?;
    } else {
        lock.remove_file(&path)?;
    }
    drop(lock);

    Ok(Some(path))
}

fn resolve_parent_ref(
    tree: &RojoTree,
    parent_id: Option<Ref>,
    parent_path: &[String],
) -> Option<Ref> {
    if let Some(id) = parent_id {
        if tree.get_instance(id).is_some() {
            return Some(id);
        }
    }

    let mut current = tree.get_root_id();
    for segment in parent_path {
        let inst = tree.get_instance(current)?;
        let next = inst.children().iter().copied().find(|child_id| {
            tree.get_instance(*child_id)
                .is_some_and(|child| child.name() == segment.as_str())
        })?;
        current = next;
    }

    Some(current)
}

fn resolve_old_ref(
    tree: &RojoTree,
    instance_id: Option<Ref>,
    parent_ref: Option<Ref>,
    name: &str,
) -> Option<Ref> {
    if let Some(id) = instance_id {
        if tree.get_instance(id).is_some() {
            return Some(id);
        }
    }

    let parent_id = parent_ref?;
    let parent = tree.get_instance(parent_id)?;
    parent.children().iter().copied().find(|child_id| {
        tree.get_instance(*child_id)
            .is_some_and(|child| child.name() == name)
    })
}

fn resolve_existing_middleware(
    vfs: &Vfs,
    project: &Project,
    inst: InstanceWithMeta<'_>,
    existing_path: &Path,
) -> Option<Middleware> {
    if let Some(mw) = inst.metadata().middleware {
        return Some(mw);
    }
    Middleware::middleware_for_path(vfs, &project.sync_rules, existing_path)
        .ok()
        .flatten()
}

fn resolve_source_path(inst: InstanceWithMeta<'_>) -> Option<PathBuf> {
    match inst.metadata().instigating_source.as_ref() {
        Some(InstigatingSource::Path(path)) => Some(path.clone()),
        Some(InstigatingSource::ProjectNode { .. }) => {
            inst.metadata().relevant_paths.first().cloned()
        }
        None => None,
    }
}

fn is_project_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".project.json"))
}

fn is_ignored_tree(project: &Project, inst_path: &str) -> bool {
    project
        .syncback_rules
        .as_ref()
        .is_some_and(|rules| {
            rules
                .ignore_trees
                .iter()
                .any(|ignored| inst_path.starts_with(ignored.as_str()))
        })
}

fn write_snapshot_if_changed(
    snapshot: &FsSnapshot,
    base_path: &Path,
    vfs: &Vfs,
) -> anyhow::Result<bool> {
    let mut changed = false;
    let mut lock = vfs.lock();

    for dir_path in snapshot.added_dirs() {
        let full_path = base_path.join(dir_path);
        if !full_path.exists() {
            lock.create_dir_all(&full_path)?;
            changed = true;
        }
    }

    for (path, contents) in snapshot.added_files_with_contents() {
        let full_path = base_path.join(path);
        let identical = fs::read(&full_path)
            .map(|existing| existing == *contents)
            .unwrap_or(false);
        if identical {
            continue;
        }
        if let Some(parent) = full_path.parent() {
            if !parent.exists() {
                lock.create_dir_all(parent)?;
            }
        }
        lock.write(&full_path, contents)?;
        changed = true;
    }

    for dir_path in snapshot.removed_dirs() {
        let full_path = base_path.join(dir_path);
        if full_path.exists() {
            lock.remove_dir_all(&full_path)?;
            changed = true;
        }
    }

    for path in snapshot.removed_files() {
        let full_path = base_path.join(path);
        if full_path.exists() {
            lock.remove_file(&full_path)?;
            changed = true;
        }
    }

    Ok(changed)
}
