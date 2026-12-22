//! Android Storage Access Framework (SAF) descriptors and staging-path mapping.
//!
//! LoopCraft's engine works on regular filesystem paths. On Android we copy opened `content://`
//! documents into app-private storage (preserving file extensions) and keep a map from local
//! staging paths back to their originating SAF URI (or folder tree URI for stem exports). When
//! `LoopcraftApp`'s `FileSavedHook` fires, the bridge copies the finished bytes back out to the
//! user-selected SAF destination.

use std::collections::HashMap;
use std::path::Path;

use loopcraft_ui_egui::FileDialog;

/// Action sent to Kotlin's `SafBridge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafMode {
    OpenDocument,
    CreateDocument,
    OpenDocumentTree,
    /// A tree picked to *read* from (the browser's Add folder): its contents are imported
    /// into app-private staging before the pick completes, unlike [`SafMode::OpenDocumentTree`]
    /// whose staging folder stays empty for an export to be written into.
    AddFolder,
}

impl SafMode {
    pub fn as_i32(self) -> i32 {
        match self {
            SafMode::OpenDocument => 0,
            SafMode::CreateDocument => 1,
            SafMode::OpenDocumentTree => 2,
            SafMode::AddFolder => 3,
        }
    }
}

/// Complete specification passed to `MainActivity.openSafPicker`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafRequest {
    pub mode: SafMode,
    pub mime: &'static str,
    pub suggested_name: &'static str,
}

/// Maps a LoopCraft [`FileDialog`] variant to the matching Android SAF request.
/// Returns `None` for desktop-only plugin folder scanning.
pub fn request_for(dialog: FileDialog) -> Option<SafRequest> {
    Some(match dialog {
        FileDialog::Open => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "project.loopproj" },
        FileDialog::Save => SafRequest { mode: SafMode::CreateDocument, mime: "application/octet-stream", suggested_name: "untitled.loopproj" },
        FileDialog::ExportWav => SafRequest { mode: SafMode::CreateDocument, mime: "audio/wav", suggested_name: "song.wav" },
        FileDialog::ExportFlac => SafRequest { mode: SafMode::CreateDocument, mime: "audio/flac", suggested_name: "song.flac" },
        FileDialog::ExportMp3 => SafRequest { mode: SafMode::CreateDocument, mime: "audio/mpeg", suggested_name: "song.mp3" },
        FileDialog::ExportOgg => SafRequest { mode: SafMode::CreateDocument, mime: "audio/ogg", suggested_name: "song.ogg" },
        FileDialog::ExportMidi => SafRequest { mode: SafMode::CreateDocument, mime: "audio/midi", suggested_name: "song.mid" },
        FileDialog::ExportZip => SafRequest { mode: SafMode::CreateDocument, mime: "application/zip", suggested_name: "song.zip" },
        FileDialog::OpenZip => SafRequest { mode: SafMode::OpenDocument, mime: "application/zip", suggested_name: "song.zip" },
        FileDialog::ImportAudio => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "sample.wav" },
        FileDialog::ImportMidi => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "pattern.mid" },
        FileDialog::ExportFolder => SafRequest { mode: SafMode::OpenDocumentTree, mime: "vnd.android.document/directory", suggested_name: "" },
        FileDialog::AddFolder => SafRequest { mode: SafMode::AddFolder, mime: "vnd.android.document/directory", suggested_name: "" },
        FileDialog::SaveMixerState => SafRequest { mode: SafMode::CreateDocument, mime: "application/octet-stream", suggested_name: "track.loopmix" },
        FileDialog::OpenMixerState => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "track.loopmix" },
        FileDialog::SaveChannelState => SafRequest { mode: SafMode::CreateDocument, mime: "application/octet-stream", suggested_name: "channel.loopchan" },
        FileDialog::OpenChannelState => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "channel.loopchan" },
        FileDialog::OpenSoundFont => SafRequest { mode: SafMode::OpenDocument, mime: "*/*", suggested_name: "soundfont.sf2" },
        FileDialog::PluginFolder => return None,
    })
}

/// Destination mapping recorded when a SAF document or tree is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafTarget {
    pub uri: String,
    pub is_tree: bool,
}

/// Tracks local staging paths associated with Android SAF URIs.
#[derive(Debug, Default)]
pub struct SafRegistry {
    files: HashMap<String, String>,
    trees: HashMap<String, String>,
}

impl SafRegistry {
    pub fn register(&mut self, local_path: String, saf_uri: String, is_tree: bool) {
        if saf_uri.is_empty() || local_path.is_empty() {
            return;
        }
        if is_tree {
            self.trees.insert(local_path, saf_uri);
        } else {
            self.files.insert(local_path, saf_uri);
        }
    }

    /// Resolves a written local file path to the SAF URI that should receive its contents.
    /// Exact file matches take precedence; otherwise checks parent staging directories for stems.
    pub fn resolve(&self, local_path: &str) -> Option<SafTarget> {
        if let Some(uri) = self.files.get(local_path) {
            return Some(SafTarget { uri: uri.clone(), is_tree: false });
        }
        // The engine appends its project extension to a picked path that had none, so the staging
        // name registered when the document was created can be this path without its last suffix.
        if let Some((head, tail)) = local_path.rsplit_once('.')
            && !head.is_empty()
            && !tail.is_empty()
            && let Some(uri) = self.files.get(head)
        {
            return Some(SafTarget { uri: uri.clone(), is_tree: false });
        }
        // Check with normalized parent directory for multi-file folder exports (e.g. stems).
        let path = Path::new(local_path);
        for (dir, uri) in &self.trees {
            let dir_path = Path::new(dir);
            if path == dir_path || path.starts_with(dir_path) {
                return Some(SafTarget { uri: uri.clone(), is_tree: true });
            }
        }
        None
    }

    /// Writes the registry to `path` so staging paths chosen in one run of the app still resolve
    /// to their `content://` URIs in the next (File ▸ Recent reopens a saved project).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::json!({ "files": self.files, "trees": self.trees });
        std::fs::write(path, serde_json::to_vec(&json).map_err(std::io::Error::other)?)
    }

    /// The registry as saved by [`SafRegistry::save`], or an empty one when there is none yet.
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return Self::default();
        };
        let map = |key: &str| {
            value
                .get(key)
                .cloned()
                .and_then(|v| serde_json::from_value::<HashMap<String, String>>(v).ok())
                .unwrap_or_default()
        };
        Self { files: map("files"), trees: map("trees") }
    }
}

/// Classifies an incoming Android `ACTION_VIEW` file path into the LoopCraft command to run.
pub fn open_command_for(path: &str) -> Option<(&'static str, &'static str)> {
    let ext = Path::new(path).extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    match ext.as_str() {
        "loopproj" => Some(("file.open", "path")),
        "zip" => Some(("file.openZip", "path")),
        "mid" | "midi" => Some(("file.importMidi", "path")),
        "wav" | "aif" | "aiff" | "flac" | "mp3" | "ogg" | "m4a" | "aac" | "alac" | "caf" | "sf2" => Some(("file.importSample", "path")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dialogs_and_hides_plugin_folders() {
        assert_eq!(request_for(FileDialog::PluginFolder), None);
        assert_eq!(request_for(FileDialog::ExportWav).map(|r| r.mode), Some(SafMode::CreateDocument));
        assert_eq!(request_for(FileDialog::ExportFolder).map(|r| r.mode), Some(SafMode::OpenDocumentTree));
        assert_eq!(request_for(FileDialog::AddFolder).map(|r| r.mode), Some(SafMode::AddFolder));
        assert_eq!(request_for(FileDialog::Open).map(|r| r.mode), Some(SafMode::OpenDocument));
    }

    #[test]
    fn a_staging_name_without_an_extension_resolves_after_the_engine_adds_one() {
        let mut reg = SafRegistry::default();
        // What Kotlin registers when the save sheet's name had no `.loopproj`…
        reg.register("/data/files/exports/ab12cd34_my song".into(), "content://doc/save".into(), false);
        // …and the path the engine actually wrote, having appended the project extension.
        assert_eq!(
            reg.resolve("/data/files/exports/ab12cd34_my song.loopproj"),
            Some(SafTarget { uri: "content://doc/save".into(), is_tree: false })
        );
        // An unrelated path never matches by the fallback.
        assert_eq!(reg.resolve("/data/files/exports/zz_other.loopproj"), None);
    }

    #[test]
    fn the_registry_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("saf-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("saf-registry.json");
        let mut reg = SafRegistry::default();
        reg.register("/data/files/exports/a_x.loopproj".into(), "content://doc/a".into(), false);
        reg.register("/data/cache/saf_trees/stems".into(), "content://tree/b".into(), true);
        reg.save(&path).expect("save");
        let loaded = SafRegistry::load(&path);
        assert_eq!(
            loaded.resolve("/data/files/exports/a_x.loopproj"),
            Some(SafTarget { uri: "content://doc/a".into(), is_tree: false })
        );
        assert_eq!(
            loaded.resolve("/data/cache/saf_trees/stems/kick.wav"),
            Some(SafTarget { uri: "content://tree/b".into(), is_tree: true })
        );
        let _ = std::fs::remove_dir_all(&dir);
        // A missing or corrupt file is an empty registry, not a failure.
        assert!(SafRegistry::load(&dir.join("absent.json")).files.is_empty());
        std::fs::write(&path, b"not json").ok();
        assert!(SafRegistry::load(&path).files.is_empty());
    }

    #[test]
    fn resolves_single_files_and_stem_export_trees() {
        let mut reg = SafRegistry::default();
        reg.register("/data/files/exports/song.wav".into(), "content://doc/1".into(), false);
        reg.register("/data/cache/saf_trees/stems".into(), "content://tree/9".into(), true);

        assert_eq!(
            reg.resolve("/data/files/exports/song.wav"),
            Some(SafTarget { uri: "content://doc/1".into(), is_tree: false })
        );
        assert_eq!(
            reg.resolve("/data/cache/saf_trees/stems/kick.wav"),
            Some(SafTarget { uri: "content://tree/9".into(), is_tree: true })
        );
        assert_eq!(reg.resolve("/data/files/other.wav"), None);
    }

    #[test]
    fn routes_incoming_view_intents_by_extension() {
        assert_eq!(open_command_for("/tmp/beat.LOOPPROJ"), Some(("file.open", "path")));
        assert_eq!(open_command_for("/tmp/pack.zip"), Some(("file.openZip", "path")));
        assert_eq!(open_command_for("/tmp/melody.mid"), Some(("file.importMidi", "path")));
        assert_eq!(open_command_for("/tmp/snare.wav"), Some(("file.importSample", "path")));
        assert_eq!(open_command_for("/tmp/readme.txt"), None);
    }
}
