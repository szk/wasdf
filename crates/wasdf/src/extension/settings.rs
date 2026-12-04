//! Settings extension: exposes app configuration as a navigable VFS tree under
//! `@/settings`. Generated dynamically from the shared `OptionStore`: **core**
//! options group by `category` at the root, while **extension-owned** options
//! group under `@/settings/Extensions/<ext-id>` — one per-extension settings
//! screen per extension that declared options (Preview's live there, not as a
//! flat root category). Each leaf shows the current value and opens an inline
//! editor on Enter. A confirmed edit is a `Configure` intent: the settings
//! store validates it, the projections pick it up, and the Persister writes it
//! to `custom.scm` (doc/SCHEME.md).

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use crate::core::{
    AppState, ConfigWrite, Entry, ExtensionIntent, ExtensionValue, InputFormSpec, InputKind, Intent,
    Mode, OptionKind, OptionStore, OptionValue, Role, KEY_ITEM,
};
use crate::extension::{About, Extension, FunctionRenderCtx};
use crate::script::condition::Conditions;
use crate::vfs::{vfs_root, VfsProvider};


// ── SettingsNode ──────────────────────────────────────────────────────────────

/// A navigable subtree grafted under a `@/settings/<category>` path — a core
/// category (e.g. `Display`) or an extension's own screen (`Extensions/<id>`,
/// anchored with the extension's id as the "category"). An extension
/// implements this to serve a rich sub-panel (e.g. Themes) that the
/// `SettingsProvider` cannot enumerate from the `OptionStore` alone.
///
/// Activation leaves carry `ExtensionIntent { extension: "<owner>", … }` so
/// the normal dispatch routes them back to the extension that owns the node.
pub trait SettingsNode: Send + Sync {
    /// Where this node grafts: `(category, node-name)`, e.g. `("Layout","Monitor")`
    /// for a core category, or `("lscolors","Palette")` to graft onto that
    /// extension's own `@/settings/Extensions/lscolors` screen. An empty
    /// node-name on an extension's screen (`("theme","")`) merges the node into
    /// the screen itself: its root entries are listed there, and every path
    /// below the screen that no named node claims is the node's.
    fn anchor(&self) -> (&str, &str);
    /// List the children of `path`, which is at or below
    /// `@/settings/<category>/<node>`. The node owns all entries at this
    /// depth and deeper.
    fn list(&self, path: &Path) -> io::Result<Vec<Entry>>;
    /// Whether this node serves the given store option key itself (so the flat
    /// category listing must not also surface it as a leaf). Default: none — a
    /// node that does not reorganise store options leaves the flat listing alone.
    fn owns_key(&self, _key: &str) -> bool {
        false
    }
}

// ── SettingsStore ─────────────────────────────────────────────────────────────

/// Shared between `SettingsProvider` and `SettingsExtension`.
pub struct SettingsStore {
    pub option_store: Arc<OptionStore>,
}

impl SettingsStore {
    pub fn new(option_store: Arc<OptionStore>) -> Self {
        SettingsStore { option_store }
    }
}

// ── SettingsProvider ──────────────────────────────────────────────────────────

/// One registered extension's id + About card, for the `@/settings/Extensions`
/// listing, in priority order. The kernel fills it once every extension is
/// registered and rewrites it whenever the `extensions` order changes.
#[derive(Debug, Clone)]
pub struct ExtInfo {
    pub id: String,
    pub about: About,
}

/// The registered extensions, highest priority first.
pub type ExtInfos = Arc<RwLock<Vec<ExtInfo>>>;

pub struct SettingsProvider {
    store: Arc<SettingsStore>,
    nodes: Vec<Arc<dyn SettingsNode>>,
    ext_infos: ExtInfos,
}

impl SettingsProvider {
    fn new(store: Arc<SettingsStore>, nodes: Vec<Arc<dyn SettingsNode>>, ext_infos: ExtInfos) -> Self {
        SettingsProvider { store, nodes, ext_infos }
    }

    /// The registered extensions (or empty until boot fills them).
    fn extensions(&self) -> Vec<ExtInfo> {
        self.ext_infos.read().map(|v| v.clone()).unwrap_or_default()
    }

    /// The ids to list under `@/settings/Extensions`: all registered extensions,
    /// falling back to the option-declaring owners before boot fills the list.
    fn extension_ids(&self) -> Vec<String> {
        let infos = self.extensions();
        if infos.is_empty() {
            self.store.option_store.owners()
        } else {
            infos.iter().map(|i| i.id.clone()).collect()
        }
    }

    /// The About card for an extension id, if the list has been filled.
    fn about_for(&self, id: &str) -> Option<About> {
        self.extensions().into_iter().find(|i| i.id == id).map(|i| i.about)
    }

    /// The extension's priority rank as `(1-based position, total)`: lower is
    /// higher priority wherever one extension is chosen over another (a key
    /// collision, the content provider, `entry_style` — doc/UI.md).
    fn rank_of(&self, id: &str) -> Option<(usize, usize)> {
        let ids = self.extension_ids();
        ids.iter().position(|i| i == id).map(|p| (p + 1, ids.len()))
    }
}

/// The 4th path component of a virtual settings path:
/// `@/settings/<cat>/<node>[/…]` → `Some("node")`.
fn node_name_for(path: &Path) -> Option<&str> {
    use std::path::Component;
    path.components().nth(3).and_then(|c| {
        if let Component::Normal(s) = c { s.to_str() } else { None }
    })
}

/// The 5th path component of a virtual settings path:
/// `@/settings/Extensions/<id>/<node>[/…]` → `Some("node")`. Used to detect a
/// path reaching below an extension's own screen into a node it grafted there
/// (e.g. lscolors' Palette), the `Extensions/<id>` analogue of a core
/// category's node dirs.
fn ext_subnode_name_for(path: &Path) -> Option<&str> {
    use std::path::Component;
    path.components().nth(4).and_then(|c| {
        if let Component::Normal(s) = c { s.to_str() } else { None }
    })
}

/// The root dir grouping every extension's own settings.
const EXTENSIONS_DIR: &str = "Extensions";

/// Capitalize the first character (for the display name of an extension id).
fn display_name(id: &str) -> String {
    let mut cs = id.chars();
    match cs.next() {
        Some(c) => c.to_uppercase().collect::<String>() + cs.as_str(),
        None => String::new(),
    }
}

/// Build one editable option leaf: `label: value`, activating the `settings`
/// extension's inline editor for the key.
fn option_leaf(path: PathBuf, key: &str, label: &str, value: &str) -> Entry {
    let mut e = Entry::virtual_leaf(path, format!("{label}: {value}"));
    e.activation = Some(ExtensionIntent {
        extension: ID.into(),
        intent: "edit".into(),
        data: ExtensionValue::String(key.to_string()),
    });
    e
}

impl VfsProvider for SettingsProvider {
    fn mount(&self) -> &str {
        ID
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let os = &self.store.option_store;
        let base = || vfs_root().join(ID);
        match (crate::vfs::tail_after_mount(path), node_name_for(path)) {
            // Root: the core categories, plus one "Extensions" dir grouping every
            // registered extension's own settings + About (dynamic).
            (None, _) => {
                let mut entries: Vec<Entry> = os
                    .core_categories()
                    .into_iter()
                    .map(|(cat, _)| Entry::virtual_dir(base().join(&cat), cat.clone()))
                    .collect();
                if !self.extension_ids().is_empty() {
                    entries.push(Entry::virtual_dir(
                        base().join(EXTENSIONS_DIR),
                        EXTENSIONS_DIR.to_string(),
                    ));
                }
                Ok(entries)
            }
            // @/settings/Extensions → one dir per registered extension, prefixed
            // with its precedence rank `[N]` in registration/consultation order
            // (rank 1 wins key collisions; the highest rank wins the panel). The
            // list is already in that order, so the ranks read top-to-bottom.
            (Some(cat), None) if cat.eq_ignore_ascii_case(EXTENSIONS_DIR) => Ok(self
                .extension_ids()
                .into_iter()
                .enumerate()
                .map(|(i, id)| {
                    let name = self.about_for(&id).map(|a| a.name.clone()).unwrap_or_else(|| display_name(&id));
                    Entry::virtual_dir(base().join(EXTENSIONS_DIR).join(&id), format!("[{}] {name}", i + 1))
                })
                .collect()),
            // @/settings/Extensions/<id> → the extension's option leaves + About,
            // plus one dir per node the extension grafted onto its own screen
            // (e.g. lscolors' Palette). Any path reaching below such a node
            // delegates to it instead, mirroring how a core category delegates
            // to its own anchored nodes.
            (Some(cat), Some(id)) if cat.eq_ignore_ascii_case(EXTENSIONS_DIR) => {
                if let Some(node_n) = ext_subnode_name_for(path) {
                    let node = self
                        .nodes
                        .iter()
                        .find(|n| {
                            let (nc, nn) = n.anchor();
                            nc.eq_ignore_ascii_case(id) && !nn.is_empty() && nn.eq_ignore_ascii_case(node_n)
                        })
                        .or_else(|| self.nodes.iter().find(|n| n.anchor().0.eq_ignore_ascii_case(id) && n.anchor().1.is_empty()));
                    return match node {
                        Some(n) => n.list(path),
                        None => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("no settings node at {EXTENSIONS_DIR}/{id}/{node_n}"),
                        )),
                    };
                }

                let mut entries: Vec<Entry> = os
                    .options_for_owner(id)
                    .into_iter()
                    .filter(|def| !self.nodes.iter().any(|n| n.owns_key(&def.key)))
                    .map(|def| {
                        let val = os.get_str(&def.key);
                        option_leaf(
                            base().join(EXTENSIONS_DIR).join(id).join(&def.key),
                            &def.key,
                            &def.label,
                            &val,
                        )
                    })
                    .collect();
                // One virtual dir per node this extension grafted onto its own screen.
                for node in &self.nodes {
                    let (nc, nn) = node.anchor();
                    if !nc.eq_ignore_ascii_case(id) {
                        continue;
                    }
                    if nn.is_empty() {
                        entries.extend(node.list(path)?);
                    } else {
                        entries.push(Entry::virtual_dir(base().join(EXTENSIONS_DIR).join(id).join(nn), nn.to_string()));
                    }
                }
                // The Priority leaf: the extension's rank, editable (it rewrites
                // the store's `extensions` order).
                if let Some((rank, total)) = self.rank_of(id) {
                    let mut e = Entry::virtual_leaf(
                        base().join(EXTENSIONS_DIR).join(id).join("Priority"),
                        format!("Priority: {rank} of {total} (1 = highest)"),
                    );
                    e.activation = Some(ExtensionIntent {
                        extension: ID.into(),
                        intent: "edit-priority".into(),
                        data: ExtensionValue::String(id.to_string()),
                    });
                    entries.push(e);
                }
                // A read-only About leaf carrying the version / description.
                if let Some(about) = self.about_for(id) {
                    let mut label = format!("About: {} v{}", about.name, about.version);
                    if !about.description.is_empty() {
                        label.push_str(" — ");
                        label.push_str(&about.description);
                    }
                    let mut e = Entry::virtual_leaf(base().join(EXTENSIONS_DIR).join(id).join("About"), label);
                    e.activation = Some(ExtensionIntent {
                        extension: ID.into(),
                        intent: "about".into(),
                        data: ExtensionValue::String(about.name.clone()),
                    });
                    entries.push(e);
                } else if entries.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no settings for extension: {id}"),
                    ));
                }
                Ok(entries)
            }
            // Core category: its (unowned) option leaves + one dir per grafted node.
            (Some(cat_name), None) => {
                let cats = os.core_categories();
                let (_, defs) = cats
                    .iter()
                    .find(|(cat, _)| cat.eq_ignore_ascii_case(cat_name))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("unknown settings category: {cat_name}"),
                        )
                    })?;
                let mut entries: Vec<Entry> = defs
                    .iter()
                    // A key reorganised by a grafted node (e.g. monitor.* under the
                    // Monitor node) must not also appear as a flat category leaf.
                    .filter(|def| !self.nodes.iter().any(|n| n.owns_key(&def.key)))
                    .map(|def| {
                        let val = os.get_str(&def.key);
                        option_leaf(base().join(cat_name).join(&def.key), &def.key, &def.label, &val)
                    })
                    .collect();
                // Append a virtual dir for each node anchored to this category.
                for node in &self.nodes {
                    let (nc, nn) = node.anchor();
                    if nc.eq_ignore_ascii_case(cat_name) {
                        entries.push(Entry::virtual_dir(base().join(cat_name).join(nn), nn.to_string()));
                    }
                }
                Ok(entries)
            }
            // Deeper: delegate to the matching node.
            (Some(cat_name), Some(node_n)) => {
                let node = self.nodes.iter().find(|n| {
                    let (nc, nn) = n.anchor();
                    nc.eq_ignore_ascii_case(cat_name) && nn.eq_ignore_ascii_case(node_n)
                });
                match node {
                    Some(n) => n.list(path),
                    None => Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no settings node at {cat_name}/{node_n}"),
                    )),
                }
            }
        }
    }
}

// ── MonitorNode ───────────────────────────────────────────────────────────────

/// Grafts `@/settings/Layout/Monitor`, organising the flat `monitor.<metric>.*`
/// store options into one dir per metric (CPU / Memory / Disk / Network), each
/// listing its settings as ordinary option-edit leaves. Backed by the same
/// `OptionStore`, so editing and persistence reuse the standard settings flow.
struct MonitorNode {
    store: Arc<OptionStore>,
}

impl MonitorNode {
    /// (display name, key segment) for each metric, in display order.
    const METRICS: &'static [(&'static str, &'static str)] =
        &[("CPU", "cpu"), ("Memory", "mem"), ("Disk", "dsk"), ("Network", "net")];
    /// The per-metric setting key suffixes, in display order.
    const SETTINGS: &'static [&'static str] =
        &["visible", "bar", "label", "label-max", "refresh", "graph-window", "bar-kind"];
}

impl SettingsNode for MonitorNode {
    fn anchor(&self) -> (&str, &str) {
        ("Layout", "Monitor")
    }

    fn owns_key(&self, key: &str) -> bool {
        key.starts_with("monitor.")
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let base = vfs_root().join(ID).join("Layout").join("Monitor");
        let depth = path.components().count();
        // @/settings/Layout/Monitor → depth 4 (the metric dirs).
        if depth <= 4 {
            return Ok(Self::METRICS
                .iter()
                .map(|(disp, _)| Entry::virtual_dir(base.join(disp), disp.to_string()))
                .collect());
        }
        // @/settings/Layout/Monitor/<Metric> → the metric's setting leaves.
        let metric_disp = path
            .components()
            .nth(4)
            .and_then(|c| if let std::path::Component::Normal(s) = c { s.to_str() } else { None })
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing metric in path"))?;
        let metric_key = Self::METRICS
            .iter()
            .find(|(disp, _)| disp.eq_ignore_ascii_case(metric_disp))
            .map(|(_, key)| *key)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("unknown metric: {metric_disp}"))
            })?;

        let mbase = base.join(metric_disp);
        let mut entries = Vec::new();
        for setting in Self::SETTINGS {
            let key = format!("monitor.{metric_key}.{setting}");
            let Some(def) = self.store.def(&key) else { continue };
            let val = self.store.get_str(&key);
            let mut e = Entry::virtual_leaf(mbase.join(setting), format!("{}: {}", def.label, val));
            e.activation = Some(ExtensionIntent {
                extension: ID.into(),
                intent: "edit".into(),
                data: ExtensionValue::String(key),
            });
            entries.push(e);
        }
        Ok(entries)
    }
}

// ── SettingsExtension ─────────────────────────────────────────────────────────

/// The leaf the cursor-follow editor shows: an option, or an extension's
/// priority rank.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Option(String),
    Priority(String),
    /// An extension's About leaf: the panel shows its name.
    About(String),
}

const ID: &str = "settings";

/// The editor's keys (doc/UI.md, `@/settings`): hjkl / HL pick and step the
/// value under the cursor from either panel; the file panel keeps wasd.
const KEYMAP_SCHEME: &str = r#"(quote (
    (file file (
        ("j" (ext "settings" "next") settings-editor-active "choose") ("k" (ext "settings" "prev") settings-editor-active "choose")
        ("h" (ext "settings" "dec") settings-editor-active "value") ("l" (ext "settings" "inc") settings-editor-active "value")
        ("H" (ext "settings" "dec-10") settings-editor-active) ("L" (ext "settings" "inc-10") settings-editor-active)))
    (file function (
        ("j" (ext "settings" "next") settings-editor-active "choose") ("k" (ext "settings" "prev") settings-editor-active "choose")
        ("h" (ext "settings" "dec") settings-editor-active "value") ("l" (ext "settings" "inc") settings-editor-active "value")
        ("H" (ext "settings" "dec-10") settings-editor-active) ("L" (ext "settings" "inc-10") settings-editor-active)))))"#;

pub struct SettingsExtension {
    /// What the cursor-follow editor in the function panel shows, if open.
    editor: RefCell<Option<Target>>,
    store: Arc<SettingsStore>,
    nodes: Vec<Arc<dyn SettingsNode>>,
    /// The registered extensions (id + About), filled by the kernel once all
    /// extensions are known; shared with the provider so it can list them under
    /// `@/settings/Extensions`.
    ext_infos: ExtInfos,
}

impl SettingsExtension {
    fn ranked_ids(&self) -> Vec<String> {
        self.ext_infos.read().map(|v| v.iter().map(|i| i.id.clone()).collect()).unwrap_or_default()
    }

    pub fn new(
        option_store: Arc<OptionStore>,
        nodes: Vec<Arc<dyn SettingsNode>>,
        ext_infos: ExtInfos,
    ) -> Self {
        let store = Arc::new(SettingsStore::new(option_store));
        // The Monitor node is settings-owned (it reorganises this store's own
        // monitor.* options), so it is grafted here rather than collected in kernel.
        let mut nodes = nodes;
        nodes.push(Arc::new(MonitorNode { store: store.option_store.clone() }));
        SettingsExtension { editor: RefCell::new(None), store, nodes, ext_infos }
    }

    /// The editable leaf under the cursor, if any: an option with a one-line
    /// value (structured ones have their own nodes), or a Priority leaf.
    fn target_of(&self, state: &AppState) -> Option<Target> {
        let act = state.current_entry()?.activation.as_ref().filter(|a| a.extension == ID)?;
        let arg = act.data.as_str()?.to_string();
        match act.intent.as_str() {
            "edit" => {
                let def = self.store.option_store.def(&arg)?;
                (!matches!(def.kind, OptionKind::Record(_) | OptionKind::Map(_))).then_some(Target::Option(arg))
            }
            "edit-priority" => Some(Target::Priority(arg)),
            "about" => Some(Target::About(arg)),
            _ => None,
        }
    }

    /// `menu` when the editor shows a menu (Bool / Choice), else `number`.
    fn menu_or(&self, menu: i64, number: i64) -> i64 {
        let os = &self.store.option_store;
        let is_menu = matches!(self.editor.borrow().as_ref(), Some(Target::Option(k))
            if os.def(k).is_some_and(|d| matches!(d.kind, OptionKind::Bool | OptionKind::Choice(_))));
        if is_menu { menu } else { number }
    }

    /// Step the shown value: `delta` rows down a menu (Bool / Choice), or
    /// `delta` added to a number (Int / Priority). The write goes straight
    /// through as a `Configure`, like every settings edit.
    fn step(&self, delta: i64) -> Vec<Intent> {
        let Some(target) = self.editor.borrow().clone() else { return Vec::new() };
        let os = &self.store.option_store;
        match target {
            Target::About(_) => Vec::new(),
            Target::Priority(id) => {
                let ids = self.ranked_ids();
                let Some(pos) = ids.iter().position(|i| *i == id) else { return Vec::new() };
                let rank = (pos as i64 + 1 + delta).clamp(1, ids.len() as i64) as usize;
                let mut items: Vec<String> = ids.into_iter().filter(|i| *i != id).collect();
                items.insert(rank - 1, id);
                vec![Intent::Configure(ConfigWrite::SetOrder { name: "extensions".into(), items })]
            }
            Target::Option(key) => {
                let Some(def) = os.def(&key) else { return Vec::new() };
                let value = match &def.kind {
                    OptionKind::Bool => {
                        let on = delta < 0;
                        if os.get_bool(&key) == on {
                            return Vec::new();
                        }
                        OptionValue::Bool(on)
                    }
                    OptionKind::Choice(opts) => {
                        let cur = opts.iter().position(|o| *o == os.get_str(&key)).unwrap_or(0) as i64;
                        let at = (cur + delta).clamp(0, opts.len() as i64 - 1) as usize;
                        OptionValue::Text(opts[at].clone())
                    }
                    OptionKind::Int { min, max } => OptionValue::Int((os.get_i64(&key) + delta).clamp(*min, *max)),
                    _ => return Vec::new(),
                };
                vec![Intent::Configure(ConfigWrite::SetOption { key, value })]
            }
        }
    }
}

impl Extension for SettingsExtension {
    fn id(&self) -> &str {
        ID
    }

    fn about(&self) -> crate::extension::About {
        crate::extension::About::new("Settings", "Browse and edit app + extension configuration under @/settings")
    }

    fn scheme_source(&self) -> Option<String> {
        Some(KEYMAP_SCHEME.to_string())
    }

    fn register_conditions(&self, c: &mut Conditions) {
        // An About leaf shows a name only: nothing for hjkl to change.
        c.register(
            "settings-editor-active",
            Box::new(|s| {
                s.function.form_owner.as_deref() == Some(ID)
                    && !s.current_entry().and_then(|e| e.activation.as_ref()).is_some_and(|a| a.intent == "about")
            }),
        );
    }

    /// Cursor-follow: an editable leaf under the cursor shows its value in
    /// the function panel (passively — the file panel keeps focus), where
    /// hjkl pick it. The panel is taken only when free (or already ours), and
    /// given back only while still ours.
    fn on_cursor_changed(&self, state: &AppState) -> Vec<Intent> {
        let owner = state.function.form_owner.as_deref();
        match self.target_of(state) {
            Some(t) => {
                if owner.is_some_and(|o| o != ID) {
                    return Vec::new();
                }
                *self.editor.borrow_mut() = Some(t);
                if owner == Some(ID) { Vec::new() } else { vec![Intent::HostFunctionForm(Some(ID.into()))] }
            }
            None => {
                let was_open = self.editor.borrow_mut().take().is_some();
                if was_open && owner == Some(ID) { vec![Intent::HostFunctionForm(None)] } else { Vec::new() }
            }
        }
    }

    fn render_form(&self, frame: &mut Frame, inner: Rect, ctx: &FunctionRenderCtx) -> Option<String> {
        let target = self.editor.borrow().clone()?;
        let os = &self.store.option_store;
        let theme = ctx.theme;
        let muted = theme.style(Role::Muted);
        let bright = theme.style(Role::Base).add_modifier(Modifier::BOLD);
        let menu = |items: &[String], at: usize| -> Vec<Line<'static>> {
            items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    let style = if i == at { theme.cursor(ctx.focused) } else { theme.style(Role::Entry) };
                    Line::from(Span::styled(format!(" {it} "), style))
                })
                .collect()
        };
        if let Target::About(name) = &target {
            frame.render_widget(Paragraph::new(Line::from(Span::styled(name.clone(), bright))), inner);
            return Some("About".into());
        }
        let (title, mut lines, hint) = match &target {
            Target::About(_) => return None,
            Target::Priority(id) => {
                let ids = self.ranked_ids();
                let rank = ids.iter().position(|i| i == id).map_or(0, |p| p + 1);
                let line = Line::from(vec![Span::styled(format!("{rank}"), bright), Span::styled(format!("  of {} (1 = highest)", ids.len()), muted)]);
                (format!("{id} priority"), vec![line], "h/l or j/k ±1")
            }
            Target::Option(key) => {
                let def = os.def(key)?;
                let value = os.get_str(key);
                match &def.kind {
                    OptionKind::Bool => {
                        let at = usize::from(!os.get_bool(key));
                        (key.clone(), menu(&["on".into(), "off".into()], at), "j/k choose")
                    }
                    OptionKind::Choice(opts) => {
                        let at = opts.iter().position(|o| *o == value).unwrap_or(0);
                        // Keep the chosen row on screen in a short panel.
                        let skip = at.saturating_sub((inner.height as usize).saturating_sub(2));
                        let mut rows = menu(opts, at);
                        rows.drain(..skip.min(rows.len()));
                        (key.clone(), rows, "j/k choose")
                    }
                    OptionKind::Int { min, max } => {
                        let line = Line::from(vec![Span::styled(value, bright), Span::styled(format!("  ({min}…{max})"), muted)]);
                        (key.clone(), vec![line], "h/l or j/k ±1  H/L ±10")
                    }
                    OptionKind::List(_) => (
                        key.clone(),
                        os.get_list(key).into_iter().map(|v| Line::from(Span::styled(v, bright))).collect(),
                        "Enter edit",
                    ),
                    _ => (key.clone(), vec![Line::from(Span::styled(value, bright))], "Enter edit"),
                }
            }
        };
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(hint, muted)));
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        Some(title)
    }

    fn vfs_providers(&self) -> Vec<Box<dyn VfsProvider>> {
        vec![Box::new(SettingsProvider::new(self.store.clone(), self.nodes.clone(), self.ext_infos.clone()))]
    }

    fn handle_intent(&self, intent: &ExtensionIntent, _state: &AppState) -> Vec<Intent> {
        match intent.intent.as_str() {
            // The editor's keys: j/k walk a menu down / up; a number grows
            // with l / k and shrinks with h / j. Text and lists edit on Enter.
            "next" => self.step(self.menu_or(1, -1)),
            "prev" => self.step(self.menu_or(-1, 1)),
            "dec" => self.step(self.menu_or(-1, -1)),
            "inc" => self.step(1),
            "dec-10" => self.step(self.menu_or(-1, -10)),
            "inc-10" => self.step(self.menu_or(1, 10)),
            "edit" => {
                let Some(key) = intent.data.as_str() else { return Vec::new() };
                let os = &self.store.option_store;
                let Some(def) = os.def(key) else { return Vec::new() };

                let template = ExtensionIntent {
                    extension: ID.into(),
                    intent: "set".into(),
                    data: ExtensionValue::Nil
                        .with("field", ExtensionValue::String(key.into())),
                };

                // Every option kind gets its own typed widget; invalid typed
                // values (Int out of range, a stale Choice option after a
                // config edit) are simply rejected by `OptionStore::set`
                // (below).
                let kind = match &def.kind {
                    OptionKind::Bool => InputKind::Bool,
                    OptionKind::Text => InputKind::Text,
                    OptionKind::List(_) => InputKind::List,
                    // Structured values have no one-line form; their editors are
                    // settings nodes of the owning extension.
                    OptionKind::Record(_) | OptionKind::Map(_) => return Vec::new(),
                    OptionKind::Int { min, max } => InputKind::Int { min: *min, max: *max },
                    OptionKind::Choice(opts) => InputKind::Choice(opts.clone()),
                };
                let hint = def.kind.hint();
                let title = if hint.is_empty() { key.to_string() } else { format!("{key} ({hint})") };
                let current = os.get_str(key);
                let spec = InputFormSpec::emit_input_widget(title, template, kind, current);

                vec![Intent::PushMode(Box::new(Mode::InputForm(spec)))]
            }
            "edit-priority" => {
                let Some(id) = intent.data.as_str() else { return Vec::new() };
                let ids = self.ranked_ids();
                let Some(pos) = ids.iter().position(|i| i == id) else { return Vec::new() };
                let template = ExtensionIntent {
                    extension: ID.into(),
                    intent: "set-priority".into(),
                    data: ExtensionValue::Nil.with("field", ExtensionValue::String(id.into())),
                };
                let kind = InputKind::Int { min: 1, max: ids.len() as i64 };
                let spec = InputFormSpec::emit_input_widget(format!("{id} priority (1 = highest)"), template, kind, (pos + 1).to_string());
                vec![Intent::PushMode(Box::new(Mode::InputForm(spec)))]
            }
            "set-priority" => {
                let Some(id) = intent.data.get("field").and_then(|v| v.as_str()) else { return Vec::new() };
                let Some(rank) = intent.data.get(KEY_ITEM).and_then(|v| v.as_str()).and_then(|v| v.trim().parse::<usize>().ok())
                else {
                    return Vec::new();
                };
                let mut items: Vec<String> = self.ranked_ids().into_iter().filter(|i| i != id).collect();
                items.insert((rank.max(1) - 1).min(items.len()), id.to_string());
                vec![Intent::Configure(ConfigWrite::SetOrder { name: "extensions".into(), items })]
            }
            "set" => {
                let Some(key) = intent.data.get("field").and_then(|v| v.as_str()) else {
                    return Vec::new();
                };
                let Some(val) = intent.data.get(KEY_ITEM).and_then(|v| v.as_str()) else {
                    return Vec::new();
                };

                let value = self
                    .store
                    .option_store
                    .def(key)
                    .and_then(|def| OptionValue::parse_flat(&def.kind, val));
                match value {
                    Some(value) => vec![Intent::Configure(ConfigWrite::SetOption { key: key.to_string(), value })],
                    None => vec![Intent::Notify(format!("{key}: invalid value {val:?}"))],
                }
            }
            _ => Vec::new(),
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{OptionDef, OptionKind};

    /// A provider whose extension list is filled (as the kernel does at boot):
    /// `preview` (with an option) and `archive` (no options, About only).
    fn provider() -> SettingsProvider {
        provider_with_nodes(vec![])
    }

    /// A stub node anchored onto an extension's own screen, e.g. `("preview","Sub")`
    /// for `@/settings/Extensions/preview/Sub` — stands in for `lscolors::LsColorsNode`
    /// without pulling in the whole extension.
    struct StubExtNode {
        anchor: (&'static str, &'static str),
    }

    impl SettingsNode for StubExtNode {
        fn anchor(&self) -> (&str, &str) {
            self.anchor
        }

        fn list(&self, _path: &Path) -> io::Result<Vec<Entry>> {
            Ok(vec![Entry::virtual_leaf(vfs_root().join(ID).join("stub-leaf"), "stub-leaf".into())])
        }
    }

    fn provider_with_nodes(nodes: Vec<Arc<dyn SettingsNode>>) -> SettingsProvider {
        let os = OptionStore::new(vec![
            OptionDef {
                key: "border-style".into(),
                category: "Display".into(),
                label: "border-style".into(),
                kind: OptionKind::Choice(vec!["single".into()]),
                default: crate::core::OptionValue::Text("single".into()),
                owner: None,
            },
            OptionDef {
                key: "preview.tab-width".into(),
                category: "Preview".into(),
                label: "tab-width".into(),
                kind: OptionKind::Int { min: 1, max: 8 },
                default: crate::core::OptionValue::Int(4),
                owner: Some("preview".into()),
            },
        ]);
        let infos: ExtInfos = Arc::new(RwLock::new(vec![
            ExtInfo { id: "preview".into(), about: About::new("Preview", "file preview") },
            ExtInfo { id: "archive".into(), about: About::new("Archive", "pack/unpack") },
        ]));
        SettingsProvider {
            store: Arc::new(SettingsStore::new(Arc::new(os))),
            nodes,
            ext_infos: infos,
        }
    }

    fn names(entries: &[Entry]) -> Vec<String> {
        entries.iter().map(|e| e.name.clone()).collect()
    }

    /// The cursor on an option leaf shows it in the function panel, where
    /// j/k walk a choice menu and h/l step a number — each step a Configure;
    /// leaving the leaf gives the panel back.
    #[test]
    fn the_leaf_under_the_cursor_is_edited_in_the_panel_with_hjkl() {
        let def = |key: &str, kind, default| OptionDef { key: key.into(), category: "Display".into(), label: key.into(), kind, default, owner: None };
        let store = Arc::new(OptionStore::new(vec![
            def("style", OptionKind::Choice(vec!["a".into(), "b".into()]), OptionValue::Text("a".into())),
            def("n", OptionKind::Int { min: 1, max: 9 }, OptionValue::Int(5)),
        ]));
        let ext = SettingsExtension::new(store, vec![], Arc::default());
        let provider = SettingsProvider::new(ext.store.clone(), vec![], Arc::default());
        let mut state = AppState::new(vfs_root().join(ID).join("Display"));
        state.entries = provider.list(&state.cwd).unwrap();
        // The editor's keys do not read the state.
        let idle = AppState::new(std::env::temp_dir());
        let key = |k: &str| ext.handle_intent(&ExtensionIntent { extension: ID.into(), intent: k.into(), data: ExtensionValue::Nil }, &idle);
        let set = |key: &str, value| vec![Intent::Configure(ConfigWrite::SetOption { key: key.into(), value })];

        state.cursor = state.entries.iter().position(|e| e.name.starts_with("style")).unwrap();
        assert_eq!(ext.on_cursor_changed(&state), vec![Intent::HostFunctionForm(Some(ID.into()))]);
        state.function.form_owner = Some(ID.into());
        assert_eq!(key("next"), set("style", OptionValue::Text("b".into())));
        assert_eq!(key("prev"), set("style", OptionValue::Text("a".into())), "clamped at the top");

        state.cursor = state.entries.iter().position(|e| e.name.starts_with("n:")).unwrap();
        assert!(ext.on_cursor_changed(&state).is_empty(), "still ours: no re-host");
        assert_eq!(key("inc"), set("n", OptionValue::Int(6)));
        assert_eq!(key("dec-10"), set("n", OptionValue::Int(1)));

        state.entries.clear();
        assert_eq!(ext.on_cursor_changed(&state), vec![Intent::HostFunctionForm(None)]);

        // An About leaf shows the extension's name; hjkl have nothing to change.
        let mut about = Entry::virtual_leaf(vfs_root().join(ID).join("About"), "About: Theme".into());
        about.activation = Some(ExtensionIntent { extension: ID.into(), intent: "about".into(), data: ExtensionValue::String("Theme".into()) });
        state.entries = vec![about];
        state.cursor = 0;
        state.function.form_owner = None;
        assert_eq!(ext.on_cursor_changed(&state), vec![Intent::HostFunctionForm(Some(ID.into()))]);
        assert_eq!(*ext.editor.borrow(), Some(Target::About("Theme".into())));
        assert!(key("inc").is_empty());
    }

    #[test]
    fn a_confirmed_edit_is_a_typed_configure_and_a_bad_value_a_notice() {
        let store = Arc::new(OptionStore::new(vec![OptionDef {
            key: "n".into(),
            category: "Display".into(),
            label: "n".into(),
            kind: OptionKind::Int { min: 1, max: 9 },
            default: OptionValue::Int(1),
            owner: None,
        }]));
        let ext = SettingsExtension::new(store.clone(), vec![], Arc::default());
        let set = |val: &str| {
            let data = ExtensionValue::Nil
                .with("field", ExtensionValue::String("n".into()))
                .with(KEY_ITEM, ExtensionValue::String(val.into()));
            let intent = ExtensionIntent { extension: ID.into(), intent: "set".into(), data };
            ext.handle_intent(&intent, &AppState::new(std::env::temp_dir()))
        };
        assert_eq!(
            set("7"),
            vec![Intent::Configure(ConfigWrite::SetOption { key: "n".into(), value: OptionValue::Int(7) })]
        );
        assert!(matches!(set("70").as_slice(), [Intent::Notify(_)]), "out of range");
        assert_eq!(store.get_i64("n"), 1, "the extension never writes the projection itself");
    }
}
