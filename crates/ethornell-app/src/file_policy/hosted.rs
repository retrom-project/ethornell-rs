//! Policy roots handed over by the host, for targets without directory
//! descriptors: the web page passes the picked game folder as
//! [`ResourceFiles`] (read in place, never copied), the consoles their game
//! directory. User data lives in memory and every change goes to
//! [`UserStore`], which the host persists. Names resolve as
//! in the Unix policy: `bgi-resource/` and `bgi-user/` select a root, a bare
//! name tries the user root and then the resource root, and components match
//! ignoring ASCII case.
use super::{
    EphemeralScratchTracker, FilePolicy, PolicyMetadata, WriterLock, is_runtime_metadata_path,
    normalize_overlay_roots, relative, user_data_alias,
};
use ethornell_archive::{ArchiveSource, OverlayLayerInput, OverlayLooseFile, OverlayLooseSource};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// The picked game folder.
pub trait ResourceFiles: Send + Sync {
    /// Every file below the root: `/`-separated path and byte length.
    fn list(&self) -> Vec<(String, u64)>;
    fn open(&self, path: &str) -> io::Result<Box<dyn ArchiveSource>>;
}

/// Receives every change to user data, so the page can persist it.
pub trait UserStore: Send + Sync {
    /// `None` deletes the file.
    fn persist(&self, path: &str, bytes: Option<&[u8]>);

    /// Report an optional cache write separately from required save writes.
    fn persist_cache(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.persist(path, Some(bytes));
        Ok(())
    }
}

struct Backend {
    resources: Arc<dyn ResourceFiles>,
    store: Arc<dyn UserStore>,
    initial_user_files: Mutex<Vec<(String, Vec<u8>)>>,
}

static BACKEND: OnceLock<Backend> = OnceLock::new();

/// Installs the roots of this page's session (first call wins);
/// `user_files` are the saves the page restored from its storage.
pub fn install(
    resources: Arc<dyn ResourceFiles>,
    store: Arc<dyn UserStore>,
    user_files: Vec<(String, Vec<u8>)>,
) {
    let _ = BACKEND.set(Backend {
        resources,
        store,
        initial_user_files: Mutex::new(user_files),
    });
}

const USER_FILE_LIMIT: u64 = 64 * 1024 * 1024;

fn fold(path: &str) -> String {
    path.to_ascii_lowercase()
}

/// A tree of files keyed by folded path; directories are implied by files
/// and may also exist on their own (user roots create empty ones).
#[derive(Default)]
struct Tree<F> {
    files: BTreeMap<String, (String, F)>,
    dirs: BTreeMap<String, String>,
}

impl<F> Tree<F> {
    fn insert(&mut self, path: &str, file: F) {
        let mut parent = String::new();
        let parts = path.split('/').collect::<Vec<_>>();
        for part in &parts[..parts.len() - 1] {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(part);
            self.dirs
                .entry(fold(&parent))
                .or_insert_with(|| parent.clone());
        }
        self.files.insert(fold(path), (path.to_string(), file));
    }

    fn is_dir(&self, key: &str) -> bool {
        key.is_empty() || self.dirs.contains_key(key)
    }

    /// `(relative name, is_dir)` below `dir`, sorted by folded name as the
    /// Unix walk does; `recursive` includes every depth.
    fn children(&self, dir: &str, recursive: bool) -> Vec<(String, bool)> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let strip = |actual: &str| actual.get(prefix.len()..).map(str::to_string);
        let mut out = Vec::new();
        let entries = self
            .dirs
            .iter()
            .map(|(key, actual)| (key, actual, true))
            .chain(
                self.files
                    .iter()
                    .map(|(key, (actual, _))| (key, actual, false)),
            );
        for (key, actual, is_dir) in entries {
            if !key.starts_with(&prefix) || key.len() == prefix.len() {
                continue;
            }
            let rest = &key[prefix.len()..];
            if !recursive && rest.contains('/') {
                continue;
            }
            if let Some(name) = strip(actual) {
                out.push((name, is_dir));
            }
        }
        out.sort_by_key(|(name, _)| fold(name));
        out
    }
}

#[derive(Default)]
struct HostedUserState {
    tree: Tree<Vec<u8>>,
    scratch: EphemeralScratchTracker,
}

pub(crate) struct HostedRoots {
    resources: Arc<dyn ResourceFiles>,
    store: Arc<dyn UserStore>,
    /// Virtual resource tree with active overlay files layered onto root paths.
    /// Value is `(actual_backing_path_for_resources_open, byte_len)`.
    resource_tree: Tree<(String, u64)>,
    /// Base (non-metadata) resource files: `(actual_path, byte_len)`.
    base_files: Vec<(String, u64)>,
    /// Ordered overlay layers: `(overlay_root, Vec<(relative_path, actual_backing_path, byte_len)>)`.
    overlay_layers: Vec<(String, Vec<(String, String, u64)>)>,
    user: Mutex<HostedUserState>,
}

impl std::fmt::Debug for HostedRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostedRoots")
    }
}

#[derive(Clone, Copy)]
enum Root {
    Resource,
    User,
}

/// A checked relative name as a folded key ("" is the root).
fn key_of(name: &str) -> io::Result<String> {
    let path = relative(name).ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?;
    let parts = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(fold(&parts.join("/")))
}

fn not_found() -> io::Error {
    io::Error::from(io::ErrorKind::NotFound)
}

impl HostedRoots {
    fn metadata_in(&self, root: Root, key: &str) -> Option<PolicyMetadata> {
        match root {
            Root::Resource => {
                if let Some((_, (_, len))) = self.resource_tree.files.get(key) {
                    return Some(PolicyMetadata {
                        is_dir: false,
                        len: *len,
                        readonly: true,
                    });
                }
                self.resource_tree.is_dir(key).then_some(PolicyMetadata {
                    is_dir: true,
                    len: 0,
                    readonly: true,
                })
            }
            Root::User => {
                let state = self.user.lock().ok()?;
                if let Some((_, bytes)) = state.tree.files.get(key) {
                    return Some(PolicyMetadata {
                        is_dir: false,
                        len: bytes.len() as u64,
                        readonly: false,
                    });
                }
                state.tree.is_dir(key).then_some(PolicyMetadata {
                    is_dir: true,
                    len: 0,
                    readonly: false,
                })
            }
        }
    }

    fn read_in(&self, root: Root, key: &str, limit: u64) -> io::Result<Vec<u8>> {
        let budget = || io::Error::new(io::ErrorKind::InvalidData, "file budget exceeded");
        match root {
            Root::Resource => {
                let (_, (backing, len)) = self.resource_tree.files.get(key).ok_or_else(not_found)?;
                if *len > limit {
                    return Err(budget());
                }
                let mut bytes = Vec::new();
                self.resources
                    .open(backing)?
                    .take(limit + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > limit {
                    return Err(budget());
                }
                Ok(bytes)
            }
            Root::User => {
                let state = self
                    .user
                    .lock()
                    .map_err(|_| io::Error::other("user tree"))?;
                let (_, bytes) = state.tree.files.get(key).ok_or_else(not_found)?;
                if bytes.len() as u64 > limit {
                    return Err(budget());
                }
                Ok(bytes.clone())
            }
        }
    }

    fn resolve_user_alias(&self, name: &str) -> String {
        let aliased = user_data_alias(name);
        if let Some(rest) = aliased.strip_prefix("bgi-resource/") {
            let first = rest.split('/').next().unwrap_or("");
            if !first.is_empty()
                && first != "."
                && first != ".."
                && !first.starts_with('.')
                && self.metadata_in(Root::Resource, &fold(first)).is_none()
                && self
                    .user
                    .lock()
                    .ok()
                    .is_some_and(|state| state.tree.is_dir(&fold(first)))
            {
                return format!("bgi-user/{rest}");
            }
        }
        aliased
    }

    /// The user-root name for a write: never the resource root, and with
    /// its parent directory present (created when `create`).
    fn user_target(&self, name: &str, create: bool) -> io::Result<(String, String)> {
        let normalized = self.resolve_user_alias(name);
        if normalized.starts_with("bgi-resource/") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let rest = normalized.strip_prefix("bgi-user/").unwrap_or(&normalized);
        let key = key_of(rest)?;
        if key.is_empty() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut state = self
            .user
            .lock()
            .map_err(|_| io::Error::other("user tree"))?;
        let tree = &mut state.tree;
        // Keep the spelling of existing components; new ones as given.
        let given = rest.replace('\\', "/");
        let parts = given
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect::<Vec<_>>();
        let leaf_of = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
        let mut actual = Vec::new();
        let mut prefix = String::new();
        for (index, part) in parts.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(&fold(part));
            if index + 1 == parts.len() {
                let existing = tree
                    .files
                    .get(&prefix)
                    .map(|(path, _)| path)
                    .or(tree.dirs.get(&prefix));
                actual.push(existing.map_or_else(|| part.to_string(), |path| leaf_of(path)));
            } else if let Some(dir) = tree.dirs.get(&prefix) {
                actual.push(leaf_of(dir));
            } else if create {
                actual.push(part.to_string());
                tree.dirs.insert(prefix.clone(), actual.join("/"));
            } else {
                return Err(not_found());
            }
        }
        Ok((key, actual.join("/")))
    }

    fn walk(&self, root: Root, dir: &str, recursive: bool) -> io::Result<Vec<(String, bool)>> {
        match root {
            Root::Resource => {
                if !self.resource_tree.is_dir(dir) {
                    return Err(not_found());
                }
                Ok(self.resource_tree.children(dir, recursive))
            }
            Root::User => {
                let state = self
                    .user
                    .lock()
                    .map_err(|_| io::Error::other("user tree"))?;
                if !state.tree.is_dir(dir) {
                    return Err(not_found());
                }
                Ok(state.tree.children(dir, recursive))
            }
        }
    }
}

impl FilePolicy {
    pub fn new(resource: &Path, user: &Path) -> io::Result<Self> {
        Self::new_with_overlays(resource, user, &[])
    }
    pub fn new_with_overlays(
        resource: &Path,
        user: &Path,
        overlay_roots: &[String],
    ) -> io::Result<Self> {
        let overlay_roots = normalize_overlay_roots(overlay_roots)?;
        let backend = BACKEND.get().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "host_policy:101:0 no hosted file roots",
            )
        })?;
        let listed = backend.resources.list();
        let mut resource_tree = Tree::default();
        let mut base_files = Vec::new();
        for (path, len) in &listed {
            if key_of(path).is_ok() && !is_runtime_metadata_path(path) {
                resource_tree.insert(path, (path.clone(), *len));
                base_files.push((path.clone(), *len));
            }
        }
        let mut overlay_layers: Vec<(String, Vec<(String, String, u64)>)> =
            Vec::with_capacity(overlay_roots.len());
        for overlay in &overlay_roots {
            let prefix_lower = format!("{}/", fold(overlay));
            let mut entries = Vec::new();
            for (path, len) in &listed {
                let normalized = path.replace('\\', "/");
                if fold(&normalized).starts_with(&prefix_lower) {
                    let rel = &normalized[prefix_lower.len()..];
                    if !rel.is_empty() && key_of(rel).is_ok() {
                        entries.push((rel.to_string(), path.clone(), *len));
                    }
                }
            }
            entries.sort_by(|a, b| fold(&a.0).cmp(&fold(&b.0)));
            overlay_layers.push((overlay.clone(), entries));
        }
        // Layer overlay files onto the logical root tree (lowest priority first so
        // earlier overlay_roots win over later ones and over base root files).
        for (_, entries) in overlay_layers.iter().rev() {
            for (rel, backing, len) in entries {
                resource_tree.insert(rel, (backing.clone(), *len));
            }
        }
        let mut user_tree = Tree::default();
        let initial = std::mem::take(&mut *backend.initial_user_files.lock().unwrap());
        for (path, bytes) in initial {
            if key_of(&path).is_ok() {
                user_tree.insert(&path, bytes);
            }
        }
        Ok(Self {
            resource: resource.to_path_buf(),
            user: user.to_path_buf(),
            hosted: Arc::new(HostedRoots {
                resources: backend.resources.clone(),
                store: backend.store.clone(),
                resource_tree,
                base_files,
                overlay_layers,
                user: Mutex::new(HostedUserState {
                    tree: user_tree,
                    scratch: EphemeralScratchTracker::default(),
                }),
            }),
        })
    }
    pub fn lock_writer(&self) -> io::Result<WriterLock> {
        Ok(())
    }
    pub fn validate_resource_tree(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn open_manager_with_encoding(
        &self,
        encoding: &'static encoding_rs::Encoding,
    ) -> ethornell_core::Result<ethornell_archive::ResourceManager> {
        use std::io::{Seek, SeekFrom};
        struct HostedOverlayLooseSource(Arc<dyn ResourceFiles>);
        impl std::fmt::Debug for HostedOverlayLooseSource {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("HostedOverlayLooseSource")
            }
        }
        impl OverlayLooseSource for HostedOverlayLooseSource {
            fn open(&self, source_key: &str) -> io::Result<Box<dyn ArchiveSource>> {
                self.0.open(source_key)
            }
        }
        let loose_source: Arc<dyn OverlayLooseSource> =
            Arc::new(HostedOverlayLooseSource(self.hosted.resources.clone()));

        let mut overlays = Vec::with_capacity(self.hosted.overlay_layers.len());
        for (overlay_root, entries) in &self.hosted.overlay_layers {
            let mut layer_archives = Vec::new();
            let mut loose_files = Vec::new();
            let overlay_root_path = self.resource.join(overlay_root);
            for (rel, backing, len) in entries {
                if *len >= 12 && rel.to_ascii_lowercase().ends_with(".arc") {
                    let mut source = self.hosted.resources.open(backing)?;
                    let mut header = [0u8; 12];
                    source.read_exact(&mut header)?;
                    if ethornell_archive::detect_archive_format_from_bytes(&header)
                        != ethornell_archive::ArchiveFormat::Unknown
                    {
                        source.seek(SeekFrom::Start(0))?;
                        layer_archives.push((overlay_root_path.join(rel), source));
                        continue;
                    }
                }
                loose_files.push(OverlayLooseFile {
                    relative_path: rel.clone(),
                    source_key: backing.clone(),
                    byte_len: *len,
                });
            }
            layer_archives.sort_by(|a, b| a.0.cmp(&b.0));
            overlays.push(OverlayLayerInput {
                root_path: overlay_root_path,
                loose_files,
                loose_source: Arc::clone(&loose_source),
                archives: layer_archives,
            });
        }

        let mut base_files = Vec::new();
        for (actual, len) in &self.hosted.base_files {
            if *len < 12 {
                continue;
            }
            let mut source = self.hosted.resources.open(actual)?;
            let mut header = [0u8; 12];
            source.read_exact(&mut header)?;
            if ethornell_archive::detect_archive_format_from_bytes(&header)
                == ethornell_archive::ArchiveFormat::Unknown
            {
                continue;
            }
            source.seek(SeekFrom::Start(0))?;
            base_files.push((self.resource.join(actual), source));
        }
        base_files.sort_by(|a, b| a.0.cmp(&b.0));
        ethornell_archive::ResourceManager::from_authorized_sources_with_overlays_and_encoding(
            self.resource.clone(),
            overlays,
            base_files,
            ethornell_archive::ResourceBudget::android(),
            encoding,
        )
    }
    pub fn read_resource(&self, name: &str, limit: u64) -> io::Result<Vec<u8>> {
        let normalized = name.replace('\\', "/");
        if normalized.starts_with("bgi-user/") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let key = key_of(
            normalized
                .strip_prefix("bgi-resource/")
                .unwrap_or(&normalized),
        )?;
        self.hosted.read_in(Root::Resource, &key, limit)
    }
    pub fn metadata(&self, name: &str) -> Option<PolicyMetadata> {
        let normalized = name.replace('\\', "/");
        if let Some(rest) = normalized.strip_prefix("bgi-user/") {
            return self.hosted.metadata_in(Root::User, &key_of(rest).ok()?);
        }
        if let Some(rest) = normalized.strip_prefix("bgi-resource/") {
            return self.hosted.metadata_in(Root::Resource, &key_of(rest).ok()?);
        }
        let key = key_of(&normalized).ok()?;
        self.hosted
            .metadata_in(Root::User, &key)
            .or_else(|| self.hosted.metadata_in(Root::Resource, &key))
    }
    pub(crate) fn resolve_user_alias(&self, name: &str) -> String {
        self.hosted.resolve_user_alias(name)
    }
    pub fn user_metadata(&self, name: &str) -> Option<PolicyMetadata> {
        self.metadata(&self.resolve_user_alias(name))
    }
    pub fn enumerate_user(
        &self,
        pattern: &str,
        recursive: bool,
        max_count: usize,
        directories: bool,
    ) -> io::Result<Vec<String>> {
        self.enumerate(
            &self.resolve_user_alias(pattern),
            recursive,
            max_count,
            directories,
        )
    }
    pub fn read_loose(&self, name: &str) -> io::Result<Vec<u8>> {
        let normalized = name.replace('\\', "/");
        if let Some(rest) = normalized.strip_prefix("bgi-resource/") {
            return self
                .hosted
                .read_in(Root::Resource, &key_of(rest)?, 256 * 1024 * 1024);
        }
        if let Some(rest) = normalized.strip_prefix("bgi-user/") {
            return self
                .hosted
                .read_in(Root::User, &key_of(rest)?, USER_FILE_LIMIT);
        }
        let key = key_of(&normalized)?;
        match self.hosted.read_in(Root::User, &key, USER_FILE_LIMIT) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.hosted.read_in(Root::Resource, &key, 256 * 1024 * 1024)
            }
            other => other,
        }
    }
    pub fn enumerate(
        &self,
        pattern: &str,
        recursive: bool,
        max_count: usize,
        directories: bool,
    ) -> io::Result<Vec<String>> {
        let normalized = pattern.replace('\\', "/");
        let (root, name) = if let Some(name) = normalized.strip_prefix("bgi-resource/") {
            (Root::Resource, name)
        } else {
            (
                Root::User,
                normalized.strip_prefix("bgi-user/").unwrap_or(&normalized),
            )
        };
        let path =
            relative(name).ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?;
        let parent = path.parent().unwrap_or(Path::new(""));
        let wildcard = path.file_name().and_then(|p| p.to_str()).unwrap_or("*");
        let dir = key_of(&parent.to_string_lossy())?;
        let limit = if max_count == 0 {
            10_000
        } else {
            max_count.clamp(1, 10_000)
        };
        Ok(self
            .hosted
            .walk(root, &dir, recursive)?
            .into_iter()
            .filter(|(name, is_dir)| {
                let leaf = name.rsplit('/').next().unwrap_or(name);
                *is_dir == directories
                    && !fold(leaf).starts_with(".ethornell-")
                    && crate::windows_wildcard_matches(wildcard, leaf)
            })
            .take(limit)
            .map(|(name, _)| name.replace('/', "\\"))
            .collect())
    }
    pub fn create_directory(&self, name: &str) -> io::Result<()> {
        let resolved = self.resolve_user_alias(name);
        let target = if let Some(rest) = resolved.strip_prefix("bgi-resource/") {
            let trimmed = rest.trim_end_matches('/');
            if !trimmed.is_empty()
                && !trimmed.contains('/')
                && !trimmed.starts_with('.')
                && relative(trimmed).is_some()
                && self
                    .hosted
                    .metadata_in(Root::Resource, &fold(trimmed))
                    .is_none()
            {
                format!("bgi-user/{trimmed}")
            } else {
                resolved
            }
        } else {
            resolved
        };
        let (key, actual) = self.hosted.user_target(&target, false)?;
        let mut state = self
            .hosted
            .user
            .lock()
            .map_err(|_| io::Error::other("user tree"))?;
        if state.tree.files.contains_key(&key) || state.tree.dirs.contains_key(&key) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        state.tree.dirs.insert(key, actual);
        Ok(())
    }
    pub fn probe_writable(&self, name: &str) -> io::Result<()> {
        let normalized = self.resolve_user_alias(name);
        if name.replace('\\', "/").starts_with("bgi-resource/")
            && normalized.starts_with("bgi-user/")
        {
            // As on Unix: materialize the user-side UserData directory.
            let marker = format!("{}/.probe-parent", normalized.trim_end_matches('/'));
            self.hosted.user_target(&marker, true)?;
        }
        if normalized.starts_with("bgi-resource/") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let key = key_of(normalized.strip_prefix("bgi-user/").unwrap_or(&normalized))?;
        let state = self
            .hosted
            .user
            .lock()
            .map_err(|_| io::Error::other("user tree"))?;
        if state.tree.is_dir(&key) {
            Ok(())
        } else {
            Err(not_found())
        }
    }
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (from_key, from_actual) = self.hosted.user_target(from, false)?;
        let (to_key, to_actual) = self.hosted.user_target(to, true)?;
        let (persist_to_bytes, from_ephemeral) = {
            let mut state = self
                .hosted
                .user
                .lock()
                .map_err(|_| io::Error::other("user tree"))?;
            let (_, bytes) = state.tree.files.remove(&from_key).ok_or_else(not_found)?;
            let from_ephemeral = state.scratch.is_ephemeral(&from_key);
            let to_ephemeral = state.scratch.is_ephemeral(&to_key);
            let persist_to_bytes = (!to_ephemeral).then(|| bytes.clone());
            state.tree.files.insert(to_key, (to_actual.clone(), bytes));
            (persist_to_bytes, from_ephemeral)
        };
        if !from_ephemeral {
            self.hosted.store.persist(&from_actual, None);
        }
        if let Some(bytes) = persist_to_bytes {
            self.hosted.store.persist(&to_actual, Some(&bytes));
        }
        Ok(())
    }
    pub fn delete(&self, name: &str) -> io::Result<()> {
        let normalized = self.hosted.resolve_user_alias(name);
        if normalized.starts_with("bgi-resource/") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let rest = normalized.strip_prefix("bgi-user/").unwrap_or(&normalized);
        let key = key_of(rest)?;
        if key.is_empty() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let (actual, ephemeral) = {
            let mut state = self
                .hosted
                .user
                .lock()
                .map_err(|_| io::Error::other("user tree"))?;
            let removed = state.tree.files.remove(&key);
            state.scratch.observe_delete(&key, removed.is_some());
            let Some((actual, _)) = removed else {
                return Err(not_found());
            };
            let ephemeral = state.scratch.is_known_ephemeral(&key);
            (actual, ephemeral)
        };
        if !ephemeral {
            self.hosted.store.persist(&actual, None);
        }
        Ok(())
    }
    pub fn read_user(&self, name: &str) -> io::Result<Vec<u8>> {
        let (key, _) = self.hosted.user_target(name, false)?;
        self.hosted.read_in(Root::User, &key, USER_FILE_LIMIT)
    }
    pub fn atomic_write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.write_user_file(name, bytes, |store, path| {
            store.persist(path, Some(bytes));
            Ok(())
        })
    }

    pub(crate) fn write_profile_cache(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.write_user_file(name, bytes, |store, path| store.persist_cache(path, bytes))
    }

    fn write_user_file(
        &self,
        name: &str,
        bytes: &[u8],
        persist: impl FnOnce(&dyn UserStore, &str) -> io::Result<()>,
    ) -> io::Result<()> {
        if bytes.len() as u64 > USER_FILE_LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "save too large"));
        }
        let (key, actual) = self.hosted.user_target(name, true)?;
        let ephemeral = {
            let mut state = self
                .hosted
                .user
                .lock()
                .map_err(|_| io::Error::other("user tree"))?;
            if state.tree.dirs.contains_key(&key) {
                return Err(io::Error::from(io::ErrorKind::IsADirectory));
            }
            state.scratch.is_ephemeral(&key)
        };
        if !ephemeral {
            persist(self.hosted.store.as_ref(), &actual)?;
        }
        let mut state = self
            .hosted
            .user
            .lock()
            .map_err(|_| io::Error::other("user tree"))?;
        if state.tree.dirs.contains_key(&key) {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }
        state
            .tree
            .files
            .insert(key, (actual, bytes.to_vec()));
        Ok(())
    }
}
