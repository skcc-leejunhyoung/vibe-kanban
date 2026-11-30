//! Execution-owned discovery and immutable snapshots. The sidecar is the source
//! of truth; JsonPatch persistence and a mounted chat/diff view are not required.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use executors::{
    executors::{SubagentLiveHandle, codex::Codex},
    logs::{
        ActionType, FileChange, NormalizedEntry, NormalizedEntryType, SubagentControlTarget,
        ToolStatus,
        artifacts::{
            ArtifactBundle, ArtifactCandidate, ArtifactList, ArtifactReference, ArtifactResource,
            ArtifactStatus, decode_file_reference, entry_candidates, markdown_candidates,
            static_references,
        },
    },
};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    file::{FileError, FileService},
    filesystem_watcher::{
        ARTIFACT_SKIP_DIRS, FilesystemWatcherError, WatcherComponents, artifact_watcher,
    },
    subagent_transcript,
};

pub const MAX_FILE_BYTES: u64 = 90 * 1024 * 1024;
const MAX_EXECUTION_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ARTIFACTS: usize = 256;
/// Live updates give up on a slower watcher setup; completion still refreshes
/// every output.
const WATCHER_SETUP_LIMIT: Duration = Duration::from_secs(30);
// ponytail: serialize rare legacy recovery; use per-execution locks if
// concurrent history recovery becomes a measured bottleneck.
pub static RECOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ObservedSubagent {
    target: SubagentControlTarget,
    terminal: bool,
    saved_terminal: bool,
    last_read: Option<Instant>,
    content_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// Work done by an observer, so tests can show what a tick actually touched.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct IoCounts {
    events: usize,
    snapshots: usize,
    bundles: usize,
    writes: usize,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    metadata.is_file().then(|| Stamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Paths whose events can change a dependency, even one that does not exist
/// yet: as written (a symlink may be replaced) and as resolved.
fn dependency_paths(path: &Path) -> Vec<PathBuf> {
    let mut written = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                written.pop();
            }
            Component::CurDir => {}
            component => written.push(component),
        }
    }
    let resolved = dunce::canonicalize(&written).ok().or_else(|| {
        let parent = dunce::canonicalize(written.parent()?).ok()?;
        Some(parent.join(written.file_name()?))
    });
    match resolved {
        Some(resolved) if resolved != written => vec![written, resolved],
        _ => vec![written],
    }
}

/// The artifact watcher reports nothing below these directories.
fn watcher_skips(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .ok()
        .and_then(Path::parent)
        .is_some_and(|dir| {
            dir.components().any(|part| {
                ARTIFACT_SKIP_DIRS
                    .iter()
                    .any(|name| part.as_os_str() == *name)
            })
        })
}

pub fn directory(session_id: Uuid, execution_id: Uuid) -> PathBuf {
    utils::execution_logs::process_log_file_path(session_id, execution_id)
        .with_extension("artifacts")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub version: u32,
    pub workspace_id: Uuid,
    pub session_id: Uuid,
    pub execution_id: Uuid,
    pub list: ArtifactList,
    pub bundles: BTreeMap<String, ArtifactBundle>,
    /// Child entry bindings survive a missing CLI transcript, including files
    /// also referenced by the parent or another child (one snapshot per file).
    #[serde(default)]
    pub transcripts: BTreeMap<String, BTreeMap<String, u32>>,
}

pub async fn load(session_id: Uuid, execution_id: Uuid) -> Result<Option<ArtifactManifest>> {
    let path = directory(session_id, execution_id).join("manifest.json");
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let manifest: ArtifactManifest = serde_json::from_slice(&bytes)?;
    if manifest.version != 1
        || manifest.session_id != session_id
        || manifest.execution_id != execution_id
    {
        bail!("Invalid artifact manifest scope or version");
    }
    Ok(Some(manifest))
}

/// Attachment lines handed in from outside the transcript (a Drawer note the
/// agent wrote through `vk drawer`) wait here until the execution's observer
/// drains them on its next tick, or until a finished execution is reopened.
pub fn requests_directory(session_id: Uuid, execution_id: Uuid) -> PathBuf {
    directory(session_id, execution_id).join("requests")
}

/// Queue markdown whose `vibe-artifact` lines should join the execution's
/// manifest. Returns at once; see [`ArtifactObserver::register_text`].
pub async fn queue_registration(session_id: Uuid, execution_id: Uuid, text: &str) -> Result<()> {
    let dir = requests_directory(session_id, execution_id);
    tokio::fs::create_dir_all(&dir).await?;
    atomic_write(&dir.join(format!("{}.md", Uuid::new_v4())), text.as_bytes()).await
}

pub async fn has_pending_registrations(session_id: Uuid, execution_id: Uuid) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(requests_directory(session_id, execution_id)).await
    else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.path().extension().is_some_and(|ext| ext == "md") {
            return true;
        }
    }
    false
}

/// What a registration did: workspace-relative paths now in the manifest and
/// attachment lines whose file could not be found under the workspace.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Registration {
    pub files: Vec<String>,
    pub missing: Vec<String>,
}

/// Register queued attachment lines (and `text`, if given) into a finished
/// execution's manifest. A live execution must not be touched here: its
/// observer owns the manifest and drains the queue itself, so this returns
/// `None` when the manifest is still open.
#[allow(clippy::too_many_arguments)]
pub async fn register(
    root: PathBuf,
    working_dir: PathBuf,
    workspace_id: Uuid,
    session_id: Uuid,
    execution_id: Uuid,
    file_service: FileService,
    text: Option<&str>,
) -> Result<Option<Registration>> {
    let root = dunce::canonicalize(&root).unwrap_or(root);
    let working_dir = dunce::canonicalize(&working_dir).unwrap_or(working_dir);
    let manifest = match load(session_id, execution_id).await? {
        Some(manifest) if manifest.workspace_id != workspace_id => {
            bail!("Cannot register into another workspace's execution")
        }
        Some(manifest) if !manifest.list.complete => return Ok(None),
        Some(manifest) => manifest,
        // No observer ever ran for this execution (not a coding turn): start a
        // closed manifest so the note's attachments still have a home.
        None => ArtifactManifest {
            version: 1,
            workspace_id,
            session_id,
            execution_id,
            list: ArtifactList {
                artifacts: Vec::new(),
                complete: true,
                warnings: Vec::new(),
            },
            bundles: BTreeMap::new(),
            transcripts: BTreeMap::new(),
        },
    };
    let mut observer =
        ArtifactObserver::attach(root, working_dir, manifest, file_service, false).await?;
    let mut outcome = observer.drain_requests().await;
    if let Some(text) = text {
        let direct = observer.register_text(text);
        outcome.files.extend(direct.files);
        outcome.missing.extend(direct.missing);
    }
    observer.flush_pending(true).await?;
    outcome.files.sort();
    outcome.files.dedup();
    outcome.missing.sort();
    outcome.missing.dedup();
    Ok(Some(outcome))
}

/// After a restart, retain only bytes that were actually persisted. A missing
/// finalizer must never turn today's workspace content into yesterday's output.
pub async fn seal_interrupted(manifest: &mut ArtifactManifest) -> Result<()> {
    manifest.list.complete = true;
    manifest.list.warnings.push(
        "Execution ended without a final snapshot; showing the last preserved version".into(),
    );
    for artifact in &mut manifest.list.artifacts {
        if artifact.status == ArtifactStatus::Preparing {
            artifact.status = ArtifactStatus::Error;
            artifact.error = Some("Final content was not preserved".into());
        }
    }
    atomic_write(
        &directory(manifest.session_id, manifest.execution_id).join("manifest.json"),
        &serde_json::to_vec(manifest)?,
    )
    .await
}

/// Absolute paths are accepted only under this workspace. Every reference is
/// canonicalized, including the session working directory and symlink targets,
/// so `..` may name a sibling of the working directory such as the scratch
/// folder but never anything outside the workspace.
pub fn resolve_path(root: &Path, working_dir: &Path, path: &str) -> Result<PathBuf> {
    if path.contains('\0')
        || path.contains('\\')
        || path.contains("://")
        || path.starts_with("data:")
    {
        bail!("Unsupported file reference");
    }
    let root = dunce::canonicalize(root)?;
    let working_dir = dunce::canonicalize(working_dir)?;
    if !working_dir.starts_with(&root) {
        bail!("Working directory is outside workspace");
    }
    let path = dunce::canonicalize(working_dir.join(path))?;
    if !path.starts_with(&root) {
        bail!("File is outside workspace");
    }
    if !path.is_file() {
        bail!("Not a regular file");
    }
    Ok(path)
}

/// `base.join(path)` resolved as the OS would as far as it exists, so symlinks
/// (dangling ones fail) and a `..` after them are followed; only the part not
/// written yet is taken as written.
fn resolve_existing(base: &Path, path: &Path) -> Result<PathBuf> {
    let mut resolved = base.to_path_buf();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => resolved.push(component),
        }
        if std::fs::symlink_metadata(&resolved).is_ok() {
            resolved = dunce::canonicalize(&resolved)?;
        }
    }
    Ok(resolved)
}

pub fn resolve_reference(root: &Path, working_dir: &Path, path: &str) -> Result<PathBuf> {
    if let Ok(path) = resolve_path(root, working_dir, path) {
        return Ok(path);
    }
    if path.contains('\0')
        || path.contains('\\')
        || path.contains("://")
        || path.contains(':') && !Path::new(path).is_absolute()
    {
        bail!("Unsupported file reference");
    }
    // Preserve a missing reference without granting access. A deleted
    // checkout keeps its references for replay under the same rule.
    let root = resolve_existing(Path::new(""), root)?;
    let working_dir = resolve_existing(Path::new(""), working_dir)?;
    let candidate = resolve_existing(&working_dir, Path::new(path))?;
    if candidate == root {
        bail!("Not a regular file");
    }
    if !candidate.starts_with(&root) {
        bail!("File is outside workspace");
    }
    Ok(candidate)
}

fn read_stable(root: &Path, path: &Path) -> Result<Vec<u8>> {
    let canonical = resolve_path(root, root, path.to_str().context("Invalid file name")?)?;
    let before = stamp(&canonical).context("Not a regular file")?;
    if before.len > MAX_FILE_BYTES {
        bail!("File exceeds 90 MiB snapshot limit");
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A replacement with a symlink/FIFO must neither escape nor block the
        // execution finalizer before the post-open identity checks below.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&canonical)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("Not a regular file");
    }
    let mut data = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_FILE_BYTES {
        bail!("File exceeds 90 MiB snapshot limit");
    }
    // Recheck after reading as writers may replace the file or an ancestor.
    if resolve_path(root, root, path.to_str().unwrap_or_default())? != canonical
        || stamp(&canonical).as_ref() != Some(&before)
        || data.len() as u64 != before.len
    {
        bail!("File is still changing");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = std::fs::metadata(&canonical)?;
        if metadata.dev() != current.dev() || metadata.ino() != current.ino() {
            bail!("File changed while reading");
        }
    }
    Ok(data)
}

fn mime(path: &str) -> String {
    match Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mmd" | "mermaid" => "text/vnd.mermaid".to_string(),
        "md" | "markdown" => "text/markdown".to_string(),
        _ => mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
    }
}

pub fn is_office(mime: &str) -> bool {
    mime.starts_with("application/vnd.openxmlformats-officedocument.")
        || mime.starts_with("application/vnd.oasis.opendocument.")
        || matches!(
            mime,
            "application/msword"
                | "application/vnd.ms-excel"
                | "application/vnd.ms-powerpoint"
                | "application/rtf"
                | "text/rtf"
        )
}

pub fn is_document(mime: &str) -> bool {
    mime == "application/pdf" || is_office(mime)
}

// ponytail: one conversion at a time; per-call profiles allow parallel runs
// if office attachments ever become frequent enough to matter.
static OFFICE_CONVERSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs the first installed candidate. `NotFound` moves on to the next path
/// because launchd and ssh sessions rarely carry the Homebrew PATH.
async fn run_first(
    candidates: &[&str],
    args: &[std::ffi::OsString],
    timeout: Duration,
) -> Result<Option<std::process::Output>> {
    for binary in candidates {
        let mut command = tokio::process::Command::new(binary);
        command.args(args).kill_on_drop(true);
        match tokio::time::timeout(timeout, command.output()).await {
            Ok(Ok(output)) => return Ok(Some(output)),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => bail!("{binary} timed out"),
        }
    }
    Ok(None)
}

/// LibreOffice import/export in a private profile so a running GUI instance
/// cannot swallow the request. A missing binary only disables the preview.
async fn soffice_convert(bytes: &[u8], name: &str, target: &str) -> Result<Vec<u8>> {
    const CANDIDATES: [&str; 5] = [
        "soffice",
        "/opt/homebrew/bin/soffice",
        "/Applications/LibreOffice.app/Contents/MacOS/soffice",
        "/usr/lib/libreoffice/program/soffice",
        "C:\\Program Files\\LibreOffice\\program\\soffice.exe",
    ];
    let _guard = OFFICE_CONVERSION.lock().await;
    let dir = tempfile::tempdir()?;
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("bin");
    let input = dir.path().join(format!("input.{extension}"));
    tokio::fs::write(&input, bytes).await?;
    let profile = url::Url::from_directory_path(dir.path().join("profile"))
        .map_err(|()| anyhow::anyhow!("Invalid conversion directory"))?;
    let args = [
        std::ffi::OsString::from(format!("-env:UserInstallation={profile}")),
        "--headless".into(),
        "--norestore".into(),
        "--convert-to".into(),
        target.into(),
        "--outdir".into(),
        dir.path().into(),
        input.as_os_str().into(),
    ];
    let output = run_first(&CANDIDATES, &args, Duration::from_secs(120))
        .await?
        .ok_or_else(|| anyhow::anyhow!("LibreOffice (soffice) is not installed"))?;
    tokio::fs::read(dir.path().join(format!("input.{target}")))
        .await
        .with_context(|| {
            format!(
                "LibreOffice could not convert this document: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })
}

/// Office documents preview through the browser's native PDF viewer.
pub async fn office_to_pdf(bytes: &[u8], name: &str) -> Result<Vec<u8>> {
    soffice_convert(bytes, name, "pdf").await
}

/// First page as PNG for the chat thumbnail: macOS ImageIO, then poppler,
/// then LibreOffice's Draw import as the slow universal fallback.
pub async fn pdf_to_png(bytes: &[u8]) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("input.pdf");
    let output = dir.path().join("input.png");
    tokio::fs::write(&input, bytes).await?;
    let renderers: [(&[&str], Vec<std::ffi::OsString>); 2] = [
        (
            &["/usr/bin/sips", "sips"],
            vec![
                "-s".into(),
                "format".into(),
                "png".into(),
                "-Z".into(),
                "1200".into(),
                input.as_os_str().into(),
                "--out".into(),
                output.as_os_str().into(),
            ],
        ),
        (
            &[
                "pdftoppm",
                "/opt/homebrew/bin/pdftoppm",
                "/usr/local/bin/pdftoppm",
            ],
            vec![
                "-png".into(),
                "-singlefile".into(),
                "-f".into(),
                "1".into(),
                "-l".into(),
                "1".into(),
                "-scale-to".into(),
                "1200".into(),
                input.as_os_str().into(),
                dir.path().join("input").as_os_str().into(),
            ],
        ),
    ];
    for (candidates, args) in renderers {
        // A failed exit leaves no file; the next renderer gets its turn.
        if run_first(candidates, &args, Duration::from_secs(60))
            .await?
            .is_some()
            && let Ok(png) = tokio::fs::read(&output).await
        {
            return Ok(png);
        }
    }
    soffice_convert(bytes, "input.pdf", "png").await
}

fn inline_id(execution: Uuid, scope: Option<&str>, index: usize, name: &str) -> String {
    // Preserve IDs already saved by the parent-only manifest format.
    let source = scope.map(|scope| format!("{scope}:")).unwrap_or_default();
    format!(
        "{:x}",
        Sha256::digest(format!("{execution}:inline:{source}{index}:{name}"))
    )
}

/// Map the same preserved bytes onto a transcript without trusting UI entry IDs
/// or adding the child's ordinal to the parent conversation's namespace.
pub fn transcript_references<'a>(
    manifest: &ArtifactManifest,
    root: &Path,
    working: &Path,
    scope: &str,
    entries: impl IntoIterator<Item = (usize, &'a NormalizedEntry)>,
) -> Vec<ArtifactReference> {
    let root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let working = dunce::canonicalize(working).unwrap_or_else(|_| working.to_path_buf());
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    for (index, entry) in entries {
        // Already saved bindings also cover artifacts created before explicit
        // attachment markers existed. This maps preserved bytes only.
        if let Ok(source_entry) = u32::try_from(index) {
            for artifact in &manifest.list.artifacts {
                let recorded = manifest
                    .transcripts
                    .get(scope)
                    .and_then(|ids| ids.get(&artifact.id));
                if (recorded == Some(&source_entry)
                    || artifact.source_scope.as_deref() == Some(scope)
                        && artifact.source_entry == Some(source_entry))
                    && seen.insert(artifact.id.clone())
                {
                    let mut artifact = artifact.clone();
                    artifact.source_entry = Some(source_entry);
                    references.push(artifact);
                }
            }
        }

        for candidate in entry_candidates(entry) {
            let id = match candidate {
                ArtifactCandidate::File(path) => {
                    if super::drawer_artifacts::is_link(&path) {
                        continue;
                    }
                    let Ok(path) = resolve_reference(&root, &working, &path) else {
                        continue;
                    };
                    let Ok(path) = path.strip_prefix(&root) else {
                        continue;
                    };
                    let relative = path.to_string_lossy().replace('\\', "/");
                    format!(
                        "{:x}",
                        Sha256::digest(format!("{}:file:{relative}", manifest.execution_id))
                    )
                }
                ArtifactCandidate::Inline { name, .. }
                | ArtifactCandidate::PreparingInline { name } => {
                    inline_id(manifest.execution_id, Some(scope), index, &name)
                }
                ArtifactCandidate::Url(url) => {
                    format!(
                        "{:x}",
                        Sha256::digest(format!("{}:url:{url}", manifest.execution_id))
                    )
                }
            };
            if let Some(artifact) = manifest
                .list
                .artifacts
                .iter()
                .find(|artifact| artifact.id == id)
                && seen.insert(id)
            {
                let mut artifact = artifact.clone();
                artifact.source_entry = u32::try_from(index).ok();
                references.push(artifact);
            }
        }
    }
    references
}

pub fn preserved_transcript_references(
    manifest: &ArtifactManifest,
    scope: &str,
) -> Vec<ArtifactReference> {
    manifest
        .list
        .artifacts
        .iter()
        .filter(|artifact| {
            manifest
                .transcripts
                .get(scope)
                .is_some_and(|ids| ids.contains_key(&artifact.id))
                || artifact.source_scope.as_deref() == Some(scope)
        })
        .cloned()
        .collect()
}

type LiveWatcher = (WatcherComponents, Arc<AtomicBool>);

pub struct ArtifactObserver {
    root: PathBuf,
    working_dir: PathBuf,
    destination: PathBuf,
    pending: HashSet<PathBuf>,
    /// Artifact IDs to rebundle on the next tick.
    stale: HashSet<String>,
    /// Paths each bundle was built from, so unrelated events cost nothing.
    dependencies: HashMap<String, Vec<PathBuf>>,
    /// Dependencies no event can report, with the stamp they were bundled at;
    /// each costs one stat per tick.
    unwatched: HashMap<String, Vec<(PathBuf, Option<Stamp>)>>,
    /// The flag is set when the watcher dropped events.
    watcher: Option<LiveWatcher>,
    /// Setup walks the whole tree (seconds for a large in-place checkout), so
    /// the agent never waits for it; ticks attach the watcher once it is done.
    watcher_setup: Option<(
        tokio::task::JoinHandle<Result<LiveWatcher, FilesystemWatcherError>>,
        Instant,
    )>,
    manifest: ArtifactManifest,
    file_service: FileService,
    stored_hashes: HashSet<String>,
    bytes: u64,
    dirty: bool,
    recovery: bool,
    subagents: BTreeMap<String, ObservedSubagent>,
    subagent_handle: Option<SubagentLiveHandle>,
    codex: Option<Codex>,
    agent_session_id: Option<String>,
    #[cfg(test)]
    io: IoCounts,
}

impl ArtifactObserver {
    pub async fn start(
        root: PathBuf,
        working_dir: PathBuf,
        workspace_id: Uuid,
        session_id: Uuid,
        execution_id: Uuid,
        file_service: FileService,
    ) -> Result<Self> {
        let root = dunce::canonicalize(root)?;
        let working_dir = dunce::canonicalize(working_dir)?;
        if !working_dir.starts_with(&root) {
            bail!("Working directory is outside workspace");
        }
        // Watch for updates to selected outputs and their static dependencies.
        let watch_root = root.clone();
        let watcher_setup = tokio::task::spawn_blocking(move || artifact_watcher(watch_root));
        let mut observer = Self {
            root,
            working_dir,
            watcher: None,
            watcher_setup: Some((watcher_setup, Instant::now())),
            pending: HashSet::new(),
            stale: HashSet::new(),
            dependencies: HashMap::new(),
            unwatched: HashMap::new(),
            destination: directory(session_id, execution_id),
            file_service,
            manifest: ArtifactManifest {
                version: 1,
                workspace_id,
                session_id,
                execution_id,
                list: ArtifactList {
                    artifacts: Vec::new(),
                    complete: false,
                    warnings: Vec::new(),
                },
                bundles: BTreeMap::new(),
                transcripts: BTreeMap::new(),
            },
            stored_hashes: HashSet::new(),
            bytes: 0,
            dirty: true,
            recovery: false,
            subagents: BTreeMap::new(),
            subagent_handle: None,
            codex: None,
            agent_session_id: None,
            #[cfg(test)]
            io: IoCounts::default(),
        };
        observer.persist().await?;
        Ok(observer)
    }

    #[allow(clippy::too_many_arguments)] // Keep workspace/session/execution ownership explicit.
    pub async fn recover(
        root: PathBuf,
        working_dir: PathBuf,
        workspace_id: Uuid,
        session_id: Uuid,
        execution_id: Uuid,
        file_service: FileService,
        entries: BTreeMap<usize, NormalizedEntry>,
        scope: Option<&str>,
    ) -> Result<ArtifactManifest> {
        let root = dunce::canonicalize(&root).unwrap_or(root);
        let working_dir = dunce::canonicalize(&working_dir).unwrap_or(working_dir);
        let previous = load(session_id, execution_id).await?;
        if let Some(manifest) = &previous {
            if manifest.workspace_id != workspace_id || !manifest.list.complete {
                bail!("Cannot recover into another workspace or an active execution");
            }
            if scope.is_none_or(|scope| manifest.transcripts.contains_key(scope)) {
                return Ok(manifest.clone());
            }
        }
        let manifest = previous.unwrap_or_else(|| ArtifactManifest {
            version: 1,
            workspace_id,
            session_id,
            execution_id,
            list: ArtifactList {
                artifacts: Vec::new(),
                complete: false,
                warnings: Vec::new(),
            },
            bundles: BTreeMap::new(),
            transcripts: BTreeMap::new(),
        });
        let mut observer = Self::attach(root, working_dir, manifest, file_service, true).await?;
        let preserved: HashSet<_> = observer
            .manifest
            .list
            .artifacts
            .iter()
            .map(|artifact| artifact.id.clone())
            .collect();
        let mut recorded_writes = BTreeMap::new();
        for (index, entry) in entries {
            observer.observe_scoped_entry(index, &entry, scope).await;
            if let NormalizedEntryType::ToolUse {
                action_type: ActionType::FileEdit { path, changes },
                status: ToolStatus::Success,
                ..
            } = &entry.entry_type
                && let Ok(path) = resolve_reference(&observer.root, &observer.working_dir, path)
            {
                recorded_writes.remove(&path);
                if let Some(FileChange::Write { content }) = changes.last() {
                    recorded_writes.insert(path, content.clone());
                }
            }
        }
        for (path, content) in recorded_writes {
            let relative = path
                .strip_prefix(&observer.root)?
                .to_string_lossy()
                .replace('\\', "/");
            let Some(index) = observer
                .manifest
                .list
                .artifacts
                .iter()
                .position(|artifact| artifact.path.as_deref() == Some(&relative))
            else {
                continue;
            };
            if preserved.contains(&observer.manifest.list.artifacts[index].id) {
                continue;
            }
            if let Ok(hash) = observer.store(content.as_bytes(), &relative).await {
                let artifact = &mut observer.manifest.list.artifacts[index];
                artifact.content_hash = Some(hash);
                artifact.size_bytes = content.len() as u32;
                artifact.status = ArtifactStatus::Ready;
                artifact.source = "recovered_log".into();
                artifact.error = None;
                observer.manifest.bundles.insert(
                    artifact.id.clone(),
                    ArtifactBundle {
                        artifact: artifact.clone(),
                        base_path: None,
                        resources: Vec::new(),
                        warnings: vec!["Historical static dependencies were not preserved".into()],
                    },
                );
                observer.pending.remove(&path);
            }
        }
        if let Some(scope) = scope {
            observer
                .manifest
                .transcripts
                .entry(scope.to_string())
                .or_default();
        }
        observer.tick(true).await?;
        Ok(observer.manifest)
    }

    /// Reopen a persisted manifest with its snapshot budget and no watcher.
    async fn attach(
        root: PathBuf,
        working_dir: PathBuf,
        manifest: ArtifactManifest,
        file_service: FileService,
        recovery: bool,
    ) -> Result<Self> {
        let mut observer = Self {
            root,
            working_dir,
            watcher: None,
            watcher_setup: None,
            pending: HashSet::new(),
            stale: HashSet::new(),
            dependencies: HashMap::new(),
            unwatched: HashMap::new(),
            destination: directory(manifest.session_id, manifest.execution_id),
            file_service,
            manifest,
            stored_hashes: HashSet::new(),
            bytes: 0,
            dirty: true,
            recovery,
            subagents: BTreeMap::new(),
            subagent_handle: None,
            codex: None,
            agent_session_id: None,
            #[cfg(test)]
            io: IoCounts::default(),
        };
        tokio::fs::create_dir_all(&observer.destination).await?;
        // Count all previous versions, including blobs no longer referenced by
        // the latest manifest. Repeated child recovery cannot reset the budget.
        let mut stored = tokio::fs::read_dir(&observer.destination).await?;
        while let Some(file) = stored.next_entry().await? {
            let hash = file.file_name().to_string_lossy().into_owned();
            if hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                && file.file_type().await?.is_file()
            {
                observer.bytes += file.metadata().await?.len();
                observer.stored_hashes.insert(hash);
            }
        }
        Ok(observer)
    }

    fn add_file(
        &mut self,
        path: PathBuf,
        source_entry: Option<u32>,
        scope: Option<&str>,
        source: &str,
    ) {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let id = format!(
            "{:x}",
            Sha256::digest(format!("{}:file:{relative}", self.manifest.execution_id))
        );
        if let Some(existing) = self.manifest.list.artifacts.iter_mut().find(|a| a.id == id) {
            // A sealed (reopened) manifest keeps what its execution produced:
            // the workspace file may have changed since.
            if self.recovery || self.manifest.list.complete && existing.content_hash.is_some() {
                return;
            }
            if source_entry.is_some()
                && (existing.source_entry.is_none()
                    || scope.is_none() && existing.source_scope.is_some())
            {
                existing.source_entry = source_entry;
                existing.source_scope = scope.map(str::to_string);
                existing.source = source.into();
                self.dirty = true;
            }
        } else if self.manifest.list.artifacts.len() < MAX_ARTIFACTS {
            self.manifest.list.artifacts.push(ArtifactReference {
                id,
                execution_id: self.manifest.execution_id.to_string(),
                name: relative.clone(),
                mime: mime(&relative),
                path: Some(relative),
                url: None,
                source_entry,
                source_scope: scope.map(str::to_string),
                source: source.into(),
                content_hash: None,
                size_bytes: 0,
                status: ArtifactStatus::Preparing,
                error: None,
            });
            self.dirty = true;
        } else {
            self.warn("Execution reached the 256 artifact limit");
            return;
        }
        self.pending.insert(path);
    }

    /// Register the `vibe-artifact` lines of markdown written outside the
    /// transcript (a Drawer note). Files join the manifest unbound to any
    /// entry; the next tick snapshots them like an assistant attachment.
    pub fn register_text(&mut self, text: &str) -> Registration {
        let mut outcome = Registration::default();
        for candidate in markdown_candidates(text) {
            let ArtifactCandidate::File(raw) = candidate else {
                continue;
            };
            if super::drawer_artifacts::is_link(&raw) {
                continue;
            }
            match self.attachment(&raw) {
                Some(path) if path.is_file() => {
                    if let Ok(relative) = path.strip_prefix(&self.root) {
                        outcome
                            .files
                            .push(relative.to_string_lossy().replace('\\', "/"));
                    }
                    self.add_file(path, None, None, "registered");
                }
                _ => outcome.missing.push(raw),
            }
        }
        outcome
    }

    /// Consume the queued registrations (see [`queue_registration`]).
    pub async fn drain_requests(&mut self) -> Registration {
        let dir = requests_directory(self.manifest.session_id, self.manifest.execution_id);
        let mut outcome = Registration::default();
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            return outcome;
        };
        let mut files = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "md") {
                files.push(path);
            }
        }
        files.sort();
        for path in files {
            if let Ok(text) = tokio::fs::read_to_string(&path).await {
                let registered = self.register_text(&text);
                outcome.files.extend(registered.files);
                outcome.missing.extend(registered.missing);
            }
            let _ = tokio::fs::remove_file(&path).await;
        }
        outcome
    }

    /// Resolve an attachment line's path; a rejected one is reported, never
    /// dropped silently.
    fn attachment(&mut self, raw: &str) -> Option<PathBuf> {
        resolve_reference(&self.root, &self.working_dir, raw)
            .inspect_err(|error| {
                // Bounded like the artifact list itself.
                if self.manifest.list.warnings.len() < MAX_ARTIFACTS {
                    self.warn(&format!("Attachment not registered: {raw} ({error})"));
                }
            })
            .ok()
    }

    fn warn(&mut self, message: &str) {
        if !self.manifest.list.warnings.iter().any(|s| s == message) {
            self.manifest.list.warnings.push(message.into());
            self.dirty = true;
        }
    }

    pub async fn observe_entry(&mut self, index: usize, entry: &NormalizedEntry) {
        if let NormalizedEntryType::ToolUse {
            action_type:
                ActionType::TaskCreate {
                    control: Some(control),
                    ..
                },
            ..
        } = &entry.entry_type
            && control.can_open_transcript
            && !self.recovery
        {
            let scope = subagent_transcript::scope(&control.target);
            if let Some(child) = self.subagents.get_mut(&scope) {
                if child.target != control.target || child.terminal == control.can_stop {
                    child.target = control.target.clone();
                    child.terminal = !control.can_stop;
                    child.saved_terminal = false;
                    child.last_read = None;
                }
            } else if self.subagents.len() < 32 {
                self.subagents.insert(
                    scope,
                    ObservedSubagent {
                        target: control.target.clone(),
                        terminal: !control.can_stop,
                        saved_terminal: false,
                        last_read: None,
                        content_hash: None,
                    },
                );
            } else {
                self.warn("Subagent discovery reached the 32 transcript limit");
            }
        }
        self.observe_scoped_entry(index, entry, None).await;
    }

    pub fn set_subagent_runtime(
        &mut self,
        handle: Option<SubagentLiveHandle>,
        codex: Option<Codex>,
    ) {
        self.subagent_handle = handle;
        self.codex = codex;
    }

    pub fn set_agent_session_id(&mut self, id: &str) {
        self.agent_session_id = Some(id.to_string());
    }

    async fn collect_subagents(&mut self, complete: bool) {
        let working = self.working_dir.to_string_lossy();
        let reads = self
            .subagents
            .iter()
            .filter(|(_, child)| {
                !child.saved_terminal
                    && (complete
                        || child
                            .last_read
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(3)))
            })
            .map(|(scope, child)| {
                let read = subagent_transcript::read(
                    &child.target,
                    self.agent_session_id.as_deref(),
                    &working,
                    self.subagent_handle.as_ref(),
                    self.codex.as_ref(),
                );
                async move {
                    (
                        scope.clone(),
                        tokio::time::timeout(Duration::from_secs(5), read).await,
                    )
                }
            });
        // Reads share one deadline so a disconnected child cannot delay log
        // finalization by one timeout per transcript. No browser subscription.
        let results = futures::future::join_all(reads).await;
        for (scope, result) in results {
            let child = self.subagents.get_mut(&scope).unwrap();
            child.last_read = Some(Instant::now());
            match result {
                Ok(Ok((_, _, true))) => {
                    child.saved_terminal = true;
                    self.warn(
                        "Subagent transcript was truncated; retaining previously preserved results",
                    );
                }
                Ok(Ok((_, entries, false))) => {
                    let bytes = serde_json::to_vec(&entries).unwrap_or_default();
                    if bytes.len() > subagent_transcript::TRANSCRIPT_MAX_BYTES {
                        child.saved_terminal = true;
                        self.warn("Subagent transcript exceeds the 512 KiB preservation limit");
                        continue;
                    }
                    let hash = format!("{:x}", Sha256::digest(&bytes));
                    let changed = child.content_hash.as_ref() != Some(&hash);
                    child.saved_terminal = child.terminal || complete;
                    child.content_hash = Some(hash);
                    if changed {
                        for (index, entry) in entries.iter().enumerate() {
                            self.observe_scoped_entry(index, entry, Some(&scope)).await;
                        }
                    }
                }
                _ if complete => self.warn(
                    "A subagent transcript was unavailable; only preserved results are shown",
                ),
                _ => {}
            }
        }
    }

    async fn observe_scoped_entry(
        &mut self,
        index: usize,
        entry: &NormalizedEntry,
        scope: Option<&str>,
    ) {
        for candidate in entry_candidates(entry) {
            match candidate {
                ArtifactCandidate::PreparingInline { name } => {
                    let id = inline_id(self.manifest.execution_id, scope, index, &name);
                    if self
                        .manifest
                        .list
                        .artifacts
                        .iter()
                        .any(|artifact| artifact.id == id)
                    {
                        continue;
                    }
                    if self.manifest.list.artifacts.len() >= MAX_ARTIFACTS {
                        self.warn("Execution reached the 256 artifact limit");
                        continue;
                    }
                    self.manifest.list.artifacts.push(ArtifactReference {
                        id,
                        execution_id: self.manifest.execution_id.to_string(),
                        mime: mime(&name),
                        name,
                        path: None,
                        url: None,
                        source_entry: u32::try_from(index).ok(),
                        source_scope: scope.map(str::to_string),
                        source: "inline".into(),
                        content_hash: None,
                        size_bytes: 0,
                        status: ArtifactStatus::Preparing,
                        error: None,
                    });
                    self.dirty = true;
                }
                ArtifactCandidate::File(path) => {
                    if super::drawer_artifacts::is_link(&path) {
                        continue;
                    }
                    if let Some(path) = self.attachment(&path) {
                        self.add_file(
                            path,
                            u32::try_from(index).ok(),
                            scope,
                            "assistant_attachment",
                        );
                    }
                }
                ArtifactCandidate::Inline { name, content } => {
                    if content.len() as u64 > MAX_FILE_BYTES {
                        continue;
                    }
                    let id = inline_id(self.manifest.execution_id, scope, index, &name);
                    let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
                    if self.manifest.list.artifacts.iter().any(|a| {
                        a.id == id && (self.recovery || a.content_hash.as_ref() == Some(&hash))
                    }) {
                        continue;
                    }
                    if !self.manifest.list.artifacts.iter().any(|a| a.id == id)
                        && self.manifest.list.artifacts.len() >= MAX_ARTIFACTS
                    {
                        self.warn("Execution reached the 256 artifact limit");
                        continue;
                    }
                    let stored = self.store(content.as_bytes(), &name).await;
                    let artifact = ArtifactReference {
                        id: id.clone(),
                        execution_id: self.manifest.execution_id.to_string(),
                        name: name.clone(),
                        mime: mime(&name),
                        path: None,
                        url: None,
                        source_entry: u32::try_from(index).ok(),
                        source_scope: scope.map(str::to_string),
                        source: if self.recovery && scope.is_some() { "recovered_transcript" } else { "inline" }.into(),
                        content_hash: stored.as_ref().ok().cloned(),
                        size_bytes: content.len() as u32,
                        status: if stored.is_ok() {
                            ArtifactStatus::Ready
                        } else {
                            ArtifactStatus::Error
                        },
                        error: stored.err().map(|e| e.to_string()).or_else(|| (self.recovery && scope.is_some()).then(|| "Original execution content was not preserved; recovered from the currently available subagent transcript".into())),
                    };
                    self.manifest.list.artifacts.retain(|a| a.id != id);
                    self.manifest.list.artifacts.push(artifact);
                    // The tick bundles it once, together with file changes.
                    self.stale.insert(id);
                    self.dirty = true;
                }
                ArtifactCandidate::Url(url) => {
                    let Ok(parsed) = url::Url::parse(&url) else {
                        continue;
                    };
                    if !parsed.username().is_empty() || parsed.password().is_some() {
                        continue;
                    }
                    let id = format!(
                        "{:x}",
                        Sha256::digest(format!("{}:url:{url}", self.manifest.execution_id))
                    );
                    if self.manifest.list.artifacts.iter().any(|a| a.id == id) {
                        continue;
                    }
                    if self.manifest.list.artifacts.len() >= MAX_ARTIFACTS {
                        self.warn("Execution reached the 256 artifact limit");
                        continue;
                    }
                    self.manifest.list.artifacts.push(ArtifactReference {
                        id,
                        execution_id: self.manifest.execution_id.to_string(),
                        name: parsed.host_str().unwrap_or("Link").into(),
                        mime: "text/uri-list".into(),
                        path: None,
                        url: Some(url),
                        source_entry: u32::try_from(index).ok(),
                        source_scope: scope.map(str::to_string),
                        source: "remote_url".into(),
                        content_hash: None,
                        size_bytes: 0,
                        status: ArtifactStatus::Ready,
                        error: None,
                    });
                    self.dirty = true;
                }
            }
        }
        if let Some(scope) = scope {
            // Reuse the same candidate IDs as API replay, including shared files.
            for artifact in transcript_references(
                &self.manifest,
                &self.root,
                &self.working_dir,
                scope,
                [(index, entry)],
            ) {
                if let Some(index) = artifact.source_entry
                    && self
                        .manifest
                        .transcripts
                        .entry(scope.to_string())
                        .or_default()
                        .insert(artifact.id, index)
                        != Some(index)
                {
                    self.dirty = true;
                }
            }
        }
    }

    /// Uses the existing attachment store/hash/size policy, then gives the
    /// execution its own hard link. Attachment GC cannot delete past results;
    /// session log cleanup removes snapshots together with their manifest.
    async fn store(&mut self, data: &[u8], name: &str) -> Result<String> {
        let hash = format!("{:x}", Sha256::digest(data));
        if self.stored_hashes.contains(&hash) {
            return Ok(hash);
        }
        if self.bytes + data.len() as u64 > MAX_EXECUTION_BYTES {
            bail!("Execution exceeds 512 MiB snapshot limit");
        }
        let destination = self.destination.join(&hash);
        let linked = match self.file_service.store_file(data, name).await {
            // A global orphan cleanup may race the attachment write. Atomic copy
            // from the already bounded bytes is the fallback, never the live file.
            Ok(cached) => {
                let source = self.file_service.get_absolute_path(&cached);
                tokio::fs::hard_link(source, &destination).await.is_ok()
            }
            // Snapshots above the attachment cap live only in this execution.
            Err(FileError::TooLarge(..)) => false,
            Err(error) => return Err(error.into()),
        };
        if !linked {
            atomic_write(&destination, data).await?;
        }
        self.bytes += data.len() as u64;
        self.stored_hashes.insert(hash.clone());
        Ok(hash)
    }

    async fn snapshot(&mut self, path: &Path) -> Result<(String, u32)> {
        #[cfg(test)]
        {
            self.io.snapshots += 1;
        }
        let root = self.root.clone();
        let source = path.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || read_stable(&root, &source)).await??;
        let hash = self
            .store(
                &bytes,
                path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
            )
            .await?;
        Ok((hash, bytes.len() as u32))
    }

    async fn convert_office(&mut self, hash: &str, name: &str) -> Result<ArtifactResource> {
        let bytes = tokio::fs::read(self.destination.join(hash)).await?;
        let pdf = office_to_pdf(&bytes, name).await?;
        let path = format!("{name}.pdf");
        let content_hash = self.store(&pdf, &path).await?;
        Ok(ArtifactResource {
            path,
            mime: "application/pdf".into(),
            content_hash,
        })
    }

    async fn thumbnail(&mut self, pdf_hash: &str, name: &str) -> Result<ArtifactResource> {
        let bytes = tokio::fs::read(self.destination.join(pdf_hash)).await?;
        let png = pdf_to_png(&bytes).await?;
        let path = format!("{name}.png");
        let content_hash = self.store(&png, &path).await?;
        Ok(ArtifactResource {
            path,
            mime: "image/png".into(),
            content_hash,
        })
    }

    async fn bundle_resources(&mut self, artifact: ArtifactReference) -> ArtifactBundle {
        #[cfg(test)]
        {
            self.io.bundles += 1;
        }
        self.dependencies.remove(&artifact.id);
        self.unwatched.remove(&artifact.id);
        let source_name = artifact.path.clone().unwrap_or_else(|| {
            self.working_dir
                .strip_prefix(&self.root)
                .unwrap_or(Path::new(""))
                .join(&artifact.name)
                .to_string_lossy()
                .replace('\\', "/")
        });
        let mut bundle = ArtifactBundle {
            artifact: artifact.clone(),
            base_path: Some(source_name.clone()),
            resources: Vec::new(),
            warnings: Vec::new(),
        };
        let Some(hash) = artifact.content_hash.as_ref() else {
            return bundle;
        };
        if is_document(&artifact.mime) {
            // Every resource refresh rebundles; derived files outlive the same snapshot.
            let previous = self
                .manifest
                .bundles
                .get(&artifact.id)
                .filter(|previous| previous.artifact.content_hash.as_deref() == Some(hash))
                .map(|previous| previous.resources.clone())
                .unwrap_or_default();
            let reuse = |mime: &str| {
                previous
                    .iter()
                    .find(|resource| resource.mime == mime)
                    .cloned()
            };
            let pdf = if is_office(&artifact.mime) {
                match reuse("application/pdf") {
                    Some(resource) => Ok(resource),
                    None => self.convert_office(hash, &source_name).await,
                }
            } else {
                Ok(ArtifactResource {
                    path: source_name.clone(),
                    mime: "application/pdf".into(),
                    content_hash: hash.clone(),
                })
            };
            let pdf = match pdf {
                Ok(pdf) => pdf,
                Err(error) => {
                    bundle
                        .warnings
                        .push(format!("PDF preview unavailable: {error:#}"));
                    return bundle;
                }
            };
            if is_office(&artifact.mime) {
                bundle.resources.push(pdf.clone());
            }
            let thumbnail = match reuse("image/png") {
                Some(resource) => Ok(resource),
                None => self.thumbnail(&pdf.content_hash, &source_name).await,
            };
            match thumbnail {
                Ok(resource) => bundle.resources.push(resource),
                Err(error) => bundle
                    .warnings
                    .push(format!("Thumbnail unavailable: {error:#}")),
            }
            return bundle;
        }
        if !matches!(
            artifact.mime.as_str(),
            "text/html" | "image/svg+xml" | "text/css"
        ) {
            return bundle;
        }
        if self.recovery {
            bundle
                .warnings
                .push("Historical static dependencies were not preserved".into());
            return bundle;
        }
        let mut queue = vec![(source_name.clone(), hash.clone(), 0)];
        let mut visited = HashSet::from([source_name]);
        let mut dependencies = Vec::new();
        let mut unwatched = Vec::new();
        let mut bytes = artifact.size_bytes as u64;
        while let Some((name, hash, depth)) = queue.pop() {
            let Ok(text) = tokio::fs::read_to_string(self.destination.join(hash)).await else {
                continue;
            };
            for reference in static_references(&name, &text) {
                if reference.starts_with('#') || reference.starts_with("data:") {
                    continue;
                }
                if reference.contains(':') || reference.starts_with('/') || reference.contains('\\')
                {
                    bundle
                        .warnings
                        .push("External or absolute dependencies are not loaded".into());
                    continue;
                }
                let Some(reference) =
                    decode_file_reference(reference.split(['?', '#']).next().unwrap_or_default())
                else {
                    continue;
                };
                let path = self
                    .root
                    .join(Path::new(&name).parent().unwrap_or(Path::new("")))
                    .join(&reference);
                for path in dependency_paths(&path) {
                    if watcher_skips(&self.root, &path) {
                        unwatched.push((path.clone(), stamp(&path)));
                    }
                    dependencies.push(path);
                }
                let path = match dunce::canonicalize(&path) {
                    Ok(path) if path.starts_with(&self.root) => path,
                    _ => {
                        bundle
                            .warnings
                            .push(format!("Missing or disallowed dependency: {reference}"));
                        continue;
                    }
                };
                let relative = path
                    .strip_prefix(&self.root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if !visited.insert(relative.clone()) {
                    continue;
                }
                let resource_mime = mime(&relative);
                if !matches!(
                    resource_mime.as_str(),
                    "text/css"
                        | "text/javascript"
                        | "application/javascript"
                        | "image/png"
                        | "image/jpeg"
                        | "image/gif"
                        | "image/webp"
                        | "image/svg+xml"
                        | "image/bmp"
                        | "image/x-icon"
                        | "image/vnd.microsoft.icon"
                ) {
                    bundle
                        .warnings
                        .push(format!("Unsupported static dependency: {relative}"));
                    continue;
                }
                if depth >= 4
                    || bundle.resources.len() >= 32
                    || bytes + stamp(&path).map_or(MAX_FILE_BYTES, |s| s.len) > 40 * 1024 * 1024
                {
                    bundle.warnings.push(
                        "Static dependencies exceed the 32 file, 4 level or 40 MiB limit".into(),
                    );
                    continue;
                }
                match self.snapshot(&path).await {
                    Ok((hash, size)) => {
                        bytes += size as u64;
                        if resource_mime == "text/css" {
                            queue.push((relative.clone(), hash.clone(), depth + 1));
                        }
                        bundle.resources.push(ArtifactResource {
                            path: relative,
                            mime: resource_mime,
                            content_hash: hash,
                        });
                    }
                    Err(_) => bundle
                        .warnings
                        .push(format!("Dependency could not be preserved: {relative}")),
                }
            }
        }
        bundle.warnings.sort();
        bundle.warnings.dedup();
        self.dependencies.insert(artifact.id.clone(), dependencies);
        self.unwatched.insert(artifact.id, unwatched);
        bundle
    }

    pub async fn tick(&mut self, complete: bool) -> Result<()> {
        // Attachment lines handed in from outside the transcript (`vk drawer`).
        self.drain_requests().await;
        self.collect_subagents(complete).await;
        let mut changed = HashSet::new();
        // Rescans, pathless events, watcher errors, dropped bursts and changes
        // made before the watcher was attached may hide any change, so they
        // refresh every output like the final check does.
        let mut lost = self.attach_watcher();
        if let Some(((_, receiver, _), dropped)) = &mut self.watcher {
            while let Ok(events) = receiver.try_recv() {
                let Ok(events) = events else {
                    lost = true;
                    continue;
                };
                for event in events {
                    lost |= event.need_rescan() || event.paths.is_empty();
                    changed.extend(event.event.paths);
                }
            }
            lost |= dropped.swap(false, Ordering::Relaxed);
        }
        #[cfg(test)]
        {
            self.io.events += changed.len();
        }
        // Events name the file itself, either end of a rename, or a directory.
        let touched = |path: &Path| path.ancestors().any(|path| changed.contains(path));
        // Filesystem events only refresh registered outputs. Never scan for or
        // register new files here: builds must not consume the attachment budget.
        if !self.recovery {
            let everything = complete || lost;
            for artifact in &self.manifest.list.artifacts {
                if let Some(relative) = &artifact.path {
                    let file = self.root.join(relative);
                    if everything || touched(&file) {
                        self.pending.insert(file);
                    }
                }
                if everything && artifact.content_hash.is_some() {
                    self.stale.insert(artifact.id.clone());
                }
            }
            if !changed.is_empty() {
                for (id, paths) in &self.dependencies {
                    if paths.iter().any(|path| touched(path)) {
                        self.stale.insert(id.clone());
                    }
                }
            }
            for (id, paths) in &self.unwatched {
                if paths.iter().any(|(path, saved)| stamp(path) != *saved) {
                    self.stale.insert(id.clone());
                }
            }
        }
        self.flush_pending(complete).await
    }

    /// Snapshot what is pending, bundle what is stale, seal when `complete`.
    /// A reopened (sealed) manifest calls this directly so only the files
    /// just registered are read — never the sealed outputs, whose current
    /// workspace content may no longer be what that execution produced.
    async fn flush_pending(&mut self, complete: bool) -> Result<()> {
        for path in std::mem::take(&mut self.pending) {
            let relative = path
                .strip_prefix(&self.root)?
                .to_string_lossy()
                .replace('\\', "/");
            let Some(index) = self
                .manifest
                .list
                .artifacts
                .iter()
                .position(|a| a.path.as_ref() == Some(&relative))
            else {
                continue;
            };
            let recent = stamp(&path)
                .and_then(|s| s.modified)
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|elapsed| elapsed < Duration::from_millis(500));
            let artifact = &mut self.manifest.list.artifacts[index];
            if recent && !complete {
                if artifact.status != ArtifactStatus::Preparing {
                    artifact.status = ArtifactStatus::Preparing;
                    self.dirty = true;
                }
                self.pending.insert(path);
                continue;
            }
            let before = artifact.clone();
            let snapshot = self.snapshot(&path).await;
            let artifact = &mut self.manifest.list.artifacts[index];
            match snapshot {
                Ok((hash, size)) => {
                    artifact.content_hash = Some(hash);
                    artifact.size_bytes = size;
                    artifact.status = ArtifactStatus::Ready;
                    artifact.error = None;
                }
                Err(error) => {
                    artifact.status = if path.exists() {
                        ArtifactStatus::Error
                    } else {
                        ArtifactStatus::Missing
                    };
                    artifact.error = Some(error.to_string());
                }
            }
            if self.recovery {
                artifact.source = "recovered_current".into();
                artifact.error = Some(if artifact.content_hash.is_some() { "Original execution content was not preserved; this is the currently available file" } else { "Original content was not preserved and the source file is unavailable" }.into());
            }
            if *artifact != before {
                self.dirty = true;
                if artifact.content_hash.is_some() {
                    self.stale.insert(artifact.id.clone());
                }
            }
        }
        // Each output is bundled at most once per tick, after its snapshot.
        let stale = std::mem::take(&mut self.stale);
        let artifacts = self
            .manifest
            .list
            .artifacts
            .iter()
            .filter(|artifact| stale.contains(&artifact.id))
            .cloned()
            .collect::<Vec<_>>();
        for artifact in artifacts {
            let bundle = self.bundle_resources(artifact).await;
            if self.manifest.bundles.get(&bundle.artifact.id) != Some(&bundle) {
                self.manifest
                    .bundles
                    .insert(bundle.artifact.id.clone(), bundle);
                self.dirty = true;
            }
        }
        if complete {
            for artifact in &mut self.manifest.list.artifacts {
                if artifact.status == ArtifactStatus::Preparing {
                    artifact.status = ArtifactStatus::Error;
                    artifact.error = Some(
                        "Execution ended before a stable complete result was available".into(),
                    );
                }
            }
            self.manifest.list.complete = true;
            self.dirty = true;
            // Stops on the release thread: the log storage task awaiting this
            // tick must not wait for an FSEvents stream to wind down. A setup
            // still running drops its watcher the same way when it ends.
            self.watcher.take();
            self.watcher_setup.take();
        }
        self.persist().await
    }

    /// Attach the watcher once its setup is done; true when it just was.
    fn attach_watcher(&mut self) -> bool {
        let Some((setup, started)) = &mut self.watcher_setup else {
            return false;
        };
        let error = match setup.now_or_never() {
            Some(Ok(Ok(watcher))) => {
                self.watcher = Some(watcher);
                self.watcher_setup = None;
                return true;
            }
            Some(Ok(Err(error))) => error.to_string(),
            Some(Err(error)) => error.to_string(),
            None if started.elapsed() < WATCHER_SETUP_LIMIT => return false,
            None => format!("setup took over {}s", WATCHER_SETUP_LIMIT.as_secs()),
        };
        self.watcher_setup = None;
        tracing::warn!(
            execution_id = %self.manifest.execution_id,
            %error,
            "Live artifact updates unavailable"
        );
        self.warn(&format!("Live artifact updates unavailable: {error}"));
        false
    }

    async fn persist(&mut self) -> Result<()> {
        if self.dirty {
            tokio::fs::create_dir_all(&self.destination).await?;
            atomic_write(
                &self.destination.join("manifest.json"),
                &serde_json::to_vec(&self.manifest)?,
            )
            .await?;
            self.dirty = false;
            #[cfg(test)]
            {
                self.io.writes += 1;
            }
        }
        Ok(())
    }
}

/// Completed manifests never rebundle, so documents preserved before PDF
/// conversion or thumbnails existed derive them on their first preview. Returns
/// the current bundle for document artifacts only; a persisted failure is not
/// retried.
pub async fn ensure_document_preview(
    session_id: Uuid,
    execution_id: Uuid,
    artifact_id: &str,
    file_service: FileService,
) -> Result<Option<ArtifactBundle>> {
    // ponytail: shares the recovery lock, so one slow conversion delays other
    // legacy recoveries; use a per-execution lock if that ever shows up.
    let _guard = RECOVERY.lock().await;
    let Some(manifest) = load(session_id, execution_id).await? else {
        return Ok(None);
    };
    let Some(bundle) = manifest.bundles.get(artifact_id) else {
        return Ok(None);
    };
    if !is_document(&bundle.artifact.mime) {
        return Ok(None);
    }
    let pending = manifest.list.complete
        && bundle.artifact.content_hash.is_some()
        && !bundle
            .resources
            .iter()
            .any(|resource| resource.mime == "image/png")
        && !bundle.warnings.iter().any(|warning| {
            warning.starts_with("PDF preview unavailable")
                || warning.starts_with("Thumbnail unavailable")
        });
    if !pending {
        return Ok(Some(bundle.clone()));
    }
    let artifact = bundle.artifact.clone();
    let mut observer = ArtifactObserver::attach(
        PathBuf::new(),
        PathBuf::new(),
        manifest,
        file_service,
        false,
    )
    .await?;
    let bundle = observer.bundle_resources(artifact).await;
    observer
        .manifest
        .bundles
        .insert(artifact_id.to_string(), bundle.clone());
    observer.dirty = true;
    observer.persist().await?;
    Ok(Some(bundle))
}
pub(super) async fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .await?;
    let result = async {
        file.write_all(bytes).await?;
        file.sync_all().await?;
        tokio::fs::rename(&temporary, path).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_paths_include_ignored_files_and_reject_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("reports")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join(".gitignore"), "reports/\n").unwrap();
        std::fs::write(root.join("reports/a.html"), "<html></html>").unwrap();
        std::fs::write(root.join("target/b.html"), "ignored").unwrap();
        assert!(resolve_path(&root, &root.join("reports"), "a.html").is_ok());
        assert!(resolve_path(&root, &root, "../secret").is_err());
        assert!(resolve_path(&root, &root, "file:///etc/passwd").is_err());
        assert!(resolve_path(&root, &root, root.join("reports/a.html").to_str().unwrap()).is_ok());
        assert!(resolve_path(&root, &root, "target/b.html").is_ok()); // explicit references are allowed
        let oversized = root.join("large.pdf");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        assert!(read_stable(&root, &oversized).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", root.join("escape.html")).unwrap();
            assert!(resolve_path(&root, &root, "escape.html").is_err());
            assert!(resolve_reference(&root, &root, "escape.html").is_err());
        }
    }

    #[test]
    fn scratch_beside_the_working_dir_resolves_but_escapes_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".vibe-scratch/qr")).unwrap();
        let scratch = root.join(".vibe-scratch/qr/a.png");
        std::fs::write(&scratch, "png").unwrap();
        let link = "../.vibe-scratch/qr/a.png";
        assert_eq!(resolve_path(&root, &repo, link).unwrap(), scratch);
        assert_eq!(resolve_reference(&root, &repo, link).unwrap(), scratch);
        assert_eq!(
            resolve_reference(&root, &repo, "src/../../.vibe-scratch/later.md").unwrap(),
            root.join(".vibe-scratch/later.md")
        );
        // An absolute path through a symlinked prefix (macOS /var) still matches.
        let written = dir.path().join(".vibe-scratch/later.md");
        assert_eq!(
            resolve_reference(&root, &repo, written.to_str().unwrap()).unwrap(),
            root.join(".vibe-scratch/later.md")
        );
        // A gone checkout keeps its references for replay, also when its
        // path runs through a symlink (macOS /var) and the reference is absolute.
        let gone = dir.path().join("gone");
        assert_eq!(
            resolve_reference(&gone, &gone.join("repo"), "../.vibe-scratch/x.md").unwrap(),
            root.join("gone/.vibe-scratch/x.md")
        );
        let written = gone.join("repo/out.md");
        assert_eq!(
            resolve_reference(&gone, &gone.join("repo"), written.to_str().unwrap()).unwrap(),
            root.join("gone/repo/out.md")
        );
        for escape in ["../../etc/passwd", "../../outside/later.md", "../..", ".."] {
            assert!(resolve_path(&root, &repo, escape).is_err(), "{escape}");
            assert!(resolve_reference(&root, &repo, escape).is_err(), "{escape}");
        }
        #[cfg(unix)]
        {
            // `..` after a symlink leaves its target, as the OS would.
            std::fs::create_dir_all(root.join("out/sub")).unwrap();
            std::os::unix::fs::symlink(root.join("out/sub"), repo.join("dist")).unwrap();
            assert_eq!(
                resolve_reference(&root, &repo, "dist/../report.html").unwrap(),
                root.join("out/report.html")
            );
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("secret"), "synthetic").unwrap();
            std::fs::create_dir(outside.path().join("sub")).unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join(".vibe-scratch/out")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("sub"), repo.join("deep")).unwrap();
            for escape in [
                "../.vibe-scratch/out/secret",
                "../.vibe-scratch/out/later.md",
                "deep/../secret",
            ] {
                assert!(resolve_path(&root, &repo, escape).is_err(), "{escape}");
                assert!(resolve_reference(&root, &repo, escape).is_err(), "{escape}");
            }
        }
    }

    #[tokio::test]
    async fn scratch_attachment_registers_and_rejected_lines_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::create_dir_all(root.join(".vibe-scratch/qr")).unwrap();
        std::fs::write(root.join(".vibe-scratch/qr/a.png"), "png").unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let (session, execution) = (Uuid::new_v4(), Uuid::new_v4());
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.join("repo"),
            Uuid::new_v4(),
            session,
            execution,
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        let entry = NormalizedEntry {
            timestamp: None,
            metadata: None,
            content: "[QR](../.vibe-scratch/qr/a.png \"vibe-artifact\")\n\
                      [Escape](../../etc/passwd \"vibe-artifact\")"
                .into(),
            entry_type: NormalizedEntryType::AssistantMessage,
        };
        observer.observe_entry(0, &entry).await;
        observer.tick(true).await.unwrap();
        let manifest = load(session, execution).await.unwrap().unwrap();
        let [artifact] = manifest.list.artifacts.as_slice() else {
            panic!("{:?}", manifest.list.artifacts);
        };
        assert_eq!(artifact.path.as_deref(), Some(".vibe-scratch/qr/a.png"));
        assert_eq!(artifact.status, ArtifactStatus::Ready);
        assert_eq!(
            manifest.list.warnings,
            ["Attachment not registered: ../../etc/passwd (File is outside workspace)"]
        );
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn managed_attachment_links_are_not_execution_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let files = FileService::new(pool).unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let existing = format!("drawer-artifacts/{}", Uuid::new_v4());
        std::fs::create_dir(root.join("drawer-artifacts")).unwrap();
        std::fs::write(root.join(&existing), "synthetic unrelated disk file").unwrap();
        let text = format!(
            "[Existing]({existing} \"vibe-artifact\")\n[Missing](drawer-artifacts/{} \"vibe-artifact\")",
            Uuid::new_v4()
        );
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            execution,
            files,
        )
        .await
        .unwrap();
        let registration = observer.register_text(&text);
        assert!(registration.files.is_empty() && registration.missing.is_empty());
        let entry = NormalizedEntry {
            timestamp: None,
            metadata: None,
            content: text,
            entry_type: NormalizedEntryType::AssistantMessage,
        };
        observer.observe_entry(0, &entry).await;
        observer.tick(true).await.unwrap();
        let manifest = load(session, execution).await.unwrap().unwrap();
        assert!(manifest.list.artifacts.is_empty());
        assert!(manifest.list.warnings.is_empty());
        assert!(
            transcript_references(&manifest, &root, &root, "synthetic-child", [(0, &entry)])
                .is_empty()
        );
    }

    #[tokio::test]
    async fn only_selected_outputs_consume_the_budget_and_keep_completed_bytes() {
        use executors::logs::{ActionType, NormalizedEntryType, ToolStatus};
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir(root.join("out")).unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let files = FileService::new(pool).unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            execution,
            files.clone(),
        )
        .await
        .unwrap();
        let html = b"<html><head><link rel=\"stylesheet\" href=\"style.css\"></head><body>saved</body></html>";
        std::fs::write(root.join("out/report.html"), html).unwrap();
        std::fs::write(root.join("out/style.css"), "body{color:blue}").unwrap();
        std::fs::create_dir_all(root.join("dist")).unwrap();
        for index in 0..300 {
            std::fs::write(root.join(format!("dist/chunk-{index}.js")), "build output").unwrap();
        }
        // Neither filesystem activity nor successful tool reads publish output.
        tokio::time::sleep(Duration::from_millis(900)).await;
        observer.tick(false).await.unwrap();
        let live = load(session, execution).await.unwrap().unwrap();
        assert!(live.list.artifacts.is_empty());
        assert!(live.list.warnings.is_empty());
        let entry = NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::ToolUse {
                tool_name: "Write".into(),
                action_type: ActionType::FileRead {
                    path: "out/report.html".into(),
                },
                status: ToolStatus::Success,
            },
            content: String::new(),
            metadata: None,
        };
        observer.observe_entry(6, &entry).await;
        observer.tick(false).await.unwrap();
        assert!(
            load(session, execution)
                .await
                .unwrap()
                .unwrap()
                .list
                .artifacts
                .is_empty()
        );
        std::fs::write(root.join("out/diagram.svg"), "<svg/>").unwrap();
        // Above the 20 MiB attachment store cap, below the snapshot cap.
        std::fs::File::create(root.join("out/demo.mp4"))
            .unwrap()
            .set_len(21 * 1024 * 1024)
            .unwrap();
        observer.observe_entry(7, &NormalizedEntry {
            entry_type: NormalizedEntryType::AssistantMessage,
            content: "[report](out/report.html \"vibe-artifact\")\n[diagram](out/diagram.svg \"vibe-artifact\")\n[demo](out/demo.mp4 \"vibe-artifact\")".into(),
            ..entry
        }).await;
        observer.tick(true).await.unwrap();
        drop(observer);
        let completed = load(session, execution).await.unwrap().unwrap();
        assert!(completed.list.complete);
        assert_eq!(completed.list.artifacts.len(), 3);
        assert!(completed.list.warnings.is_empty());
        let video = completed
            .list
            .artifacts
            .iter()
            .find(|a| a.name == "out/demo.mp4")
            .unwrap();
        assert_eq!(video.status, ArtifactStatus::Ready);
        assert_eq!(video.mime, "video/mp4");
        let outputs = completed
            .list
            .artifacts
            .iter()
            .filter(|a| a.name == "out/report.html")
            .collect::<Vec<_>>();
        assert_eq!(outputs.len(), 1);
        let artifact = outputs[0];
        assert_eq!(artifact.source_entry, Some(7));
        assert_eq!(artifact.status, ArtifactStatus::Ready);
        assert_eq!(completed.bundles[&artifact.id].resources.len(), 1);
        std::fs::write(root.join("out/report.html"), "changed after exit").unwrap();
        std::fs::remove_file(root.join("out/report.html")).unwrap();
        files.delete_orphaned_files().await.unwrap();
        let snapshot = directory(session, execution).join(artifact.content_hash.as_ref().unwrap());
        assert_eq!(std::fs::read(snapshot).unwrap(), html);
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn office_documents_convert_to_pdf_when_libreoffice_is_installed() {
        assert!(is_office(
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        ));
        assert!(!is_office("application/pdf"));
        match office_to_pdf(b"{\\rtf1\\ansi Hello}", "note.rtf").await {
            Err(error) if error.to_string().contains("not installed") => {}
            result => {
                let pdf = result.unwrap();
                assert!(pdf.starts_with(b"%PDF"));
                assert!(pdf_to_png(&pdf).await.unwrap().starts_with(b"\x89PNG"));
            }
        }
    }

    #[tokio::test]
    async fn legacy_office_snapshot_converts_on_first_preview() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let files = FileService::new(pool).unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out/note.rtf"), b"{\\rtf1\\ansi Hello}").unwrap();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            execution,
            files.clone(),
        )
        .await
        .unwrap();
        observer
            .observe_entry(
                0,
                &NormalizedEntry {
                    timestamp: None,
                    metadata: None,
                    content: "[doc](out/note.rtf \"vibe-artifact\")".into(),
                    entry_type: NormalizedEntryType::AssistantMessage,
                },
            )
            .await;
        observer.tick(true).await.unwrap();
        drop(observer);
        let mut manifest = load(session, execution).await.unwrap().unwrap();
        let id = manifest.list.artifacts[0].id.clone();
        let resource = |bundle: &ArtifactBundle, mime: &str| {
            bundle
                .resources
                .iter()
                .find(|resource| resource.mime == mime)
                .map(|resource| resource.content_hash.clone())
        };
        async fn save(session: Uuid, execution: Uuid, manifest: &ArtifactManifest) {
            atomic_write(
                &directory(session, execution).join("manifest.json"),
                &serde_json::to_vec(manifest).unwrap(),
            )
            .await
            .unwrap();
        }
        let bundle = &manifest.bundles[&id];
        if bundle.warnings.iter().any(|w| w.contains("not installed")) {
            return;
        }
        let pdf =
            resource(bundle, "application/pdf").unwrap_or_else(|| panic!("{:?}", bundle.warnings));
        assert!(
            resource(bundle, "image/png").is_some(),
            "{:?}",
            bundle.warnings
        );
        // The first shipped build derived only the PDF; its thumbnail is added
        // without converting the office document again.
        manifest
            .bundles
            .get_mut(&id)
            .unwrap()
            .resources
            .retain(|resource| resource.mime == "application/pdf");
        save(session, execution, &manifest).await;
        let backfilled = ensure_document_preview(session, execution, &id, files.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resource(&backfilled, "application/pdf"), Some(pdf));
        assert!(resource(&backfilled, "image/png").is_some());
        // A manifest preserved before conversion existed carries no derived files.
        manifest.bundles.get_mut(&id).unwrap().resources.clear();
        save(session, execution, &manifest).await;
        let converted = ensure_document_preview(session, execution, &id, files)
            .await
            .unwrap()
            .unwrap();
        assert!(resource(&converted, "application/pdf").is_some());
        assert!(resource(&converted, "image/png").is_some());
        let saved = load(session, execution).await.unwrap().unwrap();
        assert!(resource(&saved.bundles[&id], "image/png").is_some());
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn completing_returns_promptly_while_files_keep_changing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let session = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            Uuid::new_v4(),
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut index = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let dir = root.join(format!("burst/{}", index % 50));
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join(format!("{index}.txt")), "x").unwrap();
                    index += 1;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let finished = tokio::time::timeout(Duration::from_secs(5), observer.tick(true)).await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        finished
            .expect("completion waited for the watcher to stop")
            .unwrap();
        assert!(observer.watcher.is_none());
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn slow_watcher_setup_delays_neither_ticks_nor_the_final_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("notes.txt"), "v1").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let (session, execution) = (Uuid::new_v4(), Uuid::new_v4());
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            execution,
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        // A setup that ends only when released, like a walk of a large checkout.
        let gated = |observer: &mut ArtifactObserver| {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let root = root.clone();
            observer.watcher_setup = Some((
                tokio::task::spawn_blocking(move || {
                    let _ = gate.recv();
                    artifact_watcher(root)
                }),
                Instant::now(),
            ));
            release
        };
        let release = gated(&mut observer);
        tokio::time::sleep(Duration::from_millis(600)).await;
        observer
            .observe_entry(
                0,
                &NormalizedEntry {
                    timestamp: None,
                    metadata: None,
                    content: "[notes](notes.txt \"vibe-artifact\")".into(),
                    entry_type: NormalizedEntryType::AssistantMessage,
                },
            )
            .await;
        tokio::time::timeout(Duration::from_secs(1), observer.tick(false))
            .await
            .unwrap()
            .unwrap();
        let hash =
            |observer: &ArtifactObserver| observer.manifest.list.artifacts[0].content_hash.clone();
        let first = hash(&observer);
        assert!(first.is_some());
        assert!(observer.watcher.is_none());

        // No watcher reports this write; attaching one refreshes every output.
        std::fs::write(root.join("notes.txt"), "v2").unwrap();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !observer.watcher_setup.as_ref().unwrap().0.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        observer.tick(false).await.unwrap();
        assert!(observer.watcher.is_some());
        assert_ne!(hash(&observer), first);

        // Completion never waits for a setup still running and keeps the output.
        observer.watcher = None;
        let release = gated(&mut observer);
        std::fs::write(root.join("notes.txt"), "v3").unwrap();
        tokio::time::timeout(Duration::from_secs(1), observer.tick(true))
            .await
            .unwrap()
            .unwrap();
        drop(release);
        let saved = load(session, execution).await.unwrap().unwrap();
        assert!(saved.list.complete);
        assert!(saved.list.warnings.is_empty());
        let notes = saved.list.artifacts[0].content_hash.as_ref().unwrap();
        assert_eq!(
            std::fs::read_to_string(directory(session, execution).join(notes)).unwrap(),
            "v3"
        );
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn failed_or_overdue_watcher_setup_only_warns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let session = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            Uuid::new_v4(),
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        let (_release, gate) = std::sync::mpsc::channel::<()>();
        let stuck = tokio::task::spawn_blocking(move || {
            let _ = gate.recv();
            artifact_watcher(root)
        });
        observer.watcher_setup = Some((stuck, Instant::now() - WATCHER_SETUP_LIMIT));
        tokio::time::timeout(Duration::from_secs(1), observer.tick(false))
            .await
            .unwrap()
            .unwrap();
        assert!(observer.watcher_setup.is_none());

        let failing =
            tokio::task::spawn_blocking(|| artifact_watcher(PathBuf::from("/vk/missing")));
        observer.watcher_setup = Some((failing, Instant::now()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !observer.watcher_setup.as_ref().unwrap().0.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        observer.tick(false).await.unwrap();
        assert!(observer.watcher_setup.is_none() && observer.watcher.is_none());
        let warnings = &observer.manifest.list.warnings;
        assert_eq!(warnings.len(), 2);
        assert_eq!(
            warnings[0],
            "Live artifact updates unavailable: setup took over 30s"
        );
        assert!(warnings[1].starts_with("Live artifact updates unavailable: "));
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn explicit_attachment_limit_counts_unique_outputs_and_reports_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root,
            Uuid::new_v4(),
            session,
            execution,
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        let mut entry = NormalizedEntry {
            timestamp: None,
            metadata: None,
            entry_type: NormalizedEntryType::AssistantMessage,
            content: "[same](https://example.com/same \"vibe-artifact\")\n".repeat(300)
                + "[last](https://example.com/last \"vibe-artifact\")",
        };
        observer.observe_entry(0, &entry).await;
        assert_eq!(
            observer.manifest.list.artifacts.len(),
            2,
            "duplicate links must not hide a later selected result"
        );
        entry.content = (0..257)
            .map(|index| format!("[report](https://example.com/{index} \"vibe-artifact\")\n"))
            .collect();
        observer.observe_entry(1, &entry).await;
        observer.tick(true).await.unwrap();
        let saved = load(session, execution).await.unwrap().unwrap();
        assert_eq!(saved.list.artifacts.len(), MAX_ARTIFACTS);
        assert_eq!(
            saved.list.warnings,
            ["Execution reached the 256 artifact limit"]
        );
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn legacy_replay_preserves_logged_write_and_reports_missing_current_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("repo/reports")).unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let original = "<html><body>original from Write log</body></html>";
        let write = NormalizedEntry {
            timestamp: None,
            metadata: None,
            content: String::new(),
            entry_type: NormalizedEntryType::ToolUse {
                tool_name: "Write".into(),
                status: ToolStatus::Success,
                action_type: ActionType::FileEdit {
                    path: "reports/deleted.html".into(),
                    changes: vec![FileChange::Write {
                        content: original.into(),
                    }],
                },
            },
        };
        let markdown = NormalizedEntry { timestamp: None, metadata: None, content: "[logged](reports/deleted.html \"vibe-artifact\")\n[missing](reports/missing.pdf \"vibe-artifact\")\n```mermaid vibe-artifact\ngraph TD\nA-->B\n```\n```html vibe-artifact\n<html>unfinished".into(), entry_type: NormalizedEntryType::AssistantMessage };
        let workspace = Uuid::new_v4();
        let files = FileService::new(pool).unwrap();
        ArtifactObserver::recover(
            root.clone(),
            root.join("repo"),
            workspace,
            session,
            execution,
            files.clone(),
            BTreeMap::from([(1, write), (2, markdown)]),
            None,
        )
        .await
        .unwrap();
        let manifest = load(session, execution).await.unwrap().unwrap();
        assert!(manifest.list.complete);
        let logged = manifest
            .list
            .artifacts
            .iter()
            .find(|artifact| artifact.name.ends_with("deleted.html"))
            .unwrap();
        assert_eq!(logged.source, "recovered_log");
        assert_eq!(
            std::fs::read_to_string(
                directory(session, execution).join(logged.content_hash.as_ref().unwrap())
            )
            .unwrap(),
            original
        );
        let missing = manifest
            .list
            .artifacts
            .iter()
            .find(|artifact| artifact.name.ends_with("missing.pdf"))
            .unwrap();
        assert_eq!(missing.status, ArtifactStatus::Missing);
        assert!(missing.content_hash.is_none());
        assert!(
            manifest
                .list
                .artifacts
                .iter()
                .any(|artifact| artifact.mime == "text/vnd.mermaid"
                    && artifact.status == ArtifactStatus::Ready)
        );
        assert!(
            manifest
                .list
                .artifacts
                .iter()
                .any(|artifact| artifact.name == "block-1.html"
                    && artifact.status == ArtifactStatus::Error)
        );
        std::fs::write(root.join("repo/reports/deleted.html"), "changed today").unwrap();
        std::fs::write(root.join("repo/reports/missing.pdf"), "new file today").unwrap();
        let child = NormalizedEntry { timestamp: None, metadata: None, entry_type: NormalizedEntryType::AssistantMessage,
            content: "[existing](reports/deleted.html \"vibe-artifact\")\n[missing](reports/missing.pdf \"vibe-artifact\")\n```html vibe-artifact\n<html><script src=\"today.js\"></script>child</html>\n```".into() };
        let recovered = ArtifactObserver::recover(
            root.clone(),
            root.join("repo"),
            workspace,
            session,
            execution,
            files.clone(),
            BTreeMap::from([(1, child.clone())]),
            Some("codex:legacy-child"),
        )
        .await
        .unwrap();
        for artifact in &manifest.list.artifacts {
            let after = recovered
                .list
                .artifacts
                .iter()
                .find(|saved| saved.id == artifact.id)
                .unwrap();
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                serde_json::to_value(artifact).unwrap()
            );
        }
        let refs = preserved_transcript_references(&recovered, "codex:legacy-child");
        assert_eq!(refs.len(), 3);
        let inline = refs
            .iter()
            .find(|artifact| artifact.path.is_none())
            .unwrap();
        assert_eq!(inline.source, "recovered_transcript");
        assert!(
            inline
                .error
                .as_deref()
                .unwrap()
                .contains("currently available")
        );
        assert!(recovered.bundles[&inline.id].resources.is_empty());
        // Old versions still consume the execution budget on later recovery.
        std::fs::File::create(directory(session, execution).join("0".repeat(64)))
            .unwrap()
            .set_len(MAX_EXECUTION_BYTES)
            .unwrap();
        let limited = ArtifactObserver::recover(
            root.clone(),
            root.join("repo"),
            workspace,
            session,
            execution,
            files,
            BTreeMap::from([(
                1,
                NormalizedEntry {
                    content: "```mermaid vibe-artifact\ngraph TD\nA-->new\n```".into(),
                    ..child
                },
            )]),
            Some("claude:other-child"),
        )
        .await
        .unwrap();
        let refs = preserved_transcript_references(&limited, "claude:other-child");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].status, ArtifactStatus::Error);
        assert!(refs[0].error.as_deref().unwrap().contains("512 MiB"));
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn scoped_inline_dependencies_and_concurrent_rename_survive_finalization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let working = root.join("repo-a/nested");
        std::fs::create_dir_all(&working).unwrap();
        std::fs::create_dir_all(root.join("repo-b/out")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("repo-b/.gitignore"), "out/\n").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let files = FileService::new(pool).unwrap();
        let workspace = Uuid::new_v4();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let other_session = Uuid::new_v4();
        let other_execution = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            working.clone(),
            workspace,
            session,
            execution,
            files.clone(),
        )
        .await
        .unwrap();
        let mut concurrent = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            workspace,
            other_session,
            other_execution,
            files.clone(),
        )
        .await
        .unwrap();
        let inline = NormalizedEntry { timestamp: None, metadata: None, entry_type: NormalizedEntryType::AssistantMessage,
            content: "```html vibe-artifact\n<html><head><link rel=\"stylesheet\" href=\"style.css\"></head><body><script src=\"app.js\"></script>inline</body></html>\n```".into() };
        observer.observe_entry(3, &inline).await;
        observer
            .observe_scoped_entry(3, &inline, Some("codex:child-a"))
            .await;
        observer
            .observe_scoped_entry(3, &inline, Some("claude:child-b"))
            .await;
        // Dependencies may be created after a complete streamed code block.
        std::fs::write(
            working.join("style.css"),
            "@import 'cycle.css';body{color:blue}",
        )
        .unwrap();
        std::fs::write(working.join("cycle.css"), "@import 'style.css';").unwrap();
        std::fs::write(working.join("app.js"), "document.body.dataset.ready='true'").unwrap();
        std::fs::write(root.join("repo-b/out/old.html"), "<html>version one</html>").unwrap();
        observer.tick(false).await.unwrap();
        // A rename does not publish either path until the agent selects them.
        std::fs::rename(
            root.join("repo-b/out/old.html"),
            root.join("target/new.html"),
        )
        .unwrap();
        let rename = NormalizedEntry {
            timestamp: None,
            metadata: None,
            content: format!(
                "[old](<{}> \"vibe-artifact\")\n[new](<{}> \"vibe-artifact\")",
                root.join("repo-b/out/old.html").display(),
                root.join("target/new.html").display()
            ),
            entry_type: NormalizedEntryType::AssistantMessage,
        };
        observer.observe_entry(9, &rename).await;
        std::fs::write(root.join("repo-b/out/shared.svg"), "<svg></svg>").unwrap();
        let shared = NormalizedEntry {
            content: format!(
                "[shared](<{}> \"vibe-artifact\")",
                root.join("repo-b/out/shared.svg").display()
            ),
            ..rename
        };
        observer.observe_entry(10, &shared).await;
        concurrent.observe_entry(10, &shared).await;
        // Cancellation uses the same finalizer without needing any mounted UI.
        observer.tick(true).await.unwrap();
        concurrent.tick(true).await.unwrap();
        assert!(observer.watcher.is_none());
        let saved = load(session, execution).await.unwrap().unwrap();
        let inline_results = saved
            .list
            .artifacts
            .iter()
            .filter(|artifact| artifact.name == "block-0.html")
            .collect::<Vec<_>>();
        assert_eq!(inline_results.len(), 3);
        assert_eq!(
            inline_results
                .iter()
                .map(|artifact| &artifact.id)
                .collect::<HashSet<_>>()
                .len(),
            3
        );
        for artifact in inline_results {
            let bundle = &saved.bundles[&artifact.id];
            assert_eq!(
                bundle.base_path.as_deref(),
                Some("repo-a/nested/block-0.html")
            );
            assert_eq!(bundle.resources.len(), 3);
            assert!(
                bundle
                    .resources
                    .iter()
                    .all(|resource| resource.path.starts_with("repo-a/nested/"))
            );
        }
        let mapped =
            transcript_references(&saved, &root, &working, "codex:child-a", [(3, &inline)]);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].source_entry, Some(3));
        assert_eq!(mapped[0].source_scope.as_deref(), Some("codex:child-a"));
        let old_entry = NormalizedEntry {
            content: inline.content.replace(" vibe-artifact", ""),
            ..inline.clone()
        };
        assert_eq!(
            transcript_references(&saved, &root, &working, "codex:child-a", [(3, &old_entry)])
                .len(),
            1,
            "preserved legacy bindings must survive the new discovery policy"
        );
        assert!(
            saved
                .list
                .artifacts
                .iter()
                .any(
                    |artifact| artifact.path.as_deref() == Some("target/new.html")
                        && artifact.source_entry == Some(9)
                        && artifact.status == ArtifactStatus::Ready
                )
        );
        assert!(
            saved
                .list
                .artifacts
                .iter()
                .any(
                    |artifact| artifact.path.as_deref() == Some("repo-b/out/old.html")
                        && artifact.status == ArtifactStatus::Missing
                )
        );
        let other = load(other_session, other_execution).await.unwrap().unwrap();
        let observed = other
            .list
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "repo-b/out/shared.svg")
            .unwrap();
        assert_eq!(observed.source, "assistant_attachment");
        assert_eq!(observed.source_entry, Some(10));
        assert!(
            !other
                .list
                .artifacts
                .iter()
                .any(|artifact| artifact.name == "target/new.html")
        );
        let first = saved
            .list
            .artifacts
            .iter()
            .find(|artifact| artifact.name == observed.name)
            .unwrap();
        assert_ne!(first.id, observed.id);
        assert_eq!(first.content_hash, observed.content_hash);
        std::fs::remove_dir_all(&working).unwrap();
        files.delete_orphaned_files().await.unwrap();
        for bundle in saved.bundles.values() {
            for resource in &bundle.resources {
                assert!(
                    directory(session, execution)
                        .join(&resource.content_hash)
                        .is_file()
                );
            }
        }
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(
            other_session,
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn child_collection_survives_missing_transcript_and_old_manifest_fields() {
        use executors::logs::SubagentControl;
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let transcript = tempfile::tempdir().unwrap();
        let task_file = transcript
            .path()
            .join("agent-session/subagents/agent-child.jsonl");
        std::fs::create_dir_all(task_file.parent().unwrap()).unwrap();
        std::fs::write(
            &task_file,
            include_str!(
                "../../../executors/tests/fixtures/artifacts/claude-2.1.258-subagent.jsonl"
            )
            .replace("```html", "```html vibe-artifact")
            .replace("```mermaid", "```mermaid vibe-artifact"),
        )
        .unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root,
            Uuid::new_v4(),
            session,
            execution,
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        observer.set_agent_session_id("agent-session");
        observer
            .observe_entry(
                2,
                &NormalizedEntry {
                    timestamp: None,
                    metadata: None,
                    content: String::new(),
                    entry_type: NormalizedEntryType::ToolUse {
                        tool_name: "Agent".into(),
                        status: ToolStatus::Success,
                        action_type: ActionType::TaskCreate {
                            description: "Counter example".into(),
                            subagent_type: None,
                            result: None,
                            last_activity: None,
                            duration_ms: None,
                            control: Some(SubagentControl {
                                can_open_transcript: true,
                                can_stop: false,
                                target: SubagentControlTarget::ClaudeCode {
                                    task_id: "child".into(),
                                    output_file: Some(task_file.to_string_lossy().into_owned()),
                                },
                            }),
                        },
                    },
                },
            )
            .await;
        observer.tick(true).await.unwrap();
        // A growing transcript eventually loses stable entry ordinals. Keep
        // captured results and stop repeatedly polling its oversized tail.
        std::fs::write(
            &task_file,
            " ".repeat(subagent_transcript::TRANSCRIPT_MAX_BYTES + 1),
        )
        .unwrap();
        observer
            .subagents
            .get_mut("claude:child")
            .unwrap()
            .saved_terminal = false;
        observer.tick(true).await.unwrap();
        assert!(observer.subagents["claude:child"].saved_terminal);
        std::fs::remove_file(&task_file).unwrap();
        let saved = load(session, execution).await.unwrap().unwrap();
        let refs = preserved_transcript_references(&saved, "claude:child");
        assert_eq!(refs.len(), 2);
        assert!(
            refs.iter()
                .all(|artifact| artifact.status == ArtifactStatus::Ready)
        );
        assert!(preserved_transcript_references(&saved, "claude:another-child").is_empty());
        assert!(saved.list.complete);
        // Optional additions must not prevent replaying the initial sidecar format.
        let mut old = serde_json::to_value(&saved).unwrap();
        old.as_object_mut().unwrap().remove("transcripts");
        for artifact in old["list"]["artifacts"].as_array_mut().unwrap() {
            artifact.as_object_mut().unwrap().remove("source_scope");
        }
        for bundle in old["bundles"].as_object_mut().unwrap().values_mut() {
            bundle.as_object_mut().unwrap().remove("base_path");
        }
        let legacy: ArtifactManifest = serde_json::from_value(old).unwrap();
        assert_eq!(legacy.list.artifacts.len(), 2);
        assert!(legacy.transcripts.is_empty());
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dependency_paths_match_events_for_files_that_do_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(
            dependency_paths(&root.join("out/../link/late.css")),
            [root.join("link/late.css"), root.join("real/late.css")]
        );
        assert_eq!(
            dependency_paths(&root.join("assets/./late.css")),
            [root.join("assets/late.css")]
        );
    }

    #[tokio::test]
    async fn dependencies_in_unwatched_directories_refresh_without_events() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/lib")).unwrap();
        std::fs::write(
            root.join("out/page.html"),
            "<html><link rel=\"stylesheet\" href=\"../node_modules/lib/theme.css\"></html>",
        )
        .unwrap();
        std::fs::write(root.join("node_modules/lib/theme.css"), "a{color:red}").unwrap();
        std::fs::write(root.join("notes.txt"), "v1").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            Uuid::new_v4(),
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        observer
            .observe_entry(
                0,
                &NormalizedEntry {
                    timestamp: None,
                    metadata: None,
                    content: "[page](out/page.html \"vibe-artifact\")".into(),
                    entry_type: NormalizedEntryType::AssistantMessage,
                },
            )
            .await;
        observer.tick(false).await.unwrap();
        settle(&mut observer).await;
        let theme = |observer: &ArtifactObserver| {
            let bundle = observer.manifest.bundles.values().next().unwrap();
            bundle.resources[0].content_hash.clone()
        };
        let before = theme(&observer);
        // The watcher never reports node_modules; neither does an unrelated
        // save rebundle the page.
        std::fs::write(root.join("notes.txt"), "v2").unwrap();
        assert_eq!(settle(&mut observer).await.bundles, 0);
        std::fs::write(root.join("node_modules/lib/theme.css"), "a{color:blue}").unwrap();
        assert_eq!(settle(&mut observer).await.bundles, 1);
        assert_ne!(theme(&observer), before);
        drop(observer);
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }

    /// Runs one live tick after the watcher has delivered a change.
    async fn settle(observer: &mut ArtifactObserver) -> IoCounts {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        observer.io = IoCounts::default();
        observer.tick(false).await.unwrap();
        observer.io
    }

    #[tokio::test]
    async fn live_ticks_refresh_only_artifacts_whose_dependencies_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("out/report.html"),
            "<html><link rel=\"stylesheet\" href=\"style.css\"><img src=\"logo.png\"></html>",
        )
        .unwrap();
        std::fs::write(root.join("out/style.css"), "body{color:red}").unwrap();
        std::fs::write(root.join("out/next.css"), "body{color:green}").unwrap();
        std::fs::write(root.join("out/logo.png"), "logo-v1").unwrap();
        std::fs::write(root.join("out/chart.png"), "chart").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let execution = Uuid::new_v4();
        let mut observer = ArtifactObserver::start(
            root.clone(),
            root.clone(),
            Uuid::new_v4(),
            session,
            execution,
            FileService::new(pool).unwrap(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        observer
            .observe_entry(
                0,
                &NormalizedEntry {
                    timestamp: None,
                    metadata: None,
                    content: "[report](out/report.html \"vibe-artifact\")\n[chart](out/chart.png \"vibe-artifact\")\n```html vibe-artifact\n<html><link rel=\"stylesheet\" href=\"assets/late.css\"></html>\n```".into(),
                    entry_type: NormalizedEntryType::AssistantMessage,
                },
            )
            .await;
        observer.tick(false).await.unwrap();
        settle(&mut observer).await;
        let id = |name: &str| {
            observer
                .manifest
                .list
                .artifacts
                .iter()
                .find(|artifact| artifact.name == name)
                .unwrap()
                .id
                .clone()
        };
        let (report, inline, chart) = (
            id("out/report.html"),
            id("block-0.html"),
            id("out/chart.png"),
        );
        let resource = |observer: &ArtifactObserver, id: &str, path: &str| {
            observer.manifest.bundles[id]
                .resources
                .iter()
                .find(|resource| resource.path == path)
                .map(|resource| resource.content_hash.clone())
        };
        let mut counts = Vec::new();

        std::fs::write(root.join("src/main.rs"), "fn main() { run() }").unwrap();
        counts.push(("unrelated source", settle(&mut observer).await));

        let logo = resource(&observer, &report, "out/logo.png");
        std::fs::write(root.join("out/logo.png"), "logo-v2").unwrap();
        counts.push(("dependency changed", settle(&mut observer).await));
        assert_ne!(resource(&observer, &report, "out/logo.png"), logo);

        std::fs::write(
            root.join("out/report.html"),
            "<html><link rel=\"stylesheet\" href=\"style.css\"><img src=\"logo.png\">v2</html>",
        )
        .unwrap();
        std::fs::write(root.join("out/style.css"), "body{color:blue}").unwrap();
        counts.push(("artifact and dependency", settle(&mut observer).await));

        std::fs::write(root.join("out/style.css"), "body{color:blue}").unwrap();
        counts.push(("same content", settle(&mut observer).await));

        std::fs::rename(root.join("out/style.css"), root.join("out/style.old")).unwrap();
        counts.push(("renamed away", settle(&mut observer).await));
        assert_eq!(resource(&observer, &report, "out/style.css"), None);
        assert!(
            observer.manifest.bundles[&report]
                .warnings
                .contains(&"Missing or disallowed dependency: style.css".to_string())
        );

        std::fs::rename(root.join("out/next.css"), root.join("out/style.css")).unwrap();
        counts.push(("renamed into place", settle(&mut observer).await));
        assert!(resource(&observer, &report, "out/style.css").is_some());
        assert!(observer.manifest.bundles[&report].warnings.is_empty());

        std::fs::remove_file(root.join("out/logo.png")).unwrap();
        counts.push(("dependency deleted", settle(&mut observer).await));
        assert_eq!(resource(&observer, &report, "out/logo.png"), None);

        assert_eq!(resource(&observer, &inline, "assets/late.css"), None);
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/late.css"), "p{margin:0}").unwrap();
        counts.push(("missing reference created", settle(&mut observer).await));
        assert!(resource(&observer, &inline, "assets/late.css").is_some());

        // A directory event covers the files below it.
        std::fs::rename(root.join("assets"), root.join("assets-old")).unwrap();
        counts.push(("parent directory renamed", settle(&mut observer).await));
        assert_eq!(resource(&observer, &inline, "assets/late.css"), None);
        std::fs::rename(root.join("assets-old"), root.join("assets")).unwrap();
        counts.push(("parent directory restored", settle(&mut observer).await));
        assert!(resource(&observer, &inline, "assets/late.css").is_some());

        // Same content hash, new status: both the list and the bundle change.
        let status = |observer: &ArtifactObserver| {
            let mut listed = observer.manifest.list.artifacts.iter();
            let listed = listed.find(|artifact| artifact.id == chart).unwrap();
            (
                listed.status.clone(),
                observer.manifest.bundles[&chart].artifact.status.clone(),
            )
        };
        std::fs::rename(root.join("out/chart.png"), root.join("out/chart.old")).unwrap();
        counts.push(("artifact renamed away", settle(&mut observer).await));
        assert_eq!(
            status(&observer),
            (ArtifactStatus::Missing, ArtifactStatus::Missing)
        );
        std::fs::rename(root.join("out/chart.old"), root.join("out/chart.png")).unwrap();
        counts.push(("artifact restored", settle(&mut observer).await));
        assert_eq!(
            status(&observer),
            (ArtifactStatus::Ready, ArtifactStatus::Ready)
        );

        // Signals that may hide a change refresh every output once.
        let ((_, receiver, _), dropped) = observer.watcher.as_mut().unwrap();
        dropped.store(true, Ordering::Relaxed);
        let (mut events, injected) = futures::channel::mpsc::channel(4);
        *receiver = injected;
        observer.io = IoCounts::default();
        observer.tick(false).await.unwrap();
        counts.push(("dropped burst", observer.io));
        let rescan =
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
        events
            .try_send(Ok(vec![notify_debouncer_full::DebouncedEvent::new(
                rescan,
                std::time::Instant::now(),
            )]))
            .unwrap();
        observer.io = IoCounts::default();
        observer.tick(false).await.unwrap();
        counts.push(("rescan", observer.io));
        events
            .try_send(Ok(vec![notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any),
                std::time::Instant::now(),
            )]))
            .unwrap();
        observer.io = IoCounts::default();
        observer.tick(false).await.unwrap();
        counts.push(("pathless event", observer.io));
        events
            .try_send(Err(vec![notify::Error::generic("watch lost")]))
            .unwrap();
        observer.io = IoCounts::default();
        observer.tick(false).await.unwrap();
        counts.push(("watcher error", observer.io));

        // The last change never reaches the observer; completion still keeps it.
        observer.watcher.take();
        std::fs::write(root.join("assets/late.css"), "p{margin:1px}").unwrap();
        observer.io = IoCounts::default();
        tokio::time::timeout(Duration::from_secs(5), observer.tick(true))
            .await
            .unwrap()
            .unwrap();
        counts.push(("complete", observer.io));
        let saved = load(session, execution).await.unwrap().unwrap();
        let late = saved.bundles[&inline]
            .resources
            .iter()
            .find(|resource| resource.path == "assets/late.css")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(directory(session, execution).join(&late.content_hash))
                .unwrap(),
            "p{margin:1px}"
        );
        for (step, io) in &counts {
            eprintln!("{step:>26}: {io:?}");
        }
        // (snapshots, bundles, manifest writes) per step; only the touched
        // bundle rereads its dependencies, and equal results are not written.
        let expected = [
            ("unrelated source", (0, 0, 0)),
            ("dependency changed", (2, 1, 1)),
            ("artifact and dependency", (3, 1, 1)),
            ("same content", (2, 1, 0)),
            ("renamed away", (1, 1, 1)),
            ("renamed into place", (2, 1, 1)),
            ("dependency deleted", (1, 1, 1)),
            ("missing reference created", (1, 1, 1)),
            ("parent directory renamed", (0, 1, 1)),
            ("parent directory restored", (1, 1, 1)),
            ("artifact renamed away", (1, 1, 1)),
            ("artifact restored", (1, 1, 1)),
            ("dropped burst", (4, 3, 0)),
            ("rescan", (4, 3, 0)),
            ("pathless event", (4, 3, 0)),
            ("watcher error", (4, 3, 0)),
            ("complete", (4, 3, 1)),
        ];
        assert_eq!(counts.len(), expected.len());
        for ((step, io), (name, (snapshots, bundles, writes))) in counts.iter().zip(expected) {
            assert_eq!(*step, name);
            assert_eq!(
                (io.snapshots, io.bundles, io.writes),
                (snapshots, bundles, writes),
                "{step}"
            );
        }
        assert!(counts[..12].iter().all(|(_, io)| io.events > 0));
        tokio::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(session))
            .await
            .unwrap();
    }
}
