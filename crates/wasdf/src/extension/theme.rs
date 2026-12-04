//! The `theme` bundled extension: registry, presets, selection, and authoring.

pub mod registry;

pub use registry::{NamedTheme, RoleStyle, ThemeRegistry};

use std::cell::{Cell, RefCell};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use crate::core::{
    AppState, ConfigWrite, Entry, ExtensionIntent, ExtensionValue, InputFormSpec, Intent, Mode, OptionStore,
    OptionValue, Role, KEY_ITEM,
};
use crate::extension::settings::SettingsNode;
use crate::extension::{Extension, FormScroll, FunctionRenderCtx};
use crate::script::condition::Conditions;
use crate::vfs::vfs_root;

const ID: &str = "theme";
const KEYMAP_SCHEME: &str = include_str!("theme/keymap.scm");
const OPTIONS_SCHEME: &str = include_str!("theme/options.scm");
const PRELUDE_SCHEME: &str = include_str!("theme/prelude.scm");

/// The registry as a projection of the `theme.active` / `theme.custom`
/// options: rebuilt whenever the OptionStore's generation moves, so every
/// reader — the extension, its settings node on a worker thread, the frame's
/// `resolve_active` — sees the store's state without being told.
struct ThemeState {
    registry: Arc<RwLock<ThemeRegistry>>,
    options: OnceLock<Arc<OptionStore>>,
    /// The options generation the registry was last built from, plus one
    /// (0 = never built).
    synced: AtomicU64,
}

impl ThemeState {
    fn sync(&self) {
        let Some(options) = self.options.get() else { return };
        let generation = options.generation() + 1;
        if self.synced.load(Ordering::Acquire) == generation {
            return;
        }
        let customs = options.value("theme.custom").map(|v| registry::customs_from_value(&v)).unwrap_or_default();
        let active = options.get_str("theme.active");
        if let Ok(mut reg) = self.registry.write() {
            reg.replace_customs(customs);
            if !reg.set_active(&active) {
                reg.set_active("default");
            }
        }
        self.synced.store(generation, Ordering::Release);
    }

    fn read(&self) -> Option<RwLockReadGuard<'_, ThemeRegistry>> {
        self.sync();
        self.registry.read().ok()
    }

    /// The `Configure` that stores `themes` as the custom themes.
    fn write_customs<'a>(themes: impl IntoIterator<Item = &'a NamedTheme>) -> Intent {
        Intent::Configure(ConfigWrite::SetOption { key: "theme.custom".into(), value: registry::customs_to_value(themes) })
    }

    /// The `Configure` that makes `name` the active theme.
    fn write_active(name: &str) -> Intent {
        Intent::Configure(ConfigWrite::SetOption { key: "theme.active".into(), value: OptionValue::Text(name.into()) })
    }
}

/// The live Color-in-panel editor (interior-mutable inside the extension,
/// mirroring CmdOp's own form — see `app/cmdop/builder.rs`). Hosted
/// in the function panel via `Intent::HostFunctionForm` (passive — the file
/// panel keeps focus), not a `Mode::InputForm` popup: nothing here round-trips
/// through `KEY_ITEM`, since the state is entirely local to this extension.
/// Cursor-follow: landing the file cursor on a theme's role entry opens
/// this automatically (read-only for a preset) (`on_cursor_changed`); every hjkl edit writes straight
/// through — there is no confirm/cancel step, and no buffered value that could
/// diverge from what's on screen. Edits a role's fg, bg, and its three style
/// modifiers together — one leaf, one panel — instead of separate settings
/// entries per attribute.
struct ColorEdit {
    theme_name: String,
    role_tok: String,
    fg_rgb: (u8, u8, u8),
    /// `true` when fg is "nil" (`Color::Reset`, transparent) rather than
    /// `fg_rgb` — the RGB sliders keep their last value underneath so
    /// toggling nil off again restores it instead of resetting to black.
    fg_nil: bool,
    bg_rgb: (u8, u8, u8),
    bg_nil: bool,
    /// [bold, italic, underline] — indexed by `channel - MOD_CHANNEL_BASE`.
    mods: [bool; 3],
    /// Which control has focus — see the `*_CHANNEL*` constants below for the
    /// full layout (FG nil, then fg R/G/B, then the 3 modifiers, then BG nil,
    /// then bg R/G/B) — top-to-bottom, matching `render_color_form`.
    channel: usize,
    /// A preset: shown and walked like any theme, but never written.
    read_only: bool,
}

/// `ColorEdit::channel` layout, top-to-bottom as drawn: the FG nil toggle
/// first, then fg's R/G/B (`FG_CHANNEL_BASE..`), then the three style
/// modifiers (`MOD_NAMES` order, `MOD_CHANNEL_BASE..`), then the BG nil
/// toggle, then bg's R/G/B (`BG_CHANNEL_BASE..`).
const FG_NIL_CHANNEL: usize = 0;
const FG_CHANNEL_BASE: usize = 1;
const MOD_CHANNEL_BASE: usize = 4;
const MOD_NAMES: [&str; 3] = ["Bold", "Italic", "Underline"];
const BG_NIL_CHANNEL: usize = MOD_CHANNEL_BASE + MOD_NAMES.len(); // 7
const BG_CHANNEL_BASE: usize = BG_NIL_CHANNEL + 1; // 8
const MAX_CHANNEL: usize = BG_CHANNEL_BASE + 2; // 10

/// The raw preset scheme source (include_str! at compile time).
pub const PRESETS_SCHEME: &str = include_str!("theme/presets.scm");

/// The theme screen: `@/settings/Extensions/theme`. The themes are listed
/// on it directly, beside its Priority and About.
fn themes_base() -> std::path::PathBuf {
    vfs_root().join("settings").join("Extensions").join(ID)
}

/// The directory a theme is listed under: its name
/// lowercased, every run of anything but letters and digits one `-`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// The theme whose directory is `slug`.
fn name_of_slug(reg: &ThemeRegistry, slug_seg: &str) -> Option<String> {
    reg.names().into_iter().find(|n| slug(n) == slug_seg)
}

/// Why `name` cannot be a new theme's name (renaming `except`), as a notice:
/// every theme is listed under its slug, so two themes may not share one,
/// and a name with no letters or digits has none.
fn name_clash(reg: &ThemeRegistry, name: &str, except: Option<&str>) -> Option<Intent> {
    let s = slug(name);
    if s.is_empty() {
        return Some(Intent::Notify(format!("theme: \"{name}\" needs a letter or digit")));
    }
    let other = reg.names().into_iter().find(|n| Some(n.as_str()) != except && slug(n) == s)?;
    Some(Intent::Notify(format!("theme: \"{name}\" would be listed as {s}, like \"{other}\"")))
}


/// Extract `(theme slug, role_tok)` from a cursor path exactly two segments
/// below the theme screen — the shape `ThemeNode::list` gives every per-role
/// leaf. `None` for any other path (a shallower/deeper leaf, or a path
/// outside the screen) — the cursor-follow gate in
/// `on_cursor_changed`.
fn theme_role_from_path(path: Option<&Path>) -> Option<(String, String)> {
    let rel = path?.strip_prefix(themes_base()).ok()?;
    let mut comps = rel.components();
    let theme = comps.next()?.as_os_str().to_str()?.to_string();
    let role = comps.next()?.as_os_str().to_str()?.to_string();
    if comps.next().is_some() {
        return None;
    }
    Some((theme, role))
}

/// What Enter does on a theme directory's action leaf, or `None` for any
/// other leaf (a role).
fn action_text(leaf: &str, name: &str) -> Option<String> {
    Some(match leaf {
        "set-active" => format!("Make \"{name}\" the active theme."),
        "duplicate" => format!("Copy \"{name}\" into a new custom theme.\nAsks for the new theme's name."),
        PRESET_LEAF => format!(
            "\"{name}\" is a built-in preset and cannot be edited.\nDuplicate it into a custom theme to edit; asks for the new theme's name."
        ),
        "rename" => format!("Rename \"{name}\".\nAsks for the new name."),
        "delete" => format!("Delete \"{name}\".\nAsks to confirm."),
        _ => return None,
    })
}

/// The leaf heading a preset's directory; Enter duplicates the preset.
const PRESET_LEAF: &str = "(preset)";

// ── ThemeNode ─────────────────────────────────────────────────────────────────

/// Serves the themes on the theme screen (`@/settings/Extensions/theme`) via
/// a `SettingsNode` merged into it: one directory per theme, by slug, the
/// active one marked `*`.
struct ThemeNode {
    state: Arc<ThemeState>,
}

impl SettingsNode for ThemeNode {
    fn anchor(&self) -> (&str, &str) {
        (ID, "")
    }

    /// The active theme is chosen inside a theme directory (`Set active`) and
    /// the custom themes are the directories, so neither option is a plain leaf.
    fn owns_key(&self, key: &str) -> bool {
        key == "theme.active" || key == "theme.custom"
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let reg = self.state.read().ok_or_else(|| io::Error::other("theme registry lock poisoned"))?;
        let base = themes_base();
        let rel: Vec<String> = path
            .strip_prefix(&base)
            .map(|r| r.components().filter_map(|c| c.as_os_str().to_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let active = reg.active().to_string();

        match rel.as_slice() {
            [] => {
                // One directory per theme, then `+ New theme…`.
                let mut entries: Vec<Entry> = reg
                    .names()
                    .into_iter()
                    .filter_map(|name| {
                        let kind = if reg.get(&name)?.preset { "preset" } else { "custom" };
                        let s = slug(&name);
                        let mark = if name == active { format!(" {}", crate::ui::chrome::CHECK_MARK) } else { String::new() };
                        Some(Entry::virtual_dir(base.join(&s), format!("{s}{mark} ({kind})")))
                    })
                    .collect();
                let mut new_leaf = Entry::virtual_leaf(base.join("+ New theme…"), "+ New theme…".into());
                new_leaf.activation = Some(ExtensionIntent {
                    extension: "theme".into(),
                    intent: "new".into(),
                    data: ExtensionValue::Nil,
                });
                entries.push(new_leaf);
                Ok(entries)
            }
            [dir] => {
                let theme_name = name_of_slug(&reg, dir)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no theme '{dir}'")))?;
                let theme_name = theme_name.as_str();
                let nt = reg.get(theme_name).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, format!("theme '{theme_name}' not found"))
                })?;
                let is_preset = nt.preset;
                let resolved = reg.resolve(theme_name);
                let theme_base = base.join(dir);
                let mut entries: Vec<Entry> = Vec::new();

                // "Set active" leaf (omit if already active).
                if theme_name != active {
                    let mut e = Entry::virtual_leaf(theme_base.join("set-active"), "Set active".into());
                    e.activation = Some(ExtensionIntent {
                        extension: "theme".into(),
                        intent: "set-active".into(),
                        data: ExtensionValue::String(theme_name.to_string()),
                    });
                    entries.push(e);
                }

                // One leaf per role showing the current color.
                if is_preset {
                    let mut header = Entry::virtual_leaf(theme_base.join(PRESET_LEAF), "preset — duplicate to edit".into());
                    header.activation = Some(ExtensionIntent {
                        extension: "theme".into(),
                        intent: "duplicate".into(),
                        data: ExtensionValue::String(theme_name.to_string()),
                    });
                    entries.push(header);
                }
                // One leaf per role: fg, bg, and every style modifier are one
                // setting, shown and edited together — activating it opens
                // the RGB-in-panel editor (`render_color_form`), which carries
                // Bold/Italic/Underline controls alongside both fg and bg R/G/B,
                // so there is nothing left to edit as a separate leaf.
                for role in Role::ALL {
                    let tok = role.token();
                    let fg = crate::core::color_token(resolved.role(*role));
                    let bg = resolved.bg(*role);
                    let set: Vec<&str> = [
                        (resolved.bold(*role), "bold"),
                        (resolved.italic(*role), "italic"),
                        (resolved.underline(*role), "underline"),
                    ].into_iter().filter(|(on, _)| *on).map(|(_, name)| name).collect();
                    let bg_part = if bg == Color::Reset { String::new() } else { format!(" / bg:{}", crate::core::color_token(bg)) };
                    let mods_part = if set.is_empty() { String::new() } else { format!(" ({})", set.join(", ")) };
                    let label = format!("{tok}: {fg}{bg_part}{mods_part}");
                    let mut e = Entry::virtual_leaf(theme_base.join(tok), label);
                    e.activation = Some(ExtensionIntent {
                        extension: "theme".into(),
                        intent: if is_preset { "duplicate" } else { "edit-role" }.to_string(),
                        data: ExtensionValue::Nil
                            .with("theme", ExtensionValue::String(theme_name.to_string()))
                            .with("role", ExtensionValue::String(tok.to_string())),
                    });
                    entries.push(e);
                }

                // Duplicate, Rename (custom only), Delete (custom only).
                let mut dup = Entry::virtual_leaf(theme_base.join("duplicate"), "Duplicate…".into());
                dup.activation = Some(ExtensionIntent {
                    extension: "theme".into(),
                    intent: "duplicate".into(),
                    data: ExtensionValue::String(theme_name.to_string()),
                });
                entries.push(dup);

                if !is_preset {
                    let mut rename = Entry::virtual_leaf(theme_base.join("rename"), "Rename…".into());
                    rename.activation = Some(ExtensionIntent {
                        extension: "theme".into(),
                        intent: "rename".into(),
                        data: ExtensionValue::String(theme_name.to_string()),
                    });
                    entries.push(rename);

                    let mut del = Entry::virtual_leaf(theme_base.join("delete"), "Delete".into());
                    del.activation = Some(ExtensionIntent {
                        extension: "theme".into(),
                        intent: "delete".into(),
                        data: ExtensionValue::String(theme_name.to_string()),
                    });
                    entries.push(del);
                }

                Ok(entries)
            }
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "no such theme entry")),
        }
    }
}

// ── ThemeExtension ────────────────────────────────────────────────────────────

pub struct ThemeExtension {
    state: Arc<ThemeState>,
    color_edit: RefCell<Option<ColorEdit>>,
    /// What Enter does on the action leaf under the cursor, shown in the panel.
    action: RefCell<Option<String>>,
    /// The color editor's first shown body row, kept across frames so j/k
    /// scroll only when the focused item would leave the view.
    color_scroll: Cell<usize>,
    /// `(header rows, viewport, body rows)` of the last draw, for `form_scroll`.
    color_view: Cell<(u16, usize, usize)>,
}

impl ThemeExtension {
    /// `registry` is shared with the frame, which resolves the active theme
    /// from it; the extension keeps it following the theme options.
    pub fn new(registry: Arc<RwLock<ThemeRegistry>>) -> Self {
        let state = ThemeState { registry, options: OnceLock::new(), synced: AtomicU64::new(0) };
        ThemeExtension { state: Arc::new(state), color_edit: RefCell::new(None), action: RefCell::new(None), color_scroll: Cell::new(0), color_view: Cell::new((0, 0, 0)) }
    }

    /// The frame's way to the active theme: resolves through the projection,
    /// so it is never older than the store. Reading the shared registry
    /// directly is not enough — it only follows the store when something
    /// syncs it, and the frame caches what it reads per options generation.
    pub fn source(&self) -> ThemeSource {
        ThemeSource(self.state.clone())
    }
}

/// See [`ThemeExtension::source`].
#[derive(Clone)]
pub struct ThemeSource(Arc<ThemeState>);

impl ThemeSource {
    pub fn resolve_active(&self) -> crate::core::Theme {
        self.0.read().map(|r| r.resolve_active()).unwrap_or_else(crate::core::Theme::default)
    }
}

impl Extension for ThemeExtension {
    fn id(&self) -> &str {
        ID
    }

    fn scheme_source(&self) -> Option<String> {
        Some(KEYMAP_SCHEME.to_string())
    }

    fn option_scheme(&self) -> Option<String> {
        Some(OPTIONS_SCHEME.to_string())
    }

    fn prelude(&self) -> Option<String> {
        Some(PRELUDE_SCHEME.to_string())
    }

    fn bind_store(&self, store: &Arc<OptionStore>) {
        let _ = self.state.options.set(store.clone());
        self.state.sync();
    }

    /// Follow the options before the next frame resolves the active theme.
    fn on_tick(&self, _state: &AppState) -> Vec<Intent> {
        self.state.sync();
        Vec::new()
    }

    fn register_conditions(&self, c: &mut Conditions) {
        // Gates the Color-in-panel editor's keys — reads only &AppState (the
        // generic form_owner), mirroring CmdOp's own "cmdop-active".
        // Only on a role leaf: an action leaf's panel just says what Enter does.
        c.register(
            "theme-color-active",
            Box::new(|s| {
                s.function.form_owner.as_deref() == Some(ID)
                    && s.cursor_path().and_then(|p| p.file_name()?.to_str().and_then(Role::from_token)).is_some()
            }),
        );
    }

    fn about(&self) -> crate::extension::About {
        crate::extension::About::new("Theme", "Color themes: bundled presets and custom per-role overrides")
    }

    fn settings_nodes(&self) -> Vec<Arc<dyn SettingsNode>> {
        vec![Arc::new(ThemeNode { state: self.state.clone() })]
    }

    /// Cursor-follow: the file cursor landing on a theme's role leaf
    /// (`@/settings/Extensions/theme/<slug>/<role>`) opens the color-in-panel
    /// editor for it automatically — no Enter, no separate "edit" step.
    /// A preset's role opens it read-only (walkable with j/k, never written).
    /// Landing anywhere else (another leaf, another category) releases it, exactly like the content provider's own
    /// cursor-follow releases a stale preview. Passive: `HostFunctionForm`
    /// never touches focus, so the file panel keeps browsing with wasd while
    /// hjkl edits whatever role is currently under the cursor.
    fn on_cursor_changed(&self, state: &AppState) -> Vec<Intent> {
        if let Some((theme_slug, leaf)) = theme_role_from_path(state.cursor_path().as_deref())
            && let Some(theme_name) = self.state.read().and_then(|r| name_of_slug(&r, &theme_slug))
        {
            if let Some(text) = action_text(&leaf, &theme_name) {
                self.color_edit.borrow_mut().take();
                *self.action.borrow_mut() = Some(text);
                return vec![Intent::HostFunctionForm(Some(ID.into()))];
            }
            if let Some(out) = self.open_editor(&theme_name, &leaf) {
                self.action.borrow_mut().take();
                return out;
            }
        }
        self.release(state)
    }

    fn handle_intent(&self, intent: &ExtensionIntent, _state: &AppState) -> Vec<Intent> {
        match intent.intent.as_str() {
            // ── Selection ──────────────────────────────────────────────────────
            "set-active" => {
                let Some(name) = intent.data.as_str() else { return vec![] };
                let known = self.state.read().is_some_and(|r| r.get(name).is_some());
                if !known { return vec![]; }
                vec![ThemeState::write_active(name)]
            }

            // ── New theme ──────────────────────────────────────────────────────
            "new" => {
                let template = ExtensionIntent {
                    extension: "theme".into(),
                    intent: "new-apply".into(),
                    data: ExtensionValue::Nil,
                };
                let spec = InputFormSpec::emit_input_form("New theme name", template, None);
                vec![Intent::PushMode(Box::new(Mode::InputForm(spec)))]
            }
            "new-apply" => {
                let Some(name_raw) = intent.data.get(KEY_ITEM).and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let name = name_raw.trim().to_string();
                if name.is_empty() { return vec![]; }
                let Some(reg) = self.state.read() else { return vec![]; };
                if let Some(why) = name_clash(&reg, &name, None) { return vec![why]; }
                let new_theme = NamedTheme::seeded(name.clone(), reg.get(reg.active()));
                vec![
                    ThemeState::write_customs(reg.customs().chain(std::iter::once(&new_theme))),
                    ThemeState::write_active(&name),
                ]
            }

            // ── Duplicate ──────────────────────────────────────────────────────
            "duplicate" => {
                let source = match intent.data.as_str().map(str::to_string)
                    .or_else(|| intent.data.get("theme").and_then(|v| v.as_str()).map(str::to_string))
                {
                    Some(s) => s,
                    None => return vec![],
                };
                let template = ExtensionIntent {
                    extension: "theme".into(),
                    intent: "duplicate-apply".into(),
                    data: ExtensionValue::Nil
                        .with("source", ExtensionValue::String(source)),
                };
                let spec = InputFormSpec::emit_input_form("Duplicate as", template, None);
                vec![Intent::PushMode(Box::new(Mode::InputForm(spec)))]
            }
            "duplicate-apply" => {
                let Some(source_name) = intent.data.get("source").and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let Some(new_name_raw) = intent.data.get(KEY_ITEM).and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let source_name = source_name.to_string();
                let new_name = new_name_raw.trim().to_string();
                if new_name.is_empty() { return vec![]; }
                let Some(reg) = self.state.read() else { return vec![]; };
                if let Some(why) = name_clash(&reg, &new_name, None) { return vec![why]; }
                let new_theme = NamedTheme::seeded(new_name.clone(), reg.get(&source_name));
                vec![
                    ThemeState::write_customs(reg.customs().chain(std::iter::once(&new_theme))),
                    ThemeState::write_active(&new_name),
                ]
            }

            // ── Rename ─────────────────────────────────────────────────────────
            "rename" => {
                let Some(old_name) = intent.data.as_str() else { return vec![] };
                let template = ExtensionIntent {
                    extension: "theme".into(),
                    intent: "rename-apply".into(),
                    data: ExtensionValue::Nil
                        .with("source", ExtensionValue::String(old_name.to_string())),
                };
                let spec = InputFormSpec::emit_input_form("Rename to", template, Some(old_name.to_string()));
                vec![Intent::PushMode(Box::new(Mode::InputForm(spec)))]
            }
            "rename-apply" => {
                let Some(old_name) = intent.data.get("source").and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let Some(new_name_raw) = intent.data.get(KEY_ITEM).and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let old_name = old_name.to_string();
                let new_name = new_name_raw.trim().to_string();
                if new_name.is_empty() { return vec![]; }
                let Some(reg) = self.state.read() else { return vec![]; };
                if let Some(why) = name_clash(&reg, &new_name, Some(&old_name)) { return vec![why]; }
                let Some(old_nt) = reg.get(&old_name) else { return vec![]; };
                if old_nt.preset { return vec![]; }
                let renamed = NamedTheme::seeded(new_name.clone(), Some(old_nt));
                let customs = reg.customs().map(|t| if t.name == old_name { &renamed } else { t });
                let mut out = vec![ThemeState::write_customs(customs)];
                if reg.active() == old_name {
                    out.push(ThemeState::write_active(&new_name));
                }
                out
            }

            // ── Edit role fg + bg + modifiers ─────────────────────────────────
            // Hosted in the function panel (fg and bg R/G/B bars, a nil
            // toggle for each, Bold/Italic/Underline toggles, and a live
            // swatch), not a Mode::InputForm popup: the RGB
            // sliders can't preserve a named-ANSI color's identity, so the
            // role's current fg/bg are seeded via `color_to_rgb` and every
            // edit writes back as a literal `#rrggbb` (or `nil` when the
            // color's own nil toggle is on) — an accepted tradeoff of this
            // widget. A role's whole look (fg, bg, weight, slant, rule) is
            // one setting. Primarily opened by cursor-follow
            // (`on_cursor_changed`, below); this intent is kept as an
            // idempotent manual fallback (harmless if the editor is already
            // open for the same role).
            "edit-role" => {
                let Some(theme_name) = intent.data.get("theme").and_then(|v| v.as_str()) else {
                    return vec![];
                };
                let Some(role_tok) = intent.data.get("role").and_then(|v| v.as_str()) else {
                    return vec![];
                };
                self.open_editor(theme_name, role_tok).unwrap_or_default()
            }
            "channel-prev" => {
                if let Some(ce) = self.color_edit.borrow_mut().as_mut() {
                    ce.channel = ce.channel.saturating_sub(1);
                }
                vec![]
            }
            "channel-next" => {
                if let Some(ce) = self.color_edit.borrow_mut().as_mut() {
                    ce.channel = (ce.channel + 1).min(MAX_CHANNEL);
                }
                vec![]
            }
            // Every step writes straight through — there is no confirm/cancel:
            // the editor never buffers a value the real theme doesn't have.
            "color-dec" => self.step_and_apply(-1),
            "color-inc" => self.step_and_apply(1),
            "color-dec-10" => self.step_and_apply(-10),
            "color-inc-10" => self.step_and_apply(10),

            // ── Delete ─────────────────────────────────────────────────────────
            "delete" => {
                let Some(name) = intent.data.as_str() else { return vec![] };
                let is_preset = self.state.read()
                    .and_then(|r| r.get(name).map(|nt| nt.preset))
                    .unwrap_or(true);
                if is_preset { return vec![]; }
                let confirm_intent = Intent::Extension(ExtensionIntent {
                    extension: "theme".into(),
                    intent: "delete-confirm".into(),
                    data: ExtensionValue::String(name.to_string()),
                });
                vec![Intent::PushMode(Box::new(Mode::Policy(Box::new(confirm_intent))))]
            }
            "delete-confirm" => {
                let Some(name) = intent.data.as_str() else { return vec![] };
                let Some(reg) = self.state.read() else { return vec![]; };
                let mut out = vec![ThemeState::write_customs(reg.customs().filter(|t| t.name != name))];
                if reg.active() == name {
                    out.push(ThemeState::write_active("default"));
                }
                // The deleted theme's directory is gone — return to the theme screen.
                out.push(Intent::NavigateTo(themes_base()));
                out
            }

            _ => Vec::new(),
        }
    }

    fn render_form(&self, frame: &mut Frame, inner: Rect, ctx: &FunctionRenderCtx) -> Option<String> {
        if let Some(text) = self.action.borrow().as_ref() {
            let lines: Vec<Line> = text.lines().map(|l| Line::from(l.to_string())).collect();
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).style(ctx.theme.style(Role::Base)), inner);
            return Some("Enter".into());
        }
        self.render_color_form(frame, inner, ctx.theme)
    }

    fn form_scroll(&self, _ctx: &FunctionRenderCtx) -> Vec<FormScroll> {
        self.color_form_scroll()
    }
}

impl ThemeExtension {
    /// Set or remove the role's whole override (fg, bg, bold, italic,
    /// underline — one `RoleStyle`) in the named custom theme, then persist.
    /// Applying all of it at once is the point: a role's whole look is one
    /// setting from the editor's perspective, so there is one write, not
    /// several independent attributes racing each other. An override that now
    /// exactly matches `registry::default_style(role)` is removed rather than
    /// stored, keeping the theme's overrides list minimal.
    fn apply_role(&self, theme_name: &str, role_tok: &str, fg: Color, bg: Color, mods: [bool; 3]) -> Vec<Intent> {
        let Some(role) = Role::from_token(role_tok) else { return vec![]; };
        let new_style = RoleStyle { fg, bg, bold: mods[0], italic: mods[1], underline: mods[2] };
        let default = registry::default_style(role);

        let Some(reg) = self.state.read() else { return vec![]; };
        let Some(nt) = reg.get(theme_name) else { return vec![]; };
        if nt.preset { return vec![]; }

        let mut new_overrides = nt.overrides.clone();
        if new_style == default {
            new_overrides.retain(|(r, _)| *r != role);
        } else if let Some(pos) = new_overrides.iter().position(|(r, _)| *r == role) {
            new_overrides[pos].1 = new_style;
        } else {
            new_overrides.push((role, new_style));
        }
        let updated = NamedTheme { name: nt.name.clone(), preset: false, overrides: new_overrides };
        vec![ThemeState::write_customs(reg.customs().map(|t| if t.name == theme_name { &updated } else { t }))]
    }

    /// Seed (or refresh) the live `ColorEdit` from the named custom theme's
    /// resolved fg/bg/modifiers for `role_tok`, and passively host the panel.
    /// `None` when there is nothing to open: an unknown theme/role, or a
    /// preset (immutable — editing a preset's role goes through `duplicate`
    /// instead, unrelated to this seam). Idempotent: re-seeding the same
    /// theme+role that's already open is a harmless no-op re-affirmation
    /// (called both by cursor-follow on every cursor move and by the
    /// `edit-role` manual fallback).
    fn open_editor(&self, theme_name: &str, role_tok: &str) -> Option<Vec<Intent>> {
        let role = Role::from_token(role_tok)?;
        let reg = self.state.read()?;
        let read_only = reg.get(theme_name)?.preset;
        let resolved = reg.resolve(theme_name);
        let (fg, bg) = (resolved.role(role), resolved.bg(role));
        *self.color_edit.borrow_mut() = Some(ColorEdit {
            theme_name: theme_name.to_string(),
            role_tok: role_tok.to_string(),
            fg_rgb: crate::core::color_to_rgb(fg),
            fg_nil: fg == Color::Reset,
            bg_rgb: crate::core::color_to_rgb(bg),
            bg_nil: bg == Color::Reset,
            mods: [resolved.bold(role), resolved.italic(role), resolved.underline(role)],
            channel: 0,
            read_only,
        });
        Some(vec![Intent::HostFunctionForm(Some(ID.into()))])
    }

    /// Close the live editor if one is open, releasing the panel. A no-op
    /// (no intents) when nothing was open, so cursor moves outside any
    /// theme role never spam a redundant release — and the panel is only
    /// released while it is still ours: another form may have claimed it.
    fn release(&self, state: &AppState) -> Vec<Intent> {
        let was_action = self.action.borrow_mut().take().is_some();
        let was_open = self.color_edit.borrow_mut().take().is_some() || was_action;
        if was_open && state.function.form_owner.as_deref() == Some(ID) {
            vec![Intent::HostFunctionForm(None)]
        } else {
            vec![]
        }
    }

    /// Adjust the focused control of the live `ColorEdit` by `delta` (see
    /// `step_color`'s effect), then immediately persist the result via
    /// `apply_role` — every hjkl/HL press writes straight through, so the
    /// editor never buffers a value the real theme doesn't already have.
    fn step_and_apply(&self, delta: i32) -> Vec<Intent> {
        if self.color_edit.borrow().as_ref().is_none_or(|ce| ce.read_only) {
            return vec![];
        }
        self.step_color(delta);
        let Some((theme_name, role_tok, fg, bg, mods)) = self.color_edit.borrow().as_ref().map(|ce| {
            let fg = if ce.fg_nil { Color::Reset } else { Color::Rgb(ce.fg_rgb.0, ce.fg_rgb.1, ce.fg_rgb.2) };
            let bg = if ce.bg_nil { Color::Reset } else { Color::Rgb(ce.bg_rgb.0, ce.bg_rgb.1, ce.bg_rgb.2) };
            (ce.theme_name.clone(), ce.role_tok.clone(), fg, bg, ce.mods)
        }) else {
            return vec![];
        };
        self.apply_role(&theme_name, &role_tok, fg, bg, mods)
    }

    /// Adjust the focused control of the live `ColorEdit` by `delta`: steps
    /// the focused fg or bg R/G/B channel (clamped to `0..255`), or flips a
    /// nil toggle or modifier (any nonzero `delta` toggles it — there is no
    /// continuous value for a checkbox). A no-op when no Color-in-panel
    /// editor is open.
    fn step_color(&self, delta: i32) {
        if let Some(ce) = self.color_edit.borrow_mut().as_mut() {
            match ce.channel {
                FG_NIL_CHANNEL => ce.fg_nil = !ce.fg_nil,
                FG_CHANNEL_BASE => ce.fg_rgb.0 = (ce.fg_rgb.0 as i32 + delta).clamp(0, 255) as u8,
                2 => ce.fg_rgb.1 = (ce.fg_rgb.1 as i32 + delta).clamp(0, 255) as u8,
                3 => ce.fg_rgb.2 = (ce.fg_rgb.2 as i32 + delta).clamp(0, 255) as u8,
                BG_NIL_CHANNEL => ce.bg_nil = !ce.bg_nil,
                BG_CHANNEL_BASE => ce.bg_rgb.0 = (ce.bg_rgb.0 as i32 + delta).clamp(0, 255) as u8,
                9 => ce.bg_rgb.1 = (ce.bg_rgb.1 as i32 + delta).clamp(0, 255) as u8,
                10 => ce.bg_rgb.2 = (ce.bg_rgb.2 as i32 + delta).clamp(0, 255) as u8,
                c => ce.mods[c - MOD_CHANNEL_BASE] = !ce.mods[c - MOD_CHANNEL_BASE],
            }
        }
    }

    /// Render the Color-in-panel editor into the function panel's inner rect:
    /// one row per item in channel order, then a live swatch and the keys. A
    /// preset's read-only note holds the first row; the rest scroll to keep
    /// the focused item in view.
    fn render_color_form(&self, frame: &mut Frame, inner: Rect, theme: &crate::core::Theme) -> Option<String> {
        let ce = self.color_edit.borrow();
        let ce = ce.as_ref()?;
        let hex = |nil: bool, (r, g, b): (u8, u8, u8)| if nil { "nil".to_string() } else { format!("#{r:02x}{g:02x}{b:02x}") };
        let set_mods: Vec<&str> = MOD_NAMES.iter().zip(ce.mods).filter(|(_, on)| *on).map(|(n, _)| *n).collect();
        let title = format!(
            "{} — {} (fg:{} bg:{}{})",
            ce.role_tok,
            ce.theme_name,
            hex(ce.fg_nil, ce.fg_rgb),
            hex(ce.bg_nil, ce.bg_rgb),
            if set_mods.is_empty() { String::new() } else { format!(", {}", set_mods.join("+").to_lowercase()) }
        );

        let base = theme.role(Role::Base);
        let at = |i: usize, color: Color| {
            let s = Style::default().fg(color);
            if i == ce.channel { s.add_modifier(Modifier::BOLD | Modifier::UNDERLINED) } else { s }
        };
        let toggle = |label: &str, on: bool, i: usize| {
            Line::from(Span::styled(format!("{label:<10}[{}]", if on { "x" } else { " " }), at(i, base)))
        };
        // `R ████░░░░ 128`: the bar takes what the label and value leave.
        let bar_w = (inner.width as usize).saturating_sub(6).max(1);
        let bar = |label: &str, value: u8, i: usize, color: Color| {
            let fill = value as usize * bar_w / 255;
            Line::from(vec![
                Span::styled(format!("{label} "), at(i, color)),
                Span::styled("█".repeat(fill), Style::default().fg(color)),
                Span::styled("░".repeat(bar_w - fill), theme.style(Role::Muted)),
                Span::styled(format!("{value:>4}"), at(i, base)),
            ])
        };
        let rgb = |(r, g, b): (u8, u8, u8), first: usize| {
            [bar("R", r, first, Color::Red), bar("G", g, first + 1, Color::Green), bar("B", b, first + 2, Color::Blue)]
        };
        let color = |nil: bool, (r, g, b): (u8, u8, u8)| if nil { Color::Reset } else { Color::Rgb(r, g, b) };
        let mut sample = Style::default().fg(color(ce.fg_nil, ce.fg_rgb)).bg(color(ce.bg_nil, ce.bg_rgb));
        for (on, m) in ce.mods.iter().zip([Modifier::BOLD, Modifier::ITALIC, Modifier::UNDERLINED]) {
            if *on {
                sample = sample.add_modifier(m);
            }
        }

        // Body rows in channel order, with one blank row before BG nil
        // (`channel_row`), so the scroll can keep the focused item in view.
        let mut body: Vec<Line> = vec![toggle("FG nil", ce.fg_nil, FG_NIL_CHANNEL)];
        body.extend(rgb(ce.fg_rgb, FG_CHANNEL_BASE));
        body.extend(MOD_NAMES.iter().enumerate().map(|(i, n)| toggle(n, ce.mods[i], MOD_CHANNEL_BASE + i)));
        body.push(Line::from(""));
        body.push(toggle("BG nil", ce.bg_nil, BG_NIL_CHANNEL));
        body.extend(rgb(ce.bg_rgb, BG_CHANNEL_BASE));
        body.push(Line::from(""));
        body.push(Line::from(Span::styled(" Sample Aa ", sample)));
        let hint = if ce.read_only { "j/k item" } else { "j/k item  h/l ±1  H/L ±10" };
        body.push(Line::from(Span::styled(hint, theme.style(Role::Muted))));
        let channel_row = |c: usize| if c < BG_NIL_CHANNEL { c } else { c + 1 };

        // A preset says so on the first row, which never scrolls away.
        let header = u16::from(ce.read_only);
        if ce.read_only && inner.height > 0 {
            let note = "read-only preset — Enter: duplicate to edit";
            let style = theme.style(Role::NoticeError).add_modifier(Modifier::BOLD);
            frame.render_widget(Paragraph::new(Span::styled(note, style)), Rect { height: 1, ..inner });
        }
        let view = Rect { y: inner.y + header.min(inner.height), height: inner.height.saturating_sub(header), ..inner };
        let viewport = view.height as usize;
        let row = channel_row(ce.channel);
        let mut top = self.color_scroll.get().min(body.len().saturating_sub(viewport));
        if row < top {
            top = row;
        } else if viewport > 0 && row >= top + viewport {
            top = row + 1 - viewport;
        }
        self.color_scroll.set(top);
        self.color_view.set((header, viewport, body.len()));
        frame.render_widget(Paragraph::new(body).scroll((top as u16, 0)), view);
        Some(title)
    }

    fn color_form_scroll(&self) -> Vec<FormScroll> {
        if self.color_edit.borrow().is_none() {
            return Vec::new();
        }
        let (header, viewport, total) = self.color_view.get();
        if total <= viewport {
            return Vec::new();
        }
        let rows = header..header + viewport as u16;
        vec![FormScroll { rows: Some(rows), total, viewport, position: self.color_scroll.get() }]
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_presets() -> Vec<NamedTheme> {
        registry::parse_presets(PRESETS_SCHEME)
    }

    fn theme_options() -> Arc<OptionStore> {
        Arc::new(OptionStore::new(crate::app::defaults::extension_options(&ThemeExtension::new(Arc::new(RwLock::new(ThemeRegistry::bundled()))))))
    }

    /// What the kernel does with a returned `Configure`: the store accepts it
    /// and the projection (the OptionStore) follows.
    /// The user's settings load after `bind_store`, which moves the store's
    /// generation, and the frame reads the theme at once and caches it under
    /// that generation before any tick has synced the registry — so the frame
    /// must resolve the theme from the options, not the raw registry.
    /// One role form everywhere: `define-theme` takes presets.scm's
    /// `(role (fg C) (bg C) …)` with any field omitted, and custom.scm keeps
    /// the same fields under the role's name, fg before bg.
    #[test]
    fn a_partial_role_form_round_trips_through_the_store_in_field_order() {
        use crate::script::store::{Layer, Store, CORE_VOCABULARY};
        let session = crate::script::SchemeSession::spawn();
        assert!(session.wait_ready(std::time::Duration::from_secs(30)));
        let store = Store::new(session);
        let options = theme_options();
        let defs: Vec<_> = options.keys().iter().filter_map(|k| options.def(k).cloned()).collect();
        store.declare_options(&defs).unwrap();
        let mut taken = CORE_VOCABULARY.iter().map(|s| s.to_string()).collect();
        assert!(store.load_prelude(ID, PRELUDE_SCHEME, &mut taken).is_empty());
        let (changes, errors) = store.eval_program(
            Layer::Custom,
            "(define-theme \"x\" (cursor (bg \"#88c0d0\") (fg \"#2e3440\")) (title (bold #t)))",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(crate::script::projection::apply_options(&changes, &options).is_empty());
        let customs = registry::customs_from_value(&options.value("theme.custom").unwrap());
        let style = |r| customs[0].overrides.iter().find(|(role, _)| *role == r).map(|(_, s)| *s).unwrap();
        assert_eq!((style(Role::Cursor).fg, style(Role::Cursor).bg), (Color::Rgb(0x2e, 0x34, 0x40), Color::Rgb(0x88, 0xc0, 0xd0)));
        let title = style(Role::Title);
        assert!(title.bold && title.fg == Color::Reset && title.bg == Color::Reset, "omitted fields are nil / off");
        let dump = store.dump_custom().unwrap();
        assert!(dump.contains(r##"("cursor" ((fg "#2e3440") (bg "#88c0d0")))"##), "{dump}");
        assert!(dump.contains(r##"("title" ((bold #t)))"##), "{dump}");
    }

    #[test]
    fn the_frame_sees_a_theme_set_after_bind_store_without_a_tick() {
        let registry = Arc::new(RwLock::new(ThemeRegistry::bundled()));
        let ext = ThemeExtension::new(registry.clone());
        ext.bind_store(&theme_options());
        // custom.scm loads: no tick, no extension hook runs.
        assert!(ext.state.options.get().unwrap().set("theme.active", OptionValue::Text("chip".into())));
        assert_eq!(registry.read().unwrap().active(), "default", "the raw registry is stale here");
        let style = |t: &crate::core::Theme| t.style(crate::core::Role::Base);
        let (chip, default) = (ThemeRegistry::bundled().resolve("chip"), ThemeRegistry::bundled().resolve("default"));
        assert_ne!(style(&chip), style(&default), "the presets differ, so the check means something");
        assert_eq!(style(&ext.source().resolve_active()), style(&chip), "the frame's read follows the store");
        assert_eq!(registry.read().unwrap().active(), "chip", "and leaves the shared registry synced");
    }

    fn apply(ext: &ThemeExtension, intents: Vec<Intent>) {
        let store = ext.state.options.get().unwrap();
        for i in intents {
            if let Intent::Configure(ConfigWrite::SetOption { key, value }) = i {
                assert!(store.set(&key, value), "the theme options accept {key}");
            }
        }
    }

    fn ext_with_custom(name: &str, source: &str) -> ThemeExtension {
        let ext = ThemeExtension::new(Arc::new(RwLock::new(ThemeRegistry::bundled())));
        ext.bind_store(&theme_options());
        let intent = ExtensionIntent {
            extension: "theme".into(),
            intent: "duplicate-apply".into(),
            data: ExtensionValue::Nil
                .with("source", ExtensionValue::String(source.into()))
                .with(KEY_ITEM, ExtensionValue::String(name.into())),
        };
        let state = AppState::new(std::env::temp_dir());
        let out = ext.handle_intent(&intent, &state);
        apply(&ext, out);
        ext
    }

    fn edit(ext: &ThemeExtension, theme_name: &str, role_tok: &str) {
        let intent = ExtensionIntent {
            extension: "theme".into(),
            intent: "edit-role".into(),
            data: ExtensionValue::Nil
                .with("theme", ExtensionValue::String(theme_name.into()))
                .with("role", ExtensionValue::String(role_tok.into())),
        };
        let state = AppState::new(std::env::temp_dir());
        ext.handle_intent(&intent, &state);
    }

    /// A preset's role shows the editor too, but read-only: j/k walk it,
    /// h/l write nothing.
    #[test]
    fn a_presets_role_opens_the_editor_read_only() {
        let ext = ThemeExtension::new(Arc::new(RwLock::new(ThemeRegistry::bundled())));
        ext.bind_store(&theme_options());
        let mut state = AppState::new(themes_base().join("nord"));
        state.entries = vec![Entry::virtual_leaf(themes_base().join("nord").join("cursor"), "cursor".into())];
        assert_eq!(ext.on_cursor_changed(&state), vec![Intent::HostFunctionForm(Some(ID.into()))]);
        let key = |k: &str| ext.handle_intent(&ExtensionIntent { extension: ID.into(), intent: k.into(), data: ExtensionValue::Nil }, &state);
        key("channel-next");
        assert_eq!(ext.color_edit.borrow().as_ref().map(|ce| ce.channel), Some(1));
        assert!(key("color-inc").is_empty(), "a preset is never written");
    }

    /// An action leaf (Set active, Duplicate, the preset header, …) shows
    /// what Enter does instead of the role editor.
    #[test]
    fn an_action_leaf_shows_what_enter_does() {
        let ext = ThemeExtension::new(Arc::new(RwLock::new(ThemeRegistry::bundled())));
        ext.bind_store(&theme_options());
        let mut state = AppState::new(themes_base().join("nord"));
        state.entries = vec![Entry::virtual_leaf(themes_base().join("nord").join("duplicate"), "Duplicate…".into())];
        assert_eq!(ext.on_cursor_changed(&state), vec![Intent::HostFunctionForm(Some(ID.into()))]);
        assert!(ext.action.borrow().as_deref().is_some_and(|t| t.starts_with("Copy \"nord\"")));
        assert!(ext.color_edit.borrow().is_none());
    }

    /// Themes are listed by slug under the theme screen, the active one
    /// marked; a name whose slug is taken is refused.
    #[test]
    fn themes_are_listed_by_slug_with_the_active_one_marked_and_slugs_stay_unique() {
        let ext = ext_with_custom("My Theme", "nord");
        let node = ThemeNode { state: ext.state.clone() };
        let names: Vec<String> = node.list(&themes_base()).unwrap().into_iter().map(|e| e.name).collect();
        assert!(names.contains(&format!("my-theme {} (custom)", crate::ui::chrome::CHECK_MARK)), "{names:?}");
        assert!(names.contains(&"nord (preset)".to_string()), "{names:?}");
        assert!(node.list(&themes_base().join("my-theme")).is_ok());
        let reg = ext.state.read().unwrap();
        assert!(matches!(name_clash(&reg, "my-THEME!", None), Some(Intent::Notify(_))));
        assert!(name_clash(&reg, "my-THEME!", Some("My Theme")).is_none(), "renaming keeps its own slug");
    }

    #[test]
    fn edit_role_seeds_bold_from_the_resolved_theme_not_just_the_color() {
        // gruvbox's entry-dir is bold (DEFAULT_BOLD_ROLES); a duplicate must
        // seed the color-in-panel editor's Bold control from that.
        let ext = ext_with_custom("mycopy", "gruvbox");
        edit(&ext, "mycopy", "entry-dir");
        let ce = ext.color_edit.borrow();
        let ce = ce.as_ref().expect("edit-role opens the color editor");
        assert_eq!(ce.role_tok, "entry-dir");
        assert!(ce.mods[0], "entry-dir is bold in gruvbox, so the seeded editor state must be bold too");
        assert_eq!(ce.fg_rgb, crate::core::color_to_rgb(ratatui::style::Color::Rgb(0x83, 0xa5, 0x98)));
        assert!(ce.bg_nil, "entry-dir carries no bg override in gruvbox");
    }

}
