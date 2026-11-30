//! The progress panel shown in the bottom right corner during a switch.
//!
//! The panel is a separate process (`monitor-switch hud`), so drawing never
//! holds up the agent's Bluetooth run loop and a fault in it cannot take the
//! agent down. The agent starts it for one switch and writes one line per
//! change to its standard input, fields separated by tabs:
//!
//! ```text
//! row    <id>  <label>  <busy|ok|fail|warn>  <detail>   add or change a row
//! error  <text>                                         show what went wrong
//! close  <seconds>                                      close after that long
//! cancellable                                           offer a Cancel button
//! ```
//!
//! An empty label keeps the row's label. The row `title` is drawn first, in
//! bold. The panel also closes when its input ends.
//!
//! A panel told `cancellable` has a Cancel button while something is in
//! progress. A click writes `cancel` to the panel's standard output, which
//! the agent reads.
//!
//! Only one panel is on screen at a time: a new one replaces the last one,
//! also one that is still showing how the last switch ended.

use std::io::{BufRead, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

pub const BUSY: &str = "busy";
pub const OK: &str = "ok";
pub const FAIL: &str = "fail";
pub const WARN: &str = "warn";

/// The row that names the Mac being switched to.
pub const TITLE: &str = "title";

// ---- the agent's side ------------------------------------------------------

static PANEL: Mutex<Option<Child>> = Mutex::new(None);

/// The last panel after its input was closed: it stays on screen for a few
/// seconds more. Kept, not reaped, so `open` can take it away first; until
/// it is waited for, its process id cannot go to another process.
static CLOSING: Mutex<Option<Child>> = Mutex::new(None);

/// What the agent does when the user clicks Cancel.
static ON_CANCEL: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub fn set_on_cancel(action: fn()) {
    let _ = ON_CANCEL.set(action);
}

/// Set when the switch goes on after the request that started it has been
/// answered, so `done` must leave the panel open.
static KEEP: AtomicBool = AtomicBool::new(false);

fn panel() -> std::sync::MutexGuard<'static, Option<Child>> {
    PANEL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn reap(mut child: Child) {
    thread::spawn(move || {
        let _ = child.wait();
    });
}

fn closing() -> std::sync::MutexGuard<'static, Option<Child>> {
    CLOSING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Takes the closing panel off the screen, if it is still there.
fn remove_closing() {
    if let Some(mut old) = closing().take() {
        if !matches!(old.try_wait(), Ok(Some(_))) {
            let _ = old.kill();
            let _ = old.wait();
        }
    }
}

/// Reads what the panel reports: `cancel` when the user clicks Cancel.
fn listen(child: &mut Child) {
    let Some(output) = child.stdout.take() else {
        return;
    };
    thread::spawn(move || {
        for line in std::io::BufReader::new(output).lines() {
            match line.as_deref() {
                Ok("cancel") => {
                    if let Some(action) = ON_CANCEL.get() {
                        action();
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
}

/// Tabs and line ends would break the line format.
fn clean(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

fn send(line: &str) {
    let mut panel = panel();
    let sent = panel
        .as_mut()
        .and_then(|child| child.stdin.as_mut())
        .map(|stdin| writeln!(stdin, "{line}").and_then(|()| stdin.flush()));
    if matches!(sent, Some(Err(_))) {
        if let Some(child) = panel.take() {
            reap(child);
        }
    }
}

/// Opens a fresh panel with `title` in progress, replacing any panel left
/// from an earlier step of the same switch.
pub fn open(title: &str) {
    KEEP.store(false, Ordering::SeqCst);
    let mut panel = panel();
    if let Some(mut old) = panel.take() {
        let _ = old.kill();
        reap(old);
    }
    remove_closing();
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    *panel = Command::new(program)
        .arg("hud")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok();
    if let Some(child) = panel.as_mut() {
        listen(child);
    }
    drop(panel);
    row(TITLE, title, BUSY, "");
}

/// Adds the row `id`, or changes it; an empty `label` keeps its label.
pub fn row(id: &str, label: &str, state: &str, detail: &str) {
    send(&format!("row\t{}\t{}\t{state}\t{}", clean(id), clean(label), clean(detail)));
}

fn close(seconds: f64) {
    send(&format!("close\t{seconds}"));
    if let Some(mut child) = panel().take() {
        // Dropping the input lets the panel end on its own after `seconds`.
        drop(child.stdin.take());
        remove_closing();
        *closing() = Some(child);
    }
}

/// The step shown can be cancelled: the panel offers a Cancel button.
pub fn allow_cancel() {
    send("cancellable");
}

/// The switch goes on after this request: `done` leaves the panel open.
pub fn keep_open() {
    KEEP.store(true, Ordering::SeqCst);
}

/// The request ended well: the panel closes shortly.
pub fn done() {
    if !KEEP.swap(false, Ordering::SeqCst) {
        close(4.5);
    }
}

/// The request failed: the panel says why and stays for a while. With no
/// panel up yet, one is opened, so every failure is shown in the same place.
pub fn failed(reason: &str) {
    if panel().is_none() {
        open("Switch failed");
    }
    KEEP.store(false, Ordering::SeqCst);
    send(&format!("error\t{}", clean(reason)));
    close(10.0);
}

// ---- the panel process -----------------------------------------------------

use crate::appkit::{
    class, class_addMethod, color, dispatch_after_f, dispatch_async_f, dispatch_time, main_queue, nsstring,
    objc_allocateClassPair, objc_registerClassPair, rect_of, sel, Id, Rect, Sel, NIL,
};
use std::ffi::{c_void, CString};

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Insets {
    top: f64,
    left: f64,
    bottom: f64,
    right: f64,
}

/// Width of the panel and the room its texts may take.
const WIDTH: f64 = 300.0;
const TEXT_WIDTH: f64 = WIDTH - 62.0;
const MARGIN: f64 = 16.0;

/// A device still in progress after this long gets a note.
const SLOW: Duration = Duration::from_secs(12);

/// The panel never outlives a switch, whatever happens to the agent.
const LONGEST: Duration = Duration::from_secs(300);

struct Row {
    id: String,
    label: String,
    state: String,
    detail: String,
    since: Instant,
    slow: bool,
}

struct Ui {
    rows: Vec<Row>,
    error: String,
    close_at: Option<Instant>,
    started: Instant,
    /// One `(panel, stack)` per screen; touched on the main thread only.
    panels: Vec<(usize, usize)>,
    /// The agent can stop what the panel shows.
    cancellable: bool,
    /// The user clicked Cancel; the agent is winding the switch down.
    cancelling: bool,
}

impl Ui {
    /// Cancel is offered while something is still in progress.
    fn offers_cancel(&self) -> bool {
        self.cancellable && !self.cancelling && self.error.is_empty() && self.close_at.is_none() && self.rows.iter().any(|row| row.state == BUSY)
    }
}

/// Set by the Cancel button; taken in by the next redraw.
static CANCEL_CLICKED: AtomicBool = AtomicBool::new(false);

static UI: Mutex<Option<Ui>> = Mutex::new(None);
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Runs the panel until it is told to close or its input ends.
pub fn run() {
    *UI.lock().unwrap() = Some(Ui {
        rows: Vec::new(),
        error: String::new(),
        close_at: None,
        started: Instant::now(),
        panels: Vec::new(),
        cancellable: false,
        cancelling: false,
    });
    thread::spawn(|| {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            LINES.lock().unwrap().push(line);
            unsafe { dispatch_async_f(main_queue(), NIL, apply) };
        }
        LINES.lock().unwrap().push("eof".into());
        unsafe { dispatch_async_f(main_queue(), NIL, apply) };
    });
    let app = msg!(Id, class("NSApplication"), "sharedApplication");
    // Accessory: no Dock icon, no menu bar, never takes the focus.
    let _ = msg!(bool, app, "setActivationPolicy:", 1isize => isize);
    tick(NIL);
    msg!((), app, "run");
}

/// Takes in the lines read so far and redraws. Main thread.
///
/// AppKit empties its own autorelease pool only when an event arrives, and
/// the panel gets none: every callback here runs in a pool of its own, or
/// the views of each redraw would stay until the panel closes.
extern "C" fn apply(_context: *mut c_void) {
    crate::bt::with_pool(apply_lines);
}

fn apply_lines() {
    let lines: Vec<String> = std::mem::take(&mut *LINES.lock().unwrap());
    let mut guard = UI.lock().unwrap();
    let Some(ui) = guard.as_mut() else { return };
    if CANCEL_CLICKED.swap(false, Ordering::SeqCst) && ui.offers_cancel() {
        ui.cancelling = true;
        let mut output = std::io::stdout().lock();
        let _ = writeln!(output, "cancel").and_then(|()| output.flush());
        if let Some(title) = ui.rows.iter_mut().find(|row| row.id == TITLE) {
            title.detail = "Cancelling…".into();
        }
    }
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["row", id, label, state, detail] => {
                match ui.rows.iter_mut().find(|row| row.id == *id) {
                    Some(row) => {
                        if !label.is_empty() {
                            row.label = label.to_string();
                        }
                        if row.state != *state {
                            row.since = Instant::now();
                            row.slow = false;
                        }
                        row.state = state.to_string();
                        row.detail = detail.to_string();
                    }
                    None => ui.rows.push(Row {
                        id: id.to_string(),
                        label: label.to_string(),
                        state: state.to_string(),
                        detail: detail.to_string(),
                        since: Instant::now(),
                        slow: false,
                    }),
                }
            }
            ["error", text] => {
                ui.error = text.to_string();
                // Nothing is in progress any more.
                for row in ui.rows.iter_mut().filter(|row| row.state == BUSY) {
                    row.state = FAIL.into();
                }
            }
            ["close", seconds] => {
                let seconds = seconds.parse::<f64>().unwrap_or(2.5).clamp(0.0, 60.0);
                ui.close_at = Some(Instant::now() + Duration::from_secs_f64(seconds));
            }
            ["cancellable"] => ui.cancellable = true,
            ["eof"] => {
                ui.close_at.get_or_insert(Instant::now() + Duration::from_millis(300));
            }
            _ => {}
        }
    }
    draw(ui);
}

/// Comes round four times a second: closes the panel when its time is up,
/// notes devices that take long, and follows screens coming and going (the
/// monitor arrives in the middle of a switch).
extern "C" fn tick(_context: *mut c_void) {
    crate::bt::with_pool(|| {
        let mut guard = UI.lock().unwrap();
        if let Some(ui) = guard.as_mut() {
            let now = Instant::now();
            if ui.close_at.is_some_and(|at| now >= at) || ui.started.elapsed() > LONGEST {
                std::process::exit(0);
            }
            let mut changed = false;
            for row in &mut ui.rows {
                if row.state == BUSY && row.id != TITLE && !row.slow && row.since.elapsed() > SLOW {
                    row.slow = true;
                    changed = true;
                }
            }
            let screens = msg!(usize, msg!(Id, class("NSScreen"), "screens"), "count");
            if changed || screens != ui.panels.len() {
                draw(ui);
            }
        }
    });
    unsafe {
        dispatch_after_f(dispatch_time(0, 250_000_000), main_queue(), NIL, tick);
    }
}

fn label(text: &str, size: f64, bold: bool, color_name: &str) -> Id {
    let field = msg!(Id, class("NSTextField"), "wrappingLabelWithString:", nsstring(text) => Id);
    let font = if bold {
        msg!(Id, class("NSFont"), "boldSystemFontOfSize:", size => f64)
    } else {
        msg!(Id, class("NSFont"), "systemFontOfSize:", size => f64)
    };
    msg!((), field, "setFont:", font => Id);
    msg!((), field, "setTextColor:", color(color_name) => Id);
    msg!((), field, "setSelectable:", false => bool);
    msg!((), field, "setPreferredMaxLayoutWidth:", TEXT_WIDTH => f64);
    field
}

/// The mark in front of a row: a spinner while busy, else a symbol.
fn mark(state: &str) -> Id {
    let (symbol, tint) = match state {
        OK => ("checkmark.circle.fill", "systemGreenColor"),
        FAIL => ("xmark.circle.fill", "systemRedColor"),
        WARN => ("exclamationmark.triangle.fill", "systemOrangeColor"),
        _ => {
            let frame = Rect { x: 0.0, y: 0.0, width: 16.0, height: 16.0 };
            let spinner = msg!(Id, msg!(Id, class("NSProgressIndicator"), "alloc"), "initWithFrame:", frame => Rect);
            msg!((), spinner, "setStyle:", 1usize => usize);
            msg!((), spinner, "setControlSize:", 1usize => usize);
            msg!((), spinner, "setIndeterminate:", true => bool);
            msg!((), spinner, "startAnimation:", NIL => Id);
            // Owned by the row it is put into.
            return msg!(Id, spinner, "autorelease");
        }
    };
    let image = msg!(
        Id,
        class("NSImage"),
        "imageWithSystemSymbolName:accessibilityDescription:",
        nsstring(symbol) => Id,
        NIL => Id
    );
    let setup = msg!(
        Id,
        class("NSImageSymbolConfiguration"),
        "configurationWithPointSize:weight:",
        15.0f64 => f64,
        0.0f64 => f64
    );
    let image = msg!(Id, image, "imageWithSymbolConfiguration:", setup => Id);
    let view = msg!(Id, class("NSImageView"), "imageViewWithImage:", image => Id);
    msg!((), view, "setContentTintColor:", color(tint) => Id);
    view
}

fn stack(vertical: bool, spacing: f64, alignment: isize) -> Id {
    // Owned by the view it is put into.
    let view = msg!(Id, msg!(Id, msg!(Id, class("NSStackView"), "alloc"), "init"), "autorelease");
    msg!((), view, "setOrientation:", isize::from(vertical) => isize);
    msg!((), view, "setSpacing:", spacing => f64);
    msg!((), view, "setAlignment:", alignment => isize);
    view
}

// NSLayoutAttribute values.
const LEADING: isize = 5;
const CENTER_Y: isize = 10;
const TOP: isize = 3;

fn row_view(row: &Row) -> Id {
    let detail = if row.detail.is_empty() && row.slow {
        "Taking longer than usual…"
    } else {
        row.detail.as_str()
    };
    let line = stack(false, 10.0, if detail.is_empty() { CENTER_Y } else { TOP });
    msg!((), line, "addArrangedSubview:", mark(&row.state) => Id);
    let title = label(&row.label, 13.0, row.id == TITLE, "labelColor");
    if detail.is_empty() {
        msg!((), line, "addArrangedSubview:", title => Id);
    } else {
        let texts = stack(true, 1.0, LEADING);
        msg!((), texts, "addArrangedSubview:", title => Id);
        let tint = if row.state == FAIL { "systemRedColor" } else { "secondaryLabelColor" };
        msg!((), texts, "addArrangedSubview:", label(detail, 11.0, false, tint) => Id);
        msg!((), line, "addArrangedSubview:", texts => Id);
    }
    line
}

/// The Cancel button's action. The click only sets a flag: the redraw it
/// asks for removes the button, which must not happen while it is still
/// sending its action.
extern "C" fn cancel_clicked(_this: Id, _cmd: Sel, _sender: Id) {
    CANCEL_CLICKED.store(true, Ordering::SeqCst);
    unsafe { dispatch_async_f(main_queue(), NIL, apply) };
}

/// The object the Cancel button sends its action to.
fn cancel_target() -> Id {
    static TARGET: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    let existing = TARGET.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let name = CString::new("MonitorSwitchPanelHandler").unwrap();
    let types = CString::new("v@:@").unwrap();
    let target = unsafe {
        let new_class = objc_allocateClassPair(class("NSObject"), name.as_ptr(), 0);
        class_addMethod(new_class, sel("cancelSwitch:"), cancel_clicked as *const c_void, types.as_ptr());
        objc_registerClassPair(new_class);
        msg!(Id, msg!(Id, new_class, "alloc"), "init")
    };
    TARGET.store(target, Ordering::SeqCst);
    target
}

/// A button that reacts to the first click: the panel never becomes the
/// active window, so an ordinary button would take that click as a mere
/// request to activate it.
fn button_class() -> Id {
    let existing = class("MonitorSwitchPanelButton");
    if !existing.is_null() {
        return existing;
    }
    extern "C" fn accepts_first_mouse(_this: Id, _cmd: Sel, _event: Id) -> bool {
        true
    }
    let name = CString::new("MonitorSwitchPanelButton").unwrap();
    let types = CString::new("c@:@").unwrap();
    unsafe {
        let new_class = objc_allocateClassPair(class("NSButton"), name.as_ptr(), 0);
        class_addMethod(new_class, sel("acceptsFirstMouse:"), accepts_first_mouse as *const c_void, types.as_ptr());
        objc_registerClassPair(new_class);
        new_class
    }
}

fn cancel_button() -> Id {
    msg!(
        Id,
        button_class(),
        "buttonWithTitle:target:action:",
        nsstring("Cancel") => Id,
        cancel_target() => Id,
        sel("cancelSwitch:") => Sel
    )
}

/// One rounded, translucent panel that floats over everything. It takes
/// clicks only while it shows the Cancel button. Returns `(panel, stack)`.
fn new_panel() -> (Id, Id) {
    let frame = Rect { x: 0.0, y: 0.0, width: WIDTH, height: 60.0 };
    // Borderless (0) and non-activating (1 << 7); buffered backing (2).
    let panel = msg!(
        Id,
        msg!(Id, class("NSPanel"), "alloc"),
        "initWithContentRect:styleMask:backing:defer:",
        frame => Rect,
        1usize << 7 => usize,
        2usize => usize,
        false => bool
    );
    msg!((), panel, "setLevel:", 25isize => isize); // NSStatusWindowLevel
    msg!((), panel, "setOpaque:", false => bool);
    msg!((), panel, "setBackgroundColor:", color("clearColor") => Id);
    msg!((), panel, "setHasShadow:", true => bool);
    msg!((), panel, "setIgnoresMouseEvents:", true => bool);
    msg!((), panel, "setHidesOnDeactivate:", false => bool);
    // On every Space, not moved by Mission Control, over full-screen apps.
    msg!((), panel, "setCollectionBehavior:", 1usize | 16 | 256 => usize);

    let effect = msg!(Id, msg!(Id, class("NSVisualEffectView"), "alloc"), "initWithFrame:", frame => Rect);
    let effect = msg!(Id, effect, "autorelease");
    msg!((), effect, "setMaterial:", 6isize => isize); // popover
    msg!((), effect, "setBlendingMode:", 0isize => isize); // behind the window
    msg!((), effect, "setState:", 1isize => isize); // always active
    msg!((), effect, "setWantsLayer:", true => bool);
    let layer = msg!(Id, effect, "layer");
    msg!((), layer, "setCornerRadius:", 14.0f64 => f64);
    msg!((), layer, "setMasksToBounds:", true => bool);
    msg!((), panel, "setContentView:", effect => Id);

    let rows = stack(true, 10.0, LEADING);
    let insets = Insets { top: 14.0, left: 16.0, bottom: 14.0, right: 16.0 };
    msg!((), rows, "setEdgeInsets:", insets => Insets);
    msg!((), rows, "setFrame:", frame => Rect);
    msg!((), rows, "setAutoresizingMask:", 18usize => usize); // width and height
    msg!((), effect, "addSubview:", rows => Id);
    (panel, rows)
}

/// Brings the panels in line with the screens and the rows. Main thread.
fn draw(ui: &mut Ui) {
    let screens = msg!(Id, class("NSScreen"), "screens");
    let count = msg!(usize, screens, "count");
    while ui.panels.len() > count {
        let (panel, _) = ui.panels.pop().unwrap();
        msg!((), panel as Id, "close");
    }
    while ui.panels.len() < count {
        let (panel, rows) = new_panel();
        ui.panels.push((panel as usize, rows as usize));
    }
    for (index, &(panel, rows)) in ui.panels.iter().enumerate() {
        let (panel, rows) = (panel as Id, rows as Id);
        let old = msg!(Id, msg!(Id, rows, "arrangedSubviews"), "copy");
        for at in 0..msg!(usize, old, "count") {
            msg!((), msg!(Id, old, "objectAtIndex:", at => usize), "removeFromSuperview");
        }
        msg!((), old, "release");
        // The title first, then the rows as they came.
        for row in ui.rows.iter().filter(|row| row.id == TITLE) {
            msg!((), rows, "addArrangedSubview:", row_view(row) => Id);
        }
        for row in ui.rows.iter().filter(|row| row.id != TITLE) {
            msg!((), rows, "addArrangedSubview:", row_view(row) => Id);
        }
        if !ui.error.is_empty() {
            let text = label(&ui.error, 11.0, false, "systemRedColor");
            msg!((), text, "setPreferredMaxLayoutWidth:", WIDTH - 32.0 => f64);
            msg!((), rows, "addArrangedSubview:", text => Id);
        }
        let cancel = ui.offers_cancel();
        if cancel {
            msg!((), rows, "addArrangedSubview:", cancel_button() => Id);
        }
        msg!((), panel, "setIgnoresMouseEvents:", !cancel => bool);
        let fitting = msg!(Size, rows, "fittingSize");
        let height = fitting.height.max(44.0);
        let screen = msg!(Id, screens, "objectAtIndex:", index => usize);
        let visible = rect_of(screen, "visibleFrame");
        let frame = Rect {
            x: visible.x + visible.width - WIDTH - MARGIN,
            y: visible.y + MARGIN,
            width: WIDTH,
            height,
        };
        msg!((), panel, "setFrame:display:", frame => Rect, true => bool);
        msg!((), panel, "invalidateShadow");
        msg!((), panel, "orderFrontRegardless");
    }
}
