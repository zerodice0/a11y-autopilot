//! In-memory backend used by the engine and protocol tests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Capabilities, Capture,
    CaptureRequest, CaptureTarget, Change, Check, Children, ClickOpts, DisplayInfo, DragOpts,
    IdleCheck, InputGuard, InputSession, InsertAt, Interruption, NodeInfo, PasteClipboard, PasteStatus, Position,
    ReadOpts, Rect, Reports, ScreenHit, SecureWrite, SessionTarget, States, StopCheck, TakeoverError,
    TakeoverErrorKind, TextUnit, Tree, TreeNode, ValueArg, ValueRead, WindowInfo, WindowState,
};
use super::takeover::{Button, GestureKey};
use crate::image::Pixels;
use crate::keys::{KeyCombo, Modifiers};
use crate::lock::InputLock;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FakeEl(pub usize);

#[derive(Clone, Debug, Default)]
pub struct FakeNode {
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub checked: Option<Check>,
    pub selected: bool,
    pub disabled: bool,
    pub focused: bool,
    pub reports: Reports,
    pub secure: bool,
    pub actions: Vec<String>,
    pub children: Vec<usize>,
    /// The element no longer exists: every access reports it as stale.
    pub dead: bool,
    /// Where the element is on the screen; `None` for an element that is not shown.
    pub frame: Option<Rect>,
    pub full_text: Option<String>,
    pub selection: Option<Range<usize>>,
    /// `focus` is accepted but the widget does not take focus.
    pub ignores_focus: bool,
}

/// Called with each synthetic input as it is sent.
pub type InputHook = Box<dyn FnMut(&str) + Send>;

/// Scripted conditions and records of the fake takeover.
pub struct FakeTakeover {
    /// `takeover_support` fails with this message.
    pub unavailable: Option<String>,
    /// Showing the banner fails with this message.
    pub banner_error: Option<String>,
    /// Bringing the target app to the front, with its window as the key window,
    /// fails with this message once the banner is up.
    pub activation_error: Option<String>,
    /// The system reports secure input.
    pub secure_input: bool,
    /// Secure input turns on once this many inputs have been sent.
    pub secure_input_after: Option<usize>,
    /// The keyboard route has no way to type this character.
    pub untypable: Option<char>,
    /// The focused element is a password field.
    pub focused_secure: bool,
    /// A script of idle samples; hold the last sample after the others run out.
    pub idle: VecDeque<bool>,
    /// Another app is in front of the target app.
    pub frontmost_other: bool,
    /// The screens, in screen points.
    pub screens: Vec<Rect>,
    /// While the takeover ends, the fake tries to take this lock and notes
    /// whether somebody held it.
    pub lock_probe: Option<PathBuf>,

    /// Lifecycle: `banner:start`, `activate:<app>`, `banner:stop`,
    /// `restore:front`, `restore:cursor`. A takeover that fails to activate the
    /// target records only `banner:start` and `banner:stop`.
    pub events: Vec<String>,
    /// Synthetic input that was sent, including any held-input releases.
    pub inputs: Vec<String>,
    /// Whether the input lock was held when the takeover ended (needs `lock_probe`).
    pub lock_held_at_end: Option<bool>,
    pub end_warning: Option<String>,
    /// Called with each input as it is sent.
    pub on_input: Option<InputHook>,
}

impl Default for FakeTakeover {
    fn default() -> Self {
        Self {
            unavailable: None,
            banner_error: None,
            activation_error: None,
            secure_input: false,
            secure_input_after: None,
            untypable: None,
            focused_secure: false,
            idle: VecDeque::new(),
            frontmost_other: false,
            screens: vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
            lock_probe: None,
            events: Vec::new(),
            inputs: Vec::new(),
            lock_held_at_end: None,
            end_warning: None,
            on_input: None,
        }
    }
}

/// Scripted background startup and per-call availability. Entries are consumed
/// by input calls; `None` allows the call and an error happens before delivery.
#[derive(Default)]
pub struct FakeBackground {
    pub available: bool,
    pub start_error: Option<TakeoverErrorKind>,
    pub input_errors: VecDeque<Option<TakeoverErrorKind>>,
    pub lock_held_at_end: Option<bool>,
}

impl FakeTakeover {
    pub fn count(&self, event: &str) -> usize {
        self.events.iter().filter(|e| e.as_str() == event).count()
    }
}

type IdleEffect = Box<dyn FnOnce(&mut FakeState) + Send>;
type Hook = Box<dyn FnMut(&mut FakeState, usize, &str) + Send>;
type Notify = Box<dyn FnMut(usize) + Send>;

#[derive(Default)]
pub struct FakeState {
    pub nodes: Vec<FakeNode>,
    /// Apps with the node indices of their windows.
    pub apps: Vec<(AppInfo, Vec<usize>)>,
    /// One entry per action sent: `press:<node>`, `perform:<node>:<name>`,
    /// `set:<node>:<value>`, `insert:<node>:<text>`, `focus:<node>`.
    pub log: Vec<String>,
    pub children_calls: usize,
    pub count_only_calls: usize,
    pub children_many_calls: usize,
    pub read_many_calls: usize,
    /// Elements read through any read path.
    pub reads: usize,
    /// Return the stored value of secure nodes (a misbehaving backend).
    pub leak_secure_values: bool,
    /// Time every `read` takes (a slow app).
    pub read_delay: std::time::Duration,
    pub bulk: bool,
    pub bulk_reads: usize,
    /// Identity a bulk read reports instead of the current one.
    pub bulk_overrides: HashMap<usize, (String, Option<String>)>,
    pub follow: bool,
    generation: u64,
    changes: Vec<Change<FakeEl>>,
    on_read_changes: Vec<(usize, Change<FakeEl>)>,
    pub takeover: FakeTakeover,
    pub background: FakeBackground,
    pub displays: Vec<DisplayInfo>,
    pub display_pixels: HashMap<String, Pixels>,
    pub window_states: HashMap<usize, WindowState>,
    pub clipboard: (Option<String>, Option<String>),
    pub pasted: Vec<(Option<String>, Option<String>)>,
    pub clipboard_during_paste: Option<(Option<String>, Option<String>)>,
    clipboard_generation: u64,
    pub pointer_lookup_error: Option<super::ErrorKind>,
    pub next_focus: VecDeque<Result<Option<usize>, super::ErrorKind>>,
    pub idle_effect: Option<IdleEffect>,
    pub focus_on_tab: Option<usize>,
    pub text_unit: TextUnit,
    pub text_lengths: Option<VecDeque<usize>>,
    pub text_samples_before_return: Vec<usize>,
    pub focus_on_return: Option<usize>,
    pub menu_bars: HashMap<usize, usize>,
    pub open_menus: HashMap<usize, Vec<usize>>,
    /// Opens these menus in the target window when the matching input is sent.
    pub menus_on_input: HashMap<String, Vec<usize>>,
    pub prepared_apps: Vec<String>,
    pub guarded_apps: Vec<Option<String>>,
    pub read_guarded_apps: Vec<Option<String>>,
    pub operation_state_notes: Vec<&'static str>,
    /// Offer `quick_apps`, where the apps with these pids show no window.
    pub quick_without_windows: Option<Vec<u32>>,
    pub complete_app_lists: usize,
    hook: Option<Hook>,
    read_hook: Option<Notify>,
    bulk_hook: Option<Notify>,
}

impl FakeState {
    pub fn add_node(&mut self, parent: Option<usize>, role: &str, name: Option<&str>) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(FakeNode {
            role: role.to_string(),
            name: name.map(str::to_string),
            ..FakeNode::default()
        });
        if let Some(p) = parent {
            self.nodes[p].children.push(idx);
        }
        idx
    }

    pub fn add_button(&mut self, parent: usize, name: &str) -> usize {
        let idx = self.add_node(Some(parent), "button", Some(name));
        self.nodes[idx].actions = vec!["press".into()];
        idx
    }

    pub fn report(&mut self, change: Change<FakeEl>) {
        self.changes.push(change);
    }

    pub fn report_when_read(&mut self, el: usize, change: Change<FakeEl>) {
        self.on_read_changes.push((el, change));
    }

    fn position(&self) -> Position {
        Position(self.generation + self.changes.len() as u64)
    }

    fn read_info(&mut self, el: usize, opts: ReadOpts) -> BackendResult<NodeInfo> {
        self.reads += 1;
        if let Some(hook) = self.read_hook.as_mut() {
            hook(el);
        }
        let mut i = 0;
        while i < self.on_read_changes.len() {
            if self.on_read_changes[i].0 == el {
                let (_, change) = self.on_read_changes.remove(i);
                self.report(change);
            } else {
                i += 1;
            }
        }
        let node = self
            .nodes
            .get(el)
            .ok_or_else(|| BackendError::stale("no such node"))?;
        if node.dead {
            return Err(BackendError::stale("dead node"));
        }
        let value = if opts.value == ValueRead::Skip || (node.secure && !self.leak_secure_values) {
            None
        } else {
            node.value.clone()
        };
        Ok(NodeInfo {
            role: node.role.clone(),
            name: node.name.clone(),
            value,
            states: States {
                checked: node.checked,
                selected: node.selected,
                disabled: node.disabled,
                focused: node.focused,
            },
            actions: if opts.actions {
                node.actions.clone()
            } else {
                Vec::new()
            },
            secure: node.secure,
            hidden: false,
            popup_trigger: false,
            reports: node.reports,
        })
    }

    fn bulk_node(&mut self, el: usize, opts: ReadOpts, depth: usize) -> Option<TreeNode<FakeEl>> {
        let mut info = self.read_info(el, opts).ok()?;
        if let Some((role, name)) = self.bulk_overrides.get(&el) {
            info.role.clone_from(role);
            info.name.clone_from(name);
        }
        Some(TreeNode {
            element: FakeEl(el),
            info,
            depth,
            children: Vec::new(),
            hidden_children: 0,
        })
    }
}

/// Polls of the guard needed before it reports an interruption.
#[derive(Clone, Copy, Debug)]
pub struct GuardScript {
    pub after_polls: usize,
    pub interruption: Interruption,
}

pub struct FakeBackend {
    pub state: Arc<Mutex<FakeState>>,
    guard: Arc<Mutex<Option<GuardScript>>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackend {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::default())),
            guard: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    /// Registers an app with one window and returns the window's node index.
    pub fn add_app_window(
        &self,
        name: &str,
        bundle: Option<&str>,
        process: &str,
        title: &str,
    ) -> usize {
        self.with(|s| {
            let win = s.add_node(None, "window", Some(title));
            let pid = 100 + s.apps.len() as u32;
            s.apps.push((
                AppInfo {
                    name: name.into(),
                    bundle_id: bundle.map(Into::into),
                    process: process.into(),
                    pid,
                    aliases: Vec::new(),
                    handle: String::new(),
                },
                vec![win],
            ));
            win
        })
    }

    /// Runs `f` after every action with the node and the action name.
    pub fn on_perform(&self, f: impl FnMut(&mut FakeState, usize, &str) + Send + 'static) {
        self.with(|s| s.hook = Some(Box::new(f)));
    }

    /// Runs `f` with the node index at the start of every `read`.
    pub fn on_read(&self, f: impl FnMut(usize) + Send + 'static) {
        self.with(|s| s.read_hook = Some(Box::new(f)));
    }

    /// Runs `f` with the root node index inside every bulk tree read.
    pub fn on_bulk(&self, f: impl FnMut(usize) + Send + 'static) {
        self.with(|s| s.bulk_hook = Some(Box::new(f)));
    }

    pub fn report(&self, change: Change<FakeEl>) {
        self.with(|s| s.report(change));
    }

    pub fn lose_position(&self) {
        self.with(|s| {
            s.generation = s.position().0 + 1;
            s.changes.clear();
        });
    }

    pub fn log(&self) -> Vec<String> {
        self.with(|s| s.log.clone())
    }

    /// Synthetic input sent so far.
    pub fn inputs(&self) -> Vec<String> {
        self.with(|s| s.takeover.inputs.clone())
    }

    /// Takeover lifecycle events so far.
    pub fn takeover_events(&self) -> Vec<String> {
        self.with(|s| s.takeover.events.clone())
    }

    pub fn script_guard(&self, after_polls: usize, interruption: Interruption) {
        *self.guard.lock().unwrap() = Some(GuardScript {
            after_polls,
            interruption,
        });
    }

    /// Interrupt from inside an input hook, whatever number of polls came first.
    pub fn interrupter(&self, interruption: Interruption) -> impl Fn() + Send + 'static {
        let guard = self.guard.clone();
        move || {
            *guard.lock().unwrap() = Some(GuardScript {
                after_polls: 0,
                interruption,
            })
        }
    }

    fn act(&self, el: &FakeEl, entry: String, action: &str) -> BackendResult<()> {
        let mut s = self.state.lock().unwrap();
        let node = s
            .nodes
            .get(el.0)
            .ok_or_else(|| BackendError::stale("no such node"))?;
        if node.dead {
            return Err(BackendError::stale("dead node"));
        }
        s.log.push(entry);
        if let Some(mut hook) = s.hook.take() {
            hook(&mut s, el.0, action);
            s.hook = Some(hook);
        }
        Ok(())
    }
}

struct FakePaste {
    state: Arc<Mutex<FakeState>>,
    generation: u64,
    before: (Option<String>, Option<String>),
    temporary: (Option<String>, Option<String>),
    requests_before: usize,
}

impl PasteClipboard for FakePaste {
    fn install(&mut self, _: u32) -> BackendResult<()> {
        let mut state = self.state.lock().unwrap();
        if state.clipboard_generation != self.generation {
            return Err(BackendError::stale("the clipboard changed during the snapshot"));
        }
        state.clipboard = std::mem::take(&mut self.temporary);
        state.clipboard_generation += 1;
        self.generation = state.clipboard_generation;
        Ok(())
    }

    fn finish(self: Box<Self>, _: bool, _: &mut dyn FnMut() -> bool) -> BackendResult<PasteStatus> {
        let mut state = self.state.lock().unwrap();
        let restored = state.clipboard_generation == self.generation;
        if restored {
            state.clipboard = self.before;
            state.clipboard_generation += 1;
        }
        Ok(PasteStatus { requested: state.pasted.len() > self.requests_before, restored })
    }
}

struct FakeSession {
    state: Arc<Mutex<FakeState>>,
    window: Option<usize>,
    background: bool,
    ended: bool,
    keep_front: bool,
    gesture: Vec<String>,
}

impl FakeSession {
    /// The checks every input makes first, as the real backends do.
    fn check(&self, keyboard: bool) -> Result<(), TakeoverError> {
        let mut s = self.state.lock().unwrap();
        if self.background {
            if let Some(Some(kind)) = s.background.input_errors.pop_front() {
                return Err(TakeoverError::new(
                    kind,
                    "scripted background input failure",
                ));
            }
        }
        let t = &s.takeover;
        if t.secure_input {
            return Err(TakeoverError::new(
                TakeoverErrorKind::SecureInput,
                "secure input is on",
            ));
        }
        if !self.background && t.frontmost_other {
            return Err(TakeoverError::new(
                TakeoverErrorKind::FocusLost,
                "another app is in front",
            ));
        }
        let explicit = crate::policy::has_secure_recipient::<FakeEl>();
        let authorized = explicit && s.nodes.iter().enumerate().any(|(index, node)| {
            node.focused && node.secure && crate::policy::secure_recipient(&FakeEl(index)) == Some(true)
        });
        if keyboard && (t.focused_secure || explicit) && !authorized {
            return Err(TakeoverError::new(
                TakeoverErrorKind::SecureField,
                "the focused element is a password field",
            ));
        }
        Ok(())
    }

    fn record(&self, input: String) {
        let mut s = self.state.lock().unwrap();
        if let Some(hook) = s.takeover.on_input.as_mut() {
            hook(&input);
        }
        if let Some(window) = self.window {
            if let Some(menus) = s.menus_on_input.remove(&input) {
                s.open_menus.insert(window, menus);
            }
        }
        s.takeover.inputs.push(input);
        if s.takeover.secure_input_after == Some(s.takeover.inputs.len()) {
            s.takeover.secure_input = true;
        }
    }
    fn check_point(&self, x: f64, y: f64) -> Result<(), TakeoverError> {
        if self
            .state
            .lock()
            .unwrap()
            .takeover
            .screens
            .iter()
            .any(|screen| screen.contains(x, y))
        {
            Ok(())
        } else {
            Err(TakeoverError::new(
                TakeoverErrorKind::Offscreen,
                "the point is not on any screen",
            ))
        }
    }

    fn gesture_input(&mut self, input: String, down: bool) {
        if down {
            self.record(format!("down:{input}"));
            self.gesture.push(input);
        } else if let Some(index) = self.gesture.iter().position(|held| *held == input) {
            self.gesture.remove(index);
            self.record(format!("up:{input}"));
        }
    }

    /// The hook can cancel after the down event; still release held input.
    fn hold(&self, kind: &str, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        let stopped = stop();
        self.record(format!("release:{kind}"));
        if stopped {
            Err(TakeoverError::new(
                TakeoverErrorKind::Stopped,
                "held input stopped",
            ))
        } else {
            Ok(())
        }
    }
}

impl InputSession for FakeSession {
    fn click(
        &mut self,
        x: f64,
        y: f64,
        opts: &ClickOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let input = if *opts
            == (ClickOpts {
                opens_menu: opts.opens_menu,
                ..ClickOpts::default()
            }) {
            format!("click:{x},{y}")
        } else {
            format!("click:{x},{y}:{opts:?}")
        };
        if self.background
            && !opts.opens_menu
            && self
                .state
                .lock()
                .unwrap()
                .menus_on_input
                .contains_key(&input)
        {
            return Err(TakeoverError::new(
                TakeoverErrorKind::BackgroundUnavailable,
                "this background click would open an unexpected popup",
            ));
        }
        self.check(false)?;
        self.check_point(x, y)?;
        self.record(input);
        if !opts.hold.is_zero() || !opts.keys.is_empty() {
            self.hold("click", stop)?;
        }
        Ok(())
    }

    fn move_to(&mut self, x: f64, y: f64, _stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        self.check(false)?;
        self.check_point(x, y)?;
        self.record(format!("move:{x},{y}"));
        Ok(())
    }

    fn drag(
        &mut self,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.check(false)?;
        for &(x, y) in path {
            self.check_point(x, y)?;
        }
        self.record(format!("drag:{path:?}:{opts:?}"));
        self.hold("drag", stop)
    }

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        _stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.check(false)?;
        self.check_point(x, y)?;
        self.record(format!("scroll:{x},{y}:{dx},{dy}:{modifiers:?}"));
        Ok(())
    }

    fn key(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.check(true)?;
        let input = if hold.is_zero() {
            format!("key:{combo}")
        } else {
            format!("key:{combo}:{}ms", hold.as_millis())
        };
        if matches!(combo.to_string().as_str(), "ctrl+v" | "cmd+v") {
            let mut state = self.state.lock().unwrap();
            let clipboard = state.clipboard.clone();
            state.pasted.push(clipboard);
            if let Some(replacement) = state.clipboard_during_paste.take() {
                state.clipboard = replacement;
                state.clipboard_generation += 1;
            }
        }
        self.record(input);
        if combo.key == crate::keys::Key::Tab {
            let mut state = self.state.lock().unwrap();
            if let Some(target) = state.focus_on_tab.take() {
                for (index, node) in state.nodes.iter_mut().enumerate() {
                    node.focused = index == target;
                }
            }
        }
        if !hold.is_zero() {
            self.hold("key", stop)?;
        }
        Ok(())
    }

    fn gesture_check(&mut self) -> Result<(), TakeoverError> {
        self.check(true)
    }

    fn gesture_button(
        &mut self,
        button: Button,
        down: bool,
        _stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.gesture_input(format!("{button:?}"), down);
        Ok(())
    }

    fn gesture_key(&mut self, key: GestureKey, down: bool) -> Result<(), TakeoverError> {
        self.gesture_input(format!("{key:?}"), down);
        Ok(())
    }

    fn gesture_release(&mut self) -> Result<(), TakeoverError> {
        while let Some(input) = self.gesture.pop() {
            self.record(format!("up:{input}"));
        }
        Ok(())
    }

    fn hold_keys(
        &mut self,
        keys: &[KeyCombo],
        _hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.check(true)?;
        let mut held = 0;
        for key in keys {
            if stop() {
                break;
            }
            self.record(format!("key_down:{key}"));
            held += 1;
        }
        let stopped = stop();
        for key in keys[..held].iter().rev() {
            self.record(format!("key_up:{key}"));
        }
        if stopped {
            Err(TakeoverError::new(TakeoverErrorKind::Stopped, "held input stopped"))
        } else {
            Ok(())
        }
    }

    fn check_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        match self.state.lock().unwrap().takeover.untypable {
            Some(c) if text.contains(c) => Err(TakeoverError::new(
                TakeoverErrorKind::Failed,
                format!("{c:?} cannot be typed"),
            )),
            _ => Ok(()),
        }
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.check(true)?;
        {
            let mut state = self.state.lock().unwrap();
            if matches!(text, "\n" | "\r") {
                if let Some(remaining) = state.text_lengths.as_ref().map(VecDeque::len) {
                    state.text_samples_before_return.push(remaining);
                }
                if let Some(target) = state.focus_on_return {
                    for (index, node) in state.nodes.iter_mut().enumerate() {
                        node.focused = index == target;
                    }
                }
            }
            if crate::policy::has_secure_recipient::<FakeEl>() {
                if let Some((_, node)) = state.nodes.iter_mut().enumerate().find(|(index, node)| {
                    node.focused && node.secure && crate::policy::secure_recipient(&FakeEl(*index)) == Some(true)
                }) {
                    node.value.get_or_insert_with(String::new).push_str(text);
                }
            }
            if let Some(editor) = state
                .nodes
                .iter_mut()
                .find(|node| node.focused && node.role == "textarea")
            {
                if let (Some(value), Some(selection)) =
                    (&mut editor.full_text, &mut editor.selection)
                {
                    value.replace_range(selection.clone(), text);
                    let caret = selection.start + text.len();
                    *selection = caret..caret;
                }
            }
        }
        self.record(format!("type:{text}"));
        Ok(())
    }

    fn keep_in_front(&mut self) {
        self.keep_front = true;
        self.record("keep_in_front".into());
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let _ = self.gesture_release();
        let mut s = self.state.lock().unwrap();
        if self.background {
            s.takeover.events.push("background:stop".into());
        } else {
            s.takeover.events.push("banner:stop".into());
            if !self.keep_front {
                s.takeover.events.push("restore:front".into());
            }
            s.takeover.events.push("restore:cursor".into());
        }
        if let Some(path) = s.takeover.lock_probe.clone() {
            let held = InputLock::new(path)
                .acquire(Duration::ZERO, || false)
                .is_err();
            if self.background {
                s.background.lock_held_at_end = Some(held);
            } else {
                s.takeover.lock_held_at_end = Some(held);
            }
        }
        s.takeover.end_warning.iter().cloned().collect()
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        self.end();
    }
}

struct FakeGuard {
    polls: AtomicUsize,
    script: Arc<Mutex<Option<GuardScript>>>,
}

impl InputGuard for FakeGuard {
    fn poll(&mut self) -> Option<Interruption> {
        let n = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
        match *self.script.lock().unwrap() {
            Some(s) if n > s.after_polls => Some(s.interruption),
            _ => None,
        }
    }

    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

impl Backend for FakeBackend {
    type Element = FakeEl;

    fn prepare_app(&self, app: &AppInfo) {
        self.with(|s| s.prepared_apps.push(app.name.clone()));
    }

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        Ok(self.with(|s| {
            s.complete_app_lists += 1;
            s.apps.iter().map(|(a, _)| a.clone()).collect()
        }))
    }

    fn quick_apps(&self, _query: &str) -> Option<BackendResult<Vec<AppInfo>>> {
        self.with(|s| {
            s.quick_without_windows.as_ref()?;
            let mut apps: Vec<_> = s.apps.iter().map(|(a, _)| a.clone()).collect();
            for app in &mut apps {
                app.handle = "quick".into();
            }
            Some(Ok(apps))
        })
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<FakeEl>>> {
        Ok(self.with(|s| {
            let bare = s.quick_without_windows.as_deref().unwrap_or_default();
            if app.handle == "quick" && bare.contains(&app.pid) {
                return Vec::new();
            }
            s.apps
                .iter()
                .filter(|(a, _)| a.pid == app.pid)
                .flat_map(|(a, wins)| {
                    wins.iter()
                        .filter(|&&w| !s.nodes[w].dead)
                        .map(|&w| WindowInfo {
                            element: FakeEl(w),
                            app: a.clone(),
                            title: s.nodes[w].name.clone().unwrap_or_default(),
                        })
                })
                .collect::<Vec<_>>()
        }))
    }

    fn read(&self, el: &FakeEl, opts: ReadOpts) -> BackendResult<NodeInfo> {
        let delay = self.with(|s| s.read_delay);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.with(|s| s.read_info(el.0, opts))
    }

    fn children(&self, el: &FakeEl, limit: usize) -> BackendResult<Children<FakeEl>> {
        let mut s = self.state.lock().unwrap();
        s.children_calls += 1;
        s.count_only_calls += usize::from(limit == 0);
        let node = s
            .nodes
            .get(el.0)
            .ok_or_else(|| BackendError::stale("no such node"))?;
        if node.dead {
            return Err(BackendError::stale("dead node"));
        }
        Ok(Children {
            total: node.children.len(),
            items: node
                .children
                .iter()
                .take(limit)
                .map(|&c| FakeEl(c))
                .collect(),
        })
    }

    fn read_many(&self, reads: &[(FakeEl, ReadOpts)]) -> Vec<BackendResult<NodeInfo>> {
        self.with(|s| s.read_many_calls += 1);
        reads
            .iter()
            .map(|(el, opts)| self.read(el, *opts))
            .collect()
    }

    fn children_many(&self, els: &[FakeEl], limit: usize) -> Vec<BackendResult<Children<FakeEl>>> {
        self.with(|s| s.children_many_calls += 1);
        els.iter().map(|el| self.children(el, limit)).collect()
    }

    fn bulk_tree(
        &self,
        root: &FakeEl,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
    ) -> Option<Tree<FakeEl>> {
        let mut s = self.state.lock().unwrap();
        if !s.bulk {
            return None;
        }
        s.bulk_reads += 1;
        if let Some(hook) = s.bulk_hook.as_mut() {
            hook(root.0);
        }
        let mut nodes = vec![s.bulk_node(root.0, opts, 0)?];
        let mut seen = HashSet::from([root.0]);
        let mut i = 0;
        while i < nodes.len() {
            let depth = nodes[i].depth;
            let el = nodes[i].element.0;
            let total = s.nodes[el].children.len();
            if depth >= max_depth {
                nodes[i].hidden_children = total;
            } else {
                // Exercise the engine's walk when a complete bulk read will
                // not fit in the available node budget.
                let remaining = max_nodes.saturating_sub(nodes.len());
                if remaining == 0 || total > remaining {
                    return None;
                }
                for j in 0..total {
                    let child = s.nodes[el].children[j];
                    if seen.insert(child) {
                        if let Some(node) = s.bulk_node(child, opts, depth + 1) {
                            let c = nodes.len();
                            nodes[i].children.push(c);
                            nodes.push(node);
                        }
                    }
                }
            }
            i += 1;
        }
        Some(Tree {
            nodes,
            truncated: false,
            stopped: false,
        })
    }

    fn follow(&self, _window: &FakeEl) -> Option<Position> {
        self.with(|s| s.follow.then(|| s.position()))
    }

    fn changes(
        &self,
        _window: &FakeEl,
        since: Position,
    ) -> Option<(Vec<Change<FakeEl>>, Position)> {
        self.with(|s| {
            if !s.follow {
                return None;
            }
            let start = usize::try_from(since.0.checked_sub(s.generation)?).ok()?;
            let mut seen = HashSet::new();
            let changes = s
                .changes
                .get(start..)?
                .iter()
                .filter(|c| seen.insert(*c))
                .cloned()
                .collect();
            Some((changes, s.position()))
        })
    }

    fn perform(&self, el: &FakeEl, action: ActionKind<'_>) -> BackendResult<()> {
        let name = match action {
            ActionKind::Press => "press".to_string(),
            ActionKind::Named(n) => n.to_lowercase(),
        };
        {
            let s = self.state.lock().unwrap();
            let node = s
                .nodes
                .get(el.0)
                .ok_or_else(|| BackendError::stale("no such node"))?;
            if !node.dead && !node.actions.contains(&name) {
                return Err(BackendError::unsupported(format!(
                    "no action '{name}'; available: {}",
                    node.actions.join(", ")
                )));
            }
        }
        let entry = match action {
            ActionKind::Press => format!("press:{}", el.0),
            ActionKind::Named(n) => format!("perform:{}:{n}", el.0),
        };
        self.act(el, entry, &name)
    }

    fn set_value(&self, el: &FakeEl, value: &ValueArg) -> BackendResult<()> {
        let text = match value {
            ValueArg::Text(t) => t.clone(),
            ValueArg::Number(n) => n.to_string(),
            ValueArg::Bool(b) => b.to_string(),
        };
        self.act(el, format!("set:{}:{text}", el.0), "setvalue")?;
        self.with(|s| s.nodes[el.0].value = Some(text));
        Ok(())
    }

    fn insert_text(&self, el: &FakeEl, text: &str, at: InsertAt) -> BackendResult<()> {
        self.act(el, format!("insert:{}:{text}", el.0), "inserttext")?;
        self.with(|s| {
            let node = &mut s.nodes[el.0];
            let value = if let Some(full) = &mut node.full_text {
                full
            } else {
                node.value.get_or_insert_with(String::new)
            };
            let range = match at {
                InsertAt::End => value.len()..value.len(),
                InsertAt::Selection => node.selection.take().unwrap_or(value.len()..value.len()),
            };
            let caret = range.start + text.len();
            value.replace_range(range, text);
            if node.full_text.is_some() {
                node.value.clone_from(&node.full_text);
            }
            node.selection = Some(caret..caret);
        });
        Ok(())
    }

    fn write_secure(&self, el: &FakeEl, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
        match write {
            SecureWrite::Replace(text) => self.set_value(el, &ValueArg::Text(text.into()))?,
            SecureWrite::Insert(text, at) => self.insert_text(el, text, at)?,
        }
        Ok(self.secure_length(el))
    }

    fn secure_length(&self, el: &FakeEl) -> Option<usize> {
        self.with(|state| {
            let node = state.nodes.get(el.0)?;
            (node.secure && !node.dead).then(|| node.value.as_deref().map_or(0, |text| text.chars().count()))
        })
    }

    fn focus(&self, el: &FakeEl) -> BackendResult<()> {
        self.act(el, format!("focus:{}", el.0), "focus")?;
        self.with(|s| {
            if !s.nodes[el.0].ignores_focus {
                s.nodes[el.0].focused = true;
            }
        });
        Ok(())
    }

    fn focused_text_length(&self, el: &FakeEl) -> BackendResult<Option<usize>> {
        Ok(self.with(|s| {
            let editor = &s.nodes[el.0];
            if editor.dead || editor.secure || !editor.focused || editor.role != "textarea" {
                return None;
            }
            if let Some(samples) = &mut s.text_lengths {
                return samples.pop_front();
            }
            editor.full_text.as_ref().map(|text| s.text_unit.of(text))
        }))
    }

    fn text_unit(&self, _el: &FakeEl) -> TextUnit {
        self.with(|s| s.text_unit)
    }

    fn full_text(&self, el: &FakeEl) -> BackendResult<String> {
        self.with(|s| {
            let node = s
                .nodes
                .get(el.0)
                .filter(|n| !n.dead)
                .ok_or_else(|| BackendError::stale("text element no longer exists"))?;
            let text = node
                .full_text
                .as_ref()
                .or(node.value.as_ref())
                .cloned()
                .unwrap_or_default();
            s.log.push(format!("full_text:{}", el.0));
            Ok(text)
        })
    }

    fn select_range(&self, el: &FakeEl, text: &str, range: Range<usize>) -> BackendResult<()> {
        if text.get(range.clone()).is_none() {
            return Err(BackendError::failed(
                "range does not address the supplied text",
            ));
        }
        self.act(
            el,
            format!("select:{}:{}..{}", el.0, range.start, range.end),
            "select",
        )?;
        self.with(|s| s.nodes[el.0].selection = Some(range));
        Ok(())
    }

    fn displays(&self) -> BackendResult<Vec<DisplayInfo>> {
        Ok(self.with(|s| s.displays.clone()))
    }

    fn window_states(&self, windows: &[&WindowInfo<FakeEl>]) -> Vec<WindowState> {
        self.with(|s| {
            windows
                .iter()
                .map(|w| {
                    s.window_states
                        .get(&w.element.0)
                        .copied()
                        .unwrap_or_default()
                })
                .collect()
        })
    }

    fn menu_bar(&self, win: &WindowInfo<FakeEl>) -> BackendResult<Option<FakeEl>> {
        Ok(self.with(|s| s.menu_bars.get(&win.element.0).copied().map(FakeEl)))
    }

    fn open_menus(&self, win: &WindowInfo<FakeEl>) -> BackendResult<Vec<FakeEl>> {
        Ok(self.with(|s| {
            s.open_menus
                .get(&win.element.0)
                .into_iter()
                .flatten()
                .copied()
                .map(FakeEl)
                .collect()
        }))
    }

    fn capture(&self, request: &CaptureRequest<'_, FakeEl>) -> BackendResult<Capture> {
        let area = match request.target {
            CaptureTarget::Window(win) => self.window_states(&[win])[0].frame,
            CaptureTarget::Display(display) => Some(display.bounds),
        };
        let pixels = match request.target {
            CaptureTarget::Display(display) => self.with(|s| s.display_pixels.get(&display.id).cloned()),
            _ => None,
        };
        Ok(Capture {
            pixels: pixels.unwrap_or_else(|| Pixels::new(2, 2, vec![0; 16]).expect("the buffer fits")),
            area: request
                .region
                .or(area)
                .or(Some(Rect::new(0.0, 0.0, 2.0, 2.0))),
            note: None,
        })
    }

    fn element_at(
        &self,
        window: &WindowInfo<FakeEl>,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<FakeEl>> {
        self.with(|s| {
            if let Some(kind) = s.pointer_lookup_error {
                return Err(BackendError::new(kind, "scripted hit-test failure"));
            }
            let mut stack = vec![window.element.0];
            let mut hit = None;
            while let Some(index) = stack.pop() {
                let node = &s.nodes[index];
                if node.dead {
                    continue;
                }
                if node.frame.is_some_and(|frame| frame.contains(x, y)) {
                    hit = Some(FakeEl(index));
                }
                stack.extend(node.children.iter().rev().copied());
            }
            Ok(hit)
        })
    }

    fn screen_element_at(
        &self, x: f64, y: f64,
    ) -> BackendResult<Option<ScreenHit<FakeEl>>> {
        for app in self.apps()?.into_iter().rev() {
            for window in self.windows(&app)?.into_iter().rev() {
                if self.window_states(&[&window])[0].frame.is_some_and(|r| r.contains(x, y)) {
                    return Ok(self.element_at(&window, x, y)?.map(|el| (window, el)));
                }
            }
        }
        Ok(None)
    }

    fn prepare_paste(&self, text: Option<&str>, html: Option<&str>) -> BackendResult<Box<dyn PasteClipboard>> {
        Ok(self.with(|state| {
            Box::new(FakePaste {
                state: self.state.clone(),
                generation: state.clipboard_generation,
                before: state.clipboard.clone(),
                temporary: (text.map(str::to_owned), html.map(str::to_owned)),
                requests_before: state.pasted.len(),
            }) as Box<dyn PasteClipboard>
        }))
    }

    fn secure_screen_element_at(&self, x: f64, y: f64) -> BackendResult<Option<FakeEl>> {
        let Some(window) = self.keyboard_window()? else {
            return Ok(None);
        };
        Ok(self
            .element_at(&window, x, y)?
            .filter(|el| self.with(|s| s.nodes[el.0].secure)))
    }

    fn focused_element(&self, window: &WindowInfo<FakeEl>) -> BackendResult<Option<FakeEl>> {
        self.with(|s| {
            if let Some(focus) = s.next_focus.pop_front() {
                return focus
                    .map(|el| el.map(FakeEl))
                    .map_err(|kind| BackendError::new(kind, "scripted focus lookup failure"));
            }
            let mut stack = vec![window.element.0];
            while let Some(index) = stack.pop() {
                let node = &s.nodes[index];
                if !node.dead {
                    if node.focused {
                        return Ok(Some(FakeEl(index)));
                    }
                    stack.extend(node.children.iter().copied());
                }
            }
            Ok(None)
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            platform: "fake",
            capture: Ok(()),
            takeover: self.takeover_support().map_err(|e| e.message),
            background: if self.with(|s| s.background.available) {
                Ok(())
            } else {
                Err("not scripted".into())
            },
            clipboard: Ok(()),
            user_input_watch: Ok(()),
            screen_locked: None,
            secure_input: None,
        }
    }

    fn operation_state_notes(&self) -> Vec<&'static str> {
        self.with(|state| state.operation_state_notes.clone())
    }

    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        self.with(|s| s.guarded_apps.push(app.map(|a| a.name.clone())));
        Box::new(FakeGuard {
            polls: AtomicUsize::new(0),
            script: self.guard.clone(),
        })
    }

    fn read_input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        self.with(|s| s.read_guarded_apps.push(app.map(|a| a.name.clone())));
        Box::new(FakeGuard {
            polls: AtomicUsize::new(0),
            script: self.guard.clone(),
        })
    }

    fn idle_check(&self, _quiet: Duration) -> Result<IdleCheck, String> {
        if self.with(|state| state.takeover.idle.is_empty()) {
            return Err("fake input observation unavailable".into());
        }
        let state = Arc::clone(&self.state);
        Ok(IdleCheck::new(move || {
            let mut state = state.lock().unwrap();
            if let Some(effect) = state.idle_effect.take() {
                effect(&mut state);
            }
            let samples = &mut state.takeover.idle;
            Ok(if samples.len() == 1 {
                samples[0]
            } else {
                samples.pop_front().unwrap()
            })
        }))
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        match self.with(|s| s.takeover.unavailable.clone()) {
            Some(message) => Err(TakeoverError::unavailable(message)),
            None => Ok(()),
        }
    }

    fn frame(&self, _window: &WindowInfo<FakeEl>, el: &FakeEl) -> BackendResult<Option<Rect>> {
        let s = self.state.lock().unwrap();
        let node = s
            .nodes
            .get(el.0)
            .ok_or_else(|| BackendError::stale("no such node"))?;
        if node.dead {
            return Err(BackendError::stale("dead node"));
        }
        Ok(node.frame)
    }

    fn control_banner(&self) -> Result<Option<crate::banner::Banner>, TakeoverError> {
        Ok(None)
    }

    fn begin_takeover(
        &self,
        target: SessionTarget<'_, FakeEl>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        let mut s = self.state.lock().unwrap();
        if let Some(message) = &s.takeover.unavailable {
            return Err(TakeoverError::unavailable(message));
        }
        // The same order as the real backends: refuse before anything is shown.
        if s.takeover.secure_input {
            return Err(TakeoverError::new(
                TakeoverErrorKind::SecureInput,
                "secure input is on",
            ));
        }
        if let Some(message) = s.takeover.banner_error.clone() {
            return Err(TakeoverError::new(TakeoverErrorKind::Banner, message));
        }
        s.takeover.events.push("banner:start".into());
        if let Some(message) = s.takeover.activation_error.clone() {
            // The banner is closed again, as the real backends do when they fail here.
            s.takeover.events.push("banner:stop".into());
            return Err(TakeoverError::new(TakeoverErrorKind::Activation, message));
        }
        if let SessionTarget::Window(window) = target {
            s.takeover
                .events
                .push(format!("activate:{}", window.app.name));
        }
        Ok(Box::new(FakeSession {
            state: Arc::clone(&self.state),
            window: match target {
                SessionTarget::Window(win) => Some(win.element.0),
                SessionTarget::Screen => None,
            },
            background: false,
            ended: false,
            keep_front: false,
            gesture: Vec::new(),
        }))
    }

    fn begin_background(
        &self,
        window: &WindowInfo<FakeEl>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        let mut s = self.state.lock().unwrap();
        s.takeover
            .events
            .push(format!("background:try:{}", window.app.name));
        if let Some(kind) = s.background.start_error {
            return Err(TakeoverError::new(
                kind,
                "scripted background startup failure",
            ));
        }
        if !s.background.available {
            return Err(TakeoverError::new(
                TakeoverErrorKind::BackgroundUnavailable,
                "background input is not available",
            ));
        }
        s.takeover
            .events
            .push(format!("background:start:{}", window.app.name));
        Ok(Box::new(FakeSession {
            state: Arc::clone(&self.state),
            window: Some(window.element.0),
            background: true,
            ended: false,
            keep_front: false,
            gesture: Vec::new(),
        }))
    }
}
