//! The event loop: render, wait for one AppEvent, dispatch it, then run any
//! pending Suspended execution. It contains no intent-specific branches — every
//! key decision goes through the kernel's single pipeline.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};

use crate::app::kernel::App;
use crate::app::terminal;
use crate::core::AppEvent;

/// Run until quit. `Some(dir)` when the user asked to leave the calling shell
/// in `dir` (QuitCd on a real directory).
pub fn run(cwd: PathBuf) -> io::Result<Option<PathBuf>> {
    let mut term = terminal::init();
    let mut app = App::boot(cwd);
    app.ui.set_cell_px(terminal::cell_px(&mut term));
    app.ui.set_graphics_support(terminal::graphics_support());
    // What graphics are on screen; emits only the changes (ui/graphics.rs).
    let mut graphics = crate::ui::graphics::Output::new(terminal::remote());
    // The directory the window is named after; `None` = name it again.
    let mut titled: Option<PathBuf> = None;

    // While a Suspended child (the editor) runs in the foreground, the input
    // thread must not also read stdin — otherwise it steals the editor's input
    // and buffers every key typed in it, which then floods the app on return.
    let input_paused = Arc::new(AtomicBool::new(false));

    // Input thread: convert crossterm events into AppEvents (idle while paused).
    let tx = app.tx.clone();
    let paused = input_paused.clone();
    std::thread::spawn(move || loop {
        if paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }
        match event::poll(Duration::from_millis(250)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(k)) => {
                    if let Some(key) = terminal::convert_key(k)
                        && tx.send(AppEvent::Key(key)).is_err() {
                            break;
                        }
                }
                Ok(Event::Resize(w, h)) => {
                    let _ = tx.send(AppEvent::Resize(w, h));
                }
                Ok(_) => {}
                Err(_) => break,
            },
            // No idle ticks: the loop wakes on events and on its own deadlines.
            Ok(false) => {}
            Err(_) => break,
        }
    });

    // Render inputs derived from the options, rebuilt only when the options
    // generation moves (doc/ARCHITECTURE.md, Render Contract).
    let mut derived: Option<(u64, Derived)> = None;
    let result = loop {
        // Surface any diagnostic that reached the @/messages log without
        // going through a notice (boot config warnings, loader failures) —
        // before the draw, so it shows this frame, and on every pass
        // (including Tick), so boot diagnostics appear at launch.
        app.surface_new_messages();
        let generation = app.store.generation();
        if derived.as_ref().is_none_or(|(g, _)| *g != generation) {
            let d = Derived::build(&app);
            app.monitor.set_config(d.top.monitor.cadence());
            derived = Some((generation, d));
        }
        let Some((_, d)) = &derived else { unreachable!("built above") };
        if let Err(e) = draw(&mut term, &mut app, d) {
            break Err(e);
        }
        // Graphics go out after the draw, as control strings, and only what
        // changed.
        let cmds = graphics.frame(app.ui.placements(), crate::ui::graphics::take_passthrough());
        if let Err(e) = terminal::write_graphics(&mut term, &cmds) {
            break Err(e);
        }
        if titled.as_ref() != Some(&app.state.cwd) {
            if let Err(e) = terminal::write_title(&mut term, &app.state.cwd) {
                break Err(e);
            }
            titled = Some(app.state.cwd.clone());
        }
        app.after_draw();
        if app.should_quit() {
            break Ok(());
        }
        // Sleep until an event or the nearest UI deadline: the live readout's
        // refresh, or the notice expiring.
        let refresh = Duration::from_millis(app.store.get_u32("prop.refresh-ms").max(100) as u64);
        let deadline = app.ui.notice_deadline().map_or(refresh, |d| d.saturating_duration_since(Instant::now()).min(refresh));
        match app.rx.recv_timeout(deadline) {
            Ok(AppEvent::Key(k)) => app.handle_key(k),
            Ok(AppEvent::Async(r)) => app.handle_async(r),
            Ok(AppEvent::Resize(_, _)) => {
                // ratatui clears the screen on resize; the cell size may move.
                app.ui.set_cell_px(terminal::cell_px(&mut term));
                graphics.invalidate();
            }
            Ok(AppEvent::Tick) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
        // After the event, never before: an extension reacting to something
        // that finished on its own (a PTY child exiting) must see the state
        // this pass produced.
        app.tick();
        if let Some(argv) = app.take_suspend() {
            let cwd = app.cwd();
            // Hand stdin to the editor: pause the input thread, run it, then drain
            // any events that slipped through (so the keys typed in the editor do
            // not flood the app), and resume.
            input_paused.store(true, Ordering::Relaxed);
            let suspended = terminal::run_suspended(&argv, &cwd);
            while app.rx.try_recv().is_ok() {}
            input_paused.store(false, Ordering::Relaxed);
            match suspended {
                Ok(t) => term = t,
                Err(e) => break Err(e),
            }
            // A fresh screen: nothing of ours is on it, and the child may
            // have renamed the window.
            graphics.invalidate();
            titled = None;
            app.after_suspend();
        }
    };

    terminal::restore();
    // A virtual directory (`@/…`) is nowhere a shell can go.
    let cd = (app.state.cd_on_quit && !crate::vfs::is_virtual(&app.state.cwd)).then(|| app.state.cwd.clone());
    result.map(|()| cd)
}

/// Render one frame.
fn draw(term: &mut ratatui::DefaultTerminal, app: &mut App, d: &Derived) -> io::Result<()> {
    let snapshot = app.monitor.snapshot();
    let view = crate::ui::render::View {
        opts: &d.top,
        layouts: &app.layouts,
        options: &app.store,
        keymap: &app.keymap,
        conds: &app.conditions,
        monitor: &snapshot,
    };
    term.draw(|f| app.ui.render(f, &app.state, &app.extensions, &view, &d.theme)).map(|_| ())
}

/// What render needs from the options, built once per options generation.
struct Derived {
    top: crate::ui::top::TopOptions,
    theme: crate::core::Theme,
}

impl Derived {
    fn build(app: &App) -> Self {
        let s = &app.store;
        let top = crate::ui::top::TopOptions {
            border_style: s.get_str("border-style"),
            monitor: crate::ui::top::MonitorOptions::from_store(s),
            scrollbar: crate::ui::chrome::ScrollbarChars {
                thumb: s.get_str("scrollbar-thumb"),
                rail: s.get_str("scrollbar-rail"),
                disabled: s.get_str("scrollbar-disabled"),
            },
            file_row_size_graph: s.get_bool("file-row-size-graph"),
        };
        // Through the projection, not the shared registry: the registry only
        // follows the store when synced, and this is cached per generation.
        let theme = app.theme_source.resolve_active();
        Derived { top, theme }
    }
}
