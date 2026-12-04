//! TaskManager: runs plans on worker threads and returns AsyncResults. At most
//! one live task per unique purpose (content, search, refresh); a new spawn
//! cancels the previous one. Handlers never hold task ids.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;

use crate::core::{
    AppEvent, AsyncResult, AsyncStatus, Entry, ExecOutput, Payload, Plan, Purpose, Content,
};
use crate::core::OptionStore;
use crate::script::store::{Layer, Store};
use crate::services::{MatcherBackend, MatcherConfig, RankedEntry, ResolverChain, rank_paths};
use crate::vfs::Vfs;

/// Bytes read for file content, bounded so huge files stay responsive.
const READ_LIMIT: usize = 64 * 1024;

pub struct TaskManager {
    tx: Sender<AppEvent>,
    resolver: Arc<ResolverChain>,
    matcher: Arc<dyn MatcherBackend>,
    settings: Option<Arc<Store>>,
    vfs: Arc<Vfs>,
    /// The options projection; a Search builds its `MatcherConfig` from it at
    /// spawn, so the weights a search uses are the ones set when it started.
    options: Arc<OptionStore>,
    next_id: AtomicU64,
    cancels: Mutex<HashMap<Purpose, Arc<AtomicBool>>>,
    /// Cancel flag of the most recent Execute, so KillProcess can stop it.
    execute_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl TaskManager {
    pub fn new(
        tx: Sender<AppEvent>,
        resolver: Arc<ResolverChain>,
        matcher: Arc<dyn MatcherBackend>,
        settings: Option<Arc<Store>>,
        vfs: Arc<Vfs>,
        options: Arc<OptionStore>,
    ) -> Self {
        TaskManager {
            tx,
            resolver,
            matcher,
            settings,
            vfs,
            options,
            next_id: AtomicU64::new(1),
            cancels: Mutex::new(HashMap::new()),
            execute_cancel: Mutex::new(None),
        }
    }

    /// Kill the currently streaming Execute process, if any (KillProcess).
    pub fn kill_execute(&self) {
        if let Some(flag) = self.execute_cancel.lock().unwrap().as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Spawn a plan. `cwd` resolves relative destinations; `generation` tags the
    /// result for staleness. Suspend is handled by the caller, not here. Execute
    /// streams output incrementally; every other plan returns once.
    pub fn spawn(&self, plan: Plan, generation: u64, cwd: PathBuf) {
        if let Plan::Execute { argv } = plan {
            self.spawn_execute(argv, generation, cwd);
            return;
        }

        let purpose = plan.purpose();
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = self.install_cancel(purpose);

        let tx = self.tx.clone();
        let resolver = self.resolver.clone();
        let matcher = self.matcher.clone();
        let settings = self.settings.clone();
        let vfs = self.vfs.clone();
        let matcher_cfg = matches!(plan, Plan::Search { .. }).then(|| MatcherConfig::from_options(&self.options));

        std::thread::spawn(move || {
            let (status, payload) = run_plan(&plan, &resolver, matcher.as_ref(), settings.as_deref(), &vfs, &cwd, matcher_cfg.as_ref());
            let status = if cancel.load(Ordering::Relaxed) {
                AsyncStatus::Cancelled
            } else {
                status
            };
            let _ = tx.send(AppEvent::Async(AsyncResult {
                request_id,
                purpose,
                mode_generation: generation,
                status,
                payload,
            }));
        });
    }

    /// Run an Execute command, streaming its output into the Exec frame as it
    /// arrives (one AsyncResult per stdout line, then a final result on exit).
    fn spawn_execute(&self, argv: Vec<String>, generation: u64, cwd: PathBuf) {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        *self.execute_cancel.lock().unwrap() = Some(cancel.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            stream_execute(&argv, &cwd, &tx, request_id, generation, &cancel);
        });
    }

    /// For unique purposes, cancel any previous live task and return a fresh
    /// cancel flag. For non-unique purposes, return a standalone flag.
    fn install_cancel(&self, purpose: Purpose) -> Arc<AtomicBool> {
        let unique = matches!(purpose, Purpose::Content | Purpose::Search | Purpose::Refresh);
        let flag = Arc::new(AtomicBool::new(false));
        if unique {
            let mut map = self.cancels.lock().unwrap();
            if let Some(prev) = map.insert(purpose, flag.clone()) {
                prev.store(true, Ordering::Relaxed);
            }
        }
        flag
    }
}

fn run_plan(
    plan: &Plan,
    resolver: &ResolverChain,
    matcher: &dyn MatcherBackend,
    settings: Option<&Store>,
    vfs: &Vfs,
    cwd: &std::path::Path,
    matcher_cfg: Option<&MatcherConfig>,
) -> (AsyncStatus, Payload) {
    match plan {
        Plan::ReadDir { path, show_hidden } => {
            match vfs.list(path, *show_hidden) {
                Ok(entries) => {
                    let trail = vfs.trail(path);
                    let up = vfs.up(path);
                    (AsyncStatus::Ok, Payload::Entries { path: path.clone(), entries, trail, up })
                }
                // A provider's reason names what failed itself.
                Err(e) if crate::vfs::is_virtual(path) => (AsyncStatus::Failed(e.to_string()), Payload::None),
                Err(e) => (AsyncStatus::Failed(format!("read {}: {e}", path.display())), Payload::None),
            }
        }
        Plan::Search { root, query, show_hidden, owner } => {
            let default_cfg = MatcherConfig::default();
            let cfg = matcher_cfg.unwrap_or(&default_cfg);
            let walked = crate::fs::walk(root, *show_hidden, cfg.max_results);
            let ranked: Vec<RankedEntry> = rank_paths(matcher, root, walked, query, cfg);
            let entries: Vec<Entry> = ranked
                .into_iter()
                .map(|re| {
                    let name = re.path
                        .strip_prefix(root)
                        .unwrap_or(&re.path)
                        .to_string_lossy()
                        .into_owned();
                    crate::fs::make_entry_from(re.path, name, re.meta)
                })
                .collect();
            // Unaddressed (file-search): a Select's own Search
            // completion. Owner-addressed (deep search from an extension,
            // e.g. CmdOp's `/`): the same
            // generic content Read every cursor-follow provider already uses,
            // so the kernel routes it to `owner`'s `accept_content` with no
            // new plumbing.
            match owner {
                None => (AsyncStatus::Ok, Payload::Entries { path: root.clone(), entries, trail: Vec::new(), up: None }),
                Some(owner) => (
                    AsyncStatus::Ok,
                    Payload::Read { owner: owner.clone(), path: root.clone(), result: Content::Dir { entries } },
                ),
            }
        }
        Plan::Read { owner, path, offset } => read_content(owner, path, *offset, vfs),
        Plan::ResolveAndRun { request } => match resolver.resolve(request, cwd) {
            Ok(cmd) => {
                let done = crate::exec::run_background(&cmd.label, &cmd.argv, cwd);
                (AsyncStatus::Ok, Payload::OpDone(done))
            }
            Err(e) => (AsyncStatus::Failed(e), Payload::None),
        },
        Plan::RunBackground { argv, label } => {
            (AsyncStatus::Ok, Payload::OpDone(crate::exec::run_background(label, argv, cwd)))
        }
        Plan::Execute { argv } => {
            let out = crate::exec::run_captured(argv, cwd);
            (AsyncStatus::Ok, Payload::Exec(out))
        }
        Plan::Suspend { .. } => (AsyncStatus::Cancelled, Payload::None),
        Plan::EvalScheme { expr, owner } => match settings {
            Some(store) => {
                let (value, changes) = store.eval_printed(Layer::Session, expr);
                // A failed evaluation can still have changed entries before it
                // failed; the kernel applies the change set either way. An
                // owner's evaluation completed even when its value is an error:
                // the owner shows it, so core does not notify it a second time.
                let status = match &value {
                    Err(e) if owner.is_none() => AsyncStatus::Failed(e.clone()),
                    _ => AsyncStatus::Ok,
                };
                (status, Payload::Scheme { owner: owner.clone(), value, changes })
            }
            None => (AsyncStatus::Failed("the settings store is unavailable".into()), Payload::None),
        },
    }
}

/// Stream an Execute command's stdout line-by-line into the Exec frame, append
/// stderr at the end, and send a final result with the exit code. KillProcess
/// sets the cancel flag; the reader stops and kills the child.
fn stream_execute(
    argv: &[String],
    cwd: &std::path::Path,
    tx: &Sender<AppEvent>,
    request_id: u64,
    generation: u64,
    cancel: &AtomicBool,
) {
    let send = |lines: Vec<String>, finished: bool, exit: Option<i32>| {
        let _ = tx.send(AppEvent::Async(AsyncResult {
            request_id,
            purpose: Purpose::Execute,
            mode_generation: generation,
            status: AsyncStatus::Ok,
            payload: Payload::Exec(ExecOutput { lines, finished, exit }),
        }));
    };

    if argv.is_empty() {
        send(vec!["empty command".into()], true, Some(1));
        return;
    }
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            send(vec![format!("spawn failed: {e}")], true, Some(1));
            return;
        }
    };

    let mut lines: Vec<String> = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                break;
            }
            match line {
                Ok(l) => {
                    lines.push(l);
                    send(lines.clone(), false, None);
                }
                Err(_) => break,
            }
        }
    }

    // Drain stderr after stdout EOF, then report completion with the exit code.
    if let Some(mut stderr) = child.stderr.take() {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        for l in buf.lines() {
            lines.push(l.to_string());
        }
    }
    let exit = child.wait().ok().and_then(|s| s.code());
    send(lines, true, exit);
}

/// Read `path` for an extension's content: a directory's entries, or one bounded
/// byte chunk from `offset` (the owning extension pages further chunks by
/// re-issuing with a new offset). The extension decodes the result (MIME,
/// highlight, image, hexdump) on the main thread; core stays content-agnostic.
/// Virtual leaf paths return empty-EOF so preview is a harmless no-op.
fn read_content(owner: &str, path: &std::path::Path, offset: u64, vfs: &Vfs) -> (AsyncStatus, Payload) {
    let result = if crate::vfs::is_virtual(path) {
        if path.is_relative() && path.components().count() > 1 {
            // Virtual directory: list via VFS.
            match vfs.list(path, true) {
                Ok(entries) => Content::Dir { entries },
                // A provider's leaf (an archive member): nothing to show.
                Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
                    Content::Bytes { offset, bytes: Vec::new(), eof: true }
                }
                Err(e) => return (AsyncStatus::Failed(format!("{e}")), Payload::None),
            }
        } else {
            // Virtual leaf: empty-EOF so preview is a no-op.
            Content::Bytes { offset, bytes: Vec::new(), eof: true }
        }
    } else if let Some(dir) = vfs.open_as_dir(path) {
        // A file listed as a directory (an archive). When it cannot be listed
        // the provider's reason is the content, so it stays on screen while
        // the cursor is there.
        match vfs.list(&dir, true) {
            Ok(entries) => Content::Dir { entries },
            Err(e) => Content::Bytes { offset: 0, bytes: e.to_string().into_bytes(), eof: true },
        }
    } else if path.is_dir() {
        match crate::fs::read_directory(path, true) {
            Ok(entries) => Content::Dir { entries },
            Err(e) => return (AsyncStatus::Failed(format!("{e}")), Payload::None),
        }
    } else {
        match wasdf_sdk::read_chunk_at(path, offset, READ_LIMIT) {
            Ok((bytes, eof)) => Content::Bytes { offset, bytes, eof },
            Err(e) => {
                return (AsyncStatus::Failed(format!("read {}: {e}", path.display())), Payload::None)
            }
        }
    };
    (AsyncStatus::Ok, Payload::Read { owner: owner.to_string(), path: path.to_path_buf(), result })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{ResolverChain, SkimMatcher};

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wasdf-task-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("needle.txt"), "").unwrap();
        std::fs::write(dir.join("other.txt"), "").unwrap();
        dir
    }

    fn run(plan: &Plan, cwd: &std::path::Path) -> (AsyncStatus, Payload) {
        run_with_cfg(plan, cwd, MatcherConfig::default())
    }

    fn run_with_cfg(plan: &Plan, cwd: &std::path::Path, cfg: MatcherConfig) -> (AsyncStatus, Payload) {
        let resolver = ResolverChain::new();
        let matcher = SkimMatcher::default();
        let vfs = Vfs::default();
        run_plan(plan, &resolver, &matcher, None, &vfs, cwd, Some(&cfg))
    }

    #[test]
    fn an_owner_addressed_search_completes_as_a_content_read() {
        // The extension-facing deep search:
        // same walk + ranking, but addressed like Plan::Read so the kernel
        // routes it to the owner's accept_content with zero new plumbing.
        let dir = scratch_dir("addressed");
        let plan = Plan::Search {
            root: dir.clone(),
            query: "needle".into(),
            show_hidden: false,
            owner: Some("cmdop".into()),
        };
        let (status, payload) = run(&plan, &dir);
        assert_eq!(status, AsyncStatus::Ok);
        match payload {
            Payload::Read { owner, path, result: Content::Dir { entries } } => {
                assert_eq!(owner, "cmdop");
                assert_eq!(path, dir);
                assert!(entries.iter().any(|e| e.name == "needle.txt"));
            }
            other => panic!("expected Payload::Read{{Dir}}, got {other:?}"),
        }
        assert_eq!(plan.purpose(), Purpose::Content, "owner-addressed: a generic content Read, not Search");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file a provider opens as a directory reads as that listing; when the
    /// provider cannot list it, its reason is the content.
    #[test]
    fn a_file_opened_as_a_directory_reads_as_its_listing_or_the_reason() {
        struct Opens(bool);
        impl crate::vfs::VfsProvider for Opens {
            fn mount(&self) -> &str {
                "opens"
            }
            fn list(&self, _: &std::path::Path) -> std::io::Result<Vec<Entry>> {
                if self.0 {
                    Ok(vec![Entry::virtual_leaf("@/opens/x/m".into(), "m".into())])
                } else {
                    Err(std::io::Error::other("tool not available"))
                }
            }
            fn open_as_dir(&self, f: &std::path::Path) -> Option<PathBuf> {
                f.ends_with("needle.txt").then(|| PathBuf::from("@/opens/x"))
            }
        }
        let dir = scratch_dir("opens");
        for (ok, expect) in [(true, "m"), (false, "tool not available")] {
            let mut vfs = Vfs::default();
            vfs.extend([Box::new(Opens(ok)) as Box<dyn crate::vfs::VfsProvider>]);
            let (_, payload) = read_content("preview", &dir.join("needle.txt"), 0, &vfs);
            let Payload::Read { result, .. } = payload else { panic!() };
            match result {
                Content::Dir { entries } => assert_eq!(entries[0].name, expect),
                Content::Bytes { bytes, .. } => assert_eq!(String::from_utf8_lossy(&bytes), expect),
                other => panic!("{other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_configured_max_results_caps_the_walk() {
        let dir = scratch_dir("cap");
        let plan = Plan::Search { root: dir.clone(), query: "".into(), show_hidden: false, owner: None };
        let cfg = MatcherConfig { max_results: 1, ..MatcherConfig::default() };
        let (status, payload) = run_with_cfg(&plan, &dir, cfg);
        assert_eq!(status, AsyncStatus::Ok);
        match payload {
            Payload::Entries { entries, .. } => {
                assert_eq!(entries.len(), 1, "walk stopped at the configured cap, not the two files present");
            }
            other => panic!("expected Payload::Entries, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
