//! The command builder, hosted in the function panel as an **interactive
//! form** — the reference form, next to preview's reference content. It owns
//! its state in interior mutability, handles its keys via `handle_intent`,
//! draws itself via `render_form`, and reads its browse directory through the
//! generic `LoadContent` → `accept_content` path, so core / ui see only the
//! generic seams (`form_owner`, `FunctionInput`, `render_form`).
//!
//! Every operation with a source and a destination — copy, move, rename, and
//! whatever an extension starts through `start` (archive's pack / unpack) —
//! is one form: the command builder (**Source** — the file panel's live
//! targets — and the exact command about to run), the **Destination** (the
//! browsed directory, that directory plus a name, or a new name, over a
//! directories-only browser), and its options (doc/CMDOP.md).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::core::event::ResolverRequest;
use crate::core::{
    AppState, CmdToken, Entry, ExtensionIntent, ExtensionValue, FunctionInput, Intent, Content, Role,
    PANEL_FUNCTION,
};
use crate::extension::{Extension, FormScroll, FunctionRenderCtx};
use crate::script::condition::Conditions;
use crate::services::resolver::{ArgEl, ResolverChain, Slot};
use crate::ui::text;

const ID: &str = "cmdop";
/// Rows the command line may take before it is cut (`e` shows all of it).
const CMD_H: u16 = 3;
/// How often the browsed directory is re-read while the form is open.
const REFRESH: Duration = Duration::from_secs(1);

/// What the operation's destination is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// A directory, chosen by browsing (copy, move, unpack).
    Dir,
    /// A directory plus a file name (pack).
    DirAndName,
    /// A new name beside the source (rename).
    Name,
}

impl Dest {
    fn browses(self) -> bool {
        self != Dest::Name
    }
    fn from_text(s: &str) -> Option<Dest> {
        match s {
            "dir" => Some(Dest::Dir),
            "dir+name" => Some(Dest::DirAndName),
            "name" => Some(Dest::Name),
            _ => None,
        }
    }
    /// The `cmdop-browsing` / `cmdop-named` predicates read this.
    fn code(self) -> u8 {
        match self {
            Dest::Dir => 1,
            Dest::DirAndName => 2,
            Dest::Name => 3,
        }
    }
}

/// One operation: the resolver op that runs it, the panel's title, and what
/// its destination is.
#[derive(Debug, Clone)]
struct Spec {
    op: String,
    title: String,
    dest: Dest,
    /// Sources given by the opener instead of the file panel's targets: the
    /// resolver's `src` and `paths` (archive members are not paths on disk).
    fixed: Option<(PathBuf, Vec<PathBuf>)>,
    /// The folder to browse first, instead of the file panel's directory.
    dir: Option<PathBuf>,
}

impl Spec {
    fn builtin(intent: &str) -> Option<Spec> {
        let (op, title, dest) = match intent {
            "start-copy" => ("copy", "Copy", Dest::Dir),
            "start-move" => ("move", "Move", Dest::Dir),
            "start-rename" => ("rename", "Rename", Dest::Name),
            _ => return None,
        };
        Some(Spec { op: op.into(), title: title.into(), dest, fixed: None, dir: None })
    }

    /// `start`'s data: `{op, title, dest: "dir" | "dir+name" | "name", name?,
    /// src?, paths?, dir?}` — `src` and `paths` together replace the targets.
    fn from_data(data: &ExtensionValue) -> Option<(Spec, Option<String>)> {
        let text = |k: &str| data.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let op = text("op")?;
        let paths: Option<Vec<PathBuf>> = match data.get("paths") {
            Some(ExtensionValue::List(items)) => Some(items.iter().filter_map(|v| v.as_str().map(PathBuf::from)).collect()),
            _ => None,
        };
        let fixed = text("src").map(PathBuf::from).zip(paths);
        let spec = Spec {
            title: text("title").unwrap_or_else(|| op.clone()),
            dest: Dest::from_text(&text("dest")?)?,
            op,
            fixed,
            dir: text("dir").map(PathBuf::from),
        };
        Some((spec, text("name")))
    }
}

/// Where the form's cursor is. Folders and options are separate lists, so a
/// folder list that grows or shrinks on a refresh never moves an option
/// cursor; `j` / `k` walk them in screen order (folders, then options).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    Folder(usize),
    Option(usize),
}

/// A toggleable option row (e.g. `-R` / "copy directories recursively").
#[derive(Debug, Clone)]
struct OptRow {
    token: String,
    label: String,
    checked: bool,
}

/// The live builder form (interior-mutable inside the extension).
struct Form {
    spec: Spec,
    /// Create (mkdir / touch) is its own small form: a multi-line name buffer.
    create: bool,
    command_line: Vec<CmdToken>,
    options: Vec<OptRow>,
    /// The directory the command runs in (the file panel's, when opened).
    origin: PathBuf,
    /// The browsed directory's listing as read (directories are what is shown).
    entries: Vec<Entry>,
    list_cwd: PathBuf,
    /// The destination name (`DirAndName`, `Name`).
    name: String,
    cursor: Cursor,
    opt_off: usize,
    list_off: usize,
    /// The scrollbars and dividers of the last draw, for `form_scroll` /
    /// `form_rules` (which run right after `render_form`).
    scrolls: Vec<FormScroll>,
    rules: Vec<u16>,
    /// When the browsed directory was last asked for (the 1 s refresh).
    listed_at: Instant,
    /// The persisted filter query (post-submit), or `None` for no filter.
    filter_query: Option<String>,
    /// `/` two-stage deep-then-shallow search (doc/CMDOP.md): `false`
    /// until a deep search over `list_cwd` has landed, at which point `/`
    /// switches from issuing another deep search to `filter_query`'s live
    /// shallow narrowing of the results already in hand. Reset whenever
    /// `list_cwd` changes — deep results describe one directory.
    deep_results: bool,
    /// A deep search (`Intent::LoadSearch`) is in flight, so `accept_content`
    /// can tell its result from an ordinary (re)listing of the same path.
    awaiting_deep: bool,
    /// The last submitted deep-search query, shown in the title while
    /// `awaiting_deep` or `deep_results` holds. Cleared with them.
    deep_query: Option<String>,
}

impl Form {
    fn new(spec: Spec, command_line: Vec<CmdToken>, options: Vec<OptRow>, list_cwd: PathBuf, name: String) -> Self {
        let cursor = if spec.dest.browses() { Cursor::Folder(0) } else { Cursor::Option(0) };
        Form {
            spec,
            create: false,
            command_line,
            cursor,
            options,
            entries: Vec::new(),
            origin: list_cwd.clone(),
            list_cwd,
            name,
            opt_off: 0,
            list_off: 0,
            scrolls: Vec::new(),
            rules: Vec::new(),
            listed_at: Instant::now(),
            filter_query: None,
            deep_results: false,
            awaiting_deep: false,
            deep_query: None,
        }
    }

    /// Browse `dir`: the listing empties until its read lands, and deep-search
    /// state is dropped — deep results describe one directory.
    fn browse(&mut self, dir: PathBuf) -> Intent {
        self.list_cwd = dir.clone();
        self.entries.clear();
        self.cursor = Cursor::Folder(0);
        self.list_off = 0;
        self.deep_results = false;
        self.awaiting_deep = false;
        self.deep_query = None;
        self.listed_at = Instant::now();
        Intent::LoadContent { owner: ID.into(), path: dir, offset: 0 }
    }

    /// The folders the browser shows: directories only (a destination is a
    /// directory), narrowed by `filter` when one is set.
    fn folders(&self, filter: Option<&str>) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.is_dir)
            .filter(|e| filter.is_none_or(|q| q.is_empty() || substr(&e.name, q)))
            .collect()
    }

    /// The destination, from what the user chose: the browsed directory, that
    /// directory plus the name, or the name beside the (first) source.
    fn destination(&self, sources: &[PathBuf], name: &str) -> PathBuf {
        match self.spec.dest {
            Dest::Dir => self.list_cwd.clone(),
            Dest::DirAndName => self.list_cwd.join(name),
            Dest::Name => match sources.first().and_then(|s| s.parent()) {
                Some(dir) => dir.join(name),
                None => PathBuf::from(name),
            },
        }
    }

    /// The sources this form acts on: the opener's, or the live `targets`.
    fn paths(&self, targets: &[PathBuf]) -> Vec<PathBuf> {
        match &self.spec.fixed {
            Some((_, paths)) => paths.clone(),
            None => targets.to_vec(),
        }
    }

    /// The resolver's `src`: the opener's, or the first source.
    fn src(&self, targets: &[PathBuf]) -> Option<PathBuf> {
        match &self.spec.fixed {
            Some((src, _)) => Some(src.clone()),
            None => targets.first().cloned(),
        }
    }

    fn checked(&self) -> Vec<String> {
        self.options.iter().filter(|o| o.checked).map(|o| o.token.clone()).collect()
    }

    /// The live command line from the resolved skeleton (or a bare fallback).
    /// `tilde` writes the home directory as `~` — for reading only: the edit
    /// seed keeps real paths, since an edited command runs without a shell.
    fn preview(&self, targets: &[PathBuf], name: &str, tilde: bool) -> String {
        let show = |p: &Path| if tilde { show_path(p, usize::MAX) } else { p.display().to_string() };
        let sources = &self.paths(targets);
        let src = self.src(targets);
        let dest = show(&self.destination(sources, name));
        let opts = self.checked();
        let disp = |p: &PathBuf| show(p);
        let parts: Vec<String> = if self.command_line.is_empty() {
            let mut p = vec![self.spec.op.clone()];
            p.extend(opts);
            p.extend(sources.iter().map(disp));
            p.push(dest);
            p
        } else {
            self.command_line
                .iter()
                .flat_map(|tok| -> Vec<String> {
                    match tok {
                        CmdToken::Lit(s) => vec![s.clone()],
                        CmdToken::Opts => opts.clone(),
                        CmdToken::Src => src.iter().map(disp).collect(),
                        CmdToken::Paths => sources.iter().map(disp).collect(),
                        CmdToken::Names => sources
                            .iter()
                            .map(|p| crate::services::resolver::relative_to(p, &self.origin).display().to_string())
                            .collect(),
                        CmdToken::Dst | CmdToken::Path => vec![dest.clone()],
                    }
                })
                .collect()
        };
        parts.join(" ")
    }

    /// The resolver request this form runs.
    fn request(&self, targets: Vec<PathBuf>) -> ResolverRequest {
        let src = self.src(&targets);
        let sources = self.paths(&targets);
        let dst = self.destination(&sources, &self.name).to_string_lossy().into_owned();
        let named = self.spec.dest == Dest::Name;
        ResolverRequest {
            op: self.spec.op.clone(),
            src,
            dst: Some(dst),
            path: None,
            paths: if named { Vec::new() } else { sources },
            opts: self.checked(),
            label: self.spec.op.clone(),
        }
    }
}

/// The bundled CmdOp form extension.
pub struct CmdOp {
    form: RefCell<Option<Form>>,
    /// The open form's `Dest::code()` (0 = none), for the keymap predicates,
    /// which see only `AppState`.
    dest_kind: Arc<AtomicU8>,
    resolver: OnceLock<Arc<ResolverChain>>,
    /// Memo of `--help`-parsed options, one entry per external command.
    opt_cache: RefCell<HashMap<String, Vec<(String, String)>>>,
    store: OnceLock<Arc<crate::core::OptionStore>>,
    /// Every registered extension id, filled by the kernel once all are
    /// registered: `cmdop.runner` is user data and may name one that is not.
    extension_ids: Arc<OnceLock<Vec<String>>>,
}

impl CmdOp {
    pub fn new(extension_ids: Arc<OnceLock<Vec<String>>>) -> Self {
        CmdOp {
            form: RefCell::new(None),
            dest_kind: Arc::new(AtomicU8::new(0)),
            resolver: OnceLock::new(),
            opt_cache: RefCell::new(HashMap::new()),
            store: OnceLock::new(),
            extension_ids,
        }
    }

    fn set_form(&self, form: Option<Form>) {
        let code = form.as_ref().filter(|f| !f.create).map_or(0, |f| f.spec.dest.code());
        self.dest_kind.store(code, Ordering::Relaxed);
        *self.form.borrow_mut() = form;
    }

    /// The option rows for an op: the declared ones (curated), else those
    /// parsed once from the resolved command's `--help` / `man` (memoized).
    fn options_for(&self, op: &str) -> Vec<OptRow> {
        let Some(resolver) = self.resolver.get() else { return Vec::new() };
        let declared: Vec<(String, String)> = resolver.options(op).into_iter().map(|o| (o.token, o.label)).collect();
        let rows = if !declared.is_empty() {
            declared
        } else {
            match resolver.command_of(op) {
                Some(cmd) => {
                    let cached = self.opt_cache.borrow().get(&cmd).cloned();
                    cached.unwrap_or_else(|| {
                        let parsed = crate::exec::extract_options(&cmd);
                        self.opt_cache.borrow_mut().insert(cmd, parsed.clone());
                        parsed
                    })
                }
                None => Vec::new(),
            }
        };
        rows.into_iter().map(|(token, label)| OptRow { token, label, checked: false }).collect()
    }

    /// The resolver command skeleton for an op, as `CmdToken`s.
    fn command_for(&self, op: &str) -> Vec<CmdToken> {
        let Some(resolver) = self.resolver.get() else { return Vec::new() };
        resolver
            .command_template(op)
            .into_iter()
            .map(|el| match el {
                ArgEl::Lit(s) => CmdToken::Lit(s),
                ArgEl::Ph(Slot::Opts) => CmdToken::Opts,
                ArgEl::Ph(Slot::Src) => CmdToken::Src,
                ArgEl::Ph(Slot::Paths) => CmdToken::Paths,
                ArgEl::Ph(Slot::Names) => CmdToken::Names,
                ArgEl::Ph(Slot::Dst) => CmdToken::Dst,
                ArgEl::Ph(Slot::Path) => CmdToken::Path,
            })
            .collect()
    }

    /// Open the form for `spec`. A rename opens straight on its name input —
    /// the name is the whole operation; the others browse for a folder.
    fn start(&self, spec: Spec, name: Option<String>, state: &AppState) -> Vec<Intent> {
        let sources = match &spec.fixed {
            Some((_, paths)) => paths.clone(),
            None => state.targets(),
        };
        let Some(first) = sources.first() else {
            return vec![Intent::Notify(format!("{}: nothing to {}", spec.title, spec.op))];
        };
        let default_name = first.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let name = name.unwrap_or(default_name);
        let options = if spec.dest == Dest::Name { Vec::new() } else { self.options_for(&spec.op) };
        let dest = spec.dest;
        let command = self.command_for(&spec.op);
        let dir = spec.dir.clone().unwrap_or_else(|| state.cwd.clone());
        let mut form = Form::new(spec, command, options, dir.clone(), name.clone());
        let mut out = vec![Intent::SetFunctionForm(Some(ID.into()))];
        if dest.browses() {
            out.push(form.browse(dir));
        } else {
            out.push(Intent::FocusPanel(PANEL_FUNCTION.into()));
            out.push(Intent::BeginInput { purpose: "name".into(), seed: name, multiline: false, hint: "type the new name".into() });
        }
        self.set_form(Some(form));
        out
    }

    /// Open the mkdir/touch builder (M): no sources, no browser — every line
    /// is created directly in `state.cwd`. The multi-line buffer lives in the
    /// generic `FunctionInput`.
    fn start_create(&self, state: &AppState) -> Vec<Intent> {
        let spec = Spec { op: "create".into(), title: "Create".into(), dest: Dest::Dir, fixed: None, dir: None };
        let mut form = Form::new(spec, Vec::new(), Vec::new(), state.cwd.clone(), String::new());
        form.create = true;
        self.set_form(Some(form));
        vec![
            Intent::SetFunctionForm(Some(ID.into())),
            Intent::BeginInput {
                purpose: "create-lines".into(),
                seed: String::new(),
                multiline: true,
                hint: "one name per line, a trailing / makes a folder".into(),
            },
        ]
    }

    /// Drop the form and give the panel back.
    fn close(&self) -> Vec<Intent> {
        self.set_form(None);
        vec![Intent::SetFunctionForm(None)]
    }

    /// One `mkdir`/`touch` request per non-blank line (a trailing `/` makes a
    /// directory), then close the form.
    fn run_create(&self, text: &str) -> Vec<Intent> {
        self.set_form(None);
        let mut out = vec![Intent::SetFunctionForm(None)];
        out.extend(create_targets(text)
            .map(|(op, name)| {
                Intent::RunResolver(ResolverRequest {
                    op: op.into(),
                    src: None,
                    dst: None,
                    path: Some(name.to_string()),
                    paths: Vec::new(),
                    opts: Vec::new(),
                    label: op.into(),
                })
            }));
        out
    }

    /// Run the form's operation and close it; the kernel asks first when it
    /// would overwrite (doc/ARCHITECTURE.md, confirmation).
    fn run(&self, state: &AppState) -> Vec<Intent> {
        let Some(form) = self.form.borrow_mut().take() else { return Vec::new() };
        self.set_form(None);
        if form.spec.dest != Dest::Dir && form.name.trim().is_empty() {
            return vec![Intent::Notify(format!("{}: the name is empty", form.spec.title)), Intent::SetFunctionForm(None)];
        }
        // The panel is released first: an overwrite raises the modal Policy
        // prompt, which swallows every intent queued after the run.
        vec![Intent::SetFunctionForm(None), Intent::RunResolver(form.request(state.targets()))]
    }

    /// Move the cursor one row in screen order — down the folders, on into
    /// the options — stopping at either end.
    fn step(&self, down: bool) {
        if let Some(f) = self.form.borrow_mut().as_mut() {
            let folders = if f.spec.dest.browses() { f.folders(f.filter_query.as_deref()).len() } else { 0 };
            let options = f.options.len();
            f.cursor = match (f.cursor, down) {
                (Cursor::Folder(i), true) if i + 1 < folders => Cursor::Folder(i + 1),
                (Cursor::Folder(_), true) if options > 0 => Cursor::Option(0),
                (Cursor::Option(j), true) if j + 1 < options => Cursor::Option(j + 1),
                (Cursor::Folder(i), false) => Cursor::Folder(i.saturating_sub(1)),
                (Cursor::Option(0), false) if folders > 0 => Cursor::Folder(folders - 1),
                (Cursor::Option(j), false) => Cursor::Option(j.saturating_sub(1)),
                (c, _) => c,
            };
        }
    }

    /// Browse into the folder under the cursor.
    fn descend(&self) -> Vec<Intent> {
        let mut f = self.form.borrow_mut();
        let Some(form) = f.as_mut() else { return Vec::new() };
        let Cursor::Folder(idx) = form.cursor else { return Vec::new() };
        let Some(dir) = form.folders(form.filter_query.as_deref()).get(idx).map(|e| e.path.clone()) else {
            return Vec::new();
        };
        form.filter_query = None;
        vec![form.browse(dir)]
    }

    /// Browse the parent of the browsed folder.
    fn parent(&self) -> Vec<Intent> {
        let mut f = self.form.borrow_mut();
        let Some(form) = f.as_mut() else { return Vec::new() };
        let Some(parent) = form.list_cwd.parent().map(Path::to_path_buf) else { return Vec::new() };
        form.filter_query = None;
        vec![form.browse(parent)]
    }

    /// Space: toggle the option under the cursor.
    fn space(&self) {
        if let Some(form) = self.form.borrow_mut().as_mut()
            && let Cursor::Option(j) = form.cursor
            && let Some(o) = form.options.get_mut(j)
        {
            o.checked = !o.checked;
        }
    }

    /// A generic function-panel input was submitted / cancelled — dispatch by
    /// its `purpose` tag.
    fn on_input(&self, submitted: bool, data: &ExtensionValue, state: &AppState) -> Vec<Intent> {
        let purpose = data.get("purpose").and_then(|v| v.as_str()).unwrap_or("");
        let text = data.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let renaming = self.form.borrow().as_ref().is_some_and(|f| f.spec.dest == Dest::Name);
        match purpose {
            "filter" => {
                if let Some(form) = self.form.borrow_mut().as_mut() {
                    form.filter_query = if submitted && !text.is_empty() { Some(text) } else { None };
                    form.cursor = Cursor::Folder(0);
                }
                Vec::new()
            }
            // Submit-only: a deep walk per keystroke would spam searches.
            // Esc / an empty submit leaves the browser exactly as it was.
            "search-deep" => {
                if !submitted || text.is_empty() {
                    return Vec::new();
                }
                let Some(root) = self.form.borrow_mut().as_mut().map(|form| {
                    form.deep_query = Some(text.clone());
                    form.awaiting_deep = true;
                    form.entries.clear(); // loading state until results land
                    form.cursor = Cursor::Folder(0);
                    form.list_cwd.clone()
                }) else {
                    return Vec::new();
                };
                vec![Intent::LoadSearch { owner: ID.into(), root, query: text }]
            }
            // The name is a rename's whole operation, so submitting it runs
            // and cancelling it cancels; for pack it is one field of the form.
            "name" => {
                if submitted && let Some(form) = self.form.borrow_mut().as_mut() {
                    form.name = text;
                }
                match (renaming, submitted) {
                    (true, true) => self.run(state),
                    (true, false) => self.close(),
                    _ => Vec::new(),
                }
            }
            "builder-edit" => {
                let argv: Vec<String> = text.split_whitespace().map(String::from).collect();
                match (submitted, argv.is_empty()) {
                    (false, _) => Vec::new(), // back to the form
                    (true, true) => self.close(),
                    (true, false) => {
                        self.set_form(None);
                        self.run_command(argv, state)
                    }
                }
            }
            "create-lines" if submitted => self.run_create(&text),
            "create-lines" => self.close(),
            _ => Vec::new(),
        }
    }

    /// How to run a command the builder assembled: in the background with a
    /// notice for the outcome (as the resolver runs the unedited one), or — when `cmdop.runner` names a registered extension — that
    /// extension's `"run"` (the runner contract, doc/CMDOP.md). The runner
    /// claims the panel itself, so the form is released first.
    fn run_command(&self, argv: Vec<String>, state: &AppState) -> Vec<Intent> {
        let runner = self.store.get().map(|s| s.get_str("cmdop.runner")).unwrap_or_default();
        // The program alone names the op in the notice; the whole line would
        // swamp it.
        let background = |argv: Vec<String>| Intent::RunBackground { label: argv.first().cloned().unwrap_or_default(), argv };
        if runner.is_empty() {
            return vec![Intent::SetFunctionForm(None), background(argv)];
        }
        if !self.extension_ids.get().is_some_and(|ids| ids.contains(&runner)) {
            return vec![
                Intent::SetFunctionForm(None),
                Intent::Notify(format!("cmdop.runner: no extension \"{runner}\"; running it here")),
                background(argv),
            ];
        }
        let label = argv.join(" ");
        let data = std::collections::BTreeMap::from([
            ("argv".to_string(), ExtensionValue::List(argv.into_iter().map(ExtensionValue::String).collect())),
            ("cwd".to_string(), ExtensionValue::Path(state.cwd.clone())),
            ("label".to_string(), ExtensionValue::String(label)),
            ("escape".to_string(), ExtensionValue::String("prefix-and-cursor".into())),
        ]);
        vec![
            Intent::SetFunctionForm(None),
            Intent::Extension(ExtensionIntent { extension: runner, intent: "run".into(), data: ExtensionValue::Map(data) }),
        ]
    }
}

fn focus_form() -> Intent {
    Intent::FocusPanel(PANEL_FUNCTION.into())
}

/// The active filter query to apply this frame: the live input while filtering,
/// else the persisted query.
fn active_filter<'a>(form: &'a Form, input: Option<&'a FunctionInput>) -> Option<&'a str> {
    match input {
        Some(i) if i.purpose == "filter" => Some(i.query.as_str()),
        _ => form.filter_query.as_deref(),
    }
}

fn substr(name: &str, q: &str) -> bool {
    name.to_lowercase().contains(&q.to_lowercase())
}

/// A path as the form shows it: `~` for the home directory, and cut from the
/// left (`…` + the tail, which carries the name) when it does not fit.
fn show_path(p: &Path, width: usize) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let s = match home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => p.display().to_string(),
    };
    if text::width(&s) <= width {
        return s;
    }
    let mut used = 1;
    let tail: Vec<char> = s
        .chars()
        .rev()
        .take_while(|&c| {
            used += text::char_width(c);
            used <= width
        })
        .collect();
    format!("…{}", tail.into_iter().rev().collect::<String>())
}

/// `name` (or `name +N more`) for the sources line.
fn sources_text(sources: &[PathBuf]) -> String {
    let name = |p: &PathBuf| p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
    match sources {
        [] => "(nothing)".into(),
        [one] => name(one),
        [first, rest @ ..] => format!("{}  +{} more", name(first), rest.len()),
    }
}

/// A line of text with a reverse-video caret at byte `caret` (an input being typed).
fn caret_spans(t: &str, caret: usize, style: Style) -> Vec<Span<'static>> {
    let caret = caret.min(t.len());
    let under_ch = t[caret..].chars().next();
    let under = under_ch.map(|c| c.to_string()).unwrap_or_else(|| " ".into());
    let after = caret + under_ch.map(|c| c.len_utf8()).unwrap_or(0);
    vec![
        Span::styled(t[..caret].to_string(), style),
        Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)),
        Span::styled(t[after..].to_string(), style),
    ]
}

/// Parse a create-lines buffer into `(resolver_op, name)` pairs: one per
/// non-blank line, trimmed, a trailing `/` deciding `mkdir` (stripped from
/// the name) vs `touch`. Shared by `run_create` (what actually gets built)
/// and `create_preview` (what the CLI-builder shows while typing), so the two
/// can never disagree about what a line means.
fn create_targets(text: &str) -> impl Iterator<Item = (&'static str, &str)> {
    text.split('\n').map(str::trim).filter(|l| !l.is_empty()).map(|line| match line.strip_suffix('/') {
        Some(dir) => ("mkdir", dir),
        None => ("touch", line),
    })
}

/// The live CLI-builder preview for the create-lines buffer: one resolved
/// `mkdir -p NAME` / `touch NAME` line per typed name.
fn create_preview(text: &str) -> String {
    create_targets(text)
        .map(|(op, name)| if op == "mkdir" { format!("mkdir -p {name}") } else { format!("touch {name}") })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The (row, column) of byte offset `caret` within a multi-line `text` — both
/// counted from the start of their line, `column` in bytes (matching `caret`
/// itself, a byte offset — see `FunctionInput::caret`).
fn row_col_of(text: &str, caret: usize) -> (usize, usize) {
    let mut row = 0;
    let mut line_start = 0;
    for (i, ch) in text.char_indices() {
        if i >= caret {
            break;
        }
        if ch == '\n' {
            row += 1;
            line_start = i + 1;
        }
    }
    (row, caret.saturating_sub(line_start))
}

/// Render the Create builder: the live `mkdir`/`touch` CLI preview (one line
/// per typed name), a rule, then the multi-line name buffer itself with a
/// caret — no destination browser, no options, unlike Copy/Move/Rename.
/// Returns the title and the inner row of the divider under the preview.
fn render_create_form(frame: &mut Frame, inner: Rect, ctx: &FunctionRenderCtx, theme: &crate::core::Theme) -> (String, Option<u16>) {
    let title = "Create".to_string();
    let input = ctx.func.input.as_ref().filter(|i| i.purpose == "create-lines");
    let query = input.map(|i| i.query.as_str()).unwrap_or("");
    let caret = input.map(|i| i.caret).unwrap_or(0);

    let text_w = inner.width;
    let bottom = inner.y + inner.height;
    let mut row = inner.y;

    // ── CLI-builder preview ──
    let preview = create_preview(query);
    let bright = theme.style(Role::Base).add_modifier(Modifier::BOLD);
    let preview_lines: Vec<Line> = if preview.is_empty() {
        vec![Line::from(Span::styled("(type a name below)", theme.style(Role::Muted)))]
    } else {
        preview.lines().map(|l| Line::from(Span::styled(l.to_string(), bright))).collect()
    };
    let preview_h = (preview_lines.len() as u16).min(inner.height.saturating_sub(2)).max(1);
    frame.render_widget(
        Paragraph::new(preview_lines),
        Rect { x: inner.x, y: row, width: text_w, height: preview_h },
    );
    row += preview_h;
    if row >= bottom {
        return (title, None);
    }

    let rule = Some(row - inner.y);
    row += 1;
    if row >= bottom {
        return (title, rule);
    }

    // ── The multi-line name buffer, with a caret on its own line ──
    let (caret_row, caret_col) = row_col_of(query, caret);
    for (i, line) in query.split('\n').enumerate() {
        if row >= bottom {
            break;
        }
        if i == caret_row {
            let before = line.get(..caret_col).unwrap_or(line).to_string();
            let under_ch = line.get(caret_col..).and_then(|s| s.chars().next());
            let under = under_ch.map(|c| c.to_string()).unwrap_or_else(|| " ".into());
            let after_start = caret_col + under_ch.map(|c| c.len_utf8()).unwrap_or(0);
            let after = line.get(after_start..).unwrap_or("").to_string();
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::raw(before),
                    Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)),
                    Span::raw(after),
                ])),
                Rect { x: inner.x, y: row, width: text_w, height: 1 },
            );
        } else {
            frame.render_widget(
                Paragraph::new(Span::raw(line.to_string())),
                Rect { x: inner.x, y: row, width: text_w, height: 1 },
            );
        }
        row += 1;
    }
    if row < bottom {
        let hint = "one name per line — trailing / makes a dir  Enter: new line  blank Enter: create  Esc: cancel";
        frame.render_widget(
            Paragraph::new(Span::styled(hint, theme.style(Role::Muted))),
            Rect { x: inner.x, y: row, width: text_w, height: 1 },
        );
    }
    (title, rule)
}

/// Window offset that keeps `cursor` visible in `viewport` rows over `total` (the
/// file-list follow-cursor rule).
fn follow_cursor(prev: usize, cursor: usize, viewport: usize, total: usize) -> usize {
    if viewport == 0 || total == 0 {
        return 0;
    }
    let max_off = total.saturating_sub(viewport);
    let mut off = prev.min(max_off);
    if cursor < off {
        off = cursor;
    } else if cursor >= off + viewport {
        off = cursor + 1 - viewport;
    }
    off.min(max_off)
}

impl Extension for CmdOp {
    fn id(&self) -> &str {
        ID
    }

    fn about(&self) -> crate::extension::About {
        crate::extension::About::new("CmdOp", "Copy / move / rename / create — and any source → destination operation — in the function panel")
    }

    fn bind_store(&self, store: &Arc<crate::core::OptionStore>) {
        let _ = self.store.set(store.clone());
    }

    fn bind_services(&self, resolver: &Arc<ResolverChain>) {
        let _ = self.resolver.set(resolver.clone());
    }

    /// `cmdop-browsing` (the form browses for a folder) and `cmdop-named` (it
    /// has a name field the user may edit) gate the keys that only make sense
    /// then, so the help row offers exactly what works.
    fn register_conditions(&self, c: &mut Conditions) {
        let kind = self.dest_kind.clone();
        c.register("cmdop-browsing", Box::new(move |_| matches!(kind.load(Ordering::Relaxed), 1 | 2)));
        let kind = self.dest_kind.clone();
        c.register("cmdop-named", Box::new(move |_| kind.load(Ordering::Relaxed) == 2));
    }

    fn handle_intent(&self, ei: &ExtensionIntent, state: &AppState) -> Vec<Intent> {
        if ei.extension != ID {
            return Vec::new();
        }
        if let Some(spec) = Spec::builtin(&ei.intent) {
            return self.start(spec, None, state);
        }
        match ei.intent.as_str() {
            // Any source → destination operation another part of the app runs
            // through the form, by resolver op (archive's pack / unpack).
            "start" => match Spec::from_data(&ei.data) {
                Some((spec, name)) => self.start(spec, name, state),
                None => vec![Intent::Notify("cmdop: start needs op, title and dest".into())],
            },
            "start-create" => self.start_create(state),
            // The function-panel keys pull focus to the form they act on
            // (the file-side keys pull it back through Focus Follows the Action).
            "down" | "up" => {
                self.step(ei.intent == "down");
                vec![focus_form()]
            }
            "descend" => [vec![focus_form()], self.descend()].concat(),
            "parent" => [vec![focus_form()], self.parent()].concat(),
            "space" => {
                self.space();
                Vec::new()
            }
            "confirm" => self.run(state),
            "cancel" => self.close(),
            "edit-command" => {
                let seed = self.form.borrow().as_ref().map(|f| f.preview(&state.targets(), &f.name, false));
                seed.map(|seed| {
                    vec![Intent::BeginInput {
                        purpose: "builder-edit".into(),
                        seed,
                        multiline: false,
                        hint: "edit the command, Enter runs it as typed".into(),
                    }]
                })
                .unwrap_or_default()
            }
            "name" => {
                let seed = self.form.borrow().as_ref().map(|f| f.name.clone());
                seed.map(|seed| vec![Intent::BeginInput { purpose: "name".into(), seed, multiline: false, hint: "type the name".into() }])
                    .unwrap_or_default()
            }
            // `/` is two-stage (doc/CMDOP.md): deep search over the browsed
            // folder until one has landed for it, then shallow live narrowing
            // of those results.
            "filter-start" => {
                let deep = self.form.borrow().as_ref().map(|f| (f.deep_results, f.filter_query.clone()));
                let input = match deep {
                    Some((true, seed)) => vec![Intent::BeginInput {
                        purpose: "filter".into(),
                        seed: seed.unwrap_or_default(),
                        multiline: false,
                        hint: "narrow the folders found".into(),
                    }],
                    Some((false, _)) => vec![Intent::BeginInput {
                        purpose: "search-deep".into(),
                        seed: String::new(),
                        multiline: false,
                        hint: "search folders below this one".into(),
                    }],
                    None => return Vec::new(),
                };
                [vec![focus_form()], input].concat()
            }
            "input-submit" => self.on_input(true, &ei.data, state),
            "input-cancel" => self.on_input(false, &ei.data, state),
            _ => Vec::new(),
        }
    }

    /// Re-read the browsed folder every second, so files created or removed
    /// meanwhile show up. Not while a deep search is pending or shown — a
    /// plain listing would replace its results.
    fn on_tick(&self, _state: &AppState) -> Vec<Intent> {
        let mut f = self.form.borrow_mut();
        let Some(form) = f.as_mut() else { return Vec::new() };
        if form.create || !form.spec.dest.browses() || form.awaiting_deep || form.deep_results {
            return Vec::new();
        }
        if form.listed_at.elapsed() < REFRESH {
            return Vec::new();
        }
        form.listed_at = Instant::now();
        vec![Intent::LoadContent { owner: ID.into(), path: form.list_cwd.clone(), offset: 0 }]
    }

    fn accept_content(&self, path: &Path, result: &Content) {
        // Self-gate: only the listing of the folder being browsed (this also
        // drops a deep-search completion for a folder already left).
        let Content::Dir { entries } = result else { return };
        let mut f = self.form.borrow_mut();
        let Some(form) = f.as_mut() else { return };
        if form.list_cwd != path {
            return;
        }
        // Keep a folder cursor on the folder it was on across a refresh; an
        // option cursor is not about the listing at all.
        let filter = form.filter_query.clone();
        let on = match form.cursor {
            Cursor::Folder(i) => form.folders(filter.as_deref()).get(i).map(|e| e.path.clone()),
            Cursor::Option(_) => None,
        };
        form.entries = entries.clone();
        if form.awaiting_deep {
            form.awaiting_deep = false;
            form.deep_results = true;
        }
        if let Cursor::Folder(i) = form.cursor {
            let folders = form.folders(filter.as_deref());
            let at = on.and_then(|p| folders.iter().position(|e| e.path == p)).unwrap_or(i);
            form.cursor = Cursor::Folder(at.min(folders.len().saturating_sub(1)));
        }
    }

    fn render_form(&self, frame: &mut Frame, inner: Rect, ctx: &FunctionRenderCtx) -> Option<String> {
        let mut form_ref = self.form.borrow_mut();
        let form = form_ref.as_mut()?;
        let theme = ctx.theme;
        if form.create {
            let (title, rule) = render_create_form(frame, inner, ctx, theme);
            form.scrolls.clear();
            form.rules = rule.into_iter().collect();
            return Some(title);
        }
        let title = match &form.deep_query {
            Some(q) => format!("{} — search: {q}", form.spec.title),
            None => form.spec.title.clone(),
        };
        if inner.height == 0 {
            return Some(title);
        }
        let input = ctx.func.input.as_ref();
        let name_input = input.filter(|i| i.purpose == "name");
        let edit_input = input.filter(|i| i.purpose == "builder-edit");
        let name = name_input.map_or(form.name.as_str(), |i| i.query.as_str());

        let h = inner.height;
        let w = inner.width as usize;
        let label = theme.style(Role::PropLabel);
        let value = theme.style(Role::Base);
        let bright = theme.style(Role::Base).add_modifier(Modifier::BOLD);
        // Rows are counted from the top of `inner`; a row past the panel is skipped.
        let line = |frame: &mut Frame, row: u16, spans: Vec<Span<'static>>| {
            if row < h {
                frame.render_widget(Paragraph::new(Line::from(spans)), Rect { x: inner.x, y: inner.y + row, width: inner.width, height: 1 });
            }
        };
        const LABEL_W: usize = 13;
        let head = |t: &str| Span::styled(format!("{t:<LABEL_W$}"), label);
        let value_w = w.saturating_sub(LABEL_W);
        form.scrolls.clear();
        form.rules.clear();

        // ── Command builder: the sources and the command about to run ──
        line(frame, 0, vec![head("Source"), Span::styled(text::take_width(&sources_text(&form.paths(ctx.sources)), value_w), value)]);
        let cmd_para = match edit_input {
            Some(i) => Paragraph::new(Line::from(caret_spans(&i.query, i.caret, bright))),
            None => Paragraph::new(Line::from(vec![
                Span::styled("$ ", theme.style(Role::Muted)),
                Span::styled(form.preview(ctx.sources, name, true), theme.style(Role::Muted)),
            ])),
        };
        let cmd_h = CMD_H.min(h.saturating_sub(1));
        if cmd_h > 0 {
            frame.render_widget(cmd_para.wrap(Wrap { trim: false }), Rect { x: inner.x, y: inner.y + 1, width: inner.width, height: cmd_h });
        }
        let mut row = 1 + cmd_h;
        if row < h {
            form.rules.push(row);
        }
        row += 1;

        // ── Destination: where it goes, then the folders to choose it from ──
        let mut dest = vec![head("Destination")];
        match (form.spec.dest, name_input) {
            (Dest::Name, Some(i)) => dest.extend(caret_spans(&i.query, i.caret, bright)),
            (Dest::Name, None) => dest.push(Span::styled(name.to_string(), bright)),
            (Dest::Dir, _) => dest.push(Span::styled(format!("{}/", show_path(&form.list_cwd, value_w.saturating_sub(1))), bright)),
            (Dest::DirAndName, Some(i)) => {
                dest.push(Span::styled(format!("{}/", show_path(&form.list_cwd, value_w / 2)), value));
                dest.extend(caret_spans(&i.query, i.caret, bright));
            }
            (Dest::DirAndName, None) => {
                dest.push(Span::styled(format!("{}/", show_path(&form.list_cwd, value_w / 2)), value));
                dest.push(Span::styled(name.to_string(), bright));
            }
        }
        line(frame, row, dest);
        row += 1;

        // ── Heights: options pinned at the bottom, the folders take the rest ──
        let browses = form.spec.dest.browses();
        let n_opts = form.options.len() as u16;
        let avail = h.saturating_sub(row + u16::from(n_opts > 0));
        let setting = |key: &str, default: u16| {
            self.store.get().map_or(default, |s| s.get_u32(key).clamp(1, 50) as u16)
        };
        let (mut list_h, mut opt_h) = (0, n_opts.min(avail));
        if browses && n_opts > 0 {
            let opt_min = n_opts.min(setting("cmdop.options-min-rows", 5));
            let dst_min = setting("cmdop.destination-min-rows", 3);
            opt_h = avail.saturating_sub(dst_min).clamp(opt_min, n_opts);
            list_h = avail.saturating_sub(opt_h);
            if list_h == 0 {
                list_h = avail.min(1);
                opt_h = avail - list_h;
            }
        } else if browses {
            list_h = avail;
        }

        if browses && list_h > 0 {
            let filt = active_filter(form, input).map(str::to_string);
            let mut list_top = row;
            if let Some(q) = filt.as_deref() {
                let editing = input.is_some_and(|i| i.purpose == "filter");
                let marker = if editing { "/ " } else { "  " };
                line(frame, row, vec![Span::styled(format!("{marker}{q}"), theme.style(Role::SelectionMarker))]);
                list_top += 1;
            }
            let list_vh = (row + list_h).saturating_sub(list_top);
            let folders: Vec<Entry> = form.folders(filt.as_deref()).into_iter().cloned().collect();
            let on_list = match form.cursor {
                Cursor::Folder(i) => Some(i),
                Cursor::Option(_) => None,
            };
            if let Some(c) = on_list {
                form.list_off = follow_cursor(form.list_off, c, list_vh as usize, folders.len());
            }
            form.list_off = form.list_off.min(folders.len().saturating_sub(list_vh as usize));
            if folders.is_empty() && list_vh > 0 {
                let note = if form.awaiting_deep { "(searching…)" } else { "(no folders here — h goes up)" };
                line(frame, list_top, vec![Span::styled(note, theme.style(Role::Muted))]);
            }
            for vi in 0..list_vh {
                let i = form.list_off + vi as usize;
                let Some(e) = folders.get(i) else { break };
                let style = if on_list == Some(i) { theme.cursor(ctx.focused) } else { theme.style(Role::EntryDir) };
                // A deep result sits below the browsed folder: show where.
                let shown = match e.path.strip_prefix(&form.list_cwd) {
                    Ok(rel) if form.deep_results => rel.display().to_string(),
                    _ => e.name.clone(),
                };
                line(frame, list_top + vi, vec![Span::styled(text::take_width(&format!(" {shown}/"), w), style)]);
            }
            if list_vh > 0 {
                form.scrolls.push(FormScroll {
                    rows: Some(list_top..list_top + list_vh),
                    total: folders.len(),
                    viewport: list_vh as usize,
                    position: form.list_off,
                });
            }
            row += list_h;
        }

        // ── Options ──
        if opt_h > 0 {
            form.rules.push(row);
            row += 1;
            if let Cursor::Option(j) = form.cursor {
                form.opt_off = follow_cursor(form.opt_off, j, opt_h as usize, form.options.len());
            }
            form.opt_off = form.opt_off.min(form.options.len().saturating_sub(opt_h as usize));
            let token_w = form.options.iter().map(|o| text::width(&o.token)).max().unwrap_or(0);
            for vi in 0..opt_h {
                let i = form.opt_off + vi as usize;
                let Some(opt) = form.options.get(i) else { break };
                let mark = if opt.checked { "[x]" } else { "[ ]" };
                let text_line = format!("{mark} {:<token_w$}  {}", opt.token, opt.label);
                let style = if form.cursor == Cursor::Option(i) { theme.cursor(ctx.focused) } else { theme.style(Role::Entry) };
                line(frame, row + vi, vec![Span::styled(text::take_width(&text_line, w), style)]);
            }
            form.scrolls.push(FormScroll {
                rows: Some(row..row + opt_h),
                total: form.options.len(),
                viewport: opt_h as usize,
                position: form.opt_off,
            });
        }
        Some(title)
    }

    fn form_scroll(&self, _ctx: &FunctionRenderCtx) -> Vec<FormScroll> {
        self.form.borrow().as_ref().map(|f| f.scrolls.clone()).unwrap_or_default()
    }

    fn form_rules(&self, _ctx: &FunctionRenderCtx) -> Vec<u16> {
        self.form.borrow().as_ref().map(|f| f.rules.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, name: &str, is_dir: bool) -> Entry {
        Entry {
            path: path.into(),
            name: name.into(),
            is_dir,
            is_symlink: false,
            size: 0,
            mode: 0,
            uid: 0,
            gid: 0, owner: "".into(), group: "".into(),
            modified: None,
            created: None,
            accessed: None,
            symlink_target: None,
            activation: None,
            opens_as: None,
        }
    }

    fn state_with_cursor() -> AppState {
        let mut s = AppState::new(std::path::PathBuf::from("/d"));
        s.entries = vec![entry("/d/a", "a", false)];
        s.cursor = 0;
        s
    }

    fn ei(intent: &str) -> ExtensionIntent {
        ExtensionIntent { extension: ID.into(), intent: intent.into(), data: ExtensionValue::Nil }
    }

    #[test]
    fn start_copy_opens_the_form_and_reads_the_listing() {
        let ext = CmdOp::new(Arc::default());
        let out = ext.handle_intent(&ei("start-copy"), &state_with_cursor());
        assert!(ext.form.borrow().is_some(), "the form is activated");
        // Shows/focuses the panel and reads the browse directory off-thread.
        assert!(matches!(out.first(), Some(Intent::SetFunctionForm(Some(id))) if id == ID));
        assert!(out.iter().any(|i| matches!(i, Intent::LoadContent { owner, .. } if owner == ID)));
    }

    fn store_with_runner(runner: &str) -> Arc<crate::core::OptionStore> {
        let store = Arc::new(crate::core::OptionStore::new(vec![crate::core::OptionDef {
            key: "cmdop.runner".into(),
            category: "CmdOp".into(),
            label: "runner".into(),
            kind: crate::core::OptionKind::Text,
            default: crate::core::OptionValue::Text(String::new()),
            owner: None,
        }]));
        store.set("cmdop.runner", crate::core::OptionValue::Text(runner.into()));
        store
    }

    fn cmdop_with(runner: &str, registered: &[&str]) -> CmdOp {
        let ids = Arc::new(OnceLock::new());
        let _ = ids.set(registered.iter().map(|s| s.to_string()).collect());
        let c = CmdOp::new(ids);
        c.bind_store(&store_with_runner(runner));
        c
    }

    #[test]
    fn confirm_emits_the_resolver_and_closes() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        let out = ext.handle_intent(&ei("confirm"), &s);
        assert!(ext.form.borrow().is_none(), "the form closes on confirm");
        assert!(out.iter().any(|i| matches!(i, Intent::RunResolver(r) if r.op == "copy")));
        assert!(out.iter().any(|i| matches!(i, Intent::SetFunctionForm(None))));
    }

    /// The destination is the folder being browsed — never a file the cursor
    /// happens to be on — and the browser lists folders only.
    #[test]
    fn copy_goes_to_the_browsed_folder_and_lists_folders_only() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        ext.accept_content(std::path::Path::new("/d"), &Content::Dir {
            entries: vec![entry("/d/a", "a", false), entry("/d/sub", "sub", true)],
        });
        let names: Vec<String> = ext.form.borrow().as_ref().unwrap().folders(None).iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["sub"]);
        let out = ext.handle_intent(&ei("descend"), &s);
        assert!(matches!(out.as_slice(), [Intent::FocusPanel(_), Intent::LoadContent { path, .. }] if path == std::path::Path::new("/d/sub")));
        let out = ext.handle_intent(&ei("confirm"), &s);
        let Some(Intent::RunResolver(r)) = out.last() else { panic!("{out:?}") };
        assert_eq!((r.dst.as_deref(), r.paths.as_slice()), (Some("/d/sub"), &[std::path::PathBuf::from("/d/a")][..]));
    }

    /// An extension starts its own source → destination op through `start`:
    /// pack's destination is the browsed folder plus the name.
    #[test]
    fn a_started_op_with_a_name_writes_into_the_browsed_folder() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        let data = ExtensionValue::Map(
            [("op", "archive:pack"), ("title", "Pack"), ("dest", "dir+name"), ("name", "x.tar.gz")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), ExtensionValue::String(v.into())))
                .collect(),
        );
        ext.handle_intent(&ExtensionIntent { extension: ID.into(), intent: "start".into(), data }, &s);
        assert_eq!(ext.dest_kind.load(Ordering::Relaxed), 2, "cmdop-named holds");
        let out = ext.handle_intent(&ei("confirm"), &s);
        let Some(Intent::RunResolver(r)) = out.last() else { panic!("{out:?}") };
        assert_eq!((r.op.as_str(), r.dst.as_deref()), ("archive:pack", Some("/d/x.tar.gz")));
        assert_eq!(ext.dest_kind.load(Ordering::Relaxed), 0, "closed");
    }

    /// The browsed folder is re-read once a second, and not while a deep
    /// search's results would be replaced by it.
    #[test]
    fn the_browsed_folder_refreshes_every_second() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        assert!(ext.on_tick(&s).is_empty(), "just listed");
        ext.form.borrow_mut().as_mut().unwrap().listed_at = Instant::now() - REFRESH;
        assert!(matches!(ext.on_tick(&s).as_slice(), [Intent::LoadContent { .. }]));
        ext.form.borrow_mut().as_mut().unwrap().listed_at = Instant::now() - REFRESH;
        ext.form.borrow_mut().as_mut().unwrap().deep_results = true;
        assert!(ext.on_tick(&s).is_empty());
    }

    /// A copy form browsing /d with `folders` folders and `options` options.
    fn copy_form(folders: usize, options: usize) -> (CmdOp, AppState) {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        let entries = (0..folders).map(|i| entry(&format!("/d/f{i}"), &format!("f{i}"), true)).collect();
        ext.accept_content(std::path::Path::new("/d"), &Content::Dir { entries });
        ext.form.borrow_mut().as_mut().unwrap().options =
            (0..options).map(|i| OptRow { token: format!("-{i}"), label: String::new(), checked: false }).collect();
        (ext, s)
    }

    /// Source + command, a divider, Destination and its folders, a divider,
    /// then the options at the bottom — each list with its own bar beside its
    /// rows. Short of room, the options keep their 5 rows and the folders get
    /// the rest.
    #[test]
    fn the_folders_and_the_options_each_get_a_scrollbar_beside_their_rows() {
        use ratatui::{Terminal, backend::TestBackend};
        let (ext, s) = copy_form(10, 8);
        let func = crate::core::state::FunctionPanelState::default();
        let theme = crate::core::Theme::default();
        let sources = s.targets();
        let ctx = FunctionRenderCtx { width: 40, height: 14, focused: true, func: &func, sources: &sources, theme: &theme };
        let mut term = Terminal::new(TestBackend::new(40, 14)).unwrap();
        term.draw(|f| {
            ext.render_form(f, Rect::new(0, 0, 40, 14), &ctx);
        })
        .unwrap();
        // 0 Source, 1-3 command, 4 rule, 5 Destination, 6-7 folders, 8 rule, 9-13 options.
        assert_eq!(ext.form_rules(&ctx), [4, 8]);
        let bar = |rows: std::ops::Range<u16>, total, viewport| FormScroll { rows: Some(rows), total, viewport, position: 0 };
        assert_eq!(ext.form_scroll(&ctx), [bar(6..8, 10, 2), bar(9..14, 8, 5)]);
    }

    /// `j` walks the folders and on into the options; a refresh that changes
    /// the folders leaves an option cursor where it is.
    #[test]
    fn j_crosses_from_the_folders_into_the_options_and_a_refresh_keeps_the_option() {
        let (ext, s) = copy_form(2, 3);
        let cursor = || ext.form.borrow().as_ref().unwrap().cursor;
        for _ in 0..3 {
            ext.handle_intent(&ei("down"), &s);
        }
        assert_eq!(cursor(), Cursor::Option(1));
        ext.accept_content(std::path::Path::new("/d"), &Content::Dir { entries: vec![entry("/d/x", "x", true)] });
        assert_eq!(cursor(), Cursor::Option(1));
        ext.handle_intent(&ei("up"), &s);
        ext.handle_intent(&ei("up"), &s);
        assert_eq!(cursor(), Cursor::Folder(0), "up from the first option lands on the last folder");
    }

    // --- `/` two-stage deep-then-shallow search (doc/CMDOP.md) ------------

    fn submit_search_deep(ext: &CmdOp, s: &AppState, text: &str) -> Vec<Intent> {
        let data = ExtensionValue::Map(
            [
                ("purpose".to_string(), ExtensionValue::String("search-deep".into())),
                ("text".to_string(), ExtensionValue::String(text.into())),
            ]
            .into_iter()
            .collect(),
        );
        ext.handle_intent(&ExtensionIntent { extension: ID.into(), intent: "input-submit".into(), data }, s)
    }

    #[test]
    fn accepting_deep_results_flips_slash_to_the_shallow_filter() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        submit_search_deep(&ext, &s, "needle");

        // The deep search completes (owner-addressed Search → the same
        // generic content Read every LoadContent completion uses).
        let found = vec![entry("/d/sub/needle.txt", "needle.txt", false)];
        ext.accept_content(std::path::Path::new("/d"), &Content::Dir { entries: found.clone() });
        assert!(ext.form.borrow().as_ref().unwrap().deep_results);
        assert!(!ext.form.borrow().as_ref().unwrap().awaiting_deep);
        assert_eq!(ext.form.borrow().as_ref().unwrap().entries, found);

        // `/` now means shallow live narrowing of these results, not another
        // deep walk.
        let out = ext.handle_intent(&ei("filter-start"), &s);
        assert!(matches!(out.as_slice(), [Intent::FocusPanel(_), Intent::BeginInput { purpose, .. }] if purpose == "filter"));
    }

    #[test]
    fn a_stale_deep_completion_for_an_abandoned_dir_is_ignored() {
        let ext = CmdOp::new(Arc::default());
        let s = state_with_cursor();
        ext.handle_intent(&ei("start-copy"), &s);
        submit_search_deep(&ext, &s, "needle");
        // Leave the directory before the search completes. `parent` (unlike
        // `descend`) needs no entry under the cursor, so it works even while
        // the deep search has cleared the listing to a loading state.
        ext.handle_intent(&ei("parent"), &s);
        assert_eq!(ext.form.borrow().as_ref().unwrap().list_cwd, std::path::PathBuf::from("/"));
        // The stale completion, addressed to the old path, must not resurrect
        // deep_results/entries for the directory no longer being browsed.
        ext.accept_content(std::path::Path::new("/d"), &Content::Dir {
            entries: vec![entry("/d/needle.txt", "needle.txt", false)],
        });
        assert!(!ext.form.borrow().as_ref().unwrap().deep_results);
    }

}
