//! ArchiveExtension (bundled): archives as directories (the `@/archive`
//! mount), unpacking a whole archive or members picked inside it, and
//! packing. Every operation runs through core's command builder (`cmdop`'s
//! generic `start`), so it shares copy / move's form (doc/CMDOP.md).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use super::listing::{self, ArchiveProvider, Cache};
use crate::core::{AppState, Entry, ExtensionIntent, ExtensionValue, Intent, OptionStore};
use crate::extension::settings::SettingsNode;
use crate::extension::Extension;
use crate::script::condition::Conditions;
use crate::services::command::CommandDef;
use crate::services::resolver::{ArgEl, Candidate, Kind, OptDef, ResolverEntry, Slot};
use crate::vfs::{vfs_root, VfsProvider};

const ID: &str = "archive";
const KEYMAP_SCHEME: &str = include_str!("keymap.scm");
const OPTIONS_SCHEME: &str = include_str!("options.scm");

pub struct ArchiveExtension {
    cache: Arc<Cache>,
    options: Arc<OnceLock<Arc<OptionStore>>>,
}

impl ArchiveExtension {
    pub fn new() -> Self {
        ArchiveExtension { cache: Arc::default(), options: Arc::default() }
    }
}

fn ext_intent(name: &str) -> Intent {
    Intent::Extension(ExtensionIntent { extension: ID.into(), intent: name.into(), data: ExtensionValue::Nil })
}

/// Whether `cwd` is inside an archive (below the `@/archive` listing).
fn in_archive(cwd: &Path) -> bool {
    cwd.strip_prefix(vfs_root().join(listing::MOUNT)).is_ok_and(|rel| rel.components().next().is_some())
}

/// `cmdop`'s `start` with the given fields.
fn start(fields: Vec<(&str, ExtensionValue)>) -> Vec<Intent> {
    vec![Intent::Extension(ExtensionIntent {
        extension: "cmdop".into(),
        intent: "start".into(),
        data: ExtensionValue::Map(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
    })]
}

fn text(s: impl Into<String>) -> ExtensionValue {
    ExtensionValue::String(s.into())
}

/// The theme screen's way into the mount, which `@` does not list.
struct ArchiveNode;

impl SettingsNode for ArchiveNode {
    fn anchor(&self) -> (&str, &str) {
        (ID, "")
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        if path.ends_with(ID) {
            Ok(vec![Entry::virtual_dir(vfs_root().join(listing::MOUNT), "Opened archives".into())])
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "no such archive setting"))
        }
    }
}

impl Extension for ArchiveExtension {
    fn id(&self) -> &str {
        ID
    }

    fn about(&self) -> crate::extension::About {
        crate::extension::About::new("Archive", "Browse archives as folders, unpack them or picked members, pack a selection")
    }

    fn register_conditions(&self, c: &mut Conditions) {
        c.register(
            "cursor-is-archive",
            Box::new(|s| s.current_entry().is_some_and(|e| !e.is_dir && listing::is_archive_name(&e.name))),
        );
        c.register("in-archive", Box::new(|s| in_archive(&s.cwd)));
    }

    fn scheme_source(&self) -> Option<String> {
        Some(KEYMAP_SCHEME.to_string())
    }

    fn option_scheme(&self) -> Option<String> {
        Some(OPTIONS_SCHEME.to_string())
    }

    fn bind_store(&self, store: &Arc<OptionStore>) {
        let _ = self.options.set(store.clone());
    }

    fn vfs_providers(&self) -> Vec<Box<dyn VfsProvider>> {
        vec![Box::new(ArchiveProvider { cache: self.cache.clone(), options: self.options.clone() })]
    }

    fn settings_nodes(&self) -> Vec<Arc<dyn SettingsNode>> {
        vec![Arc::new(ArchiveNode)]
    }

    fn commands(&self) -> Vec<CommandDef> {
        let cmd = |name: &str, description: &str| CommandDef {
            name: name.into(),
            description: description.into(),
            intent: ext_intent(name),
        };
        vec![
            cmd("pack", "pack the targets into an archive"),
            cmd("unpack", "extract the archive under the cursor"),
            cmd("extract", "extract the picked members of the archive shown"),
        ]
    }

    fn resolver_entries(&self) -> Vec<ResolverEntry> {
        let lit = |s: &str| ArgEl::Lit(s.to_string());
        let ph = ArgEl::Ph;
        let opt = |token: &str, label: &str| OptDef { token: token.into(), label: label.into() };
        let native = |argv: Vec<ArgEl>| Candidate { kind: Kind::Native, argv };
        let keep = opt("-k", "keep existing files: never overwrite");
        vec![
            ResolverEntry {
                key: "archive:pack".into(),
                destructive: false,
                options: vec![opt("-h", "follow symbolic links, packing what they point to")],
                // `-a`: the format follows the archive's name (.tar.gz, .zip, .7z, …).
                candidates: ["bsdtar", "tar"]
                    .iter()
                    .map(|t| native(vec![lit(t), lit("-a"), lit("-c"), ph(Slot::Opts), lit("-f"), ph(Slot::Dst), ph(Slot::Names)]))
                    .collect(),
            },
            ResolverEntry {
                key: "archive:unpack".into(),
                destructive: false,
                options: vec![keep.clone()],
                candidates: ["bsdtar", "tar"]
                    .iter()
                    .map(|t| native(vec![lit(t), lit("-x"), ph(Slot::Opts), lit("-f"), ph(Slot::Src), lit("-C"), ph(Slot::Dst)]))
                    .collect(),
            },
            ResolverEntry {
                key: "archive:extract".into(),
                destructive: false,
                options: vec![keep],
                candidates: vec![native(vec![
                    lit("bsdtar"),
                    lit("-x"),
                    ph(Slot::Opts),
                    lit("-f"),
                    ph(Slot::Src),
                    lit("-C"),
                    ph(Slot::Dst),
                    ph(Slot::Paths),
                ])],
            },
        ]
    }

    fn handle_intent(&self, intent: &ExtensionIntent, state: &AppState) -> Vec<Intent> {
        match intent.intent.as_str() {
            "pack" => {
                if crate::vfs::is_virtual(&state.cwd) {
                    return vec![Intent::Notify("Pack: only files on disk can be packed".into())];
                }
                let name = match state.targets().as_slice() {
                    [one] => format!("{}.tar.gz", one.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()),
                    _ => "archive.tar.gz".into(),
                };
                if name.to_lowercase().ends_with(".rar") {
                    return vec![Intent::Notify("Pack: rar archives cannot be created".into())];
                }
                start(vec![("op", text("archive:pack")), ("title", text("Pack")), ("dest", text("dir+name")), ("name", text(name))])
            }
            "pack-virtual" => vec![Intent::Notify("Pack: only files on disk can be packed".into())],
            "unpack" => start(vec![("op", text("archive:unpack")), ("title", text("Unpack")), ("dest", text("dir"))]),
            "extract" => self.extract(state),
            _ => vec![],
        }
    }
}

impl ArchiveExtension {
    /// Unpack the targets inside the archive shown: `src` is the archive,
    /// `paths` the members, and the folder holding the archive is browsed
    /// first.
    fn extract(&self, state: &AppState) -> Vec<Intent> {
        let mut archive: Option<PathBuf> = None;
        let mut members = Vec::new();
        for target in state.targets() {
            let Some((file, member)) = listing::split(&target) else { continue };
            if member.is_empty() || archive.as_ref().is_some_and(|a| *a != file) {
                continue;
            }
            archive = Some(file);
            members.push(ExtensionValue::String(member));
        }
        let Some(file) = archive.filter(|_| !members.is_empty()) else {
            return vec![Intent::Notify("Unpack: nothing picked inside the archive".into())];
        };
        let dir = file.parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned();
        start(vec![
            ("op", text("archive:extract")),
            ("title", text("Unpack")),
            ("dest", text("dir")),
            ("src", text(file.to_string_lossy())),
            ("paths", ExtensionValue::List(members)),
            ("dir", text(dir)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Members picked inside an archive open the builder on that archive
    /// (`src`), the members (`paths`), and the folder holding it (`dir`).
    #[test]
    fn extract_hands_the_archive_and_its_members_to_the_builder() {
        let dir = std::env::temp_dir().join(format!("wasdf-extract-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.zip");
        std::fs::write(&file, b"").unwrap();
        let top = listing::mount_path(&file);
        let mut state = AppState::new(top.join("docs"));
        state.entries = vec![
            Entry::virtual_leaf(top.join("docs/x.md"), "x.md".into()),
            Entry::virtual_leaf(top.join("docs/y.md"), "y.md".into()),
        ];
        state.selection = state.entries.iter().map(|e| e.path.clone()).collect();
        let out = ArchiveExtension::new().handle_intent(
            &ExtensionIntent { extension: ID.into(), intent: "extract".into(), data: ExtensionValue::Nil },
            &state,
        );
        let [Intent::Extension(ei)] = out.as_slice() else { panic!("{out:?}") };
        assert_eq!(ei.data.get("src").and_then(|v| v.as_str()), Some(file.to_string_lossy().as_ref()));
        assert_eq!(ei.data.get("dir").and_then(|v| v.as_str()), Some(dir.to_string_lossy().as_ref()));
        let Some(ExtensionValue::List(paths)) = ei.data.get("paths") else { panic!() };
        let mut paths: Vec<&str> = paths.iter().filter_map(|v| v.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["docs/x.md", "docs/y.md"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
